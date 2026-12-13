//! HTTP/3 framing (RFC 9114) and QPACK with the static table only (RFC 9204).

pub mod qpack;
mod tables;

pub const FRAME_DATA: u64 = 0x00;
pub const FRAME_HEADERS: u64 = 0x01;
pub const FRAME_SETTINGS: u64 = 0x04;
pub const FRAME_GOAWAY: u64 = 0x07;
pub const STREAM_CONTROL: u64 = 0x00;
/// RFC 9114 section 8.1.
pub const H3_NO_ERROR: u32 = 0x100;
pub const H3_GENERAL_PROTOCOL_ERROR: u32 = 0x101;
pub const H3_FRAME_UNEXPECTED: u32 = 0x105;
pub const H3_REQUEST_REJECTED: u32 = 0x10b;
pub const H3_REQUEST_CANCELLED: u32 = 0x10c;
pub const H3_REQUEST_INCOMPLETE: u32 = 0x10d;
pub const H3_MESSAGE_ERROR: u32 = 0x10e;
/// Frame types RFC 9114 section 7.2.8 reserves from HTTP/2, plus the control-stream frames. None may appear on a request stream.
pub const NOT_ON_A_REQUEST: [u64; 8] = [0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09];

/// Reads a QUIC variable-length integer (RFC 9000 section 16) and advances `b` past it. `None` when `b` holds only part of one.
pub fn get_varint(b: &mut &[u8]) -> Option<u64> {
  let first = *b.first()?;
  let len = 1usize << (first >> 6);
  if b.len() < len {
    return None;
  }
  let mut v = (first & 0x3f) as u64;
  for &byte in &b[1..len] {
    v = (v << 8) | byte as u64;
  }
  *b = &b[len..];
  Some(v)
}

/// Appends `v` as a QUIC variable-length integer in its shortest form. `v` is below 2^62.
pub fn put_varint(out: &mut Vec<u8>, v: u64) {
  if v < 1 << 6 {
    out.push(v as u8);
  } else if v < 1 << 14 {
    out.extend_from_slice(&((v as u16) | 0x4000).to_be_bytes());
  } else if v < 1 << 30 {
    out.extend_from_slice(&((v as u32) | 0x8000_0000).to_be_bytes());
  } else {
    out.extend_from_slice(&(v | 0xc000_0000_0000_0000).to_be_bytes());
  }
}

/// Appends a frame header: its type and payload length.
pub fn put_frame_header(out: &mut Vec<u8>, kind: u64, len: usize) {
  put_varint(out, kind);
  put_varint(out, len as u64);
}

/// A whole frame: its type and payload.
pub fn frame(kind: u64, payload: &[u8]) -> Vec<u8> {
  let mut out = Vec::with_capacity(payload.len() + 16);
  put_frame_header(&mut out, kind, payload.len());
  out.extend_from_slice(payload);
  out
}

/// SETTINGS_ENABLE_CONNECT_PROTOCOL (RFC 9220): 1 lets the peer send an extended CONNECT.
pub const SETTINGS_ENABLE_CONNECT_PROTOCOL: u64 = 0x08;

/// The control stream's opening bytes: its stream type and an empty SETTINGS frame, which leaves every setting at its default, the QPACK dynamic table capacity of 0 included.
pub fn control_stream_preface() -> Vec<u8> {
  control_stream_preface_with(&[])
}

/// The control stream's opening bytes with a SETTINGS frame carrying `settings` as identifier and value pairs. Those left out keep their defaults.
pub fn control_stream_preface_with(settings: &[(u64, u64)]) -> Vec<u8> {
  let mut payload = Vec::new();
  for (id, value) in settings {
    put_varint(&mut payload, *id);
    put_varint(&mut payload, *value);
  }
  let mut out = Vec::with_capacity(3 + payload.len());
  put_varint(&mut out, STREAM_CONTROL);
  put_frame_header(&mut out, FRAME_SETTINGS, payload.len());
  out.extend_from_slice(&payload);
  out
}

/// The frame header at the start of `b`: its type, payload length and the header's own length. `None` until the whole header is there.
pub fn frame_header(b: &[u8]) -> Option<(u64, u64, usize)> {
  let mut rest = b;
  let kind = get_varint(&mut rest)?;
  let len = get_varint(&mut rest)?;
  Some((kind, len, b.len() - rest.len()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn varints_round_trip_at_every_length() {
    for v in [0u64, 63, 64, 16383, 16384, (1 << 30) - 1, 1 << 30, (1 << 62) - 1] {
      let mut out = Vec::new();
      put_varint(&mut out, v);
      assert_eq!(get_varint(&mut &out[..]), Some(v));
    }
  }

  #[test]
  fn a_frame_header_is_read_only_once_whole() {
    let f = frame(FRAME_HEADERS, &[7u8; 300]);
    assert_eq!(frame_header(&f[..2]), None);
    assert_eq!(frame_header(&f), Some((FRAME_HEADERS, 300, 3)));
  }
}
