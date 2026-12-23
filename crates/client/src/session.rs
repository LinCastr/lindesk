//! Network side of the client: handshake, approval wait, receive loop, stats.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use lindesk_proto::clipboard::{self, ClipboardReassembler};
use lindesk_proto::events::ViewerEvent;
use lindesk_proto::file_xfer::{FileReceiver, FileSender};
use lindesk_proto::session::{fingerprint, handshake_step, key_hex};
use lindesk_proto::{Identity, InputEvent, Initiator, Msg, Reassembler, VERSION};
use socket2::{Domain, Socket, Type};

use crate::audio::AudioPlayer;
use crate::decode::Decode;
use crate::record::Recorder;

/// How long the host's owner has to answer (the host itself gives up at 60 s).
const APPROVAL_WAIT: Duration = Duration::from_secs(70);
const HANDSHAKE_WAIT: Duration = Duration::from_secs(12);
/// No video for this long means the host went away.
const VIDEO_SILENCE_US: u64 = 8_000_000;

pub struct Session {
    sock: UdpSocket,
    host: SocketAddr,
    identity: Identity,
    remote_key: [u8; 32],
    chan: Mutex<lindesk_proto::Session>,
    step3: Mutex<Vec<u8>>,
    name: String,
    password: Option<String>,
    seq: AtomicU32,
    chat_seq: AtomicU32,
    file_tx_id: AtomicU32,
    file_tx: Mutex<Option<FileSender>>,
    recorder: Mutex<Option<Recorder>>,
    pub rtt_us: AtomicU64,
    last_video_us: AtomicU64,
    reconnecting: AtomicBool,
    pub control_locked: AtomicBool,
    pub stop: AtomicBool,
    start: Instant,
}

impl Session {
    /// Opens the socket and runs the Noise handshake with the host.
    /// `pinned` is the host key remembered from an earlier visit, if any.
    pub fn connect(
        host: SocketAddr,
        id: &Identity,
        name: String,
        password: Option<String>,
        pinned: Option<[u8; 32]>,
        emit: &dyn Fn(ViewerEvent),
    ) -> Result<Arc<Self>> {
        let local: SocketAddr = if host.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse()?;
        let s = Socket::new(Domain::for_address(local), Type::DGRAM, None)?;
        s.set_recv_buffer_size(4 << 20)?;
        s.bind(&local.into())?;
        let sock: UdpSocket = s.into();
        sock.connect(host)?;
        sock.set_read_timeout(Some(Duration::from_millis(300)))?;

        let (init, m1) = Initiator::new(id)?;
        let deadline = Instant::now() + HANDSHAKE_WAIT;
        let mut buf = vec![0u8; lindesk_proto::MAX_DATAGRAM];
        let (chan, step3) = loop {
            if Instant::now() > deadline {
                bail!("No answer from {host}. Is the other computer sharing, and is the network or VPN connected?");
            }
            sock.send(&m1)?;
            let Ok(n) = sock.recv(&mut buf) else { continue };
            if handshake_step(&buf[..n]) == Some(2) {
                match init.step2(&buf[..n]) {
                    Ok(r) => break r,
                    Err(e) => bail!("Handshake failed: {e}"),
                }
            }
        };
        let remote = chan.remote_static();
        emit(ViewerEvent::HostIdentity { key: key_hex(&remote), fingerprint: fingerprint(&remote) });
        if let Some(p) = pinned {
            if p != remote {
                bail!("The identity of this computer changed since your last connection. If it was reinstalled, remove it from your recent computers and connect again. Otherwise someone may be impersonating it.");
            }
        }
        Ok(Arc::new(Self {
            sock,
            host,
            identity: id.clone(),
            remote_key: remote,
            chan: Mutex::new(chan),
            step3: Mutex::new(step3),
            name,
            password,
            seq: AtomicU32::new(1),
            chat_seq: AtomicU32::new(0),
            file_tx_id: AtomicU32::new(0),
            file_tx: Mutex::new(None),
            recorder: Mutex::new(None),
            rtt_us: AtomicU64::new(0),
            last_video_us: AtomicU64::new(0),
            reconnecting: AtomicBool::new(false),
            control_locked: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            start: Instant::now(),
        }))
    }

