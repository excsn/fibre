//! Request bodies and answers that arrive before the body is done, plus bodies that must not hold up other requests.
#![cfg(all(feature = "http1", feature = "http2", feature = "rustls"))]

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use bytes::Bytes;
use fibre_http::{ClientBuilder, Error, Pool, SyncClient};
use support::*;

const BIG: usize = 8 << 20;

fn client() -> ClientBuilder {
  SyncClient::builder().no_proxy().timeout(MS(3000))
}

fn bodies() -> [Body; 3] {
  [Body::Bytes(vec![7; BIG].into()), Body::Pieces { total: BIG, length: Some(BIG as u64) }, Body::Pieces { total: BIG, length: None }]
}

fn shape(body: &Body) -> &'static str {
  match body {
    Body::None => "none",
    Body::Bytes(_) => "bytes",
    Body::Pieces { length: Some(_), .. } => "sized pieces",
    Body::Pieces { length: None, .. } => "chunked pieces",
  }
}

/// Reads one request head, sends `answer` and hands the socket to `then`. Later connections get `next`.
fn answers_early(answer: &'static [u8], then: impl Fn(BufReader<TcpStream>) + Send + Sync + 'static) -> std::net::SocketAddr {
  serve(move |n, socket| {
    let mut reader = BufReader::new(socket);
    if n > 0 {
      while head(&mut reader).is_some() {
        reader.get_mut().write_all(&ok("next")).unwrap();
      }
      return;
    }
    head(&mut reader);
    reader.get_mut().write_all(answer).unwrap();
    then(reader);
  })
}

const TOO_LARGE: &[u8] = b"HTTP/1.1 413 Too Large\r\ncontent-length: 3\r\n\r\nbig";

fn gets_the_early_answer(then: impl Fn(BufReader<TcpStream>) + Clone + Send + Sync + 'static) {
  for mode in MODES {
    for body in bodies() {
      let addr = answers_early(TOO_LARGE, then.clone());
      let c = client().build_sync().unwrap();
      let r = send(mode, &c, &post(format!("http://{addr}/"), body.clone()));
      let what = format!("{mode:?} {}", shape(&body));
      let answer = r.unwrap_or_else(|e| panic!("{what}: {e:?}"));
      assert_eq!((answer.status, answer.text()), (413, "big"), "{what}");
      assert_eq!(send(mode, &c, &get(format!("http://{addr}/"))).unwrap().text(), "next", "{what}");
    }
  }
}

#[test]
fn an_answer_before_the_body_from_a_server_that_reads_on() {
  gets_the_early_answer(|mut reader| {
    std::thread::sleep(MS(100));
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
  });
}

#[test]
fn an_answer_before_the_body_from_a_server_that_stops_reading() {
  gets_the_early_answer(|_reader| std::thread::sleep(MS(4000)));
}

#[test]
fn an_answer_before_the_body_from_a_server_that_closes() {
  gets_the_early_answer(drop);
}

#[test]
fn a_server_can_answer_while_it_reads_the_body() {
  for mode in MODES {
    for body in &bodies()[1..] {
      let addr = serve(|_, socket| {
        let mut reader = BufReader::new(socket);
        while let Some(head) = head(&mut reader) {
          reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nfirst\r\n").unwrap();
          let read = support::body(&head, &mut reader).unwrap().len().to_string();
          reader.get_mut().write_all(format!("{:x}\r\n{read}\r\n0\r\n\r\n", read.len()).as_bytes()).unwrap();
        }
      });
      let pool = Pool::default();
      let c = client().pool(&pool).build_sync().unwrap();
      for _ in 0..2 {
        assert_eq!(send(mode, &c, &post(format!("http://{addr}/"), body.clone())).unwrap().text(), format!("first{BIG}"), "{mode:?} {}", shape(body));
      }
      assert_eq!(pool.connections_opened(), 1, "{mode:?} {}", shape(body));
    }
  }
}

