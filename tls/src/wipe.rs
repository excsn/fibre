use zeroize::Zeroize;

/// Stack bytes overwritten after an operation that handles secrets.
/// The deepest operation, ML-KEM-768 decapsulation, was measured at 302 KB of stack unoptimized and 25 KB optimized (aarch64, rustc 1.98.1, libcrux-ml-kem 0.0.12).
#[cfg(not(debug_assertions))]
const REGION: usize = 64 << 10;
#[cfg(debug_assertions)]
const REGION: usize = 384 << 10;

/// Runs `op`, then overwrites the stack region `op` ran in.
/// libcrux does not wipe its stack frames, which hold the key generation seed, the decapsulation key, the encapsulation randomness and the ML-KEM shared secret.
pub(crate) fn scrubbed<T>(op: impl FnOnce() -> T) -> T {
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

#[cfg(test)]
pub(crate) mod probe {
  use core::hint::black_box;
  use core::ptr::{read_volatile, write_volatile};

  /// Just over the stack the deepest ML-KEM-768 operation was measured to use: 302 KB unoptimized, 26 KB at opt-level 1 and 25 KB in release (aarch64, rustc 1.98.1, libcrux-ml-kem 0.0.12).
  pub const DEEPEST: usize = if cfg!(debug_assertions) { 320 << 10 } else { 32 << 10 };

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
