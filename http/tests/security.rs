//! What a client trusts, what it gives away and what a server can make it do.
#![cfg(all(feature = "http1", feature = "http2", feature = "rustls"))]

mod support;

use std::io::{BufReader, Write};
use std::sync::{Arc, Mutex};

use fibre_http::{ClientBuilder, Error, Pool, Proxy, SyncClient};
use support::*;

fn client() -> ClientBuilder {
  SyncClient::builder().no_proxy().timeout(MS(5000))
}

#[test]
fn a_shared_pool_keeps_clients_that_trust_different_roots_apart() {
  for mode in MODES {
    let (port, root) = h1_tls(|_, _| ok("secret"));
    let url = format!("https://localhost:{port}/");
    let pool = Pool::default();
    let trusting = client().pool(&pool).add_root_certificate(root).build_sync().unwrap();
    let other = client().pool(&pool).build_sync().unwrap();
    assert_eq!(send(mode, &trusting, &get(&url)).unwrap().text(), "secret");
    let r = send(mode, &other, &get(&url));
    assert!(matches!(r, Err(Error::Tls(_))), "{mode:?}: {r:?}");
    assert_eq!(pool.connections_opened(), 1, "{mode:?}");
  }
}

#[test]
fn a_shared_pool_keeps_a_client_with_an_identity_apart() {
  let (port, root) = h1_tls(|_, _| ok("x"));
  let url = format!("https://localhost:{port}/");
  let pool = Pool::default();
  let cert = rcgen::generate_simple_self_signed(vec!["me".to_string()]).unwrap();
  let plain = client().pool(&pool).add_root_certificate(root.clone());
  let known = client().pool(&pool).add_root_certificate(root).identity(cert.cert.pem().into_bytes(), cert.signing_key.serialize_pem().into_bytes());
  for builder in [plain, known] {
    send(Mode::Blocking, &builder.build_sync().unwrap(), &get(&url)).unwrap();
  }
  assert_eq!(pool.connections_opened(), 2);
}

#[test]
fn a_shared_pool_keeps_an_h2c_client_apart() {
  let addr = h2c(|_, mut respond| async move { answer_h2(&mut respond, "two") });
  let pool = Pool::default();
  let two = client().pool(&pool).http2_prior_knowledge().build_sync().unwrap();
  let one = client().pool(&pool).build_sync().unwrap();
  assert_eq!(send(Mode::Blocking, &two, &get(format!("http://{addr}/"))).unwrap().text(), "two");
  assert!(send(Mode::Blocking, &one, &get(format!("http://{addr}/"))).is_err());
}

#[test]
fn clients_with_the_same_settings_share_connections() {
  for mode in MODES {
    let (port, root) = h1_tls(|_, _| ok("x"));
    let pool = Pool::default();
    for timeout in [1000, 2000, 3000] {
      let c = client().pool(&pool).timeout(MS(timeout)).add_root_certificate(root.clone()).build_sync().unwrap();
      send(mode, &c, &get(format!("https://localhost:{port}/"))).unwrap();
    }
    assert_eq!(pool.connections_opened(), 1, "{mode:?}");
  }
}

#[test]
fn a_redirect_through_a_forward_proxy_to_another_origin_drops_credentials() {
  for mode in MODES {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let proxy = h1(move |head, _| {
      log.lock().unwrap().push(head.to_string());
      match head.split(' ').nth(1).unwrap() {
        "http://a.test/" => redirect("http://a.test/same"),
        "http://a.test/same" => redirect("http://evil.test/"),
        _ => ok("x"),
      }
    });
    let c = SyncClient::builder().proxy(Proxy::parse(&format!("http://{proxy}")).unwrap()).build_sync().unwrap();
    let request = get("http://a.test/").header("authorization", "Bearer s3cret").header("cookie", "sid=1");
    send(mode, &c, &request).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(header(&seen[1], "authorization"), Some("Bearer s3cret"), "{mode:?}: {}", seen[1]);
    assert_eq!(header(&seen[1], "cookie"), Some("sid=1"), "{mode:?}: {}", seen[1]);
    assert_eq!(header(&seen[2], "authorization"), None, "{mode:?}: {}", seen[2]);
    assert_eq!(header(&seen[2], "cookie"), None, "{mode:?}: {}", seen[2]);
  }
}

#[cfg(feature = "http3")]
#[test]
fn an_alt_svc_that_never_expires_is_taken() {
  for mode in MODES {
    let (port, root) = h1_tls(|_, _| response(200, "alt-svc: h3=\":1\"; ma=18446744073709551615\r\n", b"hi"));
    let c = client().add_root_certificate(root).build_sync().unwrap();
    assert_eq!(send(mode, &c, &get(format!("https://localhost:{port}/"))).unwrap().text(), "hi", "{mode:?}");
  }
}

