mod audio;
mod decode;
mod record;
mod session;
mod window;

pub use decode::Decoder;

use std::net::SocketAddr;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use lindesk_proto::events::{ViewerCommand, ViewerEvent};

use decode::{Decode, Latest, Picture};
use session::Session;

pub struct Options {
    pub host: SocketAddr,
    pub identity: lindesk_proto::Identity,
    /// Display name of this computer, shown in the host's accept dialog.
    pub name: String,
    /// Optional unattended access password.
    pub password: Option<String>,
    /// Host key remembered from an earlier visit; a different key aborts.
    pub pinned: Option<[u8; 32]>,
    pub decoder: Decoder,
    pub fullscreen: bool,
    pub clipboard: bool,
    pub audio: bool,
    pub record: bool,
    /// Decode without a window for `seconds`, then exit (tests).
    pub headless_seconds: Option<u64>,
    /// External stop signal (e.g. parent GUI closing stdin).
    pub stop: Arc<AtomicBool>,
}

/// Connects, waits for the host's owner to accept, then opens the viewer and
/// blocks until the window closes.
pub fn run(
    opts: Options,
    commands: Receiver<ViewerCommand>,
    emit: impl Fn(ViewerEvent) + Send + Sync + 'static,
) -> Result<()> {
    let emit: Arc<dyn Fn(ViewerEvent) + Send + Sync> = Arc::new(emit);
    emit(ViewerEvent::Connecting);
    let session = Session::connect(opts.host, &opts.identity, opts.name.clone(), opts.password.clone(), opts.pinned, &*emit)?;
    let ext_stop = opts.stop;
    // Propagate external stop signal into the session even during wait_accept.
    let s_watch = session.clone();
    let stop_watch = ext_stop.clone();
    std::thread::Builder::new().name("stop-watch".into()).spawn(move || {
        while !s_watch.stop.load(Ordering::Relaxed) {
            if stop_watch.load(Ordering::Relaxed) {
                s_watch.bye();
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })?;

    session.wait_accept(&*emit)?;
    if opts.record {
        session.toggle_record(&*emit);
    }
    // Forward commands (such as chat, file sends, and recording) from parent GUI into the active session.
    let s_cmd = session.clone();
    let emit_cmd = emit.clone();
    std::thread::Builder::new().name("viewer-cmd".into()).spawn(move || {
        while let Ok(cmd) = commands.recv() {
            if s_cmd.stop.load(Ordering::Relaxed) {
                break;
            }
            match cmd {
                ViewerCommand::Chat { text } => s_cmd.send_chat(text),
                ViewerCommand::SendFile { path } => s_cmd.send_file(std::path::Path::new(&path), &*emit_cmd),
                ViewerCommand::ToggleRecord => {
                    s_cmd.toggle_record(&*emit_cmd);
                }
            }
        }
    })?;
    let latest: Latest = Arc::new(Mutex::new(Picture::default()));

    if let Some(secs) = opts.headless_seconds {
        let frames = Arc::new(AtomicU64::new(0));
        let f = frames.clone();
        let decode = Arc::new(Decode::new(opts.decoder, latest, move || {
            f.fetch_add(1, Ordering::Relaxed);
        })?);
        session.run(decode, None, emit.clone(), false, Arc::new(|_| {}));
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        while std::time::Instant::now() < deadline && !session.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        session.bye();
        anyhow::ensure!(frames.load(Ordering::Relaxed) > 0, "no frames decoded");
        return Ok(());
    }

    let audio = if opts.audio {
        match audio::AudioPlayer::new() {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => {
                log::warn!("audio playback unavailable, continuing video-only: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let audio_rx = audio.clone();
    let s2 = session.clone();
    let l2 = latest.clone();
    let emit2 = emit.clone();
    let verification = session.verification();
    let closed_emitted = Arc::new(AtomicBool::new(false));
    let closed_flag = closed_emitted.clone();
    let result = window::run(session.clone(), latest, audio, opts.fullscreen, move |proxy| {
        let p2 = proxy.clone();
        let p_stop = proxy.clone();
        let decode = Decode::new(opts.decoder, l2, move || {
            let _ = proxy.send_event(window::UserEvent::Frame);
        })?;
        let p3 = p2.clone();
        // Close the window promptly if stopped externally (e.g. GUI Disconnect button).
        let s_quit = s2.clone();
        std::thread::Builder::new().name("quit-watch".into()).spawn(move || {
            while !s_quit.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = p_stop.send_event(window::UserEvent::Quit);
        })?;
        // Stats also go to the window title, the only HUD for now.
        let wrapped: Arc<dyn Fn(ViewerEvent) + Send + Sync> = Arc::new(move |ev| {
            match &ev {
                ViewerEvent::Stats { fps, rtt_ms, .. } => {
                    let _ = p2.send_event(window::UserEvent::Title(format!("lindesk — {fps} fps · {rtt_ms:.0} ms · {verification}")));
                }
                ViewerEvent::Reconnecting => {
                    let _ = p2.send_event(window::UserEvent::Title("lindesk — Reconnecting…".into()));
                }
                ViewerEvent::Error { .. } => {
                    let _ = p2.send_event(window::UserEvent::Quit);
                }
                ViewerEvent::Closed => {
                    closed_flag.store(true, Ordering::Relaxed);
                    let _ = p2.send_event(window::UserEvent::Quit);
                }
                _ => {}
            }
            emit2(ev);
        });
        let on_lock: Arc<dyn Fn(bool) + Send + Sync> = Arc::new(move |locked| {
            let _ = p3.send_event(window::UserEvent::ControlLock(locked));
        });
        s2.run(Arc::new(decode), audio_rx, wrapped, opts.clipboard, on_lock);
        Ok(())
    });
    if !closed_emitted.load(Ordering::Relaxed) {
        emit(ViewerEvent::Closed);
    }
    result
}
