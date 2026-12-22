//! Response decompression, pushed one chunk at a time so blocking and async bodies share it.

use bytes::Bytes;

use crate::Error;

/// The `Accept-Encoding` sent when the caller sets none, or `None` with no decoder compiled in.
pub(crate) fn accept_encoding() -> Option<&'static str> {
  match (cfg!(feature = "gzip"), cfg!(feature = "zstd")) {
    (true, true) => Some("gzip, zstd"),
    (true, false) => Some("gzip"),
    (false, true) => Some("zstd"),
    (false, false) => None,
  }
}

pub(crate) enum Decoder {
  #[cfg(feature = "gzip")]
  Gzip { inner: flate2::write::MultiGzDecoder<Bounded>, fed: bool },
  #[cfg(feature = "zstd")]
  Zstd(Box<Zstd>),
  #[cfg(not(any(feature = "gzip", feature = "zstd")))]
  #[allow(dead_code)]
  Never(std::convert::Infallible),
}

/// Takes decoded bytes until there is no room for them.
#[cfg(feature = "gzip")]
#[derive(Default)]
pub(crate) struct Bounded {
  out: Vec<u8>,
  room: usize,
  full: bool,
}

#[cfg(feature = "gzip")]
impl std::io::Write for Bounded {
  fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
    if data.len() > self.room {
      self.full = true;
      return Err(std::io::ErrorKind::FileTooLarge.into());
    }
    self.room -= data.len();
    self.out.extend_from_slice(data);
    Ok(data.len())
  }

  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

/// What a gzip decoder produced since the last call.
#[cfg(feature = "gzip")]
fn gunzipped(done: std::io::Result<()>, to: &mut Bounded) -> Result<Bytes, Error> {
  match done {
    Err(_) if to.full => Err(Error::TooLarge),
    Err(e) => Err(Error::Decode(format!("gzip: {e}"))),
    Ok(()) => Ok(Bytes::from(std::mem::take(&mut to.out))),
  }
}

#[cfg(feature = "zstd")]
pub(crate) struct Zstd {
  frame: ruzstd::decoding::FrameDecoder,
  input: Vec<u8>,
  /// A frame's header has been read and the frame has not ended.
  started: bool,
  /// The frame's last block has been read, so only its checksum can follow.
  blocks_done: bool,
  scratch: Vec<u8>,
}

/// The largest zstd frame header, which the first decode call must see whole.
#[cfg(feature = "zstd")]
const ZSTD_HEADER_MAX: usize = 18;
#[cfg(feature = "zstd")]
const ZSTD_SCRATCH: usize = 128 * 1024 + 21;

impl Decoder {
  /// The decoder for a `Content-Encoding` value, if one is compiled in.
  pub(crate) fn for_encoding(value: &str) -> Option<Decoder> {
    #[allow(clippy::match_single_binding)]
    match value.trim().to_ascii_lowercase().as_str() {
      #[cfg(feature = "gzip")]
      "gzip" | "x-gzip" => Some(Decoder::Gzip { inner: flate2::write::MultiGzDecoder::new(Bounded::default()), fed: false }),
      #[cfg(feature = "zstd")]
      "zstd" => Some(Decoder::Zstd(Box::new(Zstd {
        frame: ruzstd::decoding::FrameDecoder::new(),
        input: Vec::new(),
        started: false,
        blocks_done: false,
        scratch: vec![0; ZSTD_SCRATCH],
      }))),
      _ => None,
    }
  }

  /// Decodes `chunk` and returns what it produced, possibly nothing yet. Past `room` bytes it stops with `Error::TooLarge`.
  pub(crate) fn push(&mut self, chunk: &[u8], room: usize) -> Result<Bytes, Error> {
    #[cfg(not(any(feature = "gzip", feature = "zstd")))]
    let _ = (chunk, room);
    match self {
      #[cfg(feature = "gzip")]
      Decoder::Gzip { inner, fed } => {
        use std::io::Write;
        *fed = true;
        inner.get_mut().room = room;
        let done = inner.write_all(chunk);
        gunzipped(done, inner.get_mut())
      }
      #[cfg(feature = "zstd")]
      Decoder::Zstd(z) => {
        z.input.extend_from_slice(chunk);
        z.run(false, room)
      }
      #[cfg(not(any(feature = "gzip", feature = "zstd")))]
      Decoder::Never(never) => match *never {},
    }
  }

  /// Ends the stream and returns the rest. Fails on a truncated body.
  pub(crate) fn finish(&mut self, room: usize) -> Result<Bytes, Error> {
    #[cfg(not(any(feature = "gzip", feature = "zstd")))]
    let _ = room;
    match self {
      #[cfg(feature = "gzip")]
      Decoder::Gzip { inner, fed } => {
        if !*fed {
          return Ok(Bytes::new());
        }
        inner.get_mut().room = room;
        let done = inner.try_finish();
        gunzipped(done, inner.get_mut())
      }
      #[cfg(feature = "zstd")]
      Decoder::Zstd(z) => z.run(true, room),
      #[cfg(not(any(feature = "gzip", feature = "zstd")))]
      Decoder::Never(never) => match *never {},
    }
  }
}

/// How much of `input` the decoder may take at once: one block, or a finished frame's checksum. `None` when that has not all arrived. RFC 8878 section 3.1.1.2: a block header holds the last-block flag, two bits of type and the size, where a repeated byte (type 1) takes one byte.
#[cfg(feature = "zstd")]
fn zstd_step(input: &[u8], blocks_done: bool) -> Option<usize> {
  let need = if blocks_done {
    4
  } else {
    let header = u32::from_le_bytes([*input.first()?, *input.get(1)?, *input.get(2)?, 0]);
    3 + if (header >> 1) & 3 == 1 { 1 } else { (header >> 3) as usize }
  };
  (input.len() >= need).then_some(need)
}

#[cfg(feature = "zstd")]
impl Zstd {
  /// Decodes block by block, since one block of a few bytes can be 128 KiB decoded.
  fn run(&mut self, end: bool, room: usize) -> Result<Bytes, Error> {
    use std::io::Read;
    let bad = |e: ruzstd::decoding::errors::FrameDecoderError| Error::Decode(format!("zstd: {e}"));
    let mut out = Vec::new();
    loop {
      if !self.started {
        if self.input.is_empty() || (self.input.len() < ZSTD_HEADER_MAX && !end) {
          break;
        }
        let mut rest = &self.input[..];
        self.frame.init(&mut rest).map_err(bad)?;
        let header = self.input.len() - rest.len();
        self.input.drain(..header);
        self.started = true;
        self.blocks_done = false;
      }
      if !self.frame.is_finished() {
        let Some(step) = zstd_step(&self.input, self.blocks_done) else { break };
        self.blocks_done |= self.input[0] & 1 == 1;
        self.frame.decode_from_to(&self.input[..step], &mut []).map_err(bad)?;
        self.input.drain(..step);
      }
      while self.frame.can_collect() > 0 {
        let written = self.frame.read(&mut self.scratch).map_err(|e| Error::Decode(format!("zstd: {e}")))?;
        if written > room - out.len() {
          return Err(Error::TooLarge);
        }
        out.extend_from_slice(&self.scratch[..written]);
      }
      if self.frame.is_finished() {
        self.started = false;
      }
    }
    if end && (self.started || !self.input.is_empty()) {
      return Err(Error::Decode("zstd: truncated body".into()));
    }
    Ok(Bytes::from(out))
  }
}