#[test]
fn a_reader_shorter_than_its_length_fails() {
  for mode in MODES {
    let one = h1(|_, body| ok(body));
    let two = h2c(|request, mut respond| async move {
      let body = read_h2(request.into_body()).await;
      answer_h2(&mut respond, body);
    });
    for (addr, builder) in [(one, client()), (two, client().http2_prior_knowledge())] {
      let c = builder.build_sync().unwrap();
      for total in [0, 5, 11] {
        let r = send(mode, &c, &post(format!("http://{addr}/"), Body::Pieces { total, length: Some(10) }));
        assert!(matches!(r, Err(Error::Protocol(_))), "{mode:?} {total} of 10: {r:?}");
      }
      let r = send(mode, &c, &post(format!("http://{addr}/"), Body::Pieces { total: 10, length: Some(10) })).unwrap();
      assert_eq!(r.body.len(), 10, "{mode:?}");
    }
  }
}

/// `/big` answers 4 MiB, a piece at a time after its head, and any other path `small`.
fn h2_big() -> std::net::SocketAddr {
  h2c(|request, mut respond| async move {
    if request.uri().path() != "/big" {
      return answer_h2(&mut respond, "small");
    }
    let mut send = respond.send_response(http::Response::new(()), false).unwrap();
    tokio::time::sleep(MS(20)).await;
    for i in 0..64 {
      if send.send_data(vec![1u8; 64 << 10].into(), i == 63).is_err() {
        return;
      }
    }
    let _ = std::future::poll_fn(|cx| send.poll_reset(cx)).await;
  })
}

#[test]
fn unread_http2_bodies_do_not_hold_up_other_requests() {
  let addr = h2_big();
  let c = client().http2_prior_knowledge().build_sync().unwrap();
  let unread: Vec<_> = (0..20).map(|_| c.get(format!("http://{addr}/big")).send().unwrap()).collect();
  std::thread::sleep(MS(300));
  for mode in MODES {
    assert_eq!(send(mode, &c, &get(format!("http://{addr}/small"))).unwrap().text(), "small", "{mode:?}");
  }
  for r in unread {
    assert_eq!(r.bytes().unwrap().len(), 4 << 20);
  }
}

#[test]
fn an_http2_client_refuses_pushed_responses() {
  let refused = Arc::new(AtomicUsize::new(0));
  let count = refused.clone();
  let addr = h2c(move |request, mut respond| {
    let count = count.clone();
    async move {
      if request.uri().path() == "/push" {
        let pushed = http::Request::get(format!("http://{}/pushed", request.uri().authority().unwrap())).body(()).unwrap();
        match respond.push_request(pushed) {
          Ok(mut push) => {
            let mut send = push.send_response(http::Response::new(()), false).unwrap();
            let _ = send.send_data(vec![1u8; 65_535].into(), true);
          }
          Err(_) => {
            count.fetch_add(1, SeqCst);
          }
        }
      }
      answer_h2(&mut respond, Bytes::from_static(b"page"));
    }
  });
  for mode in MODES {
    let c = client().http2_prior_knowledge().build_sync().unwrap();
    for path in ["push", "next"] {
      assert_eq!(send(mode, &c, &get(format!("http://{addr}/{path}"))).unwrap().text(), "page", "{mode:?} {path}");
    }
  }
  assert_eq!(refused.load(SeqCst), 2);
}

#[test]
fn an_endless_reader_stops_once_the_server_has_answered() {
  let addr = serve(|_, socket| {
    let mut reader = BufReader::new(socket);
    head(&mut reader);
    let mut some = vec![0; 1 << 20];
    reader.read_exact(&mut some).unwrap();
    reader.get_mut().write_all(TOO_LARGE).unwrap();
    while reader.fill_buf().is_ok_and(|b| !b.is_empty()) {
      let n = reader.buffer().len();
      reader.consume(n);
    }
  });
  let c = client().build_sync().unwrap();
  let r = c.post(format!("http://{addr}/")).body_reader(std::io::repeat(7), None).send();
  assert_eq!(r.unwrap().status(), 413);
}
