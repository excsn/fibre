//! Each protocol serving fibre_http's client end to end: HTTP/1.1 plain and over TLS, HTTP/2 over TLS with ALPN and HTTP/3.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use bytes::Bytes;
use common::{BIG, Proto, STREAM_CHUNK, STREAM_CHUNKS, cert, pattern, start, start_with};
use fibre_http_server::TlsConfig;
use http::StatusCode;

const LIMIT: Duration = Duration::from_secs(30);

macro_rules! per_protocol {
  ($($name:ident),* $(,)?) => {
    mod h1 {
      $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
      async fn $name() {
        tokio::time::timeout(super::LIMIT, super::$name(super::Proto::H1)).await.expect("finishes in time");
      })*
    }
    mod h1_tls {
      $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
      async fn $name() {
        tokio::time::timeout(super::LIMIT, super::$name(super::Proto::H1Tls)).await.expect("finishes in time");
      })*
    }
    mod h2 {
      $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
      async fn $name() {
        tokio::time::timeout(super::LIMIT, super::$name(super::Proto::H2)).await.expect("finishes in time");
      })*
    }
    #[cfg(feature = "http3")]
    mod h3 {
      $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
      async fn $name() {
        tokio::time::timeout(super::LIMIT, super::$name(super::Proto::H3)).await.expect("finishes in time");
      })*
    }
  };
}

per_protocol!(
  a_get_is_answered_over_the_protocol,
  a_request_body_reaches_the_handler_whole,
  an_echoed_body_comes_back_unchanged,
  a_large_response_body_arrives_whole,
  a_streamed_response_body_arrives_whole,
  a_handler_chosen_503_reaches_the_client,
  a_503_before_reading_the_body_reaches_the_client,
  the_handler_sees_the_peer_sni_and_certificate_names,
  a_covered_host_is_served,
  sequential_requests_reuse_the_connection,
  graceful_shutdown_finishes_the_request_in_flight,
);

async fn a_get_is_answered_over_the_protocol(proto: Proto) {
  let h = start(proto);
  let r = h.client.get(format!("{}/hello", h.base)).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::OK);
  assert_eq!(r.version(), proto.version());
  assert_eq!(r.headers()["content-length"], "5");
  assert_eq!(r.text().await.unwrap(), "hello");
}

async fn a_request_body_reaches_the_handler_whole(proto: Proto) {
  let h = start(proto);
  let body = pattern(1024 * 1024 + 7);
  let sum: u64 = body.iter().map(|b| *b as u64).sum();
  let r = h.client.post(format!("{}/len", h.base)).body(body.clone()).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::OK);
  assert_eq!(r.text().await.unwrap(), format!("{}:{}", body.len(), sum));
}

async fn an_echoed_body_comes_back_unchanged(proto: Proto) {
  let h = start(proto);
  let body = Bytes::from(pattern(300_001));
  let r = h.client.post(format!("{}/echo", h.base)).body(body.clone()).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::OK);
  assert_eq!(r.bytes().await.unwrap(), body);
}

async fn a_large_response_body_arrives_whole(proto: Proto) {
  let h = start(proto);
  let r = h.client.get(format!("{}/big", h.base)).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::OK);
  assert_eq!(r.headers()["content-length"], BIG.to_string().as_str());
  let body = r.bytes().await.unwrap();
  assert_eq!(body.len(), BIG);
  assert!(body[..] == pattern(BIG)[..], "body differs from the pattern");
}

async fn a_streamed_response_body_arrives_whole(proto: Proto) {
  let h = start(proto);
  let r = h.client.get(format!("{}/stream", h.base)).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::OK);
  assert!(r.headers().get("content-length").is_none());
  let body = r.bytes().await.unwrap();
  assert_eq!(body.len(), STREAM_CHUNKS * STREAM_CHUNK);
  assert!(body[..] == pattern(STREAM_CHUNKS * STREAM_CHUNK)[..], "body differs from the pattern");
}

async fn a_handler_chosen_503_reaches_the_client(proto: Proto) {
  let h = start(proto);
  let r = h.client.get(format!("{}/unavailable", h.base)).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
  assert_eq!(r.headers()["retry-after"], "1");
  assert_eq!(r.headers()["content-length"], "0");
  assert_eq!(r.bytes().await.unwrap().len(), 0);
  let next = h.client.get(format!("{}/hello", h.base)).send().await.unwrap();
  assert_eq!(next.text().await.unwrap(), "hello");
}

async fn a_503_before_reading_the_body_reaches_the_client(proto: Proto) {
  let h = start(proto);
  let r = h.client.post(format!("{}/unavailable", h.base)).body(pattern(512 * 1024)).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
  assert_eq!(r.bytes().await.unwrap().len(), 0);
  let next = h.client.get(format!("{}/hello", h.base)).send().await.unwrap();
  assert_eq!(next.text().await.unwrap(), "hello");
}

async fn the_handler_sees_the_peer_sni_and_certificate_names(proto: Proto) {
  let h = start(proto);
  let r = h.client.get(format!("{}/info", h.base)).send().await.unwrap();
  let text = r.text().await.unwrap();
  let expected = match proto {
    Proto::H1 => "127.0.0.1|-||HTTP/1.1|false".to_owned(),
    _ => format!("127.0.0.1|localhost|localhost|{:?}|true", proto.version()),
  };
  assert_eq!(text, expected);
}

