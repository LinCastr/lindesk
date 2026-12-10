//! Wire protocol shared by host and client.
//!
//! A connection starts with a Noise XX handshake (see [`session`]) that gives
//! both sides each other's long-term public key and fresh session keys; after
//! that every datagram is `counter(8, LE) || ChaCha20-Poly1305(plaintext)`.
//! A sliding window on the receiver rejects replays.
//!
//! Plaintext is `type(1) || body`. Video travels as fragments of one H.264
//! access unit each; losing any fragment drops the whole frame (see
//! [`Reassembler`]) because retransmitting is slower than the next frame.

pub mod auth;
pub mod clipboard;
pub mod events;
pub mod file_xfer;
pub mod id;
pub mod session;

pub use session::{Identity, Initiator, Responder, Session};

use std::collections::HashMap;

use anyhow::{Result, bail, ensure};
use reed_solomon_erasure::galois_8::ReedSolomon;

pub const VERSION: u16 = 3;
/// Payload bytes of one video fragment. Keeps the datagram under a 1280 MTU.
pub const FRAG_PAYLOAD: usize = 1100;
pub const MAX_AUDIO_PACKET: usize = 1200;
pub const MAX_CHAT_BYTES: usize = 1000;
pub const MAX_PASSWORD_BYTES: usize = 128;
pub const MAX_DATAGRAM: usize = 1500;
pub const MAX_NAME: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    /// Absolute position, 0..=65535 across the captured screen.
    MouseAbs { x: u16, y: u16 },
    /// Linux evdev button code (BTN_LEFT = 0x110 ...).
    Button { code: u16, down: bool },
    /// Linux evdev key code. `state`: 0 up, 1 down, 2 repeat.
    Key { code: u16, state: u8 },
    Wheel { dx: i16, dy: i16 },
    /// Release every pressed key and button (sent on focus loss).
    ReleaseAll,
}

