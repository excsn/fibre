//! `http`, `https`, `socks5` and `socks5h` proxies, from `ClientBuilder::proxy` and the environment.
#![cfg(all(feature = "http1", feature = "http2", feature = "rustls"))]

mod support;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use fibre_http::{ClientBuilder, Error, Pool, Proxy, SyncClient};
use support::*;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const LARGE: usize = 3 << 20;

#[derive(Clone, Default)]
struct Options {
  tls: Option<Arc<rustls::ServerConfig>>,
  /// The only credentials a SOCKS client gets in with.
  login: Option<(&'static str, &'static str)>,
  /// The SOCKS reply code for every target, or for IPv6 ones only.
  refuse: Option<u8>,
  refuse_v6: Option<u8>,
}

type Log = Arc<Mutex<Vec<String>>>;

/// A proxy that takes SOCKS5, `CONNECT` and absolute-form requests, answers the last itself and logs one line per request. `origin.test` is this machine.
fn proxy(options: Options) -> (SocketAddr, Log) {
  let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  listener.set_nonblocking(true).unwrap();
  let addr = listener.local_addr().unwrap();
  let log = Log::default();
  let seen = log.clone();
  std::thread::spawn(move || {
    runtime().block_on(async move {
      let listener = tokio::net::TcpListener::from_std(listener).unwrap();
      while let Ok((socket, _)) = listener.accept().await {
        let (options, log) = (options.clone(), seen.clone());
        tokio::spawn(async move {
          match options.tls.clone() {
            None => proxy_one(socket, options, log).await,
            Some(config) => {
              let Ok(tls) = tokio_rustls::TlsAcceptor::from(config).accept(socket).await else { return None };
              let (_, connection) = tls.get_ref();
              let certificate = if connection.peer_certificates().is_some() { " with a certificate" } else { "" };
              log.lock().unwrap().push(format!("tls {}{certificate}", connection.server_name().unwrap_or("-")));
              proxy_one(tls, options, log).await
            }
          }
        });
      }
    });
  });
  (addr, log)
}

async fn proxy_one(mut client: impl AsyncRead + AsyncWrite + Unpin, options: Options, log: Log) -> Option<()> {
  let first = client.read_u8().await.ok()?;
  let target = if first == 5 {
    let mut methods = vec![0; client.read_u8().await.ok()? as usize];
    client.read_exact(&mut methods).await.ok()?;
    let mut login = String::new();
    if let Some((user, pass)) = options.login {
      if !methods.contains(&2) {
        client.write_all(&[5, 0xff]).await.ok()?;
        return None;
      }
      client.write_all(&[5, 2]).await.ok()?;
      assert_eq!(client.read_u8().await.ok()?, 1);
      let mut given = Vec::new();
      for _ in 0..2 {
        let mut part = vec![0; client.read_u8().await.ok()? as usize];
        client.read_exact(&mut part).await.ok()?;
        given.push(String::from_utf8(part).unwrap());
      }
      let right = given == [user, pass];
      client.write_all(&[1, u8::from(!right)]).await.ok()?;
      if !right {
        return None;
      }
      login = format!(" as {user}");
    } else {
      client.write_all(&[5, 0]).await.ok()?;
    }
    let mut request = [0; 4];
    client.read_exact(&mut request).await.ok()?;
    assert_eq!(request[..3], [5, 1, 0]);
    let (kind, host) = match request[3] {
      1 => ("ipv4", std::net::Ipv4Addr::from(client.read_u32().await.ok()?).to_string()),
      4 => ("ipv6", std::net::Ipv6Addr::from(client.read_u128().await.ok()?).to_string()),
      _ => {
        let mut name = vec![0; client.read_u8().await.ok()? as usize];
        client.read_exact(&mut name).await.ok()?;
        ("name", String::from_utf8(name).unwrap())
      }
    };
    let port = client.read_u16().await.ok()?;
    log.lock().unwrap().push(format!("socks {kind} {host}{login}"));
    let refuse = options.refuse.or(options.refuse_v6.filter(|_| kind == "ipv6"));
    // A name as the bound address, the longest form of the reply.
    client.write_all(&[&[5, refuse.unwrap_or(0), 0, 3, 5][..], b"bound", &[0, 80]].concat()).await.ok()?;
    client.flush().await.ok()?;
    if refuse.is_some() {
      return None;
    }
    (host, port)
  } else {
    let mut head = vec![first];
    while !head.ends_with(b"\r\n\r\n") {
      head.push(client.read_u8().await.ok()?);
    }
    let head = String::from_utf8(head).unwrap();
    let auth = header(&head, "proxy-authorization").map(|a| format!(" {a}")).unwrap_or_default();
    let (line, _) = head.split_once(" HTTP/1.1").unwrap();
    log.lock().unwrap().push(format!("{line}{auth}"));
    let Some(target) = line.strip_prefix("CONNECT ") else {
      client.write_all(&ok("forwarded")).await.ok()?;
      client.flush().await.ok()?;
      return Box::pin(proxy_one(client, options, log)).await;
    };
    client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.ok()?;
    client.flush().await.ok()?;
    let (host, port) = target.rsplit_once(':').unwrap();
    (host.to_owned(), port.parse().unwrap())
  };
  let host = if matches!(target.0.as_str(), "origin.test" | "localhost") { "127.0.0.1" } else { &target.0 };
  let mut origin = tokio::net::TcpStream::connect((host, target.1)).await.ok()?;
  tokio::io::copy_bidirectional(&mut client, &mut origin).await.ok()?;
  Some(())
}

