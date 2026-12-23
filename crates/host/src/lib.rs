mod audio;
mod cursor_overlay;
mod inject;
mod local_mouse;
mod net;
mod pipeline;
pub mod portal;

pub use pipeline::Encoder;

use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::sync::mpsc::Receiver;

use lindesk_proto::clipboard::{self, ClipboardReassembler};
use lindesk_proto::events::{HostCommand, HostEvent};
use lindesk_proto::file_xfer::{FileReceiver, FileSender};
use lindesk_proto::session::{fingerprint, key_hex};
use lindesk_proto::{Identity, Msg, VERSION};

use net::{Net, Rx};
use pipeline::{Settings, Source, Streamer};

const SESSION_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_KBPS: u32 = 3_000;
const PHYSICAL_MOUSE_LOCK: Duration = Duration::from_secs(3);
const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_secs(1);


pub struct Options {
    pub listen: SocketAddr,
    pub identity: Identity,
    /// Public keys of computers that connect without asking.
    pub trusted: Vec<[u8; 32]>,
    /// Optional salted hash for unattended password access.
    pub unattended_hash: Option<String>,
    /// Accept everybody (tests and headless use only).
    pub accept_all: bool,
    /// portal | test | node:<pipewire-node-id>
    pub source: String,
    pub encoder: Encoder,
    pub fps: u32,
    /// Maximum (and initial) bitrate in kbit/s; lowered automatically on loss.
    pub bitrate: u32,
    pub cursor: bool,
    pub input: bool,
    pub clipboard: bool,
    pub audio: bool,
}

const PENDING_TIMEOUT: Duration = Duration::from_secs(60);

enum State {
    /// No client, or a client that has not said hello yet.
    Idle,
    /// Waiting for the owner's answer.
    Pending { name: String, since: Instant, last_ping: Instant },
    Active { name: String, allow_input: bool, allow_clipboard: bool },
}