/// One datagram of video: a data or parity shard of an FEC group.
///
/// A frame (H.264 access unit) is cut into groups of at most [`GROUP_DATA`]
/// data shards; each group gets `m` Reed-Solomon parity shards, so any `k`
/// of its `k + m` shards rebuild it. Shard `idx < k` is data, the rest parity.
#[derive(Clone, Debug, PartialEq)]
pub struct Shard {
    pub frame: u32,
    pub key: bool,
    pub group: u8,
    pub groups: u8,
    pub idx: u8,
    pub k: u8,
    pub m: u8,
    /// Length of the whole access unit in bytes.
    pub len: u32,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    /// First transport message: protocol version and a display name of the client computer.
    Hello { version: u16, name: String },
    Video(Shard),
    RequestKeyframe,
    /// Receive report for the last interval; drives the host's bitrate control.
    Stats { frames_ok: u32, frames_lost: u32 },
    Ping(u64),
    Pong(u64),
    /// `seq` lets the host drop the duplicate copies of a reliable event.
    Input { seq: u32, ev: InputEvent },
    Bye,
    /// Host's answer to Hello: 0 waiting for the owner, 1 accepted, 2 denied.
    Status(u8),
    /// UTF-8 clipboard chunk (see [`clipboard`]).
    Clipboard { seq: u32, part: u16, total: u16, data: Vec<u8> },
    /// One Opus audio frame (typically 20 ms at 48 kHz stereo).
    Audio { seq: u32, data: Vec<u8> },
    /// In-session chat text message (sent reliably via seq dedup).
    Chat { seq: u32, text: String },
    /// Begin a file transfer (see [`file_xfer`]).
    FileStart { id: u32, size: u64, name: String },
    /// One file data chunk at `offset`.
    FileChunk { id: u32, offset: u64, data: Vec<u8> },
    /// Cumulative ACK: receiver has written all bytes up to `next_offset`.
    FileAck { id: u32, next_offset: u64 },
    /// Unattended access password (sent inside the encrypted Noise channel).
    Auth { password: String },
    /// True while the physical user on the host moved their mouse (3s click lock).
    ControlLock(bool),
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(32);
        match self {
            Msg::Hello { version, name } => {
                b.push(1);
                b.extend_from_slice(&version.to_le_bytes());
                b.extend_from_slice(&name.as_bytes()[..name.len().min(MAX_NAME)]);
            }
            Msg::Video(sh) => {
                b.push(2);
                b.extend_from_slice(&sh.frame.to_le_bytes());
                b.extend_from_slice(&[sh.key as u8, sh.group, sh.groups, sh.idx, sh.k, sh.m]);
                b.extend_from_slice(&sh.len.to_le_bytes());
                b.extend_from_slice(&sh.data);
            }
            Msg::RequestKeyframe => b.push(3),
            Msg::Stats { frames_ok, frames_lost } => {
                b.push(4);
                b.extend_from_slice(&frames_ok.to_le_bytes());
                b.extend_from_slice(&frames_lost.to_le_bytes());
            }
            Msg::Ping(t) => {
                b.push(5);
                b.extend_from_slice(&t.to_le_bytes());
            }
            Msg::Pong(t) => {
                b.push(6);
                b.extend_from_slice(&t.to_le_bytes());
            }
            Msg::Input { seq, ev } => {
                b.push(7);
                b.extend_from_slice(&seq.to_le_bytes());
                match ev {
                    InputEvent::MouseAbs { x, y } => {
                        b.push(0);
                        b.extend_from_slice(&x.to_le_bytes());
                        b.extend_from_slice(&y.to_le_bytes());
                    }
                    InputEvent::Button { code, down } => {
                        b.push(1);
                        b.extend_from_slice(&code.to_le_bytes());
                        b.push(*down as u8);
                    }
                    InputEvent::Key { code, state } => {
                        b.push(2);
                        b.extend_from_slice(&code.to_le_bytes());
                        b.push(*state);
                    }
                    InputEvent::Wheel { dx, dy } => {
                        b.push(3);
                        b.extend_from_slice(&dx.to_le_bytes());
                        b.extend_from_slice(&dy.to_le_bytes());
                    }
                    InputEvent::ReleaseAll => b.push(4),
                }
            }
            Msg::Bye => b.push(8),
            Msg::Status(v) => {
                b.push(9);
                b.push(*v);
            }
            Msg::Clipboard { seq, part, total, data } => {
                b.push(10);
                b.extend_from_slice(&seq.to_le_bytes());
                b.extend_from_slice(&part.to_le_bytes());
                b.extend_from_slice(&total.to_le_bytes());
                b.extend_from_slice(data);
            }
            Msg::Audio { seq, data } => {
                b.push(11);
                b.extend_from_slice(&seq.to_le_bytes());
                b.extend_from_slice(data);
            }
            Msg::Chat { seq, text } => {
                b.push(12);
                b.extend_from_slice(&seq.to_le_bytes());
                let mut end = text.len().min(MAX_CHAT_BYTES);
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                b.extend_from_slice(&text.as_bytes()[..end]);
            }
            Msg::FileStart { id, size, name } => {
                b.push(13);
                b.extend_from_slice(&id.to_le_bytes());
                b.extend_from_slice(&size.to_le_bytes());
                let clean = file_xfer::sanitize_name(name);
                b.extend_from_slice(clean.as_bytes());
            }
            Msg::FileChunk { id, offset, data } => {
                b.push(14);
                b.extend_from_slice(&id.to_le_bytes());
                b.extend_from_slice(&offset.to_le_bytes());
                b.extend_from_slice(&data[..data.len().min(file_xfer::FILE_CHUNK)]);
            }
            Msg::FileAck { id, next_offset } => {
                b.push(15);
                b.extend_from_slice(&id.to_le_bytes());
                b.extend_from_slice(&next_offset.to_le_bytes());
            }
            Msg::Auth { password } => {
                b.push(16);
                let mut end = password.len().min(MAX_PASSWORD_BYTES);
                while end > 0 && !password.is_char_boundary(end) {
                    end -= 1;
                }
                b.extend_from_slice(&password.as_bytes()[..end]);
            }
            Msg::ControlLock(locked) => {
                b.push(17);
                b.push(*locked as u8);
            }
        }
        b
    }

    pub fn decode(p: &[u8]) -> Result<Msg> {
        ensure!(!p.is_empty(), "empty message");
        let u16_at = |i: usize| -> Result<u16> {
            Ok(u16::from_le_bytes(p.get(i..i + 2).ok_or_else(|| anyhow::anyhow!("short"))?.try_into()?))
        };
        let u32_at = |i: usize| -> Result<u32> {
            Ok(u32::from_le_bytes(p.get(i..i + 4).ok_or_else(|| anyhow::anyhow!("short"))?.try_into()?))
        };
        let u64_at = |i: usize| -> Result<u64> {
            Ok(u64::from_le_bytes(p.get(i..i + 8).ok_or_else(|| anyhow::anyhow!("short"))?.try_into()?))
        };
        let u8_at = |i: usize| -> Result<u8> { p.get(i).copied().ok_or_else(|| anyhow::anyhow!("short")) };
        Ok(match p[0] {
            1 => Msg::Hello {
                version: u16_at(1)?,
                name: String::from_utf8_lossy(p.get(3..).unwrap_or_default()).chars().filter(|c| !c.is_control()).take(MAX_NAME).collect(),
            },
            2 => {
                let (group, groups, idx, k, m) = (u8_at(6)?, u8_at(7)?, u8_at(8)?, u8_at(9)?, u8_at(10)?);
                ensure!(k > 0 && groups > 0 && group < groups, "bad group");
                ensure!((idx as usize) < k as usize + m as usize, "bad shard index");
                let data = p.get(15..).unwrap_or_default().to_vec();
                ensure!(data.len() == FRAG_PAYLOAD, "bad shard size");
                Msg::Video(Shard { frame: u32_at(1)?, key: u8_at(5)? != 0, group, groups, idx, k, m, len: u32_at(11)?, data })
            }
            3 => Msg::RequestKeyframe,
            4 => Msg::Stats { frames_ok: u32_at(1)?, frames_lost: u32_at(5)? },
            5 => Msg::Ping(u64_at(1)?),
            6 => Msg::Pong(u64_at(1)?),
            7 => {
                let seq = u32_at(1)?;
                let ev = match u8_at(5)? {
                    0 => InputEvent::MouseAbs { x: u16_at(6)?, y: u16_at(8)? },
                    1 => InputEvent::Button { code: u16_at(6)?, down: u8_at(8)? != 0 },
                    2 => InputEvent::Key { code: u16_at(6)?, state: u8_at(8)? },
                    3 => InputEvent::Wheel { dx: u16_at(6)? as i16, dy: u16_at(8)? as i16 },
                    4 => InputEvent::ReleaseAll,
                    k => bail!("unknown input kind {k}"),
                };
                Msg::Input { seq, ev }
            }
            8 => Msg::Bye,
            9 => Msg::Status(u8_at(1)?),
            10 => {
                let seq = u32_at(1)?;
                let part = u16_at(5)?;
                let total = u16_at(7)?;
                let data = p.get(9..).unwrap_or_default().to_vec();
                ensure!(data.len() <= clipboard::CLIPBOARD_CHUNK, "clipboard chunk too large");
                Msg::Clipboard { seq, part, total, data }
            }
            11 => {
                let seq = u32_at(1)?;
                let data = p.get(5..).unwrap_or_default().to_vec();
                ensure!(!data.is_empty() && data.len() <= MAX_AUDIO_PACKET, "bad audio packet size");
                Msg::Audio { seq, data }
            }
            12 => {
                let seq = u32_at(1)?;
                let raw = p.get(5..).unwrap_or_default();
                ensure!(!raw.is_empty() && raw.len() <= MAX_CHAT_BYTES, "bad chat message size");
                let text = String::from_utf8_lossy(raw)
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
                Msg::Chat { seq, text }
            }
            13 => {
                let id = u32_at(1)?;
                let size = u64_at(5)?;
                ensure!(size <= file_xfer::MAX_FILE_BYTES, "file too large");
                let raw = String::from_utf8_lossy(p.get(13..).unwrap_or_default());
                Msg::FileStart { id, size, name: file_xfer::sanitize_name(&raw) }
            }
            14 => {
                let id = u32_at(1)?;
                let offset = u64_at(5)?;
                let data = p.get(13..).unwrap_or_default().to_vec();
                ensure!(!data.is_empty() && data.len() <= file_xfer::FILE_CHUNK, "bad file chunk size");
                Msg::FileChunk { id, offset, data }
            }
            15 => Msg::FileAck { id: u32_at(1)?, next_offset: u64_at(5)? },
            16 => {
                let raw = p.get(1..).unwrap_or_default();
                ensure!(!raw.is_empty() && raw.len() <= MAX_PASSWORD_BYTES, "bad auth length");
                Msg::Auth { password: String::from_utf8(raw.to_vec())? }
            }
            17 => Msg::ControlLock(u8_at(1)? != 0),
            t => bail!("unknown message type {t}"),
        })
    }
}

