//! HTTP/3 responses written frame by frame.
#![cfg(feature = "http3")]

mod support;

use fibre_http::{Error, SyncClient};
use fibre_http_core::h3::FRAME_DATA;
use support::*;

/// A frame type no specification defines (RFC 9114 section 7.2.8).
const RESERVED: u64 = 0x21;

fn data(body: &[u8]) -> Vec<u8> {
  h3_frame(FRAME_DATA as u64, body)
}

fn send_h3(answer: impl Fn(&str) -> Vec<u8> + Clone + Send + Sync + 'static, method: &'static str) -> Vec<Result<Answer, Error>> {
  let (port, root) = raw_h3(answer);
  let client = SyncClient::builder().no_proxy().http3_prior_knowledge().add_root_certificate(root).timeout(MS(3000)).build_sync().unwrap();
  MODES.map(|mode| send(mode, &client, &Request { method, ..get(format!("https://localhost:{port}/")) })).into()
}

#[test]
fn a_body_that_is_not_its_content_length_fails() {
  for body in [&b""[..], b"four", b"longer than"] {
    let answer = move |_: &str| [h3_headers(&[(":status", "200"), ("content-length", "5")]), data(body)].concat();
    for r in send_h3(answer, "GET") {
      assert!(matches!(r, Err(Error::Protocol(_))), "{} of 5: {r:?}", body.len());
    }
  }
}

#[test]
fn a_content_length_with_no_body_to_come_is_fine() {
  for (status, method) in [("200", "HEAD"), ("304", "GET")] {
    for r in send_h3(move |_| h3_headers(&[(":status", status), ("content-length", "5")]), method) {
      assert_eq!(r.unwrap().body.len(), 0, "{method} {status}");
    }
  }
  for r in send_h3(|_| [h3_headers(&[(":status", "200"), ("content-length", "5")]), data(b"he"), data(b"llo")].concat(), "GET") {
    assert_eq!(r.unwrap().text(), "hello");
  }
}

#[test]
fn an_unknown_frame_of_any_size_is_skipped() {
  let unknown = || h3_frame(RESERVED, &vec![0; 3 << 20]);
  let answer = move |_: &str| [unknown(), h3_headers(&[(":status", "200")]), data(b"he"), unknown(), data(b"llo"), unknown()].concat();
  for r in send_h3(answer, "GET") {
    assert_eq!(r.unwrap().text(), "hello");
  }
}

#[test]
fn a_response_head_too_large_to_hold_fails() {
  let long = "x".repeat(3 << 20);
  for r in send_h3(move |_| h3_headers(&[(":status", "200"), ("x-long", &long)]), "GET") {
    assert!(matches!(r, Err(Error::Protocol(_))), "{r:?}");
  }
}