async fn a_covered_host_is_served(proto: Proto) {
  let h = start(proto);
  let r = h.client.get(format!("{}/strict", h.base)).send().await.unwrap();
  assert_eq!(r.status(), StatusCode::OK);
  let host = if proto == Proto::H1 { "127.0.0.1" } else { "localhost" };
  assert_eq!(r.text().await.unwrap(), host);
}

async fn sequential_requests_reuse_the_connection(proto: Proto) {
  let h = start(proto);
  let mut ports = HashSet::new();
  for _ in 0..5 {
    let r = h.client.get(format!("{}/gather?1", h.base)).send().await.unwrap();
    ports.insert(r.text().await.unwrap());
  }
  assert_eq!(ports.len(), 1, "every request came from one client port: {ports:?}");
}

async fn graceful_shutdown_finishes_the_request_in_flight(proto: Proto) {
  let h = start(proto);
  let warm = h.client.get(format!("{}/hello", h.base)).send().await.unwrap();
  assert_eq!(warm.text().await.unwrap(), "hello");
  let client = h.client.clone();
  let url = format!("{}/hold", h.base);
  let in_flight = tokio::spawn(async move {
    let r = client.get(url).send().await?;
    let status = r.status();
    Ok::<_, fibre_http::Error>((status, r.text().await?))
  });
  common::held(&h.state, 1).await;
  h.server.shutdown();
  tokio::time::sleep(Duration::from_millis(100)).await;
  h.state.release.notify_waiters();
  let (status, text) = in_flight.await.unwrap().unwrap();
  assert_eq!(status, StatusCode::OK);
  assert_eq!(text, "held");
  tokio::time::timeout(Duration::from_secs(10), h.server.closed()).await.expect("every connection closes after shutdown");
  assert_eq!(h.server.running(), 0);
  let fresh = common::client(proto, &h.cert);
  assert!(fresh.get(format!("{}/hello", h.base)).timeout(Duration::from_secs(3)).send().await.is_err(), "a shut down server takes no new connection");
}

mod multiplexed {
  use super::*;

  async fn concurrent_requests_share_one_connection(proto: Proto) {
    const N: usize = 16;
    let h = start(proto);
    let mut tasks = Vec::new();
    for _ in 0..N {
      let client = h.client.clone();
      let url = format!("{}/gather?{N}", h.base);
      tasks.push(tokio::spawn(async move {
        let r = client.get(url).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.text().await.unwrap()
      }));
    }
    let mut ports = HashSet::new();
    for t in tasks {
      ports.insert(t.await.unwrap());
    }
    assert_eq!(h.state.gathered.load(std::sync::atomic::Ordering::SeqCst), N);
    assert_eq!(ports.len(), 1, "all {N} requests rode one connection: {ports:?}");
  }

  async fn concurrent_bodies_each_reach_their_own_handler(proto: Proto) {
    const N: usize = 8;
    let h = start(proto);
    let mut tasks = Vec::new();
    for i in 0..N {
      let client = h.client.clone();
      let url = format!("{}/len", h.base);
      tasks.push(tokio::spawn(async move {
        let size = 200_000 + i;
        let r = client.post(url).body(vec![i as u8; size]).send().await.unwrap();
        assert_eq!(r.text().await.unwrap(), format!("{size}:{}", size * i));
      }));
    }
    for t in tasks {
      t.await.unwrap();
    }
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn h2_concurrent_requests_share_one_connection() {
    tokio::time::timeout(LIMIT, concurrent_requests_share_one_connection(Proto::H2)).await.unwrap();
  }

  #[cfg(feature = "http3")]
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn h3_concurrent_requests_share_one_connection() {
    tokio::time::timeout(LIMIT, concurrent_requests_share_one_connection(Proto::H3)).await.unwrap();
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn h2_concurrent_bodies_each_reach_their_own_handler() {
    tokio::time::timeout(LIMIT, concurrent_bodies_each_reach_their_own_handler(Proto::H2)).await.unwrap();
  }

  #[cfg(feature = "http3")]
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn h3_concurrent_bodies_each_reach_their_own_handler() {
    tokio::time::timeout(LIMIT, concurrent_bodies_each_reach_their_own_handler(Proto::H3)).await.unwrap();
  }
}

mod tls {
  use super::*;

  /// The first identity is for another name, so only SNI picks the one the client can verify.
  async fn sni_picks_the_certificate(proto: Proto) {
    let other = cert(&["a.test"]);
    let localhost = cert(&["localhost", "*.svc.test"]);
    let identity = localhost.identity.clone();
    let h = start_with(proto, localhost, |b| b.tls(TlsConfig::new(other.identity.clone()).add(identity)));
    let r = h.client.get(format!("{}/info", h.base)).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), format!("127.0.0.1|localhost|localhost,*.svc.test|{:?}|true", proto.version()));
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn h1_sni_picks_the_certificate() {
    tokio::time::timeout(LIMIT, sni_picks_the_certificate(Proto::H1Tls)).await.unwrap();
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn h2_sni_picks_the_certificate() {
    tokio::time::timeout(LIMIT, sni_picks_the_certificate(Proto::H2)).await.unwrap();
  }

  #[cfg(feature = "http3")]
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn h3_sni_picks_the_certificate() {
    tokio::time::timeout(LIMIT, sni_picks_the_certificate(Proto::H3)).await.unwrap();
  }

  /// HTTP/1.1 lets the client name a Host the connection's certificate does not cover.
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn a_host_the_certificate_does_not_cover_is_answered_421() {
    let h = start(Proto::H1Tls);
    let r = h.client.get(format!("{}/strict", h.base)).header("host", "elsewhere.test").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST);
  }
}