/// Most data shards in one FEC group (GF(2^8) allows 255 shards in total).
pub const GROUP_DATA: usize = 200;

/// Splits one access unit into FEC-protected shards.
/// `parity_permille` is parity shards per 1000 data shards (150 = 15 %); 0 disables FEC.
pub fn fragment(frame: u32, key: bool, au: &[u8], parity_permille: u32) -> Vec<Msg> {
    let total = au.len().div_ceil(FRAG_PAYLOAD).max(1);
    let groups = total.div_ceil(GROUP_DATA);
    let mut out = Vec::with_capacity(total + total / 6 + groups);
    for g in 0..groups {
        let lo = (g * GROUP_DATA * FRAG_PAYLOAD).min(au.len());
        let hi = ((g + 1) * GROUP_DATA * FRAG_PAYLOAD).min(au.len());
        let chunk = &au[lo..hi];
        let k = chunk.len().div_ceil(FRAG_PAYLOAD).max(1);
        let m = if parity_permille == 0 {
            0
        } else {
            ((k as u32 * parity_permille).div_ceil(1000).max(1) as usize).min(255 - k)
        };
        let mut shards: Vec<Vec<u8>> = (0..k + m)
            .map(|i| {
                let mut v = vec![0u8; FRAG_PAYLOAD];
                if i < k {
                    let part = &chunk[(i * FRAG_PAYLOAD).min(chunk.len())..((i + 1) * FRAG_PAYLOAD).min(chunk.len())];
                    v[..part.len()].copy_from_slice(part);
                }
                v
            })
            .collect();
        if m > 0 {
            ReedSolomon::new(k, m).expect("rs params").encode(&mut shards).expect("rs encode");
        }
        for (i, data) in shards.into_iter().enumerate() {
            out.push(Msg::Video(Shard {
                frame,
                key,
                group: g as u8,
                groups: groups as u8,
                idx: i as u8,
                k: k as u8,
                m: m as u8,
                len: au.len() as u32,
                data,
            }));
        }
    }
    out
}

