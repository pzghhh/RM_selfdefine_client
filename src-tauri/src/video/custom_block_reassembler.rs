use crate::video::reassembler::FrameReassembler;
use serde::Serialize;
use std::time::Duration;

pub enum CustomBlockOutput {
  Bytes(Vec<u8>),
  Waiting,
  InvalidPacket,
}

/// Result of feeding one MQTT / bridge chunk into the Annex-B H.264 scanner.
#[derive(Debug)]
pub enum RawAnnexBIngressOutcome {
  Waiting,
  InvalidPacket,
  /// One or more complete access units (each blob is Annex-B NALs concatenated).
  Frames(Vec<Vec<u8>>),
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct H264ParserStats {
  pub h264_seen_sps: bool,
  pub h264_seen_pps: bool,
  pub h264_seen_idr: bool,
  pub h264_last_nal_type: Option<u8>,
  pub h264_buffered_bytes: usize,
  pub h264_nal_units_parsed: u64,
  pub h264_frames_submitted_to_decoder: u64,
  pub h264_frames_dropped: u64,
}

/// Max bytes retained while scanning for Annex-B start codes between MQTT chunks.
const RAW_ANNEXB_STREAM_CAP: usize = 512 * 1024;

pub struct H264Reassembler {
  raw_buffer: Vec<u8>,
  current_access_unit: Vec<Vec<u8>>,
  current_has_vcl: bool,
  sps: Option<Vec<u8>>,
  pps: Option<Vec<u8>>,
  seen_idr: bool,
  last_nal_type: Option<u8>,
  nal_units_parsed: u64,
  frames_submitted_to_decoder: u64,
  frames_dropped: u64,
  frame_reassembler: FrameReassembler,
  frame_reassembler_le: FrameReassembler,
}

impl H264Reassembler {
  pub fn new() -> Self {
    Self {
      raw_buffer: Vec::with_capacity(4096),
      current_access_unit: Vec::new(),
      current_has_vcl: false,
      sps: None,
      pps: None,
      seen_idr: false,
      last_nal_type: None,
      nal_units_parsed: 0,
      frames_submitted_to_decoder: 0,
      frames_dropped: 0,
      frame_reassembler: FrameReassembler::new(Duration::from_millis(1200)),
      frame_reassembler_le: FrameReassembler::new(Duration::from_millis(1200)),
    }
  }

  pub fn push_raw_annexb_stream(&mut self, data: &[u8]) -> RawAnnexBIngressOutcome {
    if data.is_empty() {
      return RawAnnexBIngressOutcome::InvalidPacket;
    }
    self.raw_buffer.extend_from_slice(data);
    if self.raw_buffer.len() > RAW_ANNEXB_STREAM_CAP {
      self.raw_buffer.clear();
      self.frames_dropped += 1;
      return RawAnnexBIngressOutcome::InvalidPacket;
    }

    let mut completed_frames = Vec::new();

    let Some(first_start) = find_start_code(&self.raw_buffer, 0) else {
      if self.raw_buffer.len() > 4 {
        let keep_from = self.raw_buffer.len().saturating_sub(4);
        self.raw_buffer.drain(0..keep_from);
      }
      return RawAnnexBIngressOutcome::Waiting;
    };

    if first_start > 0 {
      self.raw_buffer.drain(0..first_start);
    }

    while let Some(next_start) = find_start_code(&self.raw_buffer, 4) {
      let nal = self.raw_buffer.drain(0..next_start).collect::<Vec<u8>>();
      match self.push_h264_nal(nal) {
        CustomBlockOutput::Bytes(bytes) => {
          self.frames_submitted_to_decoder += 1;
          completed_frames.push(bytes);
        }
        CustomBlockOutput::InvalidPacket => return RawAnnexBIngressOutcome::InvalidPacket,
        CustomBlockOutput::Waiting => {}
      }
    }

    if completed_frames.is_empty() {
      RawAnnexBIngressOutcome::Waiting
    } else {
      RawAnnexBIngressOutcome::Frames(completed_frames)
    }
  }

  pub fn push_packetized_frame(&mut self, data: &[u8]) -> CustomBlockOutput {
    self.push_packetized_frame_endian(data, true)
  }

  pub fn push_packetized_frame_le(&mut self, data: &[u8]) -> CustomBlockOutput {
    self.push_packetized_frame_endian(data, false)
  }

  fn push_packetized_frame_endian(&mut self, data: &[u8], big_endian: bool) -> CustomBlockOutput {
    if data.len() < 8 {
      return CustomBlockOutput::InvalidPacket;
    }

    let frame_id = read_u16_endian(data, 0, big_endian);
    let fragment_index = read_u16_endian(data, 2, big_endian);
    let frame_total_bytes = read_u32_endian(data, 4, big_endian);
    let payload = &data[8..];

    let reassembler = if big_endian {
      &mut self.frame_reassembler
    } else {
      &mut self.frame_reassembler_le
    };

    match reassembler.push_fragment(frame_id, fragment_index, frame_total_bytes, payload) {
      Some(frame) => {
        self.frames_submitted_to_decoder += 1;
        CustomBlockOutput::Bytes(frame)
      }
      None => CustomBlockOutput::Waiting,
    }
  }