/// `dXNlcjpwQHc=` is `user:p@w`.
const BASIC: &str = "Basic dXNlcjpwQHc=";

#[test]
fn url_credentials_go_into_authorization_and_nowhere_else() {
  for mode in MODES {
    let one = h1(|head, _| ok(head));
    let head = send(mode, &client().build_sync().unwrap(), &get(format!("http://user:p%40w@{one}/"))).unwrap();
    assert_eq!(header(head.text(), "authorization"), Some(BASIC), "{mode:?}");
    assert_eq!(header(head.text(), "host"), Some(one.to_string().as_str()), "{mode:?}");

    let two = h2c(|request, mut respond| async move {
      let authorization = request.headers().get("authorization").map(|v| v.to_str().unwrap().to_owned());
      answer_h2(&mut respond, format!("{} {authorization:?}", request.uri().authority().unwrap()));
    });
    let c = client().http2_prior_knowledge().build_sync().unwrap();
    let seen = send(mode, &c, &get(format!("http://user:p%40w@{two}/"))).unwrap();
    assert_eq!(seen.text(), format!("{two} {:?}", Some(BASIC)), "{mode:?}");
  }
}

#[test]
fn url_credentials_do_not_reach_a_forward_proxys_request_line() {
  let proxy = h1(|head, _| ok(head));
  let c = SyncClient::builder().proxy(Proxy::parse(&format!("http://{proxy}")).unwrap()).build_sync().unwrap();
  let head = send(Mode::Blocking, &c, &get("http://user:p%40w@a.test/x")).unwrap();
  assert!(head.text().starts_with("GET http://a.test/x HTTP/1.1\r\n"), "{}", head.text());
  assert_eq!(header(head.text(), "authorization"), Some(BASIC));
}

#[test]
fn an_authorization_header_wins_over_url_credentials() {
  let addr = h1(|head, _| ok(head));
  let request = get(format!("http://user:pw@{addr}/")).header("authorization", "Bearer mine");
  let head = send(Mode::Blocking, &client().build_sync().unwrap(), &request).unwrap();
  assert_eq!(header(head.text(), "authorization"), Some("Bearer mine"));
}

#[test]
fn a_body_ended_by_a_reset_is_an_error() {
  for mode in MODES {
    let addr = serve(|_, socket| {
      let mut reader = BufReader::new(socket);
      head(&mut reader);
      let mut socket = reader.into_inner();
      socket.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\npartial").unwrap();
      std::thread::sleep(MS(100));
      let linger = libc::linger { l_onoff: 1, l_linger: 0 };
      // SAFETY: the option is a `linger` of the size given.
      unsafe { libc::setsockopt(std::os::fd::AsRawFd::as_raw_fd(&socket), libc::SOL_SOCKET, libc::SO_LINGER, (&raw const linger).cast(), size_of::<libc::linger>() as u32) };
    });
    let r = send(mode, &client().build_sync().unwrap(), &get(format!("http://{addr}/")));
    assert!(matches!(r, Err(Error::Closed | Error::Io(_))), "{mode:?}: {r:?}");
  }
}

fn tls_that_closes(notify: bool) -> (u16, Vec<u8>) {
  let Cert { der, config } = cert();
  let addr = serve(move |_, socket| {
    let mut reader = BufReader::new(accept_tls(&config, socket));
    if head(&mut reader).is_none() {
      return;
    }
    let mut tls = reader.into_inner();
    tls.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nall of it").unwrap();
    if notify {
      tls.conn.send_close_notify();
    }
    tls.flush().unwrap();
  });
  (addr.port(), der)
}

fn read_to_close(builder: impl Fn() -> ClientBuilder) {
  for mode in MODES {
    let (port, root) = tls_that_closes(true);
    let c = builder().add_root_certificate(root).build_sync().unwrap();
    assert_eq!(send(mode, &c, &get(format!("https://localhost:{port}/"))).unwrap().text(), "all of it", "{mode:?}");
    let (port, root) = tls_that_closes(false);
    let c = builder().add_root_certificate(root).build_sync().unwrap();
    let r = send(mode, &c, &get(format!("https://localhost:{port}/")));
    assert!(matches!(r, Err(Error::Closed | Error::Io(_))), "{mode:?}: {r:?}");
  }
}

#[test]
fn a_tls_body_with_no_length_needs_a_close_notify() {
  read_to_close(client);
}

#[cfg(feature = "native-tls")]
#[test]
fn a_native_tls_body_with_no_length_needs_a_close_notify() {
  read_to_close(|| client().use_native_tls());
}
