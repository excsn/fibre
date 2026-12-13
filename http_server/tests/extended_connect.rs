//! WebSockets over HTTP/2 (RFC 8441) and HTTP/3 (RFC 9220): an extended CONNECT carries `:protocol`, a 200 opens the stream and bytes then flow both ways on it.

mod common;

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use common::{Proto, cert};
use fibre_http::AsyncClient;
use fibre_http_server::{Request, Response, ResponseBody, Server, TlsConfig};
use http::{Method, StatusCode};

const LIMIT: Duration = Duration::from_secs(20);

macro_rules! per_protocol {
  ($mod_name:ident, $proto:ident; $($name:ident),* $(,)?) => {
    mod $mod_name {
      $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
      async fn $name() {
        tokio::time::timeout(super::LIMIT, super::$name(super::Proto::$proto)).await.expect("finishes in time");
      })*
    }
  };
}

per_protocol!(h2, H2; an_extended_connect_carries_bytes_both_ways, the_handler_sees_the_protocol_asked_for);
#[cfg(feature = "http3")]
per_protocol!(h3, H3; an_extended_connect_carries_bytes_both_ways, the_handler_sees_the_protocol_asked_for);

/// A request body fed from a channel.
struct Feed(tokio::sync::mpsc::Receiver<Bytes>);

impl futures_core::Stream for Feed {
  type Item = Result<Bytes, std::io::Error>;
  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    self.0.poll_recv(cx).map(|b| b.map(Ok))
  }
}

/// An extended CONNECT is answered 200 and each chunk echoed as `echo:<chunk>`. `/protocol` answers the `:protocol` it saw.
async fn route(mut req: Request) -> Response {
  if req.uri().path() == "/protocol" {
    return Response::ok(format!("{} {}", req.method(), req.protocol().unwrap_or("-")));
  }
  if req.method() != Method::CONNECT || req.protocol() != Some("websocket") {
    return Response::new(StatusCode::BAD_REQUEST);
  }
  let (tx, body) = ResponseBody::channel(4);
  tokio::spawn(async move {
    while let Ok(Some(chunk)) = req.body_mut().chunk().await {
      let mut out = b"echo:".to_vec();
      out.extend_from_slice(&chunk);
      if tx.send(Bytes::from(out)).await.is_err() {
        return;
      }
    }
  });
  Response::ok("").with_body(body)
}

async fn serve(proto: Proto) -> (u16, Vec<u8>) {
  let cert = cert(&["localhost"]);
  let server = Server::builder().tls(TlsConfig::new(cert.identity.clone())).build(route).unwrap();
  let port = match proto {
    #[cfg(feature = "http3")]
    Proto::H3 => server.bind_udp("127.0.0.1:0").unwrap().port(),
    _ => server.bind_tcp("127.0.0.1:0").unwrap().port(),
  };
  std::mem::forget(server);
  (port, cert.der)
}

fn client(proto: Proto, der: &[u8]) -> AsyncClient {
  let mut b = AsyncClient::builder().no_proxy().timeout(LIMIT).add_root_certificate(der.to_vec());
  if proto == Proto::H3 {
    b = b.http3_prior_knowledge();
  }
  b.build_async().unwrap()
}

async fn an_extended_connect_carries_bytes_both_ways(proto: Proto) {
  let (port, der) = serve(proto).await;
  let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
  let mut response = client(proto, &der)
    .request(Method::CONNECT, format!("https://localhost:{port}/chat"))
    .protocol("websocket")
    .body_stream(Feed(rx), None)
    .send()
    .await
    .unwrap();
  assert_eq!((response.status(), response.version()), (StatusCode::OK, proto.version()));

  for word in ["one", "two"] {
    tx.send(Bytes::from(word)).await.unwrap();
    let chunk = response.body_mut().chunk().await.unwrap().expect("an echo");
    assert_eq!(chunk, Bytes::from(format!("echo:{word}")));
  }
  drop(tx);
  assert_eq!(response.body_mut().chunk().await.unwrap(), None, "the stream ends when the client ends its side");
}

async fn the_handler_sees_the_protocol_asked_for(proto: Proto) {
  let (port, der) = serve(proto).await;
  let c = client(proto, &der);
  let r = c.get(format!("https://localhost:{port}/protocol")).send().await.unwrap();
  assert_eq!(r.text().await.unwrap(), "GET -");
  let r = c.request(Method::CONNECT, format!("https://localhost:{port}/protocol")).protocol("x-test").send().await.unwrap();
  assert_eq!(r.text().await.unwrap(), "CONNECT x-test");
}