    /// Re-runs the Noise handshake and approval wait against the same host and
    /// pinned identity after a transient network drop.
    fn reconnect(&self, emit: &dyn Fn(ViewerEvent)) -> Result<()> {
        let (init, m1) = Initiator::new(&self.identity)?;
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut buf = vec![0u8; lindesk_proto::MAX_DATAGRAM];
        let (chan, step3) = loop {
            if self.stop.load(Ordering::Relaxed) {
                bail!("Connection cancelled.");
            }
            if Instant::now() > deadline {
                bail!("No answer from {} while reconnecting.", self.host);
            }
            let _ = self.sock.send(&m1);
            let Ok(n) = self.sock.recv(&mut buf) else { continue };
            if handshake_step(&buf[..n]) == Some(2) {
                match init.step2(&buf[..n]) {
                    Ok(r) => break r,
                    Err(e) => bail!("Reconnect handshake failed: {e}"),
                }
            }
        };
        if chan.remote_static() != self.remote_key {
            bail!("Host identity changed during reconnect.");
        }
        *self.chan.lock().unwrap() = chan;
        *self.step3.lock().unwrap() = step3;
        self.wait_accept(emit)?;
        self.last_video_us.store(self.now_us(), Ordering::Relaxed);
        self.send(&Msg::RequestKeyframe);
        Ok(())
    }

    pub fn verification(&self) -> String {
        self.chan.lock().unwrap().verification_code()
    }

    pub fn send(&self, m: &Msg) {
        let d = self.chan.lock().unwrap().seal(m);
        let _ = self.sock.send(&d);
    }

    /// Sends Hello until the host answers, then waits for its owner to accept.
    pub fn wait_accept(&self, emit: &dyn Fn(ViewerEvent)) -> Result<()> {
        let deadline = Instant::now() + APPROVAL_WAIT;
        let mut buf = vec![0u8; lindesk_proto::MAX_DATAGRAM];
        let mut told = false;
        let mut last_hello: Option<Instant> = None;
        while Instant::now() < deadline && !self.stop.load(Ordering::Relaxed) {
            if last_hello.is_none_or(|t| t.elapsed() > Duration::from_millis(400)) {
                // Message 3 may have been lost; the host ignores duplicates.
                let s3 = self.step3.lock().unwrap().clone();
                let _ = self.sock.send(&s3);
                self.send(&Msg::Hello { version: VERSION, name: self.name.clone() });
                if let Some(pw) = &self.password {
                    if !pw.is_empty() {
                        self.send(&Msg::Auth { password: pw.clone() });
                    }
                }
                last_hello = Some(Instant::now());
            }
            let Ok(n) = self.sock.recv(&mut buf) else { continue };
            let Ok(msg) = self.chan.lock().unwrap().open(&buf[..n]) else { continue };
            match msg {
                Msg::Status(0) if !told => {
                    told = true;
                    emit(ViewerEvent::Waiting { verification: self.verification() });
                }
                Msg::Status(1) => return Ok(()),
                Msg::Status(2) => {
                    emit(ViewerEvent::Denied);
                    bail!("The other computer did not accept the connection.");
                }
                Msg::Bye => {
                    self.stop.store(true, Ordering::Relaxed);
                    bail!("The other computer closed the connection.");
                }
                _ => {}
            }
        }
        if self.stop.load(Ordering::Relaxed) {
            self.bye();
            bail!("Connection cancelled.");
        }
        bail!("The other computer did not answer the request in time.")
    }

    /// Mouse motion goes out once (a lost sample is replaced by the next).
    /// Key/button events go out three times: stuck keys are worse than duplicates,
    /// and the host drops the copies by sequence number.
    pub fn input(&self, ev: InputEvent) {
        let reliable = !matches!(ev, InputEvent::MouseAbs { .. } | InputEvent::Wheel { .. });
        let seq = if reliable { self.seq.fetch_add(1, Ordering::Relaxed) } else { 0 };
        let copies = match ev {
            InputEvent::Button { down: false, .. } | InputEvent::ReleaseAll => 5,
            _ if reliable => 3,
            _ => 1,
        };
        let m = Msg::Input { seq, ev };
        for _ in 0..copies {
            self.send(&m);
        }
    }

    pub fn send_chat(&self, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let seq = self.chat_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let m = Msg::Chat { seq, text };
        for _ in 0..3 {
            self.send(&m);
        }
    }

    pub fn send_file(&self, path: &std::path::Path, emit: &dyn Fn(ViewerEvent)) {
        let id = self.file_tx_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        match FileSender::open(id, path) {
            Ok(mut s) => {
                emit(ViewerEvent::FileProgress {
                    name: s.name.clone(),
                    transferred: 0,
                    total: s.size,
                    outgoing: true,
                    saved_to: None,
                });
                for m in s.poll() {
                    self.send(&m);
                }
                *self.file_tx.lock().unwrap() = Some(s);
            }
            Err(e) => emit(ViewerEvent::Error { message: format!("Cannot send file: {e:#}") }),
        }
    }

