//! The server against curl over HTTP/1.1 and HTTP/2. Each test skips with a `SKIPPED` line on stderr when curl is not installed or lacks HTTP/2.

mod common;

use std::io::Write;
use std::process::Command;

use common::{Proto, start};

fn skip(test: &str, why: &str) {
  let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
}

/// curl's version output. `None` when it cannot be run.
fn curl_features() -> Option<String> {
  let out = Command::new("curl").arg("-V").output().ok()?;
  out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Runs curl with `args` and returns its stdout.
async fn curl(args: Vec<String>) -> String {
  tokio::task::spawn_blocking(move || {
    let out = Command::new("curl").args(&args).output().expect("curl runs");
    assert!(out.status.success(), "curl {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
  })
  .await
  .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn curl_gets_and_posts_over_http1() {
  if curl_features().is_none() {
    return skip("curl_gets_and_posts_over_http1", "curl is not installed");
  }
  let h = start(Proto::H1);
  let got = curl(vec!["-s".into(), "--http1.1".into(), "-w".into(), "|%{http_version}|%{response_code}".into(), format!("{}/hello", h.base)]).await;
  assert_eq!(got, "hello|1.1|200");
  let posted = curl(vec!["-s".into(), "--data-binary".into(), "abcdef".into(), format!("{}/echo", h.base)]).await;
  assert_eq!(posted, "abcdef");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn curl_gets_and_posts_over_http2_with_alpn() {
  match curl_features() {
    None => return skip("curl_gets_and_posts_over_http2_with_alpn", "curl is not installed"),
    Some(v) if !v.contains("HTTP2") => return skip("curl_gets_and_posts_over_http2_with_alpn", "curl has no HTTP/2"),
    Some(_) => {}
  }
  let h = start(Proto::H2);
  let got = curl(vec!["-sk".into(), "--http2".into(), "-w".into(), "|%{http_version}|%{response_code}".into(), format!("{}/hello", h.base)]).await;
  assert_eq!(got, "hello|2|200");
  let posted = curl(vec!["-sk".into(), "--http2".into(), "--data-binary".into(), "abcdef".into(), format!("{}/echo", h.base)]).await;
  assert_eq!(posted, "abcdef");
  let unavailable = curl(vec!["-sk".into(), "--http2".into(), "-o".into(), "/dev/null".into(), "-w".into(), "%{response_code}".into(), format!("{}/unavailable", h.base)]).await;
  assert_eq!(unavailable, "503");
}

/// Eight transfers on one HTTP/2 connection, each posting and getting back a body larger than the initial flow-control windows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn curl_multiplexes_echoed_bodies_over_http2() {
  match curl_features() {
    None => return skip("curl_multiplexes_echoed_bodies_over_http2", "curl is not installed"),
    Some(v) if !v.contains("HTTP2") => return skip("curl_multiplexes_echoed_bodies_over_http2", "curl has no HTTP/2"),
    Some(_) => {}
  }
  let h = start(Proto::H2);
  let dir = std::env::temp_dir().join(format!("fibre_http_server_curl_{}", std::process::id()));
  std::fs::create_dir_all(&dir).unwrap();
  let file = dir.join("body");
  std::fs::write(&file, vec![b'x'; 100_000]).unwrap();
  let mut args: Vec<String> = vec!["-sk".into(), "--http2".into(), "--parallel".into(), "--parallel-immediate".into(), "--max-time".into(), "20".into(), "--data-binary".into(), format!("@{}", file.display())];
  for _ in 0..8 {
    args.extend(["-o".into(), "/dev/null".into(), "-w".into(), "%{http_version} %{size_download}\\n".into(), format!("{}/echo", h.base)]);
  }
  let out = curl(args).await;
  let _ = std::fs::remove_dir_all(&dir);
  let lines: Vec<&str> = out.lines().collect();
  assert_eq!(lines.len(), 8, "{out}");
  for line in lines {
    assert_eq!(line, "2 100000");
  }
}