  pub fn stats(&self) -> H264ParserStats {
    H264ParserStats {
      h264_seen_sps: self.sps.is_some(),
      h264_seen_pps: self.pps.is_some(),
      h264_seen_idr: self.seen_idr,
      h264_last_nal_type: self.last_nal_type,
      h264_buffered_bytes: self.raw_buffer.len(),
      h264_nal_units_parsed: self.nal_units_parsed,
      h264_frames_submitted_to_decoder: self.frames_submitted_to_decoder,
      h264_frames_dropped: self.frames_dropped,
    }
  }

  fn push_h264_nal(&mut self, nal: Vec<u8>) -> CustomBlockOutput {
    let Some(nal_type) = h264_nal_type(&nal) else {
      return CustomBlockOutput::InvalidPacket;
    };
    self.last_nal_type = Some(nal_type);
    self.nal_units_parsed += 1;

    match nal_type {
      7 => {
        self.sps = Some(nal.clone());
        self.current_access_unit.push(nal);
        CustomBlockOutput::Waiting
      }
      8 => {
        self.pps = Some(nal.clone());
        self.current_access_unit.push(nal);
        CustomBlockOutput::Waiting
      }
      9 => {
        if self.current_has_vcl {
          let output = self.finish_access_unit();
          self.current_access_unit.push(nal);
          output
        } else {
          self.current_access_unit.push(nal);
          CustomBlockOutput::Waiting
        }
      }
      1 | 5 => {
        if nal_type == 5 {
          self.seen_idr = true;
        }
        if self.current_has_vcl && h264_first_mb_in_slice_is_zero(&nal) {
          let output = self.finish_access_unit();
          self.begin_access_unit_with_cached_parameter_sets();
          self.current_access_unit.push(nal);
          self.current_has_vcl = true;
          return output;
        }

        if self.current_access_unit.is_empty() {
          self.begin_access_unit_with_cached_parameter_sets();
        }
        self.current_access_unit.push(nal);
        self.current_has_vcl = true;
        CustomBlockOutput::Waiting
      }
      _ => {
        self.current_access_unit.push(nal);
        CustomBlockOutput::Waiting
      }
    }
  }

  fn begin_access_unit_with_cached_parameter_sets(&mut self) {
    if let Some(sps) = self.sps.clone() {
      self.current_access_unit.push(sps);
    }
    if let Some(pps) = self.pps.clone() {
      self.current_access_unit.push(pps);
    }
  }

  fn finish_access_unit(&mut self) -> CustomBlockOutput {
    if !self.current_has_vcl || self.current_access_unit.is_empty() {
      self.current_access_unit.clear();
      self.current_has_vcl = false;
      return CustomBlockOutput::Waiting;
    }

    let total_len = self.current_access_unit.iter().map(Vec::len).sum();
    let mut bytes = Vec::with_capacity(total_len);
    for nal in self.current_access_unit.drain(..) {
      bytes.extend_from_slice(&nal);
    }
    self.current_has_vcl = false;
    CustomBlockOutput::Bytes(bytes)
  }
}

fn read_u16_endian(data: &[u8], offset: usize, big_endian: bool) -> u16 {
  let b = [data[offset], data[offset + 1]];
  if big_endian {
    u16::from_be_bytes(b)
  } else {
    u16::from_le_bytes(b)
  }
}

fn read_u32_endian(data: &[u8], offset: usize, big_endian: bool) -> u32 {
  let b = [
    data[offset],
    data[offset + 1],
    data[offset + 2],
    data[offset + 3],
  ];
  if big_endian {
    u32::from_be_bytes(b)
  } else {
    u32::from_le_bytes(b)
  }
}

fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
  let mut index = from;
  while index + 3 <= data.len() {
    if index + 3 <= data.len() && data[index..].starts_with(&[0, 0, 1]) {
      return Some(index);
    }
    if index + 4 <= data.len() && data[index..].starts_with(&[0, 0, 0, 1]) {
      return Some(index);
    }
    index += 1;
  }
  None
}

fn start_code_len(data: &[u8]) -> Option<usize> {
  if data.starts_with(&[0, 0, 0, 1]) {
    Some(4)
  } else if data.starts_with(&[0, 0, 1]) {
    Some(3)
  } else {
    None
  }
}

fn h264_nal_type(nal: &[u8]) -> Option<u8> {
  let offset = start_code_len(nal)?;
  Some(*nal.get(offset)? & 0x1f)
}

fn h264_first_mb_in_slice_is_zero(nal: &[u8]) -> bool {
  let Some(offset) = start_code_len(nal) else {
    return false;
  };
  let rbsp = remove_emulation_prevention_bytes(nal.get(offset + 1..).unwrap_or_default());
  read_unsigned_exp_golomb_is_zero(&rbsp)
}

fn remove_emulation_prevention_bytes(bytes: &[u8]) -> Vec<u8> {
  let mut out = Vec::with_capacity(bytes.len());
  let mut zero_count = 0usize;
  for &byte in bytes {
    if zero_count >= 2 && byte == 0x03 {
      zero_count = 0;
      continue;
    }
    out.push(byte);
    if byte == 0 {
      zero_count += 1;
    } else {
      zero_count = 0;
    }
  }
  out
}

fn read_unsigned_exp_golomb_is_zero(bytes: &[u8]) -> bool {
  for (byte_index, byte) in bytes.iter().enumerate() {
    for bit_index in 0..8 {
      let bit = (byte >> (7 - bit_index)) & 1;
      if bit == 1 {
        return byte_index == 0 && bit_index == 0;
      }
    }
  }
  false
}