fn client(url: &str) -> ClientBuilder {
  SyncClient::builder().proxy(Proxy::parse(url).unwrap()).timeout(MS(10_000))
}

fn echo() -> SocketAddr {
  h1(|_, body| ok(body))
}

/// The builders for each TLS library this build has.
fn tls_kinds(builder: impl Fn() -> ClientBuilder) -> Vec<ClientBuilder> {
  vec![
    builder(),
    #[cfg(feature = "native-tls")]
    builder().use_native_tls(),
  ]
}

#[test]
fn socks_proxies_take_an_address_or_a_name() {
  let origin = echo();
  for (scheme, host, seen) in [("socks5", "127.0.0.1", "socks ipv4 127.0.0.1"), ("socks5h", "origin.test", "socks name origin.test"), ("socks5h", "127.0.0.1", "socks ipv4 127.0.0.1")] {
    for mode in MODES {
      let (addr, log) = proxy(Options::default());
      let pool = Pool::default();
      let c = client(&format!("{scheme}://{addr}")).pool(&pool).build_sync().unwrap();
      for _ in 0..3 {
        assert_eq!(send(mode, &c, &post(format!("http://{host}:{}/", origin.port()), Body::Bytes("hello".into()))).unwrap().text(), "hello", "{mode:?} {scheme}");
      }
      assert_eq!(*log.lock().unwrap(), [seen], "{mode:?} {scheme}");
      assert_eq!(pool.connections_opened(), 1);
    }
  }
}

#[test]
fn socks5_looks_the_name_up_here_and_tries_every_address() {
  let origin = echo();
  let (addr, log) = proxy(Options { refuse_v6: Some(4), ..Options::default() });
  for mode in MODES {
    let c = client(&format!("socks5://{addr}")).build_sync().unwrap();
    assert_eq!(send(mode, &c, &get(format!("http://localhost:{}/", origin.port()))).unwrap().status, 200, "{mode:?}");
  }
  let log = log.lock().unwrap();
  assert!(log.iter().all(|l| l.starts_with("socks ip")), "{log:?}");
  assert_eq!(log.iter().filter(|l| *l == "socks ipv4 127.0.0.1").count(), 2, "{log:?}");
}

