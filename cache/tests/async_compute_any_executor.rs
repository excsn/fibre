use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;

use fibre_cache::error::ComputeResult;
use fibre_cache::{Cache, CacheBuilder};

fn cache_with(key: &str, value: i32) -> Cache<String, i32> {
  let cache = CacheBuilder::<String, i32>::new().build().unwrap();
  cache.insert(key.to_string(), value, 1);
  cache
}

#[test]
fn an_async_compute_waits_for_a_held_value_on_a_non_tokio_executor() {
  let cache = cache_with("key1", 50);
  let held = cache.fetch(&"key1".to_string()).unwrap();

  let handle = cache.to_async();
  let (done_tx, done_rx) = channel();
  std::thread::spawn(move || {
    let computed = futures_executor::block_on(handle.compute(&"key1".to_string(), |v| *v += 1));
    done_tx.send(computed).unwrap();
  });

  std::thread::sleep(Duration::from_millis(20));
  drop(held);
  assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
  assert_eq!(*cache.fetch(&"key1".to_string()).unwrap(), 51);
}

#[test]
fn an_async_compute_val_waits_for_a_held_value_on_a_non_tokio_executor() {
  let cache = cache_with("key1", 50);
  let held = Arc::clone(&cache.fetch(&"key1".to_string()).unwrap());

  let handle = cache.to_async();
  let (done_tx, done_rx) = channel();
  std::thread::spawn(move || {
    let computed = futures_executor::block_on(handle.compute_val(&"key1".to_string(), |v| {
      *v += 1;
      *v
    }));
    done_tx.send(computed).unwrap();
  });

  std::thread::sleep(Duration::from_millis(20));
  drop(held);
  assert!(matches!(
    done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
    ComputeResult::Ok(51)
  ));
}
