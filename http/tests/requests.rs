//! What goes out for a request, where a redirect leads and what comes back at the edges.
#![cfg(all(feature = "http1", feature = "http2", feature = "rustls"))]

mod support;

use std::io::{BufReader, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use bytes::Bytes;
use fibre_http::{AsyncClient, ClientBuilder, Error, Proxy, SyncClient};
use support::*;

fn client() -> ClientBuilder {
  SyncClient::builder().no_proxy().timeout(MS(3000))
}

/// Answers with the method and how much body arrived.
fn h1_count() -> std::net::SocketAddr {
  h1(|head, body| ok(format!("{} {}", head.split(' ').next().unwrap(), body.len())))
}

fn h2_count() -> std::net::SocketAddr {
  h2c(|request, mut respond| async move {
    let method = request.method().clone();
    let body = read_h2(request.into_body()).await;
    answer_h2(&mut respond, format!("{method} {}", body.len()));
  })
}

#[test]
fn a_streamed_body_with_no_length_arrives_whatever_the_method() {
  let (one, two) = (h1_count(), h2_count());
  for mode in MODES {
    for (addr, builder) in [(one, client()), (two, client().http2_prior_knowledge())] {
      let c = builder.build_sync().unwrap();
      for method in ["POST", "REPORT", "QUERY"] {
        for length in [None, Some(5)] {
          let request = Request { method, ..post(format!("http://{addr}/"), Body::Pieces { total: 5, length }) };
          assert_eq!(send(mode, &c, &request).unwrap().text(), format!("{method} 5"), "{mode:?} {length:?}");
        }
      }
    }
  }
}

#[test]
fn extension_methods_work_over_http1() {
  let addr = h1_count();
  let c = client().build_sync().unwrap();
  for mode in MODES {
    for method in ["PROPFIND", "MKCOL", "QUERY", "X-OWN"] {
      for (body, n) in [(Body::None, 0), (Body::Bytes("hello".into()), 5)] {
        let request = Request { method, ..post(format!("http://{addr}/"), body) };
        assert_eq!(send(mode, &c, &request).unwrap().text(), format!("{method} {n}"), "{mode:?}");
      }
    }
  }
}

#[test]
fn a_method_that_carries_a_body_says_its_length_when_the_body_is_empty() {
  let addr = h1(|head, _| ok(format!("{:?} {:?}", header(head, "content-length"), header(head, "transfer-encoding"))));
  let c = client().build_sync().unwrap();
  for mode in MODES {
    for (method, sent) in [("POST", "Some(\"0\") None"), ("PUT", "Some(\"0\") None"), ("PATCH", "Some(\"0\") None"), ("QUERY", "Some(\"0\") None"), ("PROPFIND", "None None")] {
      let request = Request { method, ..post(format!("http://{addr}/"), Body::None) };
      assert_eq!(send(mode, &c, &request).unwrap().text(), sent, "{mode:?} {method}");
    }
  }
}

#[test]
fn a_redirect_target_may_hold_a_url_or_a_fragment() {
  for (location, reached) in [("/login?next=http://x.test/", "/login?next=http://x.test/"), ("/a#b?c", "/a"), ("next#x", "/next"), ("?q#x", "/start?q")] {
    let addr = h1(move |head, _| match head.split(' ').nth(1).unwrap() {
      "/start" => redirect(location),
      path => ok(path),
    });
    for mode in MODES {
      let r = send(mode, &client().build_sync().unwrap(), &get(format!("http://{addr}/start")));
      assert_eq!(r.unwrap().text(), reached, "{mode:?} {location}");
    }
  }
}

#[test]
fn a_redirect_out_of_http_is_the_response() {
  let addr = h1(|_, _| redirect("mailto:me@x.test"));
  for mode in MODES {
    let r = send(mode, &client().build_sync().unwrap(), &get(format!("http://{addr}/")));
    assert_eq!(r.unwrap().status, 302, "{mode:?}");
  }
}

#[test]
fn a_redirect_whose_body_stalls_is_followed() {
  for mode in MODES {
    let addr = serve(|_, socket| {
      let mut reader = BufReader::new(socket);
      while let Some(head) = head(&mut reader) {
        if head.starts_with("GET /next") {
          reader.get_mut().write_all(&ok("next")).unwrap();
          continue;
        }
        reader.get_mut().write_all(b"HTTP/1.1 302 Found\r\nlocation: /next\r\ncontent-length: 100\r\n\r\npart").unwrap();
        std::thread::sleep(MS(4000));
        return;
      }
    });
    let started = Instant::now();
    let r = send(mode, &client().build_sync().unwrap(), &get(format!("http://{addr}/")));
    assert_eq!(r.unwrap().text(), "next", "{mode:?}");
    assert!(started.elapsed() < MS(1000), "{mode:?}: {:?}", started.elapsed());
  }
}

#[test]
fn a_redirect_to_another_origin_sends_its_own_host() {
  for mode in MODES {
    let second = h1(|head, _| ok(header(head, "host").unwrap()));
    let first = h1(move |head, _| {
      let host = header(head, "host").unwrap();
      match head.split(' ').nth(1).unwrap() {
        "/" => redirect("/same"),
        "/same" if host == "own.test" => redirect(&format!("http://{second}/")),
        _ => ok(host),
      }
    });
    let r = send(mode, &client().build_sync().unwrap(), &get(format!("http://{first}/")).header("host", "own.test"));
    assert_eq!(r.unwrap().text(), second.to_string(), "{mode:?}");
  }
}

#[cfg(feature = "gzip")]
#[test]
fn a_range_request_asks_for_no_encoding() {
  let addr = h1(|head, _| ok(header(head, "accept-encoding").unwrap_or("none")));
  let c = client().build_sync().unwrap();
  for mode in MODES {
    assert_eq!(send(mode, &c, &get(format!("http://{addr}/")).header("range", "bytes=0-9")).unwrap().text(), "none", "{mode:?}");
    assert_ne!(send(mode, &c, &get(format!("http://{addr}/"))).unwrap().text(), "none", "{mode:?}");
  }
}

#[cfg(feature = "gzip")]
#[test]
fn every_member_of_a_gzip_body_is_decoded() {
  let member = |s: &str| {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(s.as_bytes()).unwrap();
    encoder.finish().unwrap()
  };
  let whole = [member("first "), member("second")].concat();
  let cut = whole[..whole.len() - 4].to_vec();
  let addr = h1(move |head, _| response(200, "content-encoding: gzip\r\n", if head.starts_with("GET /cut") { &cut } else { &whole }));
  let c = client().build_sync().unwrap();
  for mode in MODES {
    assert_eq!(send(mode, &c, &get(format!("http://{addr}/"))).unwrap().text(), "first second", "{mode:?}");
    let r = send(mode, &c, &get(format!("http://{addr}/cut")));
    assert!(matches!(r, Err(Error::Decode(_))), "{mode:?}: {r:?}");
  }
}

#[test]
fn the_longest_timeouts_are_no_timeouts() {
  let (one, two) = (h1_count(), h2_count());
  let forever = |b: ClientBuilder| b.timeout(Duration::MAX).connect_timeout(Duration::MAX).http2_keep_alive_interval(Duration::MAX).http2_keep_alive_timeout(Duration::MAX);
  let pool = || fibre_http::Pool::builder().idle_timeout(Duration::MAX).build();
  for mode in MODES {
    for (addr, b) in [(one, client()), (two, client().http2_prior_knowledge())] {
      let c = forever(b).pool(&pool()).build_sync().unwrap();
      for _ in 0..2 {
        assert_eq!(send(mode, &c, &get(format!("http://{addr}/"))).unwrap().text(), "GET 0", "{mode:?}");
      }
    }
  }
}

#[test]
fn proxy_credentials_with_a_stray_percent_parse() {
  for url in ["http://a%aé:b@proxy.test", "http://a%:b%2@proxy.test", "http://%é@proxy.test"] {
    Proxy::parse(url).unwrap();
  }
}

#[test]
fn a_request_refused_every_time_fails_with_refused() {
  let asked = Arc::new(AtomicUsize::new(0));
  let count = asked.clone();
  let addr = h2c(move |_, mut respond| {
    count.fetch_add(1, SeqCst);
    async move { respond.send_reset(h2::Reason::REFUSED_STREAM) }
  });
  let c = client().http2_prior_knowledge().build_sync().unwrap();
  for mode in MODES {
    asked.store(0, SeqCst);
    let r = send(mode, &c, &get(format!("http://{addr}/")));
    assert!(matches!(r, Err(Error::Refused)), "{mode:?}: {r:?}");
    assert_eq!(asked.load(SeqCst), 3, "{mode:?}");
  }
}

struct Gone(Arc<AtomicBool>);

impl Drop for Gone {
  fn drop(&mut self) {
    self.0.store(true, SeqCst);
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_response_ends_the_upload_of_its_extended_connect() {
  let addr = h2c(|request, mut respond| async move {
    let send = respond.send_response(http::Response::new(()), false).unwrap();
    read_h2(request.into_body()).await;
    drop(send);
  });
  let c = AsyncClient::builder().no_proxy().http2_prior_knowledge().build_async().unwrap();
  // One stream that keeps giving and one that waits for ever.
  for busy in [true, false] {
    let gone = Arc::new(AtomicBool::new(false));
    let stream = futures_util::stream::unfold((Gone(gone.clone()), 0), move |(gone, n)| async move {
      if n > 0 {
        tokio::time::sleep(if busy { MS(10) } else { MS(60_000) }).await;
      }
      Some((Ok(Bytes::from_static(b"x")), (gone, n + 1)))
    });
    let response = c.get(format!("http://{addr}/")).protocol("websocket").body_stream(stream, None).send().await.unwrap();
    assert_eq!(response.status(), 200);
    tokio::time::sleep(MS(100)).await;
    assert!(!gone.load(SeqCst), "busy {busy}: ended while the response was held");
    drop(response);
    tokio::time::sleep(MS(300)).await;
    assert!(gone.load(SeqCst), "busy {busy}: still held after the response went");
  }
}
