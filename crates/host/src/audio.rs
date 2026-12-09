//! Desktop audio capture → Opus (48 kHz stereo, 20 ms frames) → UDP.
//!
//! Runs only while a client is connected with audio permission enabled.
//! Gracefully stays inactive if GStreamer Opus or audio capture plugins are
//! unavailable on the host.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use lindesk_proto::{MAX_AUDIO_PACKET, Msg};

use crate::net::Net;

fn has(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

fn pick_source(test_mode: bool) -> Result<&'static str> {
    if !has("opusenc") {
        bail!("opusenc plugin not installed");
    }
    if test_mode {
        if has("audiotestsrc") {
            return Ok("audiotestsrc is-live=true wave=silence");
        }
        bail!("audiotestsrc not installed");
    }
    if has("pipewiresrc") {
        Ok("pipewiresrc do-timestamp=true stream-properties=\"props,stream.capture.sink=true\"")
    } else if has("pulsesrc") {
        Ok("pulsesrc do-timestamp=true")
    } else {
        bail!("no audio capture source (need pipewiresrc or pulsesrc)")
    }
}

pub struct AudioStreamer {
    net: Arc<Net>,
    test_mode: bool,
    running: Mutex<Option<gst::Pipeline>>,
    seq: Arc<AtomicU32>,
}

impl AudioStreamer {
    pub fn new(net: Arc<Net>, test_mode: bool) -> Self {
        Self { net, test_mode, running: Mutex::new(None), seq: Arc::new(AtomicU32::new(0)) }
    }

    pub fn start(&self) -> Result<()> {
        let mut slot = self.running.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        let src = pick_source(self.test_mode)?;
        let desc = format!(
            "{src} ! audioconvert ! audioresample ! \
             audio/x-raw,format=S16LE,rate=48000,channels=2 ! \
             opusenc bitrate=96000 frame-size=20 audio-type=restricted-lowdelay ! \
             appsink name=aout sync=false max-buffers=4 drop=true emit-signals=false"
        );
        log::debug!("audio pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)
            .context("build audio pipeline")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
        let sink = pipeline
            .by_name("aout")
            .context("audio appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("appsink type"))?;

        let net = self.net.clone();
        let seq = self.seq.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buf = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let slice = map.as_slice();
                    if !slice.is_empty() && slice.len() <= MAX_AUDIO_PACKET {
                        let n = seq.fetch_add(1, Ordering::Relaxed);
                        net.send(&Msg::Audio { seq: n, data: slice.to_vec() });
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(anyhow::Error::from(e).context("start audio pipeline"));
        }
        log::info!("audio streaming started");
        *slot = Some(pipeline);
        Ok(())
    }

    pub fn stop(&self) {
        if let Some(p) = self.running.lock().unwrap().take() {
            let _ = p.set_state(gst::State::Null);
            log::info!("audio streaming stopped");
        }
    }
}