/// A frame the decoder may consume.
pub struct Frame {
    pub key: bool,
    pub data: Vec<u8>,
}

struct Group {
    k: u8,
    m: u8,
    shards: Vec<Option<Vec<u8>>>,
    got: usize,
    done: Option<Vec<u8>>,
}

struct Partial {
    key: bool,
    len: u32,
    groups: Vec<Option<Group>>,
    ndone: usize,
}

impl Partial {
    fn new(sh: &Shard) -> Self {
        Self { key: sh.key, len: sh.len, groups: (0..sh.groups).map(|_| None).collect(), ndone: 0 }
    }

    /// Stores a shard; true once every group of the frame is rebuilt.
    fn add(&mut self, sh: Shard) -> Result<bool> {
        ensure!(sh.groups as usize == self.groups.len() && sh.len == self.len, "inconsistent shard");
        let g = self.groups[sh.group as usize].get_or_insert_with(|| Group {
            k: sh.k,
            m: sh.m,
            shards: vec![None; sh.k as usize + sh.m as usize],
            got: 0,
            done: None,
        });
        ensure!(g.k == sh.k && g.m == sh.m, "inconsistent group");
        if g.done.is_some() || g.shards[sh.idx as usize].is_some() {
            return Ok(self.ndone == self.groups.len());
        }
        g.shards[sh.idx as usize] = Some(sh.data);
        g.got += 1;
        if g.got >= g.k as usize {
            let k = g.k as usize;
            if g.shards[..k].iter().any(Option::is_none) {
                ReedSolomon::new(k, g.m as usize)?.reconstruct_data(&mut g.shards)?;
            }
            let mut bytes = Vec::with_capacity(k * FRAG_PAYLOAD);
            for s in &g.shards[..k] {
                bytes.extend_from_slice(s.as_ref().expect("data shard rebuilt"));
            }
            g.done = Some(bytes);
            self.ndone += 1;
        }
        Ok(self.ndone == self.groups.len())
    }

