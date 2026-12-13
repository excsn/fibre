//! One HTTP/3 socket stopped on its own with `serve_udp_until`, while the server's other sockets keep serving.

#![cfg(feature = "http3")]

mod common;

use std::net::UdpSocket;
use std::time::Duration;

use common::cert;
use fibre_http::AsyncClient;
use fibre_http_server::{Request, Response, Server, TlsConfig};

fn client(der: &[u8]) -> AsyncClient {
  AsyncClient::builder().no_proxy().timeout(Duration::from_secs(5)).add_root_certificate(der.to_vec()).http3_prior_knowledge().build_async().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_socket_whose_stop_resolves_closes_and_the_others_keep_serving() {
  tokio::time::timeout(Duration::from_secs(30), async {
    let cert = cert(&["localhost"]);
    let server = Server::builder().tls(TlsConfig::new(cert.identity.clone())).build(|_req: Request| async { Response::ok("served") }).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let stopping = server
      .serve_udp_until(UdpSocket::bind("127.0.0.1:0").unwrap(), async move {
        let _ = stopped.await;
      })
      .unwrap();
    let staying = server.bind_udp("127.0.0.1:0").unwrap();
    let c = client(&cert.der);

    for addr in [stopping, staying] {
      let r = c.get(format!("https://localhost:{}/", addr.port())).send().await.unwrap();
      assert_eq!(r.text().await.unwrap(), "served");
    }
    let running = server.running();

    stop.send(()).unwrap();
    let mut freed = false;
    for _ in 0..500 {
      if UdpSocket::bind(stopping).is_ok() {
        freed = true;
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(freed, "the stopped socket's port is free again");
    assert_eq!(server.running(), running - 1, "only that socket's task ended");

    let r = client(&cert.der).get(format!("https://localhost:{}/", staying.port())).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "served", "the other socket still serves");
  })
  .await
  .expect("finishes in time");
}
