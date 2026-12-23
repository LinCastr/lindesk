//! GStreamer capture → H.264 encode → UDP fragments.
//!
//! The pipeline only runs while a client is connected, so an idle host costs
//! nothing (important when the machine is also used for gaming).

use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use lindesk_proto::fragment;

use crate::net::Net;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Encoder {
    Auto,
    Va,
    Nv,
    X264,
}

pub enum Source {
    /// Screen via the xdg-desktop-portal PipeWire remote.
    Portal { fd: Arc<OwnedFd>, node: u32 },
    /// An existing PipeWire video node (no portal prompt).
    Node(u32),
    /// Synthetic moving picture, for tests that must not touch the screen.
    Test,
}

pub struct Settings {
    pub encoder: Encoder,
    pub fps: u32,
}

fn has(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

pub fn candidate_encoders(want: Encoder) -> Vec<Encoder> {
    let order = match want {
        Encoder::Auto => vec![Encoder::Va, Encoder::Nv, Encoder::X264],
        e => vec![e],
    };
    order
        .into_iter()
        .filter(|e| match e {
            Encoder::Va => has("vah264enc") && has("vapostproc"),
            Encoder::Nv => has("nvh264enc"),
            Encoder::X264 => has("x264enc"),
            Encoder::Auto => false,
        })
        .collect()
}

pub fn pick_encoder(want: Encoder) -> Result<Encoder> {
    candidate_encoders(want)
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no usable H.264 encoder ({want:?}); install gst-plugins-bad (va/nvcodec) or gst-plugins-ugly (x264)"))
}

fn source_desc(src: &Source, fps: u32) -> Result<String> {
    Ok(match src {
        // pipewiresrc takes ownership of the fd, so hand it a duplicate.
        Source::Portal { fd, node } => format!(
            "pipewiresrc fd={} path={node} do-timestamp=true keepalive-time=250 ! \
             queue leaky=downstream max-size-buffers=2 ! videorate drop-only=true max-rate={fps}",
            fd.try_clone()?.into_raw_fd()
        ),
        Source::Node(node) => format!(
            "pipewiresrc path={node} do-timestamp=true keepalive-time=250 ! \
             queue leaky=downstream max-size-buffers=2 ! videorate drop-only=true max-rate={fps}"
        ),
        Source::Test => format!(
            "videotestsrc is-live=true pattern=ball ! \
             video/x-raw,width=1920,height=1080,framerate={fps}/1"
        ),
    })
}

/// Encoder segment. Low-latency settings: no B-frames, one reference frame,
/// CBR so a keyframe cannot blow the bitrate budget by much, and a long GOP
/// because keyframes are requested on demand after packet loss.
///
/// The VBV/CPB buffer is capped at [`VBV_MS`] of bitrate, which bounds the size
/// of a keyframe: an unbounded IDR (hundreds of KB) overflows VPN/router queues
/// and never arrives whole.
fn encoder_desc(enc: Encoder, fps: u32, kbps: u32) -> String {
    let gop = fps * 4;
    let vbv = vbv_kbits(kbps);
    match enc {
        Encoder::Va => format!(
            "vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! \
             vah264enc name=enc rate-control=cbr bitrate={kbps} cpb-size={vbv} target-usage=7 \
             b-frames=0 ref-frames=1 key-int-max={gop} aud=false"
        ),
        // nvh264enc takes BGRx/RGBx itself (colour conversion on the GPU), so
        // videoconvert only does work for formats it cannot take.
        Encoder::Nv => format!(
            "videoconvert n-threads=0 ! \
             nvh264enc name=enc rc-mode=cbr bitrate={kbps} vbv-buffer-size={vbv} preset=low-latency-hq \
             zerolatency=true bframes=0 gop-size={gop} repeat-sequence-header=true"
        ),
        Encoder::X264 => format!(
            "videoconvert n-threads=0 ! video/x-raw,format=I420 ! \
             x264enc name=enc tune=zerolatency speed-preset=ultrafast bitrate={kbps} \
             vbv-buf-capacity={VBV_MS} key-int-max={gop} bframes=0 sliced-threads=true"
        ),
        Encoder::Auto => unreachable!(),
    }
}

/// Rate-control buffer, in milliseconds of bitrate. Also the largest keyframe.
const VBV_MS: u32 = 100;

fn vbv_kbits(kbps: u32) -> u32 {
    (kbps * VBV_MS / 1000).max(100)
}

const REPEAT_THREAD: &str = "repeat-frame";

/// Last picture that went to the encoder.
struct LastFrame {
    buf: gst::Buffer,
    at: Instant,
    repeated: bool,
}

/// Compositors only send frames when something changes. This feeds the last one again
/// whenever the source falls behind, so the rate stays at `fps`: a still picture keeps
/// getting sharper and a lost frame is noticed at once. It also tells the encoder that
/// rate: captures announce a variable or wrong one, and the encoder divides the bitrate
/// by it, so frames would come out many times too big.
fn steady_rate(enc: &gst::Element, fps: u32, alive: Arc<AtomicBool>) -> Result<()> {
    let pad = enc.static_pad("sink").context("encoder sink pad")?;
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(ev)) = &mut info.data {
            if let gst::EventView::Caps(c) = ev.view() {
                let mut caps = c.caps_owned();
                caps.make_mut().set("framerate", gst::Fraction::new(fps as i32, 1));
                *ev = gst::event::Caps::new(&caps);
            }
        }
        gst::PadProbeReturn::Ok
    });
    let last: Arc<Mutex<Option<LastFrame>>> = Arc::default();
    let slot = last.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(gst::PadProbeData::Buffer(b)) = &info.data else { return gst::PadProbeReturn::Ok };
        let mut last = slot.lock().unwrap();
        if std::thread::current().name() == Some(REPEAT_THREAD) {
            // A real frame got in first: repeating the older one now would step back in time.
            let current = last.as_ref().is_some_and(|l| b.iter_meta::<gst::ParentBufferMeta>().any(|m| m.parent().as_ptr() == l.buf.as_ptr()));
            return if current { gst::PadProbeReturn::Ok } else { gst::PadProbeReturn::Drop };
        }
        *last = Some(LastFrame { buf: b.clone(), at: Instant::now(), repeated: false });
        gst::PadProbeReturn::Ok
    });
    let enc = enc.clone();
    let interval = Duration::from_secs(1) / fps.max(1);
    std::thread::Builder::new().name(REPEAT_THREAD.into()).spawn(move || {
        while alive.load(Ordering::Relaxed) {
            // Leave a real frame some slack to arrive before repeating the previous one.
            let due = last.lock().unwrap().as_ref().map(|l| l.at + if l.repeated { interval } else { interval * 3 / 2 });
            let wait = due.map_or(interval, |d| d.saturating_duration_since(Instant::now()));
            if !wait.is_zero() {
                std::thread::sleep(wait);
                continue; // a real frame may have arrived meanwhile
            }
            let copy = {
                let mut l = last.lock().unwrap();
                let Some(l) = l.as_mut() else { continue };
                l.at += interval.max(l.at.elapsed().saturating_sub(interval));
                l.repeated = true;
                let mut copy = l.buf.copy();
                let b = copy.make_mut();
                b.set_pts(enc.current_running_time());
                b.set_dts(gst::ClockTime::NONE);
                // Keeps the original out of its pool while the encoder reads the shared memory.
                gst::ParentBufferMeta::add(b, &l.buf);
                copy
            };
            if let Err(e) = pad.chain(copy) {
                log::debug!("repeat frame: {e}");
            }
        }
    })?;
    Ok(())
}