    fn assemble(self) -> Vec<u8> {
        let mut data: Vec<u8> = self.groups.into_iter().flatten().filter_map(|g| g.done).flatten().collect();
        data.truncate(self.len as usize);
        data
    }
}

/// How many newer incomplete frames may arrive before an older incomplete
/// frame is considered lost. Absorbs modest UDP/VPN reordering without
/// adding latency when frames arrive in order.
const REORDER_WINDOW: u32 = 6;

/// Rebuilds frames with latency over completeness:
///
/// * a frame is delivered the moment enough shards arrive (parity is only
///   decoded when a data shard is actually missing);
/// * when a newer frame completes, every older incomplete frame is abandoned;
/// * incomplete frames are only abandoned by newer *incomplete* frames once
///   they fall more than [`REORDER_WINDOW`] behind, so packet reordering
///   across consecutive frames does not trigger a loss cascade;
/// * until the first keyframe arrives, delta frames are withheld (the decoder
///   cannot start without one); after that, a loss only requests a keyframe
///   and later deltas keep flowing. A brief smear beats a frozen or black
///   screen when big keyframes struggle to cross a lossy link.
pub struct Reassembler {
    partial: HashMap<u32, Partial>,
    /// Highest frame already completed or abandoned; older shards are ignored.
    floor: Option<u32>,
    newest_done: Option<u32>,
    /// A keyframe is wanted (start of stream or after a loss).
    waiting_key: bool,
    /// At least one keyframe was delivered, so the decoder can follow deltas.
    synced: bool,
    pub ok: u32,
    pub lost: u32,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self { partial: HashMap::new(), floor: None, newest_done: None, waiting_key: true, synced: false, ok: 0, lost: 0 }
    }
}

/// What the caller must do after feeding a shard.
#[derive(Default)]
pub struct Pushed {
    pub frame: Option<Frame>,
    /// Ask the host for a keyframe now.
    pub need_keyframe: bool,
}

fn newer(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < u32::MAX / 2
}

impl Reassembler {
    pub fn push(&mut self, sh: Shard) -> Pushed {
        let mut out = Pushed::default();
        let frame = sh.frame;
        if let Some(floor) = self.floor {
            if !newer(frame, floor) {
                return out; // late shard of a frame we already settled or abandoned
            }
        }
        let p = self.partial.entry(frame).or_insert_with(|| Partial::new(&sh));
        if !p.add(sh).unwrap_or(false) {
            // Only abandon frames that fell past the reordering window.
            let cutoff = frame.wrapping_sub(REORDER_WINDOW);
            self.abandon_older_than(cutoff, &mut out);
            return out;
        }
        let p = self.partial.remove(&frame).unwrap();
        self.abandon_older_than(frame, &mut out);
        self.partial.retain(|f, _| newer(*f, frame));
        let skipped = match self.newest_done {
            Some(d) => frame.wrapping_sub(d).saturating_sub(1),
            None => 0,
        };
        self.newest_done = Some(frame);
        self.advance_floor(frame);
        if skipped > 0 && !p.key {
            // frames vanished entirely (no shard ever arrived)
            self.lost += skipped;
            self.waiting_key = true;
            out.need_keyframe = true;
        }
        if p.key {
            self.waiting_key = false;
            self.synced = true;
        }
        if self.waiting_key {
            out.need_keyframe = true;
        }
        if !self.synced {
            // Count it, so the host's rate control sees that nothing is shown.
            self.lost += 1;
            return out;
        }
        let key = p.key;
        self.ok += 1;
        out.frame = Some(Frame { key, data: p.assemble() });
        out
    }

