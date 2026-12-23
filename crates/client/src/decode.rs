//! H.264 access units in, BGRx pixels out. Prefers hardware decoders, with
//! automatic fallback to `avdec_h264` if a hardware decoder fails at runtime.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Decoder {
    Auto,
    Va,
    Nv,
    Sw,
}

/// Latest decoded picture. The window thread always takes the newest one;
/// older pictures are overwritten, never queued.
#[derive(Default)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    /// Tightly packed little-endian `0x00RRGGBB` pixels (BGRx bytes).
    pub pixels: Vec<u32>,
    pub serial: u64,
}

pub type Latest = Arc<Mutex<Picture>>;

fn has(f: &str) -> bool {
    gst::ElementFactory::find(f).is_some()
}

fn candidates(want: Decoder) -> Vec<&'static str> {
    let order: &[(Decoder, &str)] = &[(Decoder::Va, "vah264dec"), (Decoder::Nv, "nvh264dec"), (Decoder::Sw, "avdec_h264")];
    order
        .iter()
        .filter(|(d, f)| (want == Decoder::Auto || want == *d) && has(f))
        .map(|(_, f)| *f)
        .collect()
}

struct Running {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    alive: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    decoded: Arc<AtomicU64>,
    pushed: u64,
    dec_name: &'static str,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn build_running(dec: &'static str, latest: Latest, on_frame: Arc<dyn Fn() + Send + Sync>) -> Result<Running> {
    log::info!("decoder: {dec}");
    let desc = format!(
        "appsrc name=src is-live=true format=time do-timestamp=true max-bytes=2000000 \
         leaky-type=upstream caps=video/x-h264,stream-format=byte-stream,alignment=au ! \
         h264parse ! {dec} ! videoconvert ! video/x-raw,format=BGRx ! \
         appsink name=out sync=false max-buffers=1 drop=true emit-signals=false"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
    let src = pipeline.by_name("src").context("appsrc")?.downcast::<gst_app::AppSrc>().map_err(|_| anyhow::anyhow!("appsrc"))?;
    let sink = pipeline.by_name("out").context("appsink")?.downcast::<gst_app::AppSink>().map_err(|_| anyhow::anyhow!("appsink"))?;
    let decoded = Arc::new(AtomicU64::new(0));
    let decoded_cb = decoded.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let caps = sample.caps().ok_or(gst::FlowError::Error)?;
                let info = gst_video::VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::Error)?;
                let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf, &info).map_err(|_| gst::FlowError::Error)?;
                let (w, h) = (info.width() as usize, info.height() as usize);
                let stride = info.stride()[0] as usize;
                let data = frame.plane_data(0).map_err(|_| gst::FlowError::Error)?;
                {
                    let mut pic = latest.lock().unwrap();
                    pic.width = w;
                    pic.height = h;
                    pic.pixels.resize(w * h, 0);
                    for y in 0..h {
                        let row = &data[y * stride..y * stride + w * 4];
                        for (dst, px) in pic.pixels[y * w..(y + 1) * w].iter_mut().zip(row.chunks_exact(4)) {
                            *dst = u32::from_le_bytes([px[0], px[1], px[2], 0]);
                        }
                    }
                    pic.serial += 1;
                }
                if decoded_cb.fetch_add(1, Ordering::Relaxed) == 0 {
                    log::info!("first frame decoded: {w}x{h} via {dec}");
                }
                on_frame();
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    let alive = Arc::new(AtomicBool::new(true));
    let failed = Arc::new(AtomicBool::new(false));
    if let Some(bus) = pipeline.bus() {
        let a = alive.clone();
        let f = failed.clone();
        let _ = std::thread::Builder::new().name("gst-dec-bus".into()).spawn(move || {
            while a.load(Ordering::Relaxed) {
                if let Some(m) = bus.timed_pop_filtered(
                    gst::ClockTime::from_mseconds(250),
                    &[gst::MessageType::Error, gst::MessageType::Warning],
                ) {
                    match m.view() {
                        gst::MessageView::Error(e) => {
                            log::error!("decoder error ({dec}): {} ({:?})", e.error(), e.debug());
                            f.store(true, Ordering::Relaxed);
                        }
                        gst::MessageView::Warning(w) => {
                            log::warn!("decoder warning ({dec}): {} ({:?})", w.error(), w.debug());
                        }
                        _ => {}
                    }
                }
            }
        });
    }

    pipeline.set_state(gst::State::Playing).context("start decoder")?;
    Ok(Running { pipeline, src, alive, failed, decoded, pushed: 0, dec_name: dec })
}

pub struct Decode {
    want: Decoder,
    latest: Latest,
    on_frame: Arc<dyn Fn() + Send + Sync>,
    inner: Mutex<Running>,
}

impl Decode {
    /// `on_frame` fires (from a streaming thread) after each new picture is stored.
    pub fn new(want: Decoder, latest: Latest, on_frame: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        gst::init().context("gstreamer init")?;
        let decs = candidates(want);
        if decs.is_empty() {
            bail!("no usable H.264 decoder ({want:?})");
        }
        let on_frame: Arc<dyn Fn() + Send + Sync> = Arc::new(on_frame);
        let mut last_err = None;
        for dec in decs {
            match build_running(dec, latest.clone(), on_frame.clone()) {
                Ok(running) => return Ok(Self { want, latest, on_frame, inner: Mutex::new(running) }),
                Err(e) => {
                    log::warn!("decoder {dec} failed to start, trying fallback: {e:#}");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no usable H.264 decoder ({want:?})")))
    }

    /// Returns true when a fresh decoder took over and needs a keyframe to start from.
    pub fn push(&self, data: Vec<u8>) -> bool {
        let mut r = self.inner.lock().unwrap();
        let mut switched = false;
        // If a hardware decoder errors out or produces nothing after 30 frames in Auto mode,
        // transparently switch to software decoding instead of leaving a black window.
        let need_fallback = self.want == Decoder::Auto
            && r.dec_name != "avdec_h264"
            && has("avdec_h264")
            && (r.failed.load(Ordering::Relaxed) || (r.pushed >= 30 && r.decoded.load(Ordering::Relaxed) == 0));
        if need_fallback {
            log::warn!("hardware decoder {} failed or produced no frames; falling back to avdec_h264", r.dec_name);
            if let Ok(sw) = build_running("avdec_h264", self.latest.clone(), self.on_frame.clone()) {
                *r = sw;
                switched = true;
            }
        }
        r.pushed += 1;
        let _ = r.src.push_buffer(gst::Buffer::from_slice(data));
        switched
    }
}
