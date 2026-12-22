//! `max_response_size` limits what a small compressed body can make the client allocate.
#![cfg(all(feature = "http1", feature = "gzip", feature = "zstd"))]

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use fibre_http::{Error, SyncClient};
use support::*;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    PEAK.fetch_max(LIVE.fetch_add(layout.size(), SeqCst) + layout.size(), SeqCst);
    unsafe { System.alloc(layout) }
  }
  unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
    LIVE.fetch_sub(layout.size(), SeqCst);
    unsafe { System.dealloc(at, layout) }
  }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const LIMIT: usize = 1 << 20;

/// 100 MiB of zeroes.
fn gzip_bomb() -> Vec<u8> {
  let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
  for _ in 0..100 {
    encoder.write_all(&vec![0; 1 << 20]).unwrap();
  }
  encoder.finish().unwrap()
}

/// 200 MiB of zeroes: one frame of 1,600 blocks that each repeat a byte 128 KiB times.
fn zstd_bomb() -> Vec<u8> {
  let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x38];
  for i in 0..1600u32 {
    let header = (131072u32 << 3) | (1 << 1) | u32::from(i == 1599);
    frame.extend_from_slice(&header.to_le_bytes()[..3]);
    frame.push(0);
  }
  frame
}

#[test]
fn a_compressed_body_past_the_limit_fails_before_it_is_decoded() {
  for (encoding, bomb) in [("gzip", gzip_bomb()), ("zstd", zstd_bomb())] {
    let addr = h1(move |_, _| response(200, &format!("content-encoding: {encoding}\r\n"), &bomb));
    let client = SyncClient::builder().no_proxy().max_response_size(LIMIT).build_sync().unwrap();
    for mode in MODES {
      let before = LIVE.load(SeqCst);
      PEAK.store(before, SeqCst);
      let r = send(mode, &client, &get(format!("http://{addr}/")));
      assert!(matches!(r, Err(Error::TooLarge)), "{encoding} {mode:?}: {r:?}");
      let used = PEAK.load(SeqCst) - before;
      assert!(used < 8 * LIMIT, "{encoding} {mode:?}: {} MiB", used >> 20);
    }
  }
}