    fn advance_floor(&mut self, frame: u32) {
        if self.floor.is_none_or(|f| newer(frame, f)) {
            self.floor = Some(frame);
        }
    }

    fn abandon_older_than(&mut self, frame: u32, out: &mut Pushed) {
        let stale: Vec<u32> = self.partial.keys().copied().filter(|f| newer(frame, *f)).collect();
        if !stale.is_empty() {
            for f in &stale {
                self.partial.remove(f);
                self.advance_floor(*f);
            }
            self.lost += stale.len() as u32;
            self.waiting_key = true;
            out.need_keyframe = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_roundtrip() {
        for m in [
            Msg::Hello { version: 1, name: "PC de Teste".into() },
            Msg::Status(1),
            Msg::ControlLock(true),
            Msg::ControlLock(false),
            Msg::RequestKeyframe,
            Msg::Stats { frames_ok: 5, frames_lost: 2 },
            Msg::Input { seq: 9, ev: InputEvent::MouseAbs { x: 1, y: 65535 } },
            Msg::Input { seq: 9, ev: InputEvent::Wheel { dx: -3, dy: 7 } },
            Msg::Input { seq: 1, ev: InputEvent::Key { code: 30, state: 2 } },
            Msg::Video(Shard { frame: 3, key: true, group: 0, groups: 1, idx: 1, k: 2, m: 1, len: 5, data: vec![7; FRAG_PAYLOAD] }),
            Msg::Clipboard { seq: 4, part: 0, total: 2, data: b"copied text".to_vec() },
            Msg::Audio { seq: 77, data: vec![0xaa, 0xbb, 0xcc] },
            Msg::Chat { seq: 12, text: "hello from chat!".into() },
            Msg::FileStart { id: 1, size: 4096, name: "report.pdf".into() },
            Msg::FileChunk { id: 1, offset: 1024, data: vec![1, 2, 3, 4] },
            Msg::FileAck { id: 1, next_offset: 2048 },
            Msg::Auth { password: "secret-pass".into() },
        ] {
            assert_eq!(Msg::decode(&m.encode()).unwrap(), m);
        }
    }

    fn feed(r: &mut Reassembler, frame: u32, key: bool, au: &[u8], fec: u32, skip: &[usize]) -> Vec<Pushed> {
        let mut res = Vec::new();
        for (i, m) in fragment(frame, key, au, fec).into_iter().enumerate() {
            if skip.contains(&i) {
                continue;
            }
            if let Msg::Video(sh) = m {
                res.push(r.push(sh));
            }
        }
        res
    }

    #[test]
    fn delivers_in_order() {
        let mut r = Reassembler::default();
        let au: Vec<u8> = (0..3000u32).map(|x| x as u8).collect();
        let out = feed(&mut r, 0, true, &au, 150, &[]);
        assert_eq!(out.iter().find_map(|p| p.frame.as_ref()).unwrap().data, au);
        assert_eq!(feed(&mut r, 1, false, &au, 150, &[]).iter().filter(|p| p.frame.is_some()).count(), 1);
        assert_eq!((r.ok, r.lost), (2, 0));
    }

    #[test]
    fn fec_recovers_lost_shards() {
        let mut r = Reassembler::default();
        let au: Vec<u8> = (0..60_000u32).map(|x| (x * 7) as u8).collect(); // 55 data shards
        let out = feed(&mut r, 0, true, &au, 150, &[3, 20, 40]); // 3 of 55 data lost, 9 parity
        assert_eq!(out.iter().find_map(|p| p.frame.as_ref()).unwrap().data, au);
        assert_eq!(r.lost, 0);
    }

    #[test]
    fn large_frame_uses_several_groups() {
        let mut r = Reassembler::default();
        let au: Vec<u8> = (0..300_000u32).map(|x| (x ^ (x >> 8)) as u8).collect(); // 273 shards -> 2 groups
        let out = feed(&mut r, 0, true, &au, 100, &[5, 250]);
        assert_eq!(out.iter().find_map(|p| p.frame.as_ref()).unwrap().data, au);
    }

    #[test]
    fn unrecoverable_loss_waits_for_keyframe() {
        let mut r = Reassembler::default();
        let au = vec![1u8; 3000]; // 3 data + 1 parity
        feed(&mut r, 0, true, &au, 150, &[]);
        feed(&mut r, 1, false, &au, 150, &[0, 1]); // 2 lost > 1 parity
        let out = feed(&mut r, 2, false, &au, 150, &[]);
        assert!(out.iter().any(|p| p.need_keyframe));
        assert!(out.iter().any(|p| p.frame.is_some()), "delta after loss keeps flowing once synced");
        let out = feed(&mut r, 3, true, &au, 150, &[]);
        assert!(out.iter().any(|p| p.frame.is_some()));
        assert!(out.iter().all(|p| !p.need_keyframe), "keyframe clears the request");
        assert!(r.lost >= 1);
    }

    #[test]
    fn deltas_before_first_keyframe_are_withheld_and_counted() {
        let mut r = Reassembler::default();
        let au = vec![1u8; 3000];
        let out = feed(&mut r, 0, false, &au, 150, &[]);
        assert!(out.iter().all(|p| p.frame.is_none()));
        assert!(out.iter().any(|p| p.need_keyframe));
        assert_eq!((r.ok, r.lost), (0, 1));
        let out = feed(&mut r, 1, true, &au, 150, &[]);
        assert!(out.iter().any(|p| p.frame.is_some()));
    }

    #[test]
    fn no_fec_mode() {
        let mut r = Reassembler::default();
        let au = vec![9u8; 2500];
        let out = feed(&mut r, 0, true, &au, 0, &[]);
        assert_eq!(out.iter().find_map(|p| p.frame.as_ref()).unwrap().data, au);
    }

    #[test]
    fn tolerates_reordering_between_frames() {
        let mut r = Reassembler::default();
        let au0 = vec![1u8; 3000]; // 3 data + 1 parity
        let au1 = vec![2u8; 3000];
        let f0: Vec<Shard> = fragment(0, true, &au0, 0).into_iter().filter_map(|m| if let Msg::Video(s) = m { Some(s) } else { None }).collect();
        let f1: Vec<Shard> = fragment(1, false, &au1, 0).into_iter().filter_map(|m| if let Msg::Video(s) = m { Some(s) } else { None }).collect();
        // Interleave shards of frame 1 before frame 0 finishes.
        assert!(r.push(f0[0].clone()).frame.is_none());
        assert!(r.push(f0[1].clone()).frame.is_none());
        assert!(r.push(f1[0].clone()).frame.is_none());
        assert_eq!(r.push(f0[2].clone()).frame.unwrap().data, au0);
        assert!(r.push(f1[1].clone()).frame.is_none());
        assert_eq!(r.push(f1[2].clone()).frame.unwrap().data, au1);
        assert_eq!((r.ok, r.lost), (2, 0));
    }

    #[test]
    fn abandoned_frame_is_never_counted_twice() {
        let mut r = Reassembler::default();
        let au = vec![3u8; 4000];
        let f0: Vec<Shard> = fragment(0, true, &au, 0).into_iter().filter_map(|m| if let Msg::Video(s) = m { Some(s) } else { None }).collect();
        r.push(f0[0].clone());
        // Push partial shard of frame 7 (> REORDER_WINDOW ahead) to abandon frame 0.
        let f7: Vec<Shard> = fragment(7, true, &au, 0).into_iter().filter_map(|m| if let Msg::Video(s) = m { Some(s) } else { None }).collect();
        r.push(f7[0].clone());
        assert_eq!(r.lost, 1);
        // Late shard of frame 0 must be ignored, not re-inserted and re-abandoned.
        r.push(f0[1].clone());
        r.push(f7[1].clone());
        assert_eq!(r.lost, 1);
    }
}
