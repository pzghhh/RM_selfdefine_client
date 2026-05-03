//! FFmpeg decode path tuned for **live** Annex-B style feeds (similar intent to GStreamer
//! `appsrc is-live=true ! h264parse ! avdec_h264`): ordered byte concat before decode, `LOW_DELAY`,
//! slice threading, and faster RGBA pack / scaler flags. Display-side dropping matches Python’s
//! `Queue(maxsize=3)` + non-blocking put — we keep only the latest RGBA snapshot for the UI.

use crate::video::frame_hub::LatestFrameHub;
use crate::video::source::CodecMode;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

#[cfg(not(feature = "real-decoder"))]
use std::time::Duration;
#[cfg(not(feature = "real-decoder"))]
use tokio::time::sleep;

#[cfg(feature = "real-decoder")]
use ffmpeg_next as ffmpeg;
#[cfg(feature = "real-decoder")]
use std::sync::{
  atomic::{AtomicBool, Ordering},
  mpsc as std_mpsc,
};

pub struct DecoderRuntime {
  stop_tx: Option<oneshot::Sender<()>>,
  join_handle: tokio::task::JoinHandle<()>,
}

impl DecoderRuntime {
  pub fn new(stop_tx: oneshot::Sender<()>, join_handle: tokio::task::JoinHandle<()>) -> Self {
    Self {
      stop_tx: Some(stop_tx),
      join_handle,
    }
  }

  pub async fn stop(mut self) {
    if let Some(stop_tx) = self.stop_tx.take() {
      let _ = stop_tx.send(());
    }
    let _ = self.join_handle.await;
  }
}

/// Bounded queue between async ingress and the blocking decoder thread.
/// Ingress merges consecutive chunks (same burst) before sending — avoids dropping middle NAL slices.
pub(crate) const DECODER_INPUT_QUEUE_DEPTH: usize = 64;

/// Prefer GStreamer (GPU-capable, matches Python `h264parse` + `d3d11`/`mf` + `avdec` fallback), then FFmpeg.
pub async fn spawn_decoder_preferred(
  frame_hub: Arc<LatestFrameHub>,
  codec_mode: CodecMode,
) -> (DecoderRuntime, mpsc::Sender<Vec<u8>>) {
  #[cfg(feature = "gst-decoder")]
  {
    match crate::video::gst_decoder::try_spawn(frame_hub.clone(), codec_mode).await {
      Ok(pair) => return pair,
      Err(e) => log::warn!("GStreamer video decoder failed ({e}), falling back to FFmpeg/stub"),
    }
  }
  spawn_decoder_ffmpeg_or_stub(frame_hub, codec_mode)
}

pub fn spawn_decoder_ffmpeg_or_stub(
  frame_hub: Arc<LatestFrameHub>,
  codec_mode: CodecMode,
) -> (DecoderRuntime, mpsc::Sender<Vec<u8>>) {
  #[cfg(feature = "real-decoder")]
  {
    return spawn_real_decoder(frame_hub, codec_mode);
  }
  #[cfg(not(feature = "real-decoder"))]
  {
    return spawn_stub_decoder(frame_hub, codec_mode);
  }
}

#[cfg(feature = "real-decoder")]
fn spawn_real_decoder(
  frame_hub: Arc<LatestFrameHub>,
  codec_mode: CodecMode,
) -> (DecoderRuntime, mpsc::Sender<Vec<u8>>) {
  let (tx, mut rx) = mpsc::channel::<Vec<u8>>(DECODER_INPUT_QUEUE_DEPTH);
  let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

  let join_handle = tokio::spawn(async move {
    let rt_handle = tokio::runtime::Handle::current();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_for_decoder = Arc::clone(&stop_flag);
    let frame_hub_for_decoder = Arc::clone(&frame_hub);
    let (packet_tx, packet_rx) = std_mpsc::sync_channel::<Vec<u8>>(DECODER_INPUT_QUEUE_DEPTH);

    let decoder_worker = tokio::task::spawn_blocking(move || {
      run_real_decoder_loop(packet_rx, stop_flag_for_decoder, frame_hub_for_decoder, rt_handle, codec_mode);
    });

    loop {
      tokio::select! {
        _ = &mut stop_rx => {
          stop_flag.store(true, Ordering::Relaxed);
          break;
        }
        maybe_data = rx.recv() => {
          let Some(mut data) = maybe_data else {
            stop_flag.store(true, Ordering::Relaxed);
            break;
          };
          // Concatenate all pending ingress in FIFO order (matches appsrc-style byte stream + h264parse).
          while let Ok(more) = rx.try_recv() {
            data.extend(more);
          }
          match packet_tx.try_send(data) {
            Ok(()) => {}
            Err(std_mpsc::TrySendError::Full(data)) => {
              let packet_tx = packet_tx.clone();
              let send_result = tokio::task::spawn_blocking(move || packet_tx.send(data)).await;
              match send_result {
                Ok(Ok(())) => {}
                Ok(Err(std_mpsc::SendError(_))) | Err(_) => {
                  stop_flag.store(true, Ordering::Relaxed);
                  break;
                }
              }
            }
            Err(std_mpsc::TrySendError::Disconnected(_)) => {
              stop_flag.store(true, Ordering::Relaxed);
              break;
            }
          }
        }
      }
    }

    drop(packet_tx);
    let _ = decoder_worker.await;
  });

  (DecoderRuntime::new(stop_tx, join_handle), tx)
}

