//! Local session recording: writes incoming H.264 Annex-B access units
//! directly to disk (`~/Videos/lindesk/lindesk-<timestamp>.h264`, or
//! `LINDESK_RECORD_DIR`), starting cleanly on the first keyframe (SPS/PPS/IDR)
//! so the file is immediately playable in mpv/vlc or remuxable with ffmpeg.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

pub fn record_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LINDESK_RECORD_DIR") {
        return PathBuf::from(d);
    }
    if let Some(home) = std::env::var_os("HOME") {
        for sub in ["Videos", "Vídeos"] {
            let p = PathBuf::from(&home).join(sub);
            if p.exists() {
                return p.join("lindesk");
            }
        }
        return PathBuf::from(home).join("lindesk-recordings");
    }
    PathBuf::from("lindesk-recordings")
}

pub struct Recorder {
    path: PathBuf,
    writer: BufWriter<File>,
    got_keyframe: bool,
    frames: u64,
}

impl Recorder {
    pub fn start() -> Result<Self> {
        let dir = record_dir();
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut path = dir.join(format!("lindesk-{ts}.h264"));
        let mut suffix = 1u32;
        while path.exists() {
            path = dir.join(format!("lindesk-{ts}-{suffix}.h264"));
            suffix += 1;
        }
        let file = File::create(&path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self {
            path,
            writer: BufWriter::new(file),
            got_keyframe: false,
            frames: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn push(&mut self, data: &[u8], key: bool) {
        if !self.got_keyframe {
            if !key {
                return;
            }
            self.got_keyframe = true;
        }
        if self.writer.write_all(data).is_ok() {
            self.frames += 1;
        }
    }

    pub fn finish(mut self) -> PathBuf {
        let _ = self.writer.flush();
        self.path.clone()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.writer.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_keyframe_and_writes_frames() {
        let dir = std::env::temp_dir().join(format!("lindesk-rec-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // SAFETY: isolated unit test directory.
        unsafe { std::env::set_var("LINDESK_RECORD_DIR", &dir) };

        let mut rec = Recorder::start().unwrap();
        rec.push(b"delta-before-key", false);
        rec.push(b"KEYFRAME", true);
        rec.push(b"DELTA1", false);
        let path = rec.finish();

        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes, b"KEYFRAMEDELTA1");
        let _ = fs::remove_dir_all(&dir);
    }
}
