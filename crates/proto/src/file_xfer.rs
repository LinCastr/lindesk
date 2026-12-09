//! Reliable, windowed file transfer over the encrypted Noise UDP channel.
//!
//! Uses cumulative ACKs (`Msg::FileAck { id, next_offset }`) with a small
//! in-flight window so transfers stay fast without starving video frames.
//! Incoming files are written to `.part` in the download directory with strict
//! basename sanitization (no path traversal) and atomically renamed on finish.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::Msg;

pub const FILE_CHUNK: usize = 1024;
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024; // 100 MiB
pub const MAX_FILE_NAME: usize = 128;
const WINDOW_CHUNKS: usize = 8;
const RETRANSMIT_MS: u64 = 180;

/// Strips directory components, traversal attempts, and control characters.
pub fn sanitize_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("file");
    let clean: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\' && *c != '\0')
        .take(MAX_FILE_NAME)
        .collect();
    let trimmed = clean.trim().trim_matches('.');
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Directory where received files are saved (`LINDESK_DOWNLOAD_DIR` overrides
/// for tests; defaults to `~/Downloads/lindesk`).
pub fn download_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LINDESK_DOWNLOAD_DIR") {
        return PathBuf::from(d);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let dl = PathBuf::from(&home).join("Downloads");
        if dl.exists() {
            return dl.join("lindesk");
        }
        return PathBuf::from(home).join("lindesk-files");
    }
    PathBuf::from("lindesk-files")
}

/// Picks a non-colliding path inside `dir` (appends `-1`, `-2`, ... if needed).
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    for n in 1..10_000u32 {
        let alt = match ext {
            Some(e) => format!("{stem}-{n}.{e}"),
            None => format!("{stem}-{n}"),
        };
        let p = dir.join(alt);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}-copy"))
}

pub struct FileSender {
    pub id: u32,
    pub name: String,
    pub size: u64,
    file: File,
    acked: u64,
    sent_to: u64,
    started_ack: bool,
    last_tx: Instant,
}

impl FileSender {
    pub fn open(id: u32, path: &Path) -> Result<Self> {
        let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
        ensure!(meta.is_file(), "not a regular file");
        let size = meta.len();
        ensure!(size <= MAX_FILE_BYTES, "file exceeds 100 MiB limit");
        let raw_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
        let name = sanitize_name(raw_name);
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        Ok(Self {
            id,
            name,
            size,
            file,
            acked: 0,
            sent_to: 0,
            started_ack: false,
            last_tx: Instant::now() - Duration::from_secs(1),
        })
    }

    pub fn acked(&self) -> u64 {
        self.acked
    }

    pub fn is_done(&self) -> bool {
        self.started_ack && self.acked >= self.size
    }

    /// Processes an incoming `FileAck`. Returns `true` if progress advanced.
    pub fn on_ack(&mut self, id: u32, next_offset: u64) -> bool {
        if id != self.id {
            return false;
        }
        let was_started = self.started_ack;
        self.started_ack = true;
        let clamped = next_offset.min(self.size);
        if clamped > self.acked {
            self.acked = clamped;
            if self.sent_to < self.acked {
                self.sent_to = self.acked;
            }
            return true;
        }
        !was_started
    }

    /// Produces the next batch of packets to send (window fill or retransmit).
    pub fn poll(&mut self) -> Vec<Msg> {
        if self.is_done() {
            return Vec::new();
        }
        let timed_out = self.last_tx.elapsed() >= Duration::from_millis(RETRANSMIT_MS);
        if !self.started_ack {
            if !timed_out {
                return Vec::new();
            }
            self.last_tx = Instant::now();
            return vec![Msg::FileStart { id: self.id, size: self.size, name: self.name.clone() }];
        }
        if timed_out {
            self.sent_to = self.acked;
        }
        let window_end = (self.acked + (WINDOW_CHUNKS * FILE_CHUNK) as u64).min(self.size);
        if self.sent_to >= window_end {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut buf = vec![0u8; FILE_CHUNK];
        while self.sent_to < window_end {
            let offset = self.sent_to;
            let want = ((window_end - offset) as usize).min(FILE_CHUNK);
            if self.file.seek(SeekFrom::Start(offset)).is_err() {
                break;
            }
            let Ok(n) = self.file.read(&mut buf[..want]) else { break };
            if n == 0 {
                break;
            }
            out.push(Msg::FileChunk { id: self.id, offset, data: buf[..n].to_vec() });
            self.sent_to += n as u64;
        }
        if !out.is_empty() {
            self.last_tx = Instant::now();
        }
        out
    }
}

pub struct FileReceiver {
    pub id: u32,
    pub name: String,
    pub size: u64,
    pub received: u64,
    part_path: PathBuf,
    final_path: PathBuf,
    file: Option<File>,
    finished: bool,
}

impl FileReceiver {
    pub fn start(id: u32, size: u64, raw_name: &str) -> Result<Self> {
        ensure!(size <= MAX_FILE_BYTES, "incoming file too large");
        let name = sanitize_name(raw_name);
        let dir = download_dir();
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let final_path = unique_path(&dir, &name);
        let part_path = final_path.with_extension(format!(
            "{}.part",
            final_path.extension().and_then(|e| e.to_str()).unwrap_or("lindesk")
        ));
        let file = File::create(&part_path).with_context(|| format!("create {}", part_path.display()))?;
        let mut r = Self {
            id,
            name,
            size,
            received: 0,
            part_path,
            final_path,
            file: Some(file),
            finished: false,
        };
        if size == 0 {
            r.finish()?;
        }
        Ok(r)
    }