#[test]
fn socks_credentials_are_sent_and_checked() {
  let origin = echo();
  let (addr, log) = proxy(Options { login: Some(("al ice", "p@ss:word")), ..Options::default() });
  for mode in MODES {
    let ask = |userinfo: &str| send(mode, &client(&format!("socks5h://{userinfo}{addr}")).build_sync().unwrap(), &get(format!("http://origin.test:{}/", origin.port())));
    assert_eq!(ask("al%20ice:p%40ss%3Aword@").unwrap().status, 200, "{mode:?}");
    for wrong in ["", "al%20ice@", "al%20ice:guess@"] {
      let r = ask(wrong);
      assert!(matches!(r, Err(Error::ProxyAuth)), "{mode:?} {wrong}: {r:?}");
    }
  }
  assert_eq!(*log.lock().unwrap(), ["socks name origin.test as al ice"; 2]);
}

#[test]
fn a_target_the_socks_proxy_refuses_is_an_error() {
  for mode in MODES {
    for code in [1, 2, 5, 99] {
      let (addr, _) = proxy(Options { refuse: Some(code), ..Options::default() });
      let r = send(mode, &client(&format!("socks5h://{addr}")).build_sync().unwrap(), &get("http://origin.test:1/"));
      assert!(matches!(r, Err(Error::Protocol(_))), "{mode:?} {code}: {r:?}");
    }
  }
}

#[test]
fn http2_with_prior_knowledge_goes_through_a_socks_proxy() {
  let origin = h2c(|request, mut respond| async move {
    let body = read_h2(request.into_body()).await;
    answer_h2(&mut respond, body);
  });
  let (addr, _) = proxy(Options::default());
  for mode in MODES {
    let c = client(&format!("socks5h://{addr}")).http2_prior_knowledge().build_sync().unwrap();
    let r = send(mode, &c, &post(format!("http://origin.test:{}/", origin.port()), Body::Bytes("two".into())));
    assert_eq!(r.unwrap().text(), "two", "{mode:?}");
  }
}

#[test]
fn https_origins_work_through_every_kind_of_proxy() {
  let (port, root) = h1_tls(|_, body| ok(body));
  let Cert { der, config } = cert();
  let body = bytes::Bytes::from((0..LARGE).map(|i| (i % 251) as u8).collect::<Vec<_>>());
  for (scheme, host, seen) in [
    ("http", "127.0.0.1", vec![format!("CONNECT localhost:{port}")]),
    ("https", "localhost", vec!["tls localhost".into(), format!("CONNECT localhost:{port}")]),
    ("socks5h", "127.0.0.1", vec!["socks name localhost".into()]),
  ] {
    for mode in MODES {
      let (addr, log) = proxy(Options { tls: (scheme == "https").then(|| config.clone()), ..Options::default() });
      let builders = tls_kinds(|| client(&format!("{scheme}://{host}:{}", addr.port())).add_root_certificate(root.clone()).add_root_certificate(der.clone()));
      for builder in builders {
        log.lock().unwrap().clear();
        let c = builder.build_sync().unwrap();
        for _ in 0..2 {
          let r = send(mode, &c, &post(format!("https://localhost:{port}/"), Body::Bytes(body.clone()))).unwrap();
          assert!(r.body == body, "{mode:?} {scheme}: {} bytes back", r.body.len());
        }
        assert_eq!(*log.lock().unwrap(), seen, "{mode:?} {scheme}");
      }
    }
  }
}

#[test]
fn http_origins_are_forwarded_by_an_https_proxy() {
  let Cert { der, config } = cert();
  for mode in MODES {
    let (addr, log) = proxy(Options { tls: Some(config.clone()), ..Options::default() });
    for builder in tls_kinds(|| client(&format!("https://al:pw@localhost:{}", addr.port())).add_root_certificate(der.clone())) {
      log.lock().unwrap().clear();
      let c = builder.build_sync().unwrap();
      for _ in 0..2 {
        assert_eq!(send(mode, &c, &get("http://origin.test/x")).unwrap().text(), "forwarded", "{mode:?}");
      }
      assert_eq!(*log.lock().unwrap(), ["tls localhost", "GET http://origin.test/x Basic YWw6cHc=", "GET http://origin.test/x Basic YWw6cHc="], "{mode:?}");
    }
  }
}