#[cfg(feature = "real-decoder")]
fn run_real_decoder_loop(
  packet_rx: std_mpsc::Receiver<Vec<u8>>,
  stop_flag: Arc<AtomicBool>,
  frame_hub: Arc<LatestFrameHub>,
  rt_handle: tokio::runtime::Handle,
  codec_mode: CodecMode,
) {
  let _ = ffmpeg::init();

  let decoder_name = codec_mode.decoder_name(true);
  let mut decoder = match create_video_decoder(codec_mode) {
    Ok(v) => {
      rt_handle.block_on(frame_hub.set_decoder_status(decoder_name.clone(), true));
      Some(v)
    }
    Err(error) => {
      log::error!("create {codec_mode:?} decoder failed: {error}");
      rt_handle.block_on(frame_hub.set_decoder_status(decoder_name.clone(), false));
      rt_handle.block_on(frame_hub.mark_decoder_reset());
      None
    }
  };
  let mut scaler: Option<ffmpeg::software::scaling::Context> = None;
  let mut scaler_src_w = 0u32;
  let mut scaler_src_h = 0u32;
  let mut scaler_src_fmt = ffmpeg::format::Pixel::None;
  let mut decoded = ffmpeg::frame::Video::empty();

  while !stop_flag.load(Ordering::Relaxed) {
    let mut data = match packet_rx.recv_timeout(std::time::Duration::from_millis(20)) {
      Ok(v) => v,
      Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
      Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
    };
    while let Ok(more) = packet_rx.try_recv() {
      data.extend(more);
    }

    if decoder.is_none() {
      match create_video_decoder(codec_mode) {
        Ok(value) => {
          rt_handle.block_on(frame_hub.set_decoder_status(decoder_name.clone(), true));
          decoder = Some(value);
        }
        Err(_) => {
          rt_handle.block_on(frame_hub.set_decoder_status(decoder_name.clone(), false));
          rt_handle.block_on(frame_hub.mark_decoder_reset());
          continue;
        }
      }
    }

    let start = Instant::now();
    let packet = ffmpeg::Packet::copy(&data);
    let send_ok = if let Some(decoder_ref) = decoder.as_mut() {
      decoder_ref.send_packet(&packet).is_ok()
    } else {
      false
    };

    if !send_ok {
      decoder = None;
      scaler = None;
      scaler_src_w = 0;
      scaler_src_h = 0;
      scaler_src_fmt = ffmpeg::format::Pixel::None;
      rt_handle.block_on(frame_hub.mark_decoder_reset());
      continue;
    }

    loop {
      let receive = if let Some(decoder_ref) = decoder.as_mut() {
        decoder_ref.receive_frame(&mut decoded)
      } else {
        break;
      };

      match receive {
        Ok(()) => {
          let fmt = decoded.format();
          let dw = decoded.width();
          let dh = decoded.height();
          if scaler.is_none()
            || dw != scaler_src_w
            || dh != scaler_src_h
            || fmt != scaler_src_fmt
          {
            scaler = ffmpeg::software::scaling::Context::get(
              fmt,
              dw,
              dh,
              ffmpeg::format::Pixel::RGBA,
              dw,
              dh,
              ffmpeg::software::scaling::flag::Flags::FAST_BILINEAR,
            )
            .ok();
            scaler_src_w = dw;
            scaler_src_h = dh;
            scaler_src_fmt = fmt;
          }

          let Some(scaler_ref) = scaler.as_mut() else {
            decoder = None;
            rt_handle.block_on(frame_hub.mark_decoder_reset());
            break;
          };

          let mut rgba = ffmpeg::frame::Video::empty();
          rgba.set_format(ffmpeg::format::Pixel::RGBA);
          rgba.set_width(decoded.width());
          rgba.set_height(decoded.height());

          if scaler_ref.run(&decoded, &mut rgba).is_err() {
            decoder = None;
            scaler = None;
            scaler_src_w = 0;
            scaler_src_h = 0;
            scaler_src_fmt = ffmpeg::format::Pixel::None;
            rt_handle.block_on(frame_hub.mark_decoder_reset());
            break;
          }

          let width = rgba.width() as usize;
          let height = rgba.height() as usize;
          let stride = rgba.stride(0);
          let src = rgba.data(0);
          let row_bytes = width * 4;
          let packed = if stride == row_bytes {
            src[..row_bytes * height].to_vec()
          } else {
            let mut out = vec![0u8; row_bytes * height];
            for y in 0..height {
              let src_start = y * stride;
              out[y * row_bytes..(y + 1) * row_bytes]
                .copy_from_slice(&src[src_start..src_start + row_bytes]);
            }
            out
          };

          rt_handle.block_on(
            frame_hub.publish_frame(
              width as u32,
              height as u32,
              packed,
              start.elapsed().as_secs_f64() * 1000.0,
            ),
          );
        }
        Err(_) => {
          break;
        }
      }
    }
  }
}