pub struct Streamer {
    net: Arc<Net>,
    src: Source,
    set: Settings,
    enc_kind: Mutex<Encoder>,
    running: Mutex<Option<Running>>,
    frame_no: Arc<AtomicU32>,
}

struct Running {
    pipeline: gst::Pipeline,
    enc: gst::Element,
    alive: Arc<AtomicBool>,
}

impl Streamer {
    pub fn new(net: Arc<Net>, src: Source, set: Settings) -> Result<Self> {
        gst::init().context("gstreamer init")?;
        let enc_kind = pick_encoder(set.encoder)?;
        log::info!("encoder: {enc_kind:?}");
        Ok(Self {
            net,
            src,
            set,
            enc_kind: Mutex::new(enc_kind),
            running: Mutex::new(None),
            frame_no: Arc::new(AtomicU32::new(0)),
        })
    }

    pub fn encoder(&self) -> Encoder {
        *self.enc_kind.lock().unwrap()
    }

    /// Starts encoding at `kbps` (ignored if already running).
    pub fn start(&self, kbps: u32) -> Result<()> {
        let mut slot = self.running.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        let candidates = candidate_encoders(self.set.encoder);
        if candidates.is_empty() {
            bail!("no usable H.264 encoder ({:?})", self.set.encoder);
        }
        let mut last_err = None;
        for enc_kind in candidates {
            match self.try_start_with(enc_kind, kbps) {
                Ok(running) => {
                    *self.enc_kind.lock().unwrap() = enc_kind;
                    log::info!("streaming started ({enc_kind:?})");
                    *slot = Some(running);
                    return Ok(());
                }
                Err(e) => {
                    log::warn!("encoder {enc_kind:?} failed to start, trying fallback: {e:#}");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("cannot start streaming")))
    }

    fn try_start_with(&self, enc_kind: Encoder, kbps: u32) -> Result<Running> {
        // The queue gives sending its own thread: packets are paced over much of a frame
        // interval, and doing that on the encoder's thread halves the frame rate.
        let desc = format!(
            "{} ! {} ! h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,alignment=au ! \
             queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 ! \
             appsink name=out sync=false max-buffers=2 drop=true emit-signals=false",
            source_desc(&self.src, self.set.fps)?,
            encoder_desc(enc_kind, self.set.fps, kbps),
        );
        log::debug!("pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)
            .context("build pipeline")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
        let enc = pipeline.by_name("enc").context("encoder element")?;
        let sink = pipeline
            .by_name("out")
            .context("appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("appsink type"))?;

        let net = self.net.clone();
        let frame_no = self.frame_no.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let key = !buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let n = frame_no.fetch_add(1, Ordering::Relaxed);
                    net.frames_sent.fetch_add(1, Ordering::Relaxed);
                    let fec = net.fec_permille.load(Ordering::Relaxed);
                    let shards = fragment(n, key, map.as_slice(), fec);
                    if n == 0 {
                        log::info!("first video frame sent: {} bytes, {} shards (key={key})", map.len(), shards.len());
                    }
                    net.send_all(&shards);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        // Surface pipeline errors in the log instead of dying silently.
        let alive = Arc::new(AtomicBool::new(true));
        let bus = pipeline.bus().context("bus")?;
        let flag = alive.clone();
        std::thread::Builder::new().name("gst-bus".into()).spawn(move || {
            while flag.load(Ordering::Relaxed) {
                if let Some(m) = bus.timed_pop_filtered(
                    gst::ClockTime::from_mseconds(500),
                    &[gst::MessageType::Error, gst::MessageType::Warning],
                ) {
                    match m.view() {
                        gst::MessageView::Error(e) => {
                            log::error!("gst error: {} ({:?})", e.error(), e.debug())
                        }
                        gst::MessageView::Warning(w) => {
                            log::warn!("gst warning: {} ({:?})", w.error(), w.debug())
                        }
                        _ => {}
                    }
                }
            }
        })?;

        // Before starting, so it sees the first caps event.
        steady_rate(&enc, self.set.fps, alive.clone())?;
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            alive.store(false, Ordering::Relaxed);
            let _ = pipeline.set_state(gst::State::Null);
            return Err(anyhow::Error::from(e).context(format!("start pipeline ({enc_kind:?})")));
        }
        Ok(Running { pipeline, enc, alive })
    }

    pub fn stop(&self) {
        if let Some(r) = self.running.lock().unwrap().take() {
            r.alive.store(false, Ordering::Relaxed);
            let _ = r.pipeline.set_state(gst::State::Null);
            log::info!("streaming stopped");
        }
    }

    /// Next frame is an IDR with fresh SPS/PPS.
    pub fn force_keyframe(&self) {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            let ev = gstreamer_video::UpstreamForceKeyUnitEvent::builder()
                .all_headers(true)
                .build();
            // Upstream events must enter the encoder through its src pad (sending on the
            // element itself forwards to sink pads, bypassing the encoder).
            let sent = r.enc.static_pad("src").is_some_and(|p| p.send_event(ev.clone()));
            if !sent {
                let _ = r.pipeline.send_event(ev);
            }
        }
    }

    pub fn set_bitrate(&self, kbps: u32) {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            r.enc.set_property("bitrate", kbps);
            // Keep the keyframe bound in step with the bitrate (x264 uses ms, unchanged).
            for prop in ["vbv-buffer-size", "cpb-size"] {
                if r.enc.find_property(prop).is_some() {
                    r.enc.set_property(prop, vbv_kbits(kbps));
                }
            }
        }
    }
}
