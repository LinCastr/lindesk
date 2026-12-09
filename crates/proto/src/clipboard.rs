//! Bidirectional text clipboard chunking, reassembly, and Linux clipboard I/O.
//!
//! Clipboard text travels over the encrypted Noise UDP channel as 1 KiB chunks
//! (`Msg::Clipboard`). Each chunk is small enough to stay well below the 1280
//! MTU, and callers send each chunk twice so a single dropped datagram does
//! not lose a copy/paste.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::Msg;

/// Cap synced text at 64 KiB so a huge copy never floods the video link.
pub const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;
/// Payload bytes per clipboard datagram.
pub const CLIPBOARD_CHUNK: usize = 1024;
const MAX_PARTS: usize = MAX_CLIPBOARD_BYTES / CLIPBOARD_CHUNK;

/// Splits UTF-8 text into `Msg::Clipboard` chunks, truncating cleanly at a
/// UTF-8 character boundary if it exceeds [`MAX_CLIPBOARD_BYTES`].
pub fn fragment(seq: u32, text: &str) -> Vec<Msg> {
    let mut end = text.len().min(MAX_CLIPBOARD_BYTES);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let bytes = &text.as_bytes()[..end];
    if bytes.is_empty() {
        return Vec::new();
    }
    let total = bytes.len().div_ceil(CLIPBOARD_CHUNK) as u16;
    bytes
        .chunks(CLIPBOARD_CHUNK)
        .enumerate()
        .map(|(i, chunk)| Msg::Clipboard {
            seq,
            part: i as u16,
            total,
            data: chunk.to_vec(),
        })
        .collect()
}

/// Reassembles incoming `Msg::Clipboard` chunks into a UTF-8 string.
#[derive(Default)]
pub struct ClipboardReassembler {
    last_completed: Option<u32>,
    in_flight: Option<InFlight>,
}

struct InFlight {
    seq: u32,
    total: usize,
    parts: Vec<Option<Vec<u8>>>,
    have: usize,
}

impl ClipboardReassembler {
    pub fn push(&mut self, seq: u32, part: u16, total: u16, data: Vec<u8>) -> Option<String> {
        let total = total as usize;
        let part = part as usize;
        if total == 0 || total > MAX_PARTS || part >= total || data.len() > CLIPBOARD_CHUNK {
            return None;
        }
        if let Some(done) = self.last_completed {
            // Ignore duplicates or older transfers.
            if seq == done || seq.wrapping_sub(done) > u32::MAX / 2 {
                return None;
            }
        }
        let reset = match &self.in_flight {
            Some(f) if f.seq == seq && f.total == total => false,
            Some(f) if seq.wrapping_sub(f.seq) > u32::MAX / 2 => return None,
            _ => true,
        };
        if reset {
            self.in_flight = Some(InFlight {
                seq,
                total,
                parts: vec![None; total],
                have: 0,
            });
        }
        let f = self.in_flight.as_mut().unwrap();
        if f.parts[part].is_none() {
            f.parts[part] = Some(data);
            f.have += 1;
        }
        if f.have < f.total {
            return None;
        }
        let finished = self.in_flight.take().unwrap();
        self.last_completed = Some(finished.seq);
        let mut out = Vec::with_capacity(finished.total * CLIPBOARD_CHUNK);
        for p in finished.parts.into_iter().flatten() {
            out.extend_from_slice(&p);
        }
        String::from_utf8(out).ok()
    }
}

/// Reads plain text from the local desktop clipboard (Wayland `wl-paste`, or
/// X11 `xclip`/`xsel`). Returns `None` if unavailable, empty, or non-text.
pub fn read_text() -> Option<String> {
    let out = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        Command::new("wl-paste")
            .args(["--no-newline", "--type", "text/plain;charset=utf-8"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .or_else(|| {
                Command::new("wl-paste")
                    .args(["--no-newline"])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
            })
    } else if std::env::var_os("DISPLAY").is_some() {
        Command::new("xclip")
            .args(["-o", "-selection", "clipboard"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .or_else(|| {
                Command::new("xsel")
                    .args(["-ob"])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
            })
    } else {
        None
    }?;
    if out.stdout.is_empty() || out.stdout.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Writes plain text to the local desktop clipboard (Wayland `wl-copy`, or
/// X11 `xclip`/`xsel`).
pub fn write_text(text: &str) -> bool {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        if pipe_to("wl-copy", &["--type", "text/plain;charset=utf-8"], text) {
            return true;
        }
    }
    if std::env::var_os("DISPLAY").is_some() {
        if pipe_to("xclip", &["-i", "-selection", "clipboard"], text) {
            return true;
        }
        if pipe_to("xsel", &["-ib"], text) {
            return true;
        }
    }
    false
}

fn pipe_to(bin: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_and_multipart_roundtrip_out_of_order() {
        let mut r = ClipboardReassembler::default();
        let small = "hello lindesk 🚀";
        let msgs = fragment(1, small);
        assert_eq!(msgs.len(), 1);
        let Msg::Clipboard { seq, part, total, data } = msgs[0].clone() else { panic!() };
        assert_eq!(r.push(seq, part, total, data.clone()).as_deref(), Some(small));
        // Duplicate is ignored.
        assert_eq!(r.push(seq, part, total, data), None);

        // Multi-part delivered in reverse order with duplicates.
        let big = "a".repeat(CLIPBOARD_CHUNK * 2 + 123);
        let msgs = fragment(2, &big);
        assert_eq!(msgs.len(), 3);
        let mut out = None;
        for m in msgs.iter().rev().chain(msgs.iter()) {
            if let Msg::Clipboard { seq, part, total, data } = m.clone() {
                if let Some(s) = r.push(seq, part, total, data) {
                    assert!(out.is_none());
                    out = Some(s);
                }
            }
        }
        assert_eq!(out.as_deref(), Some(big.as_str()));
    }

    #[test]
    fn truncates_oversized_on_char_boundary() {
        let text = "é".repeat(MAX_CLIPBOARD_BYTES); // 2 bytes per char
        let msgs = fragment(1, &text);
        let mut r = ClipboardReassembler::default();
        let mut out = None;
        for m in msgs {
            if let Msg::Clipboard { seq, part, total, data } = m {
                if let Some(s) = r.push(seq, part, total, data) {
                    out = Some(s);
                }
            }
        }
        let s = out.expect("reassembled");
        assert!(s.len() <= MAX_CLIPBOARD_BYTES);
        assert!(s.chars().all(|c| c == 'é'));
    }
}