#[cfg(not(feature = "real-decoder"))]
fn spawn_stub_decoder(
  frame_hub: Arc<LatestFrameHub>,
  codec_mode: CodecMode,
) -> (DecoderRuntime, mpsc::Sender<Vec<u8>>) {
  let (tx, mut rx) = mpsc::channel::<Vec<u8>>(DECODER_INPUT_QUEUE_DEPTH);
  let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

  let join_handle = tokio::spawn(async move {
    frame_hub
      .set_decoder_status(codec_mode.decoder_name(false), true)
      .await;
    let mut tick: u8 = 0;
    loop {
      tokio::select! {
        _ = &mut stop_rx => {
          break;
        }
        maybe_data = rx.recv() => {
          let Some(_data) = maybe_data else {
            break;
          };

          let start = Instant::now();
          let width = 640usize;
          let height = 360usize;
          let mut rgba = vec![0u8; width * height * 4];
          for y in 0..height {
            for x in 0..width {
              let i = (y * width + x) * 4;
              rgba[i] = tick;
              rgba[i + 1] = (x as u8).wrapping_add(tick / 2);
              rgba[i + 2] = (y as u8).wrapping_add(tick / 3);
              rgba[i + 3] = 255;
            }
          }
          tick = tick.wrapping_add(3);

          frame_hub
            .publish_frame(width as u32, height as u32, rgba, start.elapsed().as_secs_f64() * 1000.0)
            .await;
        }
        _ = sleep(Duration::from_millis(5)) => {}
      }
    }
  });

  (DecoderRuntime::new(stop_tx, join_handle), tx)
}

#[cfg(feature = "real-decoder")]
fn create_video_decoder(codec_mode: CodecMode) -> Result<ffmpeg::decoder::Video, ffmpeg::Error> {
  use ffmpeg::codec::threading::{Config as ThreadConfig, Type as ThreadType};
  use ffmpeg::codec::Flags;

  let codec_id = match codec_mode {
    CodecMode::Auto | CodecMode::Hevc => ffmpeg::codec::Id::HEVC,
    CodecMode::H264 => ffmpeg::codec::Id::H264,
  };
  let codec = ffmpeg::codec::decoder::find(codec_id).ok_or(ffmpeg::Error::DecoderNotFound)?;
  let mut context = ffmpeg::codec::Context::new_with_codec(codec);
  // Live byte-stream behaviour similar to GStreamer appsrc + h264parse + avdec_h264 (LOW_DELAY ≈ sync=false).
  context.set_flags(Flags::LOW_DELAY);
  let threads = std::thread::available_parallelism()
    .map(|n| n.get())
    .unwrap_or(4)
    .clamp(2, 8);
  let mut thread_cfg = ThreadConfig::kind(ThreadType::Slice);
  thread_cfg.count = threads;
  context.set_threading(thread_cfg);

  context.decoder().video()
}

pub const REAL_DECODER_ENABLED: bool = cfg!(feature = "real-decoder") || cfg!(feature = "gst-decoder");
pub const GSTREAMER_DECODER_ENABLED: bool = cfg!(feature = "gst-decoder");
pub const MOCK_DECODER_ENABLED: bool = !REAL_DECODER_ENABLED;