#[test]
fn an_https_proxy_with_an_untrusted_certificate_is_refused() {
  let (addr, log) = proxy(Options { tls: Some(cert().config), ..Options::default() });
  for mode in MODES {
    for builder in tls_kinds(|| client(&format!("https://localhost:{}", addr.port()))) {
      let r = send(mode, &builder.build_sync().unwrap(), &get("http://origin.test/"));
      assert!(matches!(r, Err(Error::Tls(_))), "{mode:?}: {r:?}");
    }
  }
  assert!(log.lock().unwrap().iter().all(|l| l.starts_with("tls")), "{log:?}");
}

#[test]
fn the_clients_certificate_is_not_given_to_the_proxy() {
  let me = rcgen::generate_simple_self_signed(vec!["me".to_string()]).unwrap();
  let mut roots = rustls::RootCertStore::empty();
  roots.add(me.cert.der().clone()).unwrap();
  let provider = Arc::new(rustls::crypto::ring::default_provider());
  let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone()).allow_unauthenticated().build().unwrap();
  let own = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
  let key = rustls::pki_types::PrivateKeyDer::try_from(own.signing_key.serialize_der()).unwrap();
  let config = rustls::ServerConfig::builder_with_provider(provider)
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_client_cert_verifier(verifier)
    .with_single_cert(vec![own.cert.der().clone()], key)
    .unwrap();
  let (addr, log) = proxy(Options { tls: Some(Arc::new(config)), ..Options::default() });
  let c = client(&format!("https://localhost:{}", addr.port()))
    .add_root_certificate(own.cert.der().to_vec())
    .identity(me.cert.pem().into_bytes(), me.signing_key.serialize_pem().into_bytes())
    .build_sync()
    .unwrap();
  assert_eq!(send(Mode::Blocking, &c, &get("http://origin.test/")).unwrap().text(), "forwarded");
  assert_eq!(log.lock().unwrap()[0], "tls localhost");
}

/// Runs itself again as a child process, since the environment belongs to the whole process.
#[test]
fn a_bad_proxy_in_the_environment_fails_the_requests_it_is_for() {
  const CHILD: &str = "FIBRE_HTTP_TEST_ORIGIN";
  if let Ok(origin) = std::env::var(CHILD) {
    let c = SyncClient::builder().timeout(MS(3000)).build_sync().unwrap();
    for mode in MODES {
      let e = send(mode, &c, &get("http://127.0.0.1:1/")).unwrap_err();
      let text = format!("{e} {e:?}");
      assert!(matches!(e, Error::Url(_)) && text.contains("http_proxy") && !text.contains("hunter2"), "{mode:?}: {text}");
      assert_eq!(send(mode, &c, &get(format!("http://localhost:{origin}/"))).unwrap().status, 200, "{mode:?}");
    }
    return;
  }
  let origin = echo();
  for value in ["ftp://al:hunter2@proxy.test", "http://al:hunter2@proxy.test:port", "http://al:hun/hunter2@proxy.test", "http://al:hunter2"] {
    let run = std::process::Command::new(std::env::current_exe().unwrap())
      .args(["--exact", "a_bad_proxy_in_the_environment_fails_the_requests_it_is_for"])
      .env(CHILD, origin.port().to_string())
      .env("http_proxy", value)
      .env("no_proxy", "localhost")
      .output()
      .unwrap();
    assert!(run.status.success(), "{value}: {}", String::from_utf8_lossy(&run.stdout));
  }
}

#[test]
fn a_proxy_does_not_print_its_password() {
  for scheme in ["http", "https", "socks5", "socks5h"] {
    let shown = format!("{:?}", Proxy::parse(&format!("{scheme}://al:hunter2@proxy.test")).unwrap());
    assert!(shown.contains("proxy.test") && !shown.contains("hunter2"), "{shown}");
  }
  for bad in ["ftp://al:hunter2@proxy.test", "http://al:hunter2@", "http://al:hunter2", "socks4://al:hunter2@proxy.test"] {
    let shown = format!("{:?}", Proxy::parse(bad).unwrap_err());
    assert!(!shown.contains("hunter2"), "{shown}");
  }
}
