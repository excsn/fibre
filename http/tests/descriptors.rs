//! Running out of file descriptors. In a file of its own, since the limit belongs to the whole process.
#![cfg(feature = "http1")]

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Duration;

use fibre_http::{Error, Pool, SyncClient};

fn server() -> std::net::SocketAddr {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let addr = listener.local_addr().unwrap();
  std::thread::spawn(move || {
    loop {
      let Ok((mut socket, _)) = listener.accept() else {
        std::thread::sleep(Duration::from_millis(5));
        continue;
      };
      std::thread::spawn(move || {
        let mut line = String::new();
        {
          let mut reader = BufReader::new(&socket);
          while reader.read_line(&mut line).unwrap_or(0) > 2 {
            line.clear();
          }
        }
        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 5\r\n\r\nhello");
      });
    }
  });
  addr
}

#[test]
fn running_out_of_descriptors_is_an_error_and_the_host_recovers() {
  let url = format!("http://{}/", server());
  let pool = Pool::builder().max_per_host(2).build();
  let client = SyncClient::builder().no_proxy().pool(&pool).timeout(Duration::from_millis(500)).build_sync().unwrap();
  let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
  let asynchronous = client.clone().to_async();
  let limit = libc::rlimit { rlim_cur: 128, rlim_max: 128 };
  // SAFETY: `limit` is a valid rlimit.
  assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
  let mut held: Vec<File> = std::iter::from_fn(|| File::open("/dev/null").ok()).collect();
  for free in 0..4 {
    for _ in 0..3 {
      let r = client.get(&url).send().and_then(|r| r.text());
      assert!(matches!(&r, Ok(_) | Err(Error::Io(_) | Error::Timeout | Error::Closed)), "{free} free: {r:?}");
      let r = rt.block_on(async { asynchronous.get(&url).send().await?.text().await });
      assert!(matches!(&r, Ok(_) | Err(Error::Io(_) | Error::Timeout | Error::Closed)), "{free} free: {r:?}");
    }
    held.pop();
  }
  drop(held);
  std::thread::sleep(Duration::from_millis(50));
  assert_eq!(client.get(&url).send().and_then(|r| r.text()).as_deref(), Ok("hello"));
  assert_eq!(rt.block_on(async { asynchronous.get(&url).send().await?.text().await }).as_deref(), Ok("hello"));
}
