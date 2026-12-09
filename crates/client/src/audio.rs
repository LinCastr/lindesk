//! Opus audio frames in, desktop audio playback out.
//!
//! Prefers `pipewiresink`, falling back to `pulsesink` or `autoaudiosink`.
//! If no audio sink or `opusdec` is available, the viewer continues video-only.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

fn has(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

fn sink_candidates() -> Vec<&'static str> {
    ["pipewiresink", "pulsesink", "autoaudiosink"]
        .into_iter()
        .filter(|s| has(s))
        .collect()
}

pub struct AudioPlayer {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    muted: AtomicBool,
}

impl AudioPlayer {
    pub fn new() -> Result<Self> {
        gst::init().context("gstreamer init")?;
        if !has("opusdec") {
            bail!("opusdec plugin not installed");
        }
        let sinks = sink_candidates();
        if sinks.is_empty() {
            bail!("no audio sink (need pipewiresink, pulsesink, or autoaudiosink)");
        }
        let mut last_err = None;
        for sink in sinks {
            match Self::try_start(sink) {
                Ok(p) => {
                    log::info!("audio playback: {sink}");
                    return Ok(p);
                }
                Err(e) => {
                    log::warn!("audio sink {sink} failed, trying fallback: {e:#}");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("cannot start audio playback")))
    }

    fn try_start(sink: &str) -> Result<Self> {
        let desc = format!(
            "appsrc name=asrc is-live=true format=time do-timestamp=true max-bytes=65536 \
             leaky-type=upstream caps=audio/x-opus,rate=48000,channels=2,channel-mapping-family=0 ! \
             opusdec plc=true ! audioconvert ! audioresample ! {sink} sync=false"
        );
        let pipeline = gst::parse::launch(&desc)
            .context("build audio playback pipeline")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
        let src = pipeline
            .by_name("asrc")
            .context("audio appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("appsrc type"))?;
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(anyhow::Error::from(e).context(format!("start audio sink {sink}")));
        }
        Ok(Self { pipeline, src, muted: AtomicBool::new(false) })
    }

    pub fn push(&self, data: Vec<u8>) {
        if self.muted.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.src.push_buffer(gst::Buffer::from_slice(data));
    }

    pub fn toggle_mute(&self) -> bool {
        let next = !self.muted.load(Ordering::Relaxed);
        self.muted.store(next, Ordering::Relaxed);
        next
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