/// Runs the host until `stop` is set. Blocks.
pub fn run(opts: Options, stop: Arc<AtomicBool>, commands: Receiver<HostCommand>, emit: impl Fn(HostEvent)) -> Result<()> {
    let net = Arc::new(Net::bind(opts.listen, opts.identity.clone())?);

    // Keep the portal session alive for the whole run; dropping it ends the capture.
    let mut _portal = None;
    let source = match opts.source.as_str() {
        "test" => Source::Test,
        "portal" => {
            let p = portal::open(opts.cursor)?;
            let fd = Arc::new(p.fd.try_clone()?);
            let node = p.node;
            _portal = Some(p);
            Source::Portal { fd, node }
        }
        s => Source::Node(s.strip_prefix("node:").and_then(|n| n.parse().ok()).context("source: portal | test | node:<id>")?),
    };

    let streamer = Streamer::new(
        net.clone(),
        source,
        Settings { encoder: opts.encoder, fps: opts.fps },
    )?;
    let audio = audio::AudioStreamer::new(net.clone(), opts.source == "test");
    let mut injector = if opts.input {
        match inject::Injector::new() {
            Ok(i) => Some(i),
            Err(e) => {
                emit(HostEvent::Error { message: format!("Input control unavailable: {e:#}") });
                None
            }
        }
    } else {
        None
    };
    let local_mouse = opts.input.then(|| local_mouse::Monitor::start(stop.clone()));
    let overlay = opts.input.then(cursor_overlay::CursorOverlay::start);

    emit(HostEvent::Listening { addr: opts.listen.to_string(), encoder: format!("{:?}", streamer.encoder()) });
    let mut trusted: HashSet<[u8; 32]> = opts.trusted.iter().copied().collect();
    let mut state = State::Idle;
    let mut buf = vec![0u8; lindesk_proto::MAX_DATAGRAM];
    let mut last_stats = Instant::now();
    let mut last_clip_poll = Instant::now();
    let mut clip_rx = ClipboardReassembler::default();
    let mut clip_last = String::new();
    let mut clip_seq = 0u32;
    let mut chat_tx_seq = 0u32;
    let mut chat_rx_last: Option<u32> = None;
    let mut file_tx_id = 0u32;
    let mut file_tx: Option<FileSender> = None;
    let mut file_rx: Option<FileReceiver> = None;
    let mut auth_failures = 0u32;
    let mut auth_locked_until: Option<Instant> = None;
    let mut last_keyframe = Instant::now() - KEYFRAME_MIN_INTERVAL;
    let mut kbps = opts.bitrate;
    net.pace_kbps.store(kbps, Ordering::Relaxed);
    let mut calm = 0u32;
    let mut lossy_reports = 0u32;
    let mut was_locked = false;
    let mut cursor_pos: Option<(u16, u16)> = None;

    // Ends the current client (if any) and goes back to waiting.
    let hang_up = |state: &mut State, inj: Option<&mut inject::Injector>, was_locked: &mut bool, cursor_pos: &mut Option<(u16, u16)>, reason: &str, notify_peer: bool| {
        if !matches!(state, State::Idle) {
            if notify_peer {
                for _ in 0..3 {
                    net.send(&Msg::Bye);
                }
            }
            emit(HostEvent::ClientLeft { reason: reason.into() });
        }
        streamer.stop();
        audio.stop();
        net.drop_session();
        if let Some(i) = inj {
            i.release_all();
        }
        if let Some(ov) = &overlay {
            ov.hide();
        }
        *was_locked = false;
        *cursor_pos = None;
        *state = State::Idle;
    };

    while !stop.load(Ordering::Relaxed) {
        // Answers from the window (accept / reject / forget a computer).
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                HostCommand::Accept { trust, allow_input, allow_clipboard, allow_audio } => {
                    if let State::Pending { name, .. } = &state {
                        let name = name.clone();
                        if let Some(key) = net.remote_static() {
                            if trust {
                                trusted.insert(key);
                                emit(HostEvent::Trusted { key: key_hex(&key), name: name.clone() });
                            }
                            kbps = activate(&net, &streamer, &emit, name.clone(), &key, opts.bitrate);
                            calm = 0;
                            if opts.audio && allow_audio {
                                if let Err(e) = audio.start() {
                                    log::warn!("audio unavailable: {e:#}");
                                }
                            }
                            clip_rx = ClipboardReassembler::default();
                            chat_rx_last = None;
                            let eff_clip = opts.clipboard && allow_clipboard;
                            clip_last = if eff_clip { clipboard::read_text().unwrap_or_default() } else { String::new() };
                            state = State::Active {
                                name,
                                allow_input: opts.input && allow_input,
                                allow_clipboard: eff_clip,
                            };
                        }
                    }
                }
                HostCommand::Reject => {
                    if matches!(state, State::Pending { .. }) {
                        for _ in 0..3 {
                            net.send(&Msg::Status(2));
                        }
                        hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "rejected", false);
                    }
                }
                HostCommand::Disconnect => {
                    if matches!(state, State::Active { .. }) {
                        hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "disconnected by host", true);
                    }
                }
                HostCommand::Chat { text } => {
                    let text = text.trim().to_string();
                    if !text.is_empty() && matches!(state, State::Active { .. }) {
                        chat_tx_seq = chat_tx_seq.wrapping_add(1);
                        let m = Msg::Chat { seq: chat_tx_seq, text };
                        for _ in 0..3 {
                            net.send(&m);
                        }
                    }
                }
                HostCommand::SendFile { path } => {
                    if matches!(state, State::Active { .. }) {
                        file_tx_id = file_tx_id.wrapping_add(1);
                        match FileSender::open(file_tx_id, std::path::Path::new(&path)) {
                            Ok(mut s) => {
                                emit(HostEvent::FileProgress {
                                    name: s.name.clone(),
                                    transferred: 0,
                                    total: s.size,
                                    outgoing: true,
                                    saved_to: None,
                                });
                                net.send_all(&s.poll());
                                file_tx = Some(s);
                            }
                            Err(e) => emit(HostEvent::Error { message: format!("Cannot send file: {e:#}") }),
                        }
                    }
                }
                HostCommand::Untrust { key } => {
                    if let Ok(k) = lindesk_proto::session::from_hex32(&key) {
                        trusted.remove(&k);
                        if net.remote_static() == Some(k) && !matches!(state, State::Idle) {
                            hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "removed from trusted", true);
                        }
                    }
                }
            }
        }

        match net.receive(&mut buf) {
            Rx::Nothing => {}
            Rx::Established => {
                // A fresh handshake replaces whatever was running.
                streamer.stop();
                audio.stop();
                if let Some(i) = injector.as_mut() {
                    i.release_all();
                }
                if let Some(ov) = &overlay {
                    ov.hide();
                }
                was_locked = false;
                cursor_pos = None;
                state = State::Idle;
            }
            Rx::Msg(msg, from) => match (&mut state, msg) {
                (_, Msg::Ping(t)) => net.send(&Msg::Pong(t)),
                (_, Msg::Bye) => hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "disconnected", false),
                (State::Idle, Msg::Hello { version, name }) => {
                    let Some(key) = net.remote_static() else { continue };
                    if version != VERSION {
                        emit(HostEvent::Error { message: format!("The other computer runs an incompatible version ({version}); update both.") });
                        for _ in 0..3 {
                            net.send(&Msg::Status(2));
                        }
                        net.drop_session();
                        continue;
                    }
                    let name = if name.trim().is_empty() { from.ip().to_string() } else { name };
                    if opts.accept_all || trusted.contains(&key) {
                        kbps = activate(&net, &streamer, &emit, name.clone(), &key, opts.bitrate);
                            calm = 0;
                        if opts.audio {
                            if let Err(e) = audio.start() {
                                log::warn!("audio unavailable: {e:#}");
                            }
                        }
                        clip_rx = ClipboardReassembler::default();
                        chat_rx_last = None;
                        clip_last = if opts.clipboard { clipboard::read_text().unwrap_or_default() } else { String::new() };
                        state = State::Active { name, allow_input: opts.input, allow_clipboard: opts.clipboard };
                    } else {
                        emit(HostEvent::ConnectRequest {
                            name: name.clone(),
                            addr: from.to_string(),
                            key: key_hex(&key),
                            fingerprint: fingerprint(&key),
                            verification: net.verification(),
                        });
                        net.send(&Msg::Status(0));
                        state = State::Pending { name, since: Instant::now(), last_ping: Instant::now() };
                    }
                }
                (State::Pending { .. }, Msg::Hello { .. }) => net.send(&Msg::Status(0)),
                (State::Pending { name, .. }, Msg::Auth { password }) => {
                    let locked = auth_locked_until.is_some_and(|until| Instant::now() < until);
                    if let (Some(hash), false) = (opts.unattended_hash.as_deref(), locked) {
                        if lindesk_proto::auth::verify_password(hash, &password) {
                            auth_failures = 0;
                            let name = name.clone();
                            if let Some(key) = net.remote_static() {
                                kbps = activate(&net, &streamer, &emit, name.clone(), &key, opts.bitrate);
                            calm = 0;
                                if opts.audio {
                                    if let Err(e) = audio.start() {
                                        log::warn!("audio unavailable: {e:#}");
                                    }
                                }
                                clip_rx = ClipboardReassembler::default();
                                chat_rx_last = None;
                                clip_last = if opts.clipboard { clipboard::read_text().unwrap_or_default() } else { String::new() };
                                state = State::Active { name, allow_input: opts.input, allow_clipboard: opts.clipboard };
                            }
                        } else {
                            auth_failures += 1;
                            if auth_failures >= 5 {
                                auth_failures = 0;
                                auth_locked_until = Some(Instant::now() + Duration::from_secs(30));
                            }
                            for _ in 0..3 {
                                net.send(&Msg::Status(2));
                            }
                            hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "wrong password", false);
                        }
                    }
                }
                (State::Active { .. }, Msg::Hello { .. }) => net.send(&Msg::Status(1)),
                (State::Active { .. }, Msg::RequestKeyframe) => {
                    // Rate-limit on-demand keyframes so loss cannot trigger a 10/s keyframe storm.
                    if last_keyframe.elapsed() >= KEYFRAME_MIN_INTERVAL {
                        last_keyframe = Instant::now();
                        streamer.force_keyframe();
                    }
                }
                (State::Active { .. }, Msg::Stats { frames_ok, frames_lost }) => {
                    if frames_lost > 0 {
                        let f = net.fec_permille.load(Ordering::Relaxed);
                        net.fec_permille.store((f + 100).min(500), Ordering::Relaxed);
                    }
                    // Cut only on real congestion: VPNs lose the odd burst at any bitrate,
                    // and reacting to each one would pin the picture at the lowest quality.
                    let loss = loss_percent(frames_ok, frames_lost);
                    lossy_reports = if loss > CONGESTED_PERCENT { lossy_reports + 1 } else { 0 };
                    if loss > SEVERE_PERCENT || lossy_reports >= 2 {
                        lossy_reports = 0;
                        kbps = (kbps * 7 / 10).max(MIN_KBPS).min(opts.bitrate);
                        calm = 0;
                        net.pace_kbps.store(kbps, Ordering::Relaxed);
                        streamer.set_bitrate(kbps);
                        log::info!("loss {frames_lost}/{}: bitrate -> {kbps} kbit/s", frames_ok + frames_lost);
                    } else if frames_ok > 0 && loss <= CLEAN_PERCENT {
                        calm += 1;
                        if calm >= 2 {
                            calm = 0;
                            let f = net.fec_permille.load(Ordering::Relaxed);
                            net.fec_permille.store(f.saturating_sub(50).max(net::DEFAULT_FEC), Ordering::Relaxed);
                            if kbps < opts.bitrate {
                                kbps = (kbps * 115 / 100).min(opts.bitrate);
                                net.pace_kbps.store(kbps, Ordering::Relaxed);
                                streamer.set_bitrate(kbps);
                            }
                        }
                    }
                }
                // Input only ever reaches the system from an approved client with input permission.
                (State::Active { allow_input: true, .. }, Msg::Input { seq, ev }) => {
                    let locked = local_mouse.as_ref().is_some_and(|m| m.is_locked(PHYSICAL_MOUSE_LOCK));
                    if let lindesk_proto::InputEvent::MouseAbs { x, y } = ev {
                        cursor_pos = Some((x, y));
                        if let Some(ov) = &overlay {
                            ov.update(x, y, locked);
                        }
                    }
                    if let Some(inj) = injector.as_mut() {
                        inj.apply(seq, ev, locked);
                    }
                }
                (State::Active { allow_clipboard: true, .. }, Msg::Clipboard { seq, part, total, data }) => {
                    if let Some(text) = clip_rx.push(seq, part, total, data) {
                        if text != clip_last {
                            clip_last = text.clone();
                            clipboard::write_text(&text);
                        }
                    }
                }
                (State::Active { name, .. }, Msg::Chat { seq, text }) => {
                    let is_new = chat_rx_last.is_none_or(|last| seq != last && seq.wrapping_sub(last) < u32::MAX / 2);
                    if is_new && !text.is_empty() {
                        chat_rx_last = Some(seq);
                        emit(HostEvent::Chat { from: name.clone(), text });
                    }
                }
                (State::Active { .. }, Msg::FileStart { id, size, name }) => {
                    let already = file_rx.as_ref().is_some_and(|r| r.id == id);
                    if already {
                        if let Some(r) = &file_rx {
                            net.send(&r.ack());
                        }
                    } else {
                        match FileReceiver::start(id, size, &name) {
                            Ok(r) => {
                                net.send(&r.ack());
                                emit(HostEvent::FileProgress {
                                    name: r.name.clone(),
                                    transferred: r.received,
                                    total: r.size,
                                    outgoing: false,
                                    saved_to: r.saved_path().map(|p| p.display().to_string()),
                                });
                                file_rx = if r.is_done() { None } else { Some(r) };
                            }
                            Err(e) => emit(HostEvent::Error { message: format!("Incoming file rejected: {e:#}") }),
                        }
                    }
                }
                (State::Active { .. }, Msg::FileChunk { id, offset, data }) => {
                    if let Some(r) = file_rx.as_mut() {
                        if let Ok(ack) = r.on_chunk(id, offset, &data) {
                            net.send(&ack);
                            if r.is_done() {
                                emit(HostEvent::FileProgress {
                                    name: r.name.clone(),
                                    transferred: r.received,
                                    total: r.size,
                                    outgoing: false,
                                    saved_to: r.saved_path().map(|p| p.display().to_string()),
                                });
                                file_rx = None;
                            }
                        }
                    }
                }
                (State::Active { .. }, Msg::FileAck { id, next_offset }) => {
                    if let Some(s) = file_tx.as_mut() {
                        if s.on_ack(id, next_offset) {
                            net.send_all(&s.poll());
                            if s.is_done() {
                                emit(HostEvent::FileProgress {
                                    name: s.name.clone(),
                                    transferred: s.acked(),
                                    total: s.size,
                                    outgoing: true,
                                    saved_to: None,
                                });
                                file_tx = None;
                            }
                        }
                    }
                }
                _ => {}
            },
        }

        match &mut state {
            State::Pending { since, last_ping, .. } => {
                if since.elapsed() > PENDING_TIMEOUT {
                    for _ in 0..3 {
                        net.send(&Msg::Status(2));
                    }
                    hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "no answer", false);
                } else if last_ping.elapsed() >= Duration::from_secs(1) {
                    *last_ping = Instant::now();
                    net.send(&Msg::Status(0));
                }
            }
            State::Active { allow_clipboard, .. } => {
                let sync_clip = *allow_clipboard;
                let locked = local_mouse.as_ref().is_some_and(|m| m.is_locked(PHYSICAL_MOUSE_LOCK));
                if locked != was_locked {
                    was_locked = locked;
                    if locked {
                        if let Some(inj) = injector.as_mut() {
                            inj.release_buttons();
                        }
                    }
                    for _ in 0..3 {
                        net.send(&Msg::ControlLock(locked));
                    }
                    if let (Some(ov), Some((x, y))) = (&overlay, cursor_pos) {
                        ov.update(x, y, locked);
                    }
                }
                if net.idle() > SESSION_TIMEOUT {
                    hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "timed out", false);
                    file_tx = None;
                    file_rx = None;
                    kbps = opts.bitrate;
                } else {
                    if let Some(s) = file_tx.as_mut() {
                        let pkts = s.poll();
                        if !pkts.is_empty() {
                            net.send_all(&pkts);
                        }
                    }
                    if sync_clip && last_clip_poll.elapsed() >= Duration::from_millis(600) {
                        last_clip_poll = Instant::now();
                        if let Some(text) = clipboard::read_text() {
                            if text != clip_last {
                                clip_last = text.clone();
                                clip_seq = clip_seq.wrapping_add(1);
                                let chunks = clipboard::fragment(clip_seq, &text);
                                net.send_all(&chunks);
                                net.send_all(&chunks);
                            }
                        }
                    }
                    if last_stats.elapsed() >= Duration::from_secs(1) {
                        last_stats = Instant::now();
                        emit(HostEvent::Stats {
                            fps: net.frames_sent.swap(0, Ordering::Relaxed),
                            kbps,
                            fec_permille: net.fec_permille.load(Ordering::Relaxed),
                        });
                    }
                }
            }
            State::Idle => {
                if net.peer().is_some() && net.idle() > SESSION_TIMEOUT {
                    net.drop_session(); // handshake finished but the client never said hello
                }
            }
        }
    }
    hang_up(&mut state, injector.as_mut(), &mut was_locked, &mut cursor_pos, "stopped", true);
    Ok(())
}