    pub fn is_done(&self) -> bool {
        self.finished
    }

    pub fn saved_path(&self) -> Option<&Path> {
        self.finished.then_some(self.final_path.as_path())
    }

    /// Accepts an in-order chunk; always returns the cumulative `FileAck` to send back.
    pub fn on_chunk(&mut self, id: u32, offset: u64, data: &[u8]) -> Result<Msg> {
        if id != self.id {
            bail!("mismatched file id");
        }
        if !self.finished && offset == self.received && !data.is_empty() {
            let rem = (self.size - self.received) as usize;
            let take = data.len().min(rem);
            if let Some(f) = self.file.as_mut() {
                f.write_all(&data[..take])?;
            }
            self.received += take as u64;
            if self.received >= self.size {
                self.finish()?;
            }
        }
        Ok(Msg::FileAck { id: self.id, next_offset: self.received })
    }

    pub fn ack(&self) -> Msg {
        Msg::FileAck { id: self.id, next_offset: self.received }
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(mut f) = self.file.take() {
            f.flush()?;
        }
        fs::rename(&self.part_path, &self.final_path)?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for FileReceiver {
    fn drop(&mut self) {
        if !self.finished {
            drop(self.file.take());
            let _ = fs::remove_file(&self.part_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_blocks_traversal() {
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name(r"C:\Windows\System32\cmd.exe"), "cmd.exe");
        assert_eq!(sanitize_name("..."), "file");
        assert_eq!(sanitize_name("hello\0world\n.txt"), "helloworld.txt");
    }

    #[test]
    fn windowed_transfer_recovers_from_loss() {
        let dir = std::env::temp_dir().join(format!("lindesk-xfer-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("sample.bin");
        let payload: Vec<u8> = (0..12_345u32).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &payload).unwrap();

        let dl = dir.join("dl");
        // SAFETY: single-threaded test setting isolated download dir.
        unsafe { std::env::set_var("LINDESK_DOWNLOAD_DIR", &dl) };

        let mut sender = FileSender::open(42, &src).unwrap();
        let start = sender.poll();
        assert_eq!(start.len(), 1);
        let Msg::FileStart { id, size, name } = start[0].clone() else { panic!() };
        let mut recv = FileReceiver::start(id, size, &name).unwrap();
        let Msg::FileAck { id: aid, next_offset } = recv.ack() else { panic!() };
        assert!(sender.on_ack(aid, next_offset));

        let mut drop_once = true;
        for _ in 0..50 {
            if sender.is_done() {
                break;
            }
            let pkts = sender.poll();
            if pkts.is_empty() {
                std::thread::sleep(Duration::from_millis(RETRANSMIT_MS + 10));
                continue;
            }
            for p in pkts {
                if let Msg::FileChunk { id, offset, data } = p {
                    // Simulate dropping the 3rd chunk once.
                    if drop_once && offset == (FILE_CHUNK * 2) as u64 {
                        drop_once = false;
                        continue;
                    }
                    let Msg::FileAck { id, next_offset } = recv.on_chunk(id, offset, &data).unwrap() else { panic!() };
                    sender.on_ack(id, next_offset);
                }
            }
        }
        assert!(sender.is_done());
        assert!(recv.is_done());
        let saved = fs::read(recv.saved_path().unwrap()).unwrap();
        assert_eq!(saved, payload);
        let _ = fs::remove_dir_all(&dir);
    }
}
