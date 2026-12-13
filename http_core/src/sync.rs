//! Threads, locks and atomics for the wait, the wake-up and the transports. Under `RUSTFLAGS="--cfg shuttle"` they are shuttle's modelled types, so shuttle models in the crates above can explore their interleavings. This module and the model transport are the only `cfg(shuttle)` sites.

#[cfg(not(shuttle))]
mod real {
  pub use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
  pub use std::thread;
  pub use std::thread::Thread;

  pub use parking_lot::Mutex;
}

#[cfg(shuttle)]
mod shuttled {
  pub use shuttle::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
  pub use shuttle::thread;
  pub use shuttle::thread::Thread;

  /// shuttle's `Mutex` with parking_lot's API: `lock` returns the guard, `try_lock` an `Option`.
  #[derive(Debug, Default)]
  pub struct Mutex<T>(shuttle::sync::Mutex<T>);

  impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
      Self(shuttle::sync::Mutex::new(value))
    }

    pub fn lock(&self) -> shuttle::sync::MutexGuard<'_, T> {
      self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[allow(dead_code)]
    pub fn try_lock(&self) -> Option<shuttle::sync::MutexGuard<'_, T>> {
      self.0.try_lock().ok()
    }
  }
}

#[cfg(not(shuttle))]
pub use real::*;
#[cfg(shuttle)]
pub use shuttled::*;
