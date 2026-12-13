//! Overwriting the stack an operation used, for libraries that leave secrets in dead stack frames. libcrux leaves its keys, seeds and shared secrets there.

use zeroize::Zeroize;

/// Stack bytes overwritten after an operation that handles secrets.
/// The deepest operations, measured on aarch64 with rustc 1.98.1: ML-DSA-65 signing (libcrux-ml-dsa 0.0.13) 333 KiB unoptimized, 119 KiB at opt-level 1 and 121 KiB in release; ML-KEM-768 decapsulation (libcrux-ml-kem 0.0.12) 302 KB unoptimized and 25 KB in release.
#[cfg(not(debug_assertions))]
pub const REGION: usize = 192 << 10;
#[cfg(debug_assertions)]
pub const REGION: usize = 384 << 10;

/// Runs `op`, then overwrites the `REGION` bytes of stack below the caller that `op` ran in.
pub fn scrubbed<T>(op: impl FnOnce() -> T) -> T {
  let out = run(op);
  scrub();
  out
}

/// `run` and `scrub` are never inlined so that both frames start at the same address.
#[inline(never)]
fn run<T>(op: impl FnOnce() -> T) -> T {
  op()
}

#[inline(never)]
fn scrub() {
  let mut region = [0u64; REGION / 8];
  region.zeroize();
}

/// Reading dead stack, for tests that check a secret is gone. Feature `probe`; never for production.
#[cfg(any(test, feature = "probe"))]
pub mod probe {
  use core::hint::black_box;
  use core::ptr::{read_volatile, write_volatile};

  /// Just over the stack the deepest operation in `REGION`'s list was measured to use at the opt-level these tests build at.
  pub const DEEPEST: usize = if cfg!(debug_assertions) { 352 << 10 } else { 160 << 10 };

  #[inline(never)]
  pub fn fill(word: u64) {
    let mut frame = [0u64; DEEPEST / 8];
    for slot in frame.iter_mut() {
      unsafe { write_volatile(slot, word) };
    }
    black_box(&frame);
  }

  #[inline(never)]
  fn stack_pointer() -> usize {
    let here = 0u8;
    black_box(&raw const here) as usize
  }

  /// Copies of `needle` in the dead stack below the caller. Reads below the stack pointer, which Rust does not define.
  #[inline(never)]
  pub fn left_behind(needle: &[u8]) -> usize {
    let top = stack_pointer() - 512;
    let mut at = top - DEEPEST - 4096;
    let mut copies = 0;
    while at + needle.len() <= top {
      if (0..needle.len()).all(|i| unsafe { read_volatile((at + i) as *const u8) } == needle[i]) {
        copies += 1;
      }
      at += 1;
    }
    copies
  }
}

#[cfg(test)]
mod tests {
  use super::probe::*;
  use super::*;

  #[test]
  fn scrubbed_overwrites_the_stack_its_operation_used() {
    let first = 0x5a5a_0001_a5a5_0001u64.to_ne_bytes();
    fill(u64::from_ne_bytes(first));
    assert!(left_behind(&first) > DEEPEST / 16, "the probe cannot see the stack of a call that returned");

    let second = 0x5a5a_0002_a5a5_0002u64.to_ne_bytes();
    scrubbed(|| fill(u64::from_ne_bytes(second)));
    assert_eq!(left_behind(&second), 0);
  }
}