    /// Starts or stops local H.264 session recording. Returns `(active, path)`.
    pub fn toggle_record(&self, emit: &dyn Fn(ViewerEvent)) -> bool {
        let mut guard = self.recorder.lock().unwrap();
        if let Some(rec) = guard.take() {
            let path = rec.finish().display().to_string();
            emit(ViewerEvent::Recording { active: false, path: Some(path) });
            false
        } else {
            match Recorder::start() {
                Ok(rec) => {
                    let path = rec.path().display().to_string();
                    *guard = Some(rec);
                    drop(guard);
                    self.send(&Msg::RequestKeyframe);
                    emit(ViewerEvent::Recording { active: true, path: Some(path) });
                    true
                }
                Err(e) => {
                    emit(ViewerEvent::Error { message: format!("Cannot start recording: {e:#}") });
                    false
                }
            }
        }
    }

    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    /// Spawns the receive and keepalive threads. Frames go to `decode`.
    pub fn run(
        self: &Arc<Self>,
        decode: Arc<Decode>,
        audio: Option<Arc<AudioPlayer>>,
        emit: Arc<dyn Fn(ViewerEvent) + Send + Sync>,
        clipboard_sync: bool,
        on_lock: Arc<dyn Fn(bool) + Send + Sync>,
    ) {
        self.last_video_us.store(self.now_us(), Ordering::Relaxed);
        let clip_last = Arc::new(Mutex::new(if clipboard_sync {
            clipboard::read_text().unwrap_or_default()
        } else {
            String::new()
        }));
        let me = self.clone();
        let emit_rx = emit.clone();
        let clip_rx_last = clip_last.clone();
        let stats = Arc::new(Mutex::new((0u32, 0u32))); // (ok, lost) since last report
        let st = stats.clone();
        std::thread::Builder::new()
            .name("net-rx".into())
            .spawn(move || {
                let mut re = Reassembler::default();
                let mut clip_re = ClipboardReassembler::default();
                let mut file_rx: Option<FileReceiver> = None;
                let mut chat_rx_last: Option<u32> = None;
                let mut buf = vec![0u8; lindesk_proto::MAX_DATAGRAM];
                let mut last_req = Instant::now() - Duration::from_secs(1);
                let (mut seen_ok, mut seen_lost) = (0u32, 0u32);
                let mut first = true;
                let mut first_frame = true;
                while !me.stop.load(Ordering::Relaxed) {
                    if me.reconnecting.load(Ordering::Relaxed) {
                        re = Reassembler::default();
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    let Ok(n) = me.sock.recv(&mut buf) else { continue };
                    if me.reconnecting.load(Ordering::Relaxed) {
                        continue;
                    }
                    let Ok(msg) = me.chan.lock().unwrap().open(&buf[..n]) else { continue };
                    match msg {
                        Msg::Video(shard) => {
                            if std::mem::take(&mut first) {
                                emit_rx(ViewerEvent::Connected);
                            }
                            me.last_video_us.store(me.now_us(), Ordering::Relaxed);
                            let out = re.push(shard);
                            if let Some(f) = out.frame {
                                if std::mem::take(&mut first_frame) {
                                    log::info!("first video frame reassembled ({} bytes, key={})", f.data.len(), f.key);
                                }
                                if let Some(rec) = me.recorder.lock().unwrap().as_mut() {
                                    rec.push(&f.data, f.key);
                                }
                                if decode.push(f.data) {
                                    me.send(&Msg::RequestKeyframe);
                                }
                            }
                            if out.need_keyframe && last_req.elapsed() > Duration::from_millis(800) {
                                last_req = Instant::now();
                                me.send(&Msg::RequestKeyframe);
                            }
                            let mut s = st.lock().unwrap();
                            s.0 += re.ok - seen_ok;
                            s.1 += re.lost - seen_lost;
                            seen_ok = re.ok;
                            seen_lost = re.lost;
                        }
                        Msg::Clipboard { seq, part, total, data } if clipboard_sync => {
                            if let Some(text) = clip_re.push(seq, part, total, data) {
                                let mut last = clip_rx_last.lock().unwrap();
                                if *last != text {
                                    *last = text.clone();
                                    drop(last);
                                    clipboard::write_text(&text);
                                }
                            }
                        }
                        Msg::Audio { data, .. } => {
                            if let Some(a) = &audio {
                                a.push(data);
                            }
                        }
                        Msg::Chat { seq, text } => {
                            let is_new = chat_rx_last.is_none_or(|last| seq != last && seq.wrapping_sub(last) < u32::MAX / 2);
                            if is_new && !text.is_empty() {
                                chat_rx_last = Some(seq);
                                emit_rx(ViewerEvent::Chat { text });
                            }
                        }
                        Msg::FileStart { id, size, name } => {
                            let already = file_rx.as_ref().is_some_and(|r| r.id == id);
                            if already {
                                if let Some(r) = &file_rx {
                                    me.send(&r.ack());
                                }
                            } else {
                                match FileReceiver::start(id, size, &name) {
                                    Ok(r) => {
                                        me.send(&r.ack());
                                        emit_rx(ViewerEvent::FileProgress {
                                            name: r.name.clone(),
                                            transferred: r.received,
                                            total: r.size,
                                            outgoing: false,
                                            saved_to: r.saved_path().map(|p| p.display().to_string()),
                                        });
                                        file_rx = if r.is_done() { None } else { Some(r) };
                                    }
                                    Err(e) => log::warn!("incoming file rejected: {e:#}"),
                                }
                            }
                        }
                        Msg::FileChunk { id, offset, data } => {
                            if let Some(r) = file_rx.as_mut() {
                                if let Ok(ack) = r.on_chunk(id, offset, &data) {
                                    me.send(&ack);
                                    if r.is_done() {
                                        emit_rx(ViewerEvent::FileProgress {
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
                        Msg::FileAck { id, next_offset } => {
                            let mut guard = me.file_tx.lock().unwrap();
                            if let Some(s) = guard.as_mut() {
                                if s.on_ack(id, next_offset) {
                                    let pkts = s.poll();
                                    let done = s.is_done();
                                    let info = done.then(|| (s.name.clone(), s.acked(), s.size));
                                    if done {
                                        *guard = None;
                                    }
                                    drop(guard);
                                    for m in pkts {
                                        me.send(&m);
                                    }
                                    if let Some((name, transferred, total)) = info {
                                        emit_rx(ViewerEvent::FileProgress {
                                            name,
                                            transferred,
                                            total,
                                            outgoing: true,
                                            saved_to: None,
                                        });
                                    }
                                }
                            }
                        }
                        Msg::Pong(t) => me.rtt_us.store(me.now_us().saturating_sub(t), Ordering::Relaxed),
                        Msg::Bye => {
                            me.stop.store(true, Ordering::Relaxed);
                            emit_rx(ViewerEvent::Closed);
                            break;
                        }
                        Msg::ControlLock(locked) => {
                            if me.control_locked.swap(locked, Ordering::Relaxed) != locked {
                                on_lock(locked);
                            }
                        }
                        _ => {}
                    }
                }
            })
            .expect("spawn net-rx");

        // Keepalive + stats report once per second; give up when the video stops.
        let me = self.clone();
        std::thread::Builder::new()
            .name("net-tick".into())
            .spawn(move || {
                let mut clip_seq = 0u32;
                while !me.stop.load(Ordering::Relaxed) {
                    if me.now_us().saturating_sub(me.last_video_us.load(Ordering::Relaxed)) > VIDEO_SILENCE_US {
                        emit(ViewerEvent::Reconnecting);
                        me.reconnecting.store(true, Ordering::Relaxed);
                        // Give net-rx a moment to yield the socket.
                        std::thread::sleep(Duration::from_millis(350));
                        let mut ok = false;
                        for attempt in 1..=4u64 {
                            if me.stop.load(Ordering::Relaxed) {
                                break;
                            }
                            if me.reconnect(&*emit).is_ok() {
                                ok = true;
                                break;
                            }
                            std::thread::sleep(Duration::from_secs(attempt));
                        }
                        me.reconnecting.store(false, Ordering::Relaxed);
                        if ok {
                            emit(ViewerEvent::Connected);
                            continue;
                        }
                        me.stop.store(true, Ordering::Relaxed);
                        emit(ViewerEvent::Error { message: "Connection lost: the other computer stopped sending video.".into() });
                        return;
                    }
                    if clipboard_sync {
                        if let Some(text) = clipboard::read_text() {
                            let changed = {
                                let mut last = clip_last.lock().unwrap();
                                if *last != text {
                                    *last = text.clone();
                                    true
                                } else {
                                    false
                                }
                            };
                            if changed {
                                clip_seq = clip_seq.wrapping_add(1);
                                let chunks = clipboard::fragment(clip_seq, &text);
                                for _ in 0..2 {
                                    for c in &chunks {
                                        me.send(c);
                                    }
                                }
                            }
                        }
                    }
                    {
                        let mut guard = me.file_tx.lock().unwrap();
                        if let Some(s) = guard.as_mut() {
                            let pkts = s.poll();
                            drop(guard);
                            for m in pkts {
                                me.send(&m);
                            }
                        }
                    }
                    me.send(&Msg::Ping(me.now_us()));
                    let (ok, lost) = std::mem::take(&mut *stats.lock().unwrap());
                    me.send(&Msg::Stats { frames_ok: ok, frames_lost: lost });
                    emit(ViewerEvent::Stats { fps: ok, lost, rtt_ms: me.rtt_us.load(Ordering::Relaxed) as f32 / 1000.0 });
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .expect("spawn net-tick");
    }

    pub fn bye(&self) {
        for _ in 0..3 {
            self.send(&Msg::Bye);
        }
        self.stop.store(true, Ordering::Relaxed);
    }
}