/// Bitrate a new session starts at. Only a LAN can be trusted with the full
/// configured rate from the first frame; over a VPN or the internet the link is
/// usually slower, and AIMD climbs from here when it stays clean.
const REMOTE_START_KBPS: u32 = 12_000;

/// Percentage of frames lost in one report (1 s). Above SEVERE, or above CONGESTED twice
/// in a row, the bitrate is cut; up to CLEAN it can grow; in between it holds.
const SEVERE_PERCENT: u32 = 30;
const CONGESTED_PERCENT: u32 = 10;
const CLEAN_PERCENT: u32 = 3;

fn loss_percent(ok: u32, lost: u32) -> u32 {
    (lost as u64 * 100 / (ok as u64 + lost as u64).max(1)) as u32
}

fn start_kbps(peer: Option<SocketAddr>, max: u32) -> u32 {
    let lan = peer.is_some_and(|a| match a.ip() {
        std::net::IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    });
    if lan { max } else { max.min(REMOTE_START_KBPS) }
}

/// Approves the client and starts streaming; returns the starting bitrate.
fn activate(net: &Net, streamer: &Streamer, emit: &impl Fn(HostEvent), name: String, key: &[u8; 32], max_kbps: u32) -> u32 {
    for _ in 0..3 {
        net.send(&Msg::Status(1));
    }
    let kbps = start_kbps(net.peer(), max_kbps);
    log::info!("session start: peer {:?}, {kbps} kbit/s", net.peer());
    net.pace_kbps.store(kbps, Ordering::Relaxed);
    net.fec_permille.store(net::DEFAULT_FEC, Ordering::Relaxed);
    if let Err(e) = streamer.start(kbps) {
        emit(HostEvent::Error { message: format!("cannot start streaming: {e:#}") });
    }
    streamer.force_keyframe();
    emit(HostEvent::ClientConnected {
        name,
        addr: net.peer().map(|a| a.to_string()).unwrap_or_default(),
        fingerprint: fingerprint(key),
        verification: net.verification(),
    });
    kbps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_burst_is_not_congestion() {
        assert_eq!(loss_percent(0, 0), 0);
        assert!(loss_percent(59, 1) <= CLEAN_PERCENT);
        assert!((CLEAN_PERCENT + 1..=CONGESTED_PERCENT).contains(&loss_percent(56, 4)));
        assert!(loss_percent(45, 15) > CONGESTED_PERCENT);
        assert!(loss_percent(0, 3) > SEVERE_PERCENT);
    }

    #[test]
    fn start_bitrate_depends_on_route() {
        let at = |s: &str| Some(s.parse::<SocketAddr>().unwrap());
        assert_eq!(start_kbps(at("192.168.0.5:1"), 40_000), 40_000);
        assert_eq!(start_kbps(at("127.0.0.1:1"), 40_000), 40_000);
        assert_eq!(start_kbps(at("26.1.2.3:1"), 40_000), REMOTE_START_KBPS); // Radmin
        assert_eq!(start_kbps(at("100.64.1.2:1"), 40_000), REMOTE_START_KBPS); // Tailscale
        assert_eq!(start_kbps(at("26.1.1.1:1"), 6_000), 6_000);
    }
}
