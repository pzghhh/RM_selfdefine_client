//! GStreamer pipeline matching the Python reference:
//! `appsrc is-live ! queue leaky ! h264parse|h265parse ! HW/SW decoder ! videoconvert ! RGBA ! appsink sync=false drop=true`.
//!
//! Windows GPU order: **d3d11** → **mf** (Media Foundation) → **avdec_*** (software).

use crate::video::decoder::{DecoderRuntime, DECODER_INPUT_QUEUE_DEPTH};
use crate::video::frame_hub::LatestFrameHub;
use crate::video::source::CodecMode;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSrc};
use gstreamer_video::{VideoFrameExt, VideoInfo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

struct PreparedPipeline {
  pipeline: gst::Pipeline,
  appsrc: AppSrc,
  appsink: AppSink,
  decoder_label: String,
}

fn caps_for_codec(mode: CodecMode) -> gst::Caps {
  match mode {
    CodecMode::H264 => gst::Caps::builder("video/x-h264")
      .field("stream-format", "byte-stream")
      .field("alignment", "nal")
      .build(),
    CodecMode::Hevc | CodecMode::Auto => gst::Caps::builder("video/x-h265")
      .field("stream-format", "byte-stream")
      .field("alignment", "nal")
      .build(),
  }
}

fn decoder_suffix_chains(mode: CodecMode) -> Vec<(&'static str, &'static str)> {
  match mode {
    CodecMode::H264 => vec![
      (
        "h264parse ! d3d11h264dec ! d3d11download ! videoconvert ! video/x-raw,format=RGBA !",
        "gst-h264-d3d11",
      ),
      (
        "h264parse ! mfh264dec ! videoconvert ! video/x-raw,format=RGBA !",
        "gst-h264-mf",
      ),
      (
        "h264parse ! avdec_h264 ! videoconvert ! video/x-raw,format=RGBA !",
        "gst-h264-sw",
      ),
    ],
    CodecMode::Hevc | CodecMode::Auto => vec![
      (
        "h265parse ! d3d11h265dec ! d3d11download ! videoconvert ! video/x-raw,format=RGBA !",
        "gst-h265-d3d11",
      ),
      (
        "h265parse ! mfh265dec ! videoconvert ! video/x-raw,format=RGBA !",
        "gst-h265-mf",
      ),
      (
        "h265parse ! avdec_hevc ! videoconvert ! video/x-raw,format=RGBA !",
        "gst-h265-sw",
      ),
    ],
  }
}

fn prepare_pipeline(mode: CodecMode) -> Result<PreparedPipeline, String> {
  gst::init().map_err(|e| format!("gst_init: {e}"))?;

  let caps = caps_for_codec(mode);

  for (chain, label) in decoder_suffix_chains(mode) {
    let desc = format!(
      "appsrc name=src is-live=true format=time do-timestamp=true ! \
       queue max-size-buffers=2 max-size-time=0 max-size-bytes=0 leaky=downstream ! \
       {chain} \
       appsink name=sink sync=false max-buffers=1 drop=true enable-last-sample=false"
    );

    let pipeline = match gst::parse::launch(&desc) {
      Ok(element) => match element.downcast::<gst::Pipeline>() {
        Ok(p) => p,
        Err(_) => continue,
      },
      Err(e) => {
        log::debug!("gst parse failed ({label}): {e}");
        continue;
      }
    };

    let appsrc = match pipeline.by_name("src") {
      Some(e) => match e.downcast::<AppSrc>() {
        Ok(a) => a,
        Err(_) => continue,
      },
      None => continue,
    };

    let appsink = match pipeline.by_name("sink") {
      Some(e) => match e.downcast::<AppSink>() {
        Ok(a) => a,
        Err(_) => continue,
      },
      None => continue,
    };

    appsrc.set_caps(Some(&caps));
    appsrc.set_property("is-live", true);
    appsrc.set_property("format", gst::Format::Time);
    appsrc.set_property("do-timestamp", true);

    appsink.set_property("sync", false);
    appsink.set_property("max-buffers", 1u32);
    appsink.set_property("drop", true);

    if pipeline.set_state(gst::State::Ready).is_err() {
      let _ = pipeline.set_state(gst::State::Null);
      continue;
    }

    log::info!("gstreamer decoder pipeline ready: {label}");
    return Ok(PreparedPipeline {
      pipeline,
      appsrc,
      appsink,
      decoder_label: label.to_string(),
    });
  }

  Err("no usable GStreamer H264/H265 pipeline (install full GStreamer MSVC runtime + plugins)".into())
}

fn sample_to_rgba(sample: &gst::Sample) -> Option<(u32, u32, Vec<u8>)> {
  let caps = sample.caps()?;
  let vi = VideoInfo::from_caps(caps).ok()?;
  if vi.format() != gstreamer_video::VideoFormat::Rgba {
    log::warn!("gst sample not RGBA: {:?}", vi.format());
    return None;
  }
  let buffer = sample.buffer()?;
  let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(&buffer, &vi).ok()?;
  let width = vi.width();
  let height = vi.height();
  let stride = frame.plane_stride()[0] as usize;
  let row = width as usize * 4;
  let mut out = Vec::with_capacity(row * height as usize);
  let plane = frame.plane_data(0).ok()?;
  for y in 0..height as usize {
    let s = y * stride;
    let e = s + row;
    if e <= plane.len() {
      out.extend_from_slice(&plane[s..e]);
    }
  }
  Some((width, height, out))
}

fn run_gst_thread(
  prepared: PreparedPipeline,
  packet_rx: std::sync::mpsc::Receiver<Vec<u8>>,
  frame_hub: Arc<LatestFrameHub>,
  rt_handle: tokio::runtime::Handle,
  stop: Arc<AtomicBool>,
) -> Result<(), String> {
  let PreparedPipeline {
    pipeline,
    appsrc,
    appsink,
    decoder_label,
  } = prepared;

  pipeline
    .set_state(gst::State::Playing)
    .map_err(|e| format!("gst PLAYING: {e}"))?;

  rt_handle.block_on(frame_hub.set_decoder_status(decoder_label.clone(), true));

  while !stop.load(Ordering::Relaxed) {
    let pull_start = Instant::now();
    while let Some(sample) = appsink.try_pull_sample(gst::ClockTime::ZERO) {
      let decode_ms = pull_start.elapsed().as_secs_f64() * 1000.0;
      if let Some((w, h, rgba)) = sample_to_rgba(&sample) {
        rt_handle.block_on(frame_hub.publish_frame(w, h, rgba, decode_ms));
      }
    }

    match packet_rx.recv_timeout(Duration::from_millis(8)) {
      Ok(mut buf) => {
        while let Ok(more) = packet_rx.try_recv() {
          buf.extend(more);
        }
        let gst_buf = gst::Buffer::from_slice(buf);
        if appsrc.push_buffer(gst_buf).is_err() {
          log::warn!("gst appsrc push_buffer flow error");
        }
      }
      Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
      Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
    }
  }

  let _ = pipeline.set_state(gst::State::Null);
  Ok(())
}

pub async fn try_spawn(
  frame_hub: Arc<LatestFrameHub>,
  codec_mode: CodecMode,
) -> Result<(DecoderRuntime, mpsc::Sender<Vec<u8>>), String> {
  let prepared = tokio::task::spawn_blocking(move || prepare_pipeline(codec_mode))
    .await
    .map_err(|e| format!("gst prepare join: {e}"))?;
  let prepared = prepared?;

  let (packet_tx, packet_rx) = sync_channel::<Vec<u8>>(DECODER_INPUT_QUEUE_DEPTH);
  let (tx, mut rx) = mpsc::channel::<Vec<u8>>(DECODER_INPUT_QUEUE_DEPTH);
  let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
  let stop_flag = Arc::new(AtomicBool::new(false));
  let stop_worker = Arc::clone(&stop_flag);

  let rt_handle = tokio::runtime::Handle::try_current().map_err(|e| format!("tokio handle: {e}"))?;

  let gh = frame_hub.clone();
  let gst_join = std::thread::spawn(move || {
    let _ = run_gst_thread(prepared, packet_rx, gh, rt_handle, stop_worker);
  });

  let packet_tx_opt: Option<SyncSender<Vec<u8>>> = Some(packet_tx);

  let join_handle = tokio::spawn(async move {
    loop {
      tokio::select! {
        _ = &mut stop_rx => {
          stop_flag.store(true, Ordering::Relaxed);
          break;
        }
        maybe = rx.recv() => {
          let Some(mut data) = maybe else {
            stop_flag.store(true, Ordering::Relaxed);
            break;
          };
          while let Ok(more) = rx.try_recv() {
            data.extend(more);
          }
          let Some(ptx) = packet_tx_opt.as_ref() else { break };
          match ptx.try_send(data) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(buf)) => {
              let ptx_owned = ptx.clone();
              let _ = tokio::task::spawn_blocking(move || {
                let _ = ptx_owned.send(buf);
              })
              .await;
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
              stop_flag.store(true, Ordering::Relaxed);
              break;
            }
          }
        }
      }
    }
    drop(packet_tx_opt);
    stop_flag.store(true, Ordering::Relaxed);
    let _ = gst_join.join();
  });

  Ok((DecoderRuntime::new(stop_tx, join_handle), tx))
}
