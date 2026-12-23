//! `SyncClient` and `AsyncClient`: two handles to one client, switched with `to_sync` and `to_async`.

use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{CONTENT_LENGTH, HeaderName, HeaderValue, USER_AGENT};
use http::{HeaderMap, Method, StatusCode, Uri, Version};

use crate::Error;
use crate::body::{AsyncBody, BodyState, SyncBody, Upload};
use crate::conn::Proto;
use crate::dial::{Dialer, Tls};
use crate::engine::{Event, OpenError, RequestHead};
use crate::pool::{Group, Key, Lease, Pool, Settings};
use crate::response::Response;

const DEFAULT_USER_AGENT: &str = concat!("fibre_http/", env!("CARGO_PKG_VERSION"));
const ATTEMPTS: usize = 3;
const DEFAULT_REDIRECTS: usize = 10;
const DEFAULT_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);
const BODY_CHUNK: usize = 64 * 1024;

type BodyReader = Box<dyn std::io::Read + Send>;
type BodyStream = std::pin::Pin<Box<dyn futures_core::Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

/// A request body. A reader or a stream is read once, so a request carrying one is not sent again.
#[derive(Clone)]
enum ReqBody {
  Full(Bytes),
  Reader(Arc<parking_lot::Mutex<Option<BodyReader>>>, Option<u64>),
  Stream(Arc<parking_lot::Mutex<Option<BodyStream>>>, Option<u64>),
}

impl ReqBody {
  fn replayable(&self) -> bool {
    matches!(self, ReqBody::Full(_))
  }

  fn length(&self) -> Option<u64> {
    match self {
      ReqBody::Full(b) => Some(b.len() as u64),
      ReqBody::Reader(_, n) | ReqBody::Stream(_, n) => *n,
    }
  }
}
/// A redirect's own body is read up to this much so its connection can be reused; a longer one is dropped.
const REDIRECT_DRAIN: usize = 64 * 1024;

struct Inner {
  pool: Pool,
  group: Group,
  dialer: Dialer,
  timeout: Option<Duration>,
  user_agent: HeaderValue,
  redirects: usize,
  decompress: bool,
  default_headers: HeaderMap,
  max_response_size: Option<usize>,
  #[cfg(feature = "cookies")]
  cookies: Option<Arc<parking_lot::Mutex<cookie_store::CookieStore>>>,
}

pub struct ClientBuilder {
  pool: Option<Pool>,
  timeout: Option<Duration>,
  connect_timeout: Option<Duration>,
  redirects: usize,
  decompress: bool,
  default_headers: HeaderMap,
  max_response_size: Option<usize>,
  /// `None` reads the environment when the client is built.
  proxies: Option<crate::proxy::Proxies>,
  #[cfg(feature = "cookies")]
  cookie_store: bool,
  user_agent: HeaderValue,
  h2_prior_knowledge: bool,
  h2_keep_alive_interval: Option<Duration>,
  h2_keep_alive_timeout: Duration,
  #[cfg(feature = "http3")]
  h3_prior_knowledge: bool,
  #[cfg(feature = "http3")]
  h3_alt_svc: bool,
  roots: Vec<Vec<u8>>,
  identity: Option<(Vec<u8>, Vec<u8>)>,
  bundled_roots: bool,
  #[cfg(feature = "rustls")]
  post_quantum: bool,
  #[cfg(feature = "native-tls")]
  native_tls: bool,
}

impl Default for ClientBuilder {
  fn default() -> Self {
    Self {
      pool: None,
      timeout: None,
      connect_timeout: None,
      redirects: DEFAULT_REDIRECTS,
      decompress: true,
      default_headers: HeaderMap::new(),
      max_response_size: None,
      proxies: None,
      #[cfg(feature = "cookies")]
      cookie_store: false,
      user_agent: HeaderValue::from_static(DEFAULT_USER_AGENT),
      h2_prior_knowledge: false,
      h2_keep_alive_interval: None,
      h2_keep_alive_timeout: DEFAULT_KEEP_ALIVE_TIMEOUT,
      #[cfg(feature = "http3")]
      h3_prior_knowledge: false,
      #[cfg(feature = "http3")]
      h3_alt_svc: true,
      roots: Vec::new(),
      identity: None,
      bundled_roots: true,
      #[cfg(feature = "rustls")]
      post_quantum: true,
      #[cfg(feature = "native-tls")]
      native_tls: !cfg!(feature = "rustls"),
    }
  }
}

impl ClientBuilder {
  /// Shares `pool` with every other client built from it. Clients share its connections when their TLS and protocol settings are equal.
  pub fn pool(mut self, pool: &Pool) -> Self {
    self.pool = Some(pool.clone());
    self
  }

  /// Deadline for a whole request, from checkout to the response head. Bodies keep the same deadline.
  pub fn timeout(mut self, timeout: Duration) -> Self {
    self.timeout = Some(timeout);
    self
  }

  /// The most time opening one connection may take: the name lookup on the async client, the TCP connect, a proxy tunnel and the TLS or QUIC handshake. A request's own deadline still applies when it comes sooner.
  pub fn connect_timeout(mut self, timeout: Duration) -> Self {
    self.connect_timeout = Some(timeout);
    self
  }

  /// The most redirects a request follows, 10 by default. 0 hands every redirect back as the response.
  pub fn redirects(mut self, n: usize) -> Self {
    self.redirects = n;
    self
  }

  /// Keeps cookies from `Set-Cookie` in memory and sends them on later requests that match.
  #[cfg(feature = "cookies")]
  pub fn cookie_store(mut self, on: bool) -> Self {
    self.cookie_store = on;
    self
  }

  /// Sends every request through `proxy`, in place of the proxies from the environment.
  pub fn proxy(mut self, proxy: crate::proxy::Proxy) -> Self {
    let mut p = self.proxies.take().unwrap_or_default();
    p.http = Some(Ok(proxy.clone()));
    p.https = Some(Ok(proxy));
    self.proxies = Some(p);
    self
  }

  /// Hosts that skip the proxy, in `NO_PROXY` form: `a.test, .b.test, 10.0.0.1, *`.
  pub fn no_proxy_for(mut self, list: &str) -> Self {
    let mut p = self.proxies.take().unwrap_or_default();
    p.no_proxy = crate::proxy::NoProxy::parse(list);
    self.proxies = Some(p);
    self
  }

  /// No proxy, whatever the environment says.
  pub fn no_proxy(mut self) -> Self {
    self.proxies = Some(crate::proxy::Proxies::default());
    self
  }

  /// The most bytes a response body may decode to. A longer one fails with `Error::TooLarge`.
  pub fn max_response_size(mut self, bytes: usize) -> Self {
    self.max_response_size = Some(bytes);
    self
  }

  /// Headers every request carries. A request header of the same name replaces them.
  pub fn default_headers(mut self, headers: HeaderMap) -> Self {
    self.default_headers = headers;
    self
  }

  /// Whether gzip and zstd responses are decoded, on by default. Off, `Accept-Encoding` is not sent and bodies arrive as the server encoded them.
  pub fn decompress(mut self, on: bool) -> Self {
    self.decompress = on;
    self
  }

  pub fn user_agent(mut self, value: &str) -> Result<Self, Error> {
    self.user_agent = HeaderValue::from_str(value).map_err(|e| Error::Protocol(e.to_string()))?;
    Ok(self)
  }

  /// Speaks HTTP/2 without TLS (h2c) to `http://` origins, with no upgrade.
  pub fn http2_prior_knowledge(mut self) -> Self {
    self.h2_prior_knowledge = true;
    self
  }

  /// Sends an HTTP/2 PING after `interval` with nothing read while a request is in flight, off by default. A connection idle in the pool is not pinged.
  pub fn http2_keep_alive_interval(mut self, interval: Duration) -> Self {
    self.h2_keep_alive_interval = Some(interval);
    self
  }

  /// How long to wait for the PONG before the connection is closed and its requests fail with `Error::Timeout`, 20 s by default.
  pub fn http2_keep_alive_timeout(mut self, timeout: Duration) -> Self {
    self.h2_keep_alive_timeout = timeout;
    self
  }

  /// Speaks HTTP/3 to every `https://` origin, with no TCP connection first and no fallback. Requests through a proxy stay on TCP.
  #[cfg(feature = "http3")]
  pub fn http3_prior_knowledge(mut self) -> Self {
    self.h3_prior_knowledge = true;
    self
  }

  /// Whether an `https://` origin's `Alt-Svc: h3=...` moves its next connection to HTTP/3, on by default. When that QUIC handshake fails or takes over a second, the origin stays on TCP for 5 minutes, doubling with each failure in a row.
  #[cfg(feature = "http3")]
  pub fn http3_alt_svc(mut self, on: bool) -> Self {
    self.h3_alt_svc = on;
    self
  }

  /// Trusts `der` as a root certificate, beside the bundled roots.
  pub fn add_root_certificate(mut self, der: Vec<u8>) -> Self {
    self.roots.push(der);
    self
  }

  /// Presents `cert_chain_pem` and its `key_pem` when a server asks for a client certificate: mutual TLS. A chain or key that does not parse fails the build with `Error::Tls`.
  pub fn identity(mut self, cert_chain_pem: Vec<u8>, key_pem: Vec<u8>) -> Self {
    self.identity = Some((cert_chain_pem, key_pem));
    self
  }

  /// Whether rustls offers the hybrid post-quantum key exchange X25519MLKEM768 first, on by default. A P-384 share goes beside it, so a server without the hybrid agrees P-384 with no extra round trip. Off, P-384 is offered first, then X25519. HTTP/3 follows the same setting. No effect with `use_native_tls`.
  #[cfg(feature = "rustls")]
  pub fn post_quantum(mut self, on: bool) -> Self {
    self.post_quantum = on;
    self
  }

  /// HTTPS through the platform's TLS (Security.framework, SChannel or OpenSSL) instead of rustls.
  #[cfg(feature = "native-tls")]
  pub fn use_native_tls(mut self) -> Self {
    self.native_tls = true;
    self
  }

  /// Trusts only the roots added with `add_root_certificate`, leaving out the bundled roots and, with `native-roots` or native-tls, the OS store.
  pub fn no_bundled_roots(mut self) -> Self {
    self.bundled_roots = false;
    self
  }

  /// The settings an open connection carries. Every field is named, so a new one has to be placed here too.
  fn settings(&self) -> Settings {
    let ClientBuilder {
      pool: _,
      timeout: _,
      connect_timeout: _,
      redirects: _,
      decompress: _,
      default_headers: _,
      max_response_size: _,
      // Part of the pool's key for each connection.
      proxies: _,
      #[cfg(feature = "cookies")]
      cookie_store: _,
      user_agent: _,
      h2_prior_knowledge,
      h2_keep_alive_interval,
      h2_keep_alive_timeout,
      #[cfg(feature = "http3")]
      h3_prior_knowledge,
      #[cfg(feature = "http3")]
      h3_alt_svc,
      roots,
      identity,
      bundled_roots,
      #[cfg(feature = "rustls")]
      post_quantum,
      #[cfg(feature = "native-tls")]
      native_tls,
    } = self;
    #[cfg(not(feature = "http3"))]
    let (h3_prior_knowledge, h3_alt_svc) = (&false, &false);
    #[cfg(not(feature = "rustls"))]
    let post_quantum = &false;
    #[cfg(not(feature = "native-tls"))]
    let native_tls = &false;
    Settings {
      roots: roots.clone(),
      bundled_roots: *bundled_roots,
      identity: identity.clone(),
      post_quantum: *post_quantum,
      native_tls: *native_tls,
      h2_prior_knowledge: *h2_prior_knowledge,
      h2_keep_alive: h2_keep_alive_interval.map(|interval| (interval, *h2_keep_alive_timeout)),
      h3_prior_knowledge: *h3_prior_knowledge,
      h3_alt_svc: *h3_alt_svc,
    }
  }

  fn inner(self) -> Result<Arc<Inner>, Error> {
    let settings = self.settings();
    let proxies = self.proxies.clone().unwrap_or_else(crate::proxy::Proxies::from_env);
    #[allow(unused_mut)]
    let mut tls = Tls::default();
    #[allow(unused_mut)]
    let mut proxy_tls = proxies.uses_tls().then(Tls::default);
    #[cfg(feature = "native-tls")]
    if self.native_tls {
      let connector = |alpn: &[&str], identity: Option<&(Vec<u8>, Vec<u8>)>| -> Result<native_tls::TlsConnector, Error> {
        let mut builder = native_tls::TlsConnector::builder();
        builder.request_alpns(alpn);
        for der in &self.roots {
          builder.add_root_certificate(native_tls::Certificate::from_der(der).map_err(|e| Error::Tls(e.to_string()))?);
        }
        builder.disable_built_in_roots(!self.bundled_roots);
        if let Some((chain, key)) = identity {
          builder.identity(native_tls::Identity::from_pkcs8(chain, key).map_err(|e| Error::Tls(e.to_string()))?);
        }
        builder.build().map_err(|e| Error::Tls(e.to_string()))
      };
      let alpn = [
        #[cfg(feature = "http2")]
        "h2",
        #[cfg(feature = "http1")]
        "http/1.1",
      ];
      tls.native = Some(connector(&alpn, self.identity.as_ref())?);
      if let Some(proxy_tls) = &mut proxy_tls {
        proxy_tls.native = Some(connector(&["http/1.1"], None)?);
      }
    }
    #[cfg(feature = "http3")]
    let h3: Option<crate::dial::H3>;
    #[cfg(feature = "rustls")]
    {
      let mut store = rustls::RootCertStore::empty();
      #[cfg(feature = "webpki-roots")]
      if self.bundled_roots {
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
      }
      #[cfg(feature = "native-roots")]
      if self.bundled_roots {
        for der in rustls_native_certs::load_native_certs().certs {
          let _ = store.add(der);
        }
      }
      for der in &self.roots {
        store.add(rustls::pki_types::CertificateDer::from(der.clone())).map_err(|e| Error::Tls(e.to_string()))?;
      }
      let provider = if self.post_quantum { fibre_tls::crypto_provider() } else { fibre_tls::classical_crypto_provider() };
      let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_root_certificates(store);
      if let Some(proxy_tls) = &mut proxy_tls {
        let mut config = builder.clone().with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        proxy_tls.rustls = Some(Arc::new(config));
      }
      let mut config = match &self.identity {
        None => builder.with_no_client_auth(),
        Some((chain, key)) => {
          use rustls::pki_types::pem::PemObject;
          let chain = rustls::pki_types::CertificateDer::pem_slice_iter(chain).collect::<Result<Vec<_>, _>>().map_err(|e| Error::Tls(format!("client certificate chain: {e}")))?;
          if chain.is_empty() {
            return Err(Error::Tls("client certificate chain: no certificate".into()));
          }
          let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(key).map_err(|e| Error::Tls(format!("client key: {e}")))?;
          builder.with_client_auth_cert(chain, key).map_err(|e| Error::Tls(e.to_string()))?
        }
      };
      #[allow(unused_mut)]
      let mut alpn = Vec::new();
      #[cfg(feature = "http2")]
      alpn.push(b"h2".to_vec());
      #[cfg(feature = "http1")]
      alpn.push(b"http/1.1".to_vec());
      config.alpn_protocols = alpn;
      #[cfg(feature = "http3")]
      {
        let mut quic_tls = config.clone();
        quic_tls.alpn_protocols = vec![b"h3".to_vec()];
        // A clone shares the ticket store, and a ticket from a TLS-over-TCP session offered in a QUIC handshake is refused by some servers (quiche answers illegal_parameter).
        quic_tls.resumption = rustls::client::Resumption::default();
        let crypto = quinn_proto::crypto::rustls::QuicClientConfig::try_from(Arc::new(quic_tls)).map_err(|e| Error::Tls(e.to_string()))?;
        let mut quic = quinn_proto::ClientConfig::new(Arc::new(crypto));
        let mut transport = quinn_proto::TransportConfig::default();
        transport.max_concurrent_bidi_streams(quinn_proto::VarInt::from_u32(0));
        quic.transport_config(Arc::new(transport));
        h3 = Some(crate::dial::H3 { quic, prior_knowledge: self.h3_prior_knowledge, alt_svc: self.h3_alt_svc });
      }
      tls.rustls = Some(Arc::new(config));
    }
    #[cfg(all(feature = "http3", feature = "native-tls"))]
    let h3 = h3.filter(|_| tls.native.is_none());
    let pool = self.pool.unwrap_or_default();
    Ok(Arc::new(Inner {
      group: pool.group(settings),
      pool,
      dialer: Dialer {
        tls,
        proxy_tls,
        h2_prior_knowledge: self.h2_prior_knowledge,
        h2_keep_alive: self.h2_keep_alive_interval.map(|interval| (interval, self.h2_keep_alive_timeout)),
        proxies,
        user_agent: self.user_agent.to_str().unwrap_or(DEFAULT_USER_AGENT).to_owned(),
        connect_timeout: self.connect_timeout,
        #[cfg(feature = "http3")]
        h3,
      },
      timeout: self.timeout,
      user_agent: self.user_agent,
      redirects: self.redirects,
      decompress: self.decompress,
      default_headers: self.default_headers,
      max_response_size: self.max_response_size,
      #[cfg(feature = "cookies")]
      cookies: self.cookie_store.then(|| Arc::new(parking_lot::Mutex::new(cookie_store::CookieStore::default()))),
    }))
  }

  pub fn build_sync(self) -> Result<SyncClient, Error> {
    Ok(SyncClient { inner: self.inner()? })
  }

  pub fn build_async(self) -> Result<AsyncClient, Error> {
    Ok(AsyncClient { inner: self.inner()? })
  }
}

#[derive(Clone)]
pub struct SyncClient {
  inner: Arc<Inner>,
}

#[derive(Clone)]
pub struct AsyncClient {
  inner: Arc<Inner>,
}

pub struct Blocking;
pub struct Async;

macro_rules! verbs {
  ($mode:ty) => {
    pub fn get(&self, url: impl AsRef<str>) -> RequestBuilder<$mode> {
      self.request(Method::GET, url)
    }
    pub fn post(&self, url: impl AsRef<str>) -> RequestBuilder<$mode> {
      self.request(Method::POST, url)
    }
    pub fn put(&self, url: impl AsRef<str>) -> RequestBuilder<$mode> {
      self.request(Method::PUT, url)
    }
    pub fn patch(&self, url: impl AsRef<str>) -> RequestBuilder<$mode> {
      self.request(Method::PATCH, url)
    }
    pub fn delete(&self, url: impl AsRef<str>) -> RequestBuilder<$mode> {
      self.request(Method::DELETE, url)
    }
    pub fn head(&self, url: impl AsRef<str>) -> RequestBuilder<$mode> {
      self.request(Method::HEAD, url)
    }
    pub fn request(&self, method: Method, url: impl AsRef<str>) -> RequestBuilder<$mode> {
      RequestBuilder::new(self.inner.clone(), method, url.as_ref())
    }
  };
}

impl SyncClient {
  pub fn new() -> Self {
    ClientBuilder::default().build_sync().expect("default client configuration is valid")
  }

  pub fn builder() -> ClientBuilder {
    ClientBuilder::default()
  }

  pub fn to_async(self) -> AsyncClient {
    AsyncClient { inner: self.inner }
  }

  verbs!(Blocking);
}

impl Default for SyncClient {
  fn default() -> Self {
    Self::new()
  }
}

impl AsyncClient {
  pub fn new() -> Self {
    ClientBuilder::default().build_async().expect("default client configuration is valid")
  }

  pub fn builder() -> ClientBuilder {
    ClientBuilder::default()
  }

  pub fn to_sync(self) -> SyncClient {
    SyncClient { inner: self.inner }
  }

  verbs!(Async);
}

impl Default for AsyncClient {
  fn default() -> Self {
    Self::new()
  }
}

pub struct RequestBuilder<M> {
  inner: Arc<Inner>,
  method: Method,
  uri: Result<Uri, Error>,
  headers: HeaderMap,
  body: ReqBody,
  timeout: Option<Duration>,
  error: Option<Error>,
  protocol: Option<String>,
  _mode: PhantomData<M>,
}

impl<M> RequestBuilder<M> {
  fn new(inner: Arc<Inner>, method: Method, url: &str) -> Self {
    let uri = url.parse::<Uri>().map_err(|e| Error::Url(e.to_string()));
    let timeout = inner.timeout;
    Self { inner, method, uri, headers: HeaderMap::new(), body: ReqBody::Full(Bytes::new()), timeout, error: None, protocol: None, _mode: PhantomData }
  }

  /// Sends the request as an extended CONNECT carrying `:protocol`, such as `websocket` (RFC 8441, RFC 9220), and makes its method CONNECT. It needs HTTP/2 or HTTP/3 and the async client. After a 2xx the response body carries the server's bytes and the request body yours, for as long as the stream stays open.
  pub fn protocol(mut self, protocol: &str) -> Self {
    self.method = Method::CONNECT;
    self.protocol = Some(protocol.to_owned());
    self
  }

  pub fn header(mut self, name: &str, value: &str) -> Self {
    match (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
      (Ok(n), Ok(v)) => {
        self.headers.append(n, v);
      }
      _ => self.error = Some(Error::Protocol(format!("invalid header {name}"))),
    }
    self
  }

  /// Sets `Authorization` to HTTP Basic credentials (RFC 7617), replacing any already set. No password sends an empty one.
  pub fn basic_auth(mut self, username: &str, password: Option<&str>) -> Self {
    let credentials = crate::proxy::base64(format!("{username}:{}", password.unwrap_or("")).as_bytes());
    match HeaderValue::from_str(&format!("Basic {credentials}")) {
      Ok(mut value) => {
        value.set_sensitive(true);
        self.headers.insert(http::header::AUTHORIZATION, value);
      }
      Err(_) => self.error = Some(Error::Protocol("invalid header authorization".into())),
    }
    self
  }

  /// Appends `pairs` to the URL's query, form-encoded.
  pub fn query<K: AsRef<str>, V: AsRef<str>>(mut self, pairs: &[(K, V)]) -> Self {
    if pairs.is_empty() {
      return self;
    }
    if let Ok(uri) = &self.uri {
      let mut parts = uri.clone().into_parts();
      let (path, existing) = match parts.path_and_query.as_ref() {
        Some(pq) => (pq.path().to_owned(), pq.query().map(str::to_owned)),
        None => ("/".to_owned(), None),
      };
      let mut query = existing.unwrap_or_default();
      for (k, v) in pairs {
        if !query.is_empty() {
          query.push('&');
        }
        form_encode(k.as_ref(), &mut query);
        query.push('=');
        form_encode(v.as_ref(), &mut query);
      }
      self.uri = format!("{path}?{query}")
        .parse()
        .map_err(|e: http::uri::InvalidUri| Error::Url(e.to_string()))
        .and_then(|pq| {
          parts.path_and_query = Some(pq);
          Uri::from_parts(parts).map_err(|e| Error::Url(e.to_string()))
        });
    }
    self
  }

  /// An `application/x-www-form-urlencoded` body of `pairs`.
  pub fn form<K: AsRef<str>, V: AsRef<str>>(mut self, pairs: &[(K, V)]) -> Self {
    let mut encoded = String::new();
    for (k, v) in pairs {
      if !encoded.is_empty() {
        encoded.push('&');
      }
      form_encode(k.as_ref(), &mut encoded);
      encoded.push('=');
      form_encode(v.as_ref(), &mut encoded);
    }
    self.body = ReqBody::Full(Bytes::from(encoded));
    if !self.headers.contains_key(http::header::CONTENT_TYPE) {
      self.headers.insert(http::header::CONTENT_TYPE, HeaderValue::from_static("application/x-www-form-urlencoded"));
    }
    self
  }

  pub fn body(mut self, body: impl Into<Bytes>) -> Self {
    self.body = ReqBody::Full(body.into());
    self
  }

  #[cfg(feature = "json")]
  pub fn json<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Self {
    match serde_json::to_vec(value) {
      Ok(v) => {
        self.body = ReqBody::Full(Bytes::from(v));
        if !self.headers.contains_key(http::header::CONTENT_TYPE) {
          self.headers.insert(http::header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
      }
      Err(e) => self.error = Some(Error::Decode(e.to_string())),
    }
    self
  }

  pub fn timeout(mut self, timeout: Duration) -> Self {
    self.timeout = Some(timeout);
    self
  }

  fn prepare(self) -> Result<Prepared, Error> {
    if let Some(e) = self.error {
      return Err(e);
    }
    let mut headers = self.headers;
    let uri = take_credentials(self.uri?, &mut headers)?;
    let key = Key::for_target(&uri, &self.inner.dialer.proxies, &self.inner.group)?;
    for name in self.inner.default_headers.keys() {
      if !headers.contains_key(name) {
        for value in self.inner.default_headers.get_all(name) {
          headers.append(name.clone(), value.clone());
        }
      }
    }
    if !headers.contains_key(USER_AGENT) {
      headers.insert(USER_AGENT, self.inner.user_agent.clone());
    }
    let caller_encoding = headers.contains_key(http::header::ACCEPT_ENCODING);
    // Part of an encoded body cannot be decoded, so a range is asked for as it is.
    let decode = self.inner.decompress && !caller_encoding && !headers.contains_key(http::header::RANGE);
    if decode {
      if let Some(accept) = crate::decode::accept_encoding() {
        headers.insert(http::header::ACCEPT_ENCODING, HeaderValue::from_static(accept));
      }
    }
    let sends_body = match &self.body {
      _ if self.protocol.is_some() => true,
      ReqBody::Full(b) => !b.is_empty() || matches!(self.method, Method::POST | Method::PUT | Method::PATCH),
      _ => {
        if matches!(self.method, Method::GET | Method::HEAD | Method::DELETE | Method::OPTIONS) {
          return Err(Error::Protocol(format!("a streamed body needs a method that carries one, not {}", self.method)));
        }
        true
      }
    };
    if sends_body && self.protocol.is_none() && !headers.contains_key(CONTENT_LENGTH) {
      if let Some(n) = self.body.length() {
        headers.insert(CONTENT_LENGTH, HeaderValue::from(n));
      }
    }
    let deadline = self.timeout.map(|t| crate::after(Instant::now(), t));
    let caller_cookie = headers.contains_key(http::header::COOKIE);
    Ok(Prepared { inner: self.inner, method: self.method, uri, headers, body: self.body, sends_body, key, deadline, decode, caller_cookie, protocol: self.protocol })
  }
}

/// `uri` without its userinfo, which goes into `Authorization` as Basic credentials unless that is set already.
fn take_credentials(uri: Uri, headers: &mut HeaderMap) -> Result<Uri, Error> {
  let Some((userinfo, host)) = uri.authority().and_then(|a| a.as_str().rsplit_once('@')) else { return Ok(uri) };
  if !headers.contains_key(http::header::AUTHORIZATION) {
    let mut value = HeaderValue::from_str(&crate::proxy::basic(userinfo)).map_err(|e| Error::Url(e.to_string()))?;
    value.set_sensitive(true);
    headers.insert(http::header::AUTHORIZATION, value);
  }
  let authority = host.parse().map_err(|e: http::uri::InvalidUri| Error::Url(e.to_string()))?;
  let mut parts = uri.into_parts();
  parts.authority = Some(authority);
  Uri::from_parts(parts).map_err(|e| Error::Url(e.to_string()))
}

/// `application/x-www-form-urlencoded`: unreserved bytes as they are, space as `+`, the rest as `%XX`.
fn form_encode(s: &str, out: &mut String) {
  for b in s.bytes() {
    match b {
      b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => out.push(b as char),
      b' ' => out.push('+'),
      _ => out.push_str(&format!("%{b:02X}")),
    }
  }
}

#[derive(Clone)]
struct Prepared {
  inner: Arc<Inner>,
  method: Method,
  uri: Uri,
  headers: HeaderMap,
  body: ReqBody,
  sends_body: bool,
  key: Key,
  deadline: Option<Instant>,
  /// Decode the response body by its `Content-Encoding`; off when the caller asked for an encoding themselves.
  decode: bool,
  /// The caller set `Cookie` themselves, so the store adds none.
  caller_cookie: bool,
  /// The `:protocol` of an extended CONNECT.
  protocol: Option<String>,
}

fn is_redirect(status: StatusCode) -> bool {
  matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

/// Whether a URL reference starts with a scheme (RFC 3986 section 3.1).
fn has_scheme(reference: &str) -> bool {
  let Some((scheme, _)) = reference.split_once(':') else { return false };
  scheme.starts_with(|c: char| c.is_ascii_alphabetic()) && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Resolves a `Location` against the URL that answered with it (RFC 3986 section 5.2).
fn resolve(base: &Uri, location: &str) -> Result<Uri, Error> {
  let bad = |e: String| Error::Url(format!("redirect to {location}: {e}"));
  let location = location.split_once('#').map_or(location, |(l, _)| l);
  if has_scheme(location) {
    return location.parse().map_err(|e: http::uri::InvalidUri| bad(e.to_string()));
  }
  let scheme = base.scheme_str().unwrap_or("http");
  let authority = base.authority().map(|a| a.as_str()).unwrap_or("");
  if let Some(rest) = location.strip_prefix("//") {
    return format!("{scheme}://{rest}").parse().map_err(|e: http::uri::InvalidUri| bad(e.to_string()));
  }
  let (reference, query) = match location.split_once('?') {
    Some((p, q)) => (p, Some(q)),
    None => (location, None),
  };
  let merged = if reference.starts_with('/') {
    reference.to_owned()
  } else if reference.is_empty() {
    base.path().to_owned()
  } else {
    let dir = base.path().rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    format!("{dir}/{reference}")
  };
  let mut out: Vec<&str> = Vec::new();
  for segment in merged.split('/').skip(1) {
    match segment {
      "." => {}
      ".." => {
        out.pop();
      }
      s => out.push(s),
    }
  }
  let mut path = format!("/{}", out.join("/"));
  if (merged.ends_with("/.") || merged.ends_with("/..")) && !path.ends_with('/') {
    path.push('/');
  }
  let query = match query {
    Some(q) => format!("?{q}"),
    None if reference.is_empty() => base.query().map(|q| format!("?{q}")).unwrap_or_default(),
    None => String::new(),
  };
  format!("{scheme}://{authority}{path}{query}").parse().map_err(|e: http::uri::InvalidUri| bad(e.to_string()))
}

impl Prepared {
  /// The request a redirect asks for, or `None` when `status` is not one to follow.
  fn redirected(&self, status: StatusCode, headers: &HeaderMap, hops: usize) -> Result<Option<Prepared>, Error> {
    if self.inner.redirects == 0 || !is_redirect(status) {
      return Ok(None);
    }
    let Some(location) = headers.get(http::header::LOCATION).and_then(|v| v.to_str().ok()) else { return Ok(None) };
    if hops >= self.inner.redirects {
      return Err(Error::TooManyRedirects);
    }
    let Ok(uri) = resolve(&self.uri, location) else { return Ok(None) };
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
      return Ok(None);
    }
    let to_get = match status.as_u16() {
      303 => self.method != Method::HEAD,
      301 | 302 => self.method == Method::POST,
      _ => false,
    };
    if !to_get && self.sends_body && !self.body.replayable() {
      return Ok(None);
    }
    let mut next = self.clone();
    if to_get {
      next.method = Method::GET;
      next.body = ReqBody::Full(Bytes::new());
      next.sends_body = false;
      for name in [CONTENT_LENGTH, http::header::CONTENT_TYPE, http::header::CONTENT_ENCODING, http::header::TRANSFER_ENCODING] {
        next.headers.remove(name);
      }
    }
    if !crate::pool::same_origin(&uri, &self.uri) {
      for name in [http::header::AUTHORIZATION, http::header::COOKIE, http::header::PROXY_AUTHORIZATION, http::header::HOST] {
        next.headers.remove(name);
      }
      next.caller_cookie = false;
    }
    next.uri = take_credentials(uri, &mut next.headers)?;
    next.key = Key::for_target(&next.uri, &self.inner.dialer.proxies, &self.inner.group)?;
    Ok(Some(next))
  }

  /// The decoder for this response, taking `Content-Encoding` and `Content-Length` off its headers when there is one.
  fn decoder(&self, headers: &mut HeaderMap) -> Option<crate::decode::Decoder> {
    if !self.decode || self.method == Method::HEAD {
      return None;
    }
    let value = headers.get(http::header::CONTENT_ENCODING)?.to_str().ok()?;
    let decoder = crate::decode::Decoder::for_encoding(value)?;
    headers.remove(http::header::CONTENT_ENCODING);
    headers.remove(CONTENT_LENGTH);
    Some(decoder)
  }

  fn head(&self, proto: Proto) -> RequestHead {
    let version = match proto {
      Proto::H1 => Version::HTTP_11,
      Proto::H2 => Version::HTTP_2,
      Proto::H3 => Version::HTTP_3,
    };
    let mut headers = self.headers.clone();
    if let Some(auth) = self.key.forwarded().and_then(|p| p.authorization()) {
      if let Ok(v) = HeaderValue::from_str(&auth) {
        headers.insert(http::header::PROXY_AUTHORIZATION, v);
      }
    }
    #[cfg(feature = "cookies")]
    if !self.caller_cookie {
      if let Some(value) = self.stored_cookies() {
        headers.insert(http::header::COOKIE, value);
      }
    }
    let mut head = RequestHead::new(self.method.clone(), self.uri.clone(), version, headers);
    head.protocol = self.protocol.clone();
    head.streamed = self.sends_body && self.body.length().is_none();
    head
  }

  #[cfg(feature = "cookies")]
  fn stored_cookies(&self) -> Option<HeaderValue> {
    let store = self.inner.cookies.as_ref()?;
    let url = url::Url::parse(&self.uri.to_string()).ok()?;
    let store = store.lock();
    let pairs: Vec<String> = store.get_request_values(&url).map(|(name, value)| format!("{name}={value}")).collect();
    if pairs.is_empty() {
      return None;
    }
    HeaderValue::from_str(&pairs.join("; ")).ok()
  }

  /// Records the response's `Alt-Svc` for its origin when HTTP/3 alternatives are followed.
  fn note_alt_svc(&self, headers: &HeaderMap) {
    #[cfg(feature = "http3")]
    if self.inner.dialer.h3.as_ref().is_some_and(|h3| h3.alt_svc) {
      self.inner.pool.alt_svc(&self.key, headers);
    }
    #[cfg(not(feature = "http3"))]
    let _ = headers;
  }

  /// Keeps the response's `Set-Cookie` values when the client has a store.
  fn remember(&self, headers: &HeaderMap) {
    #[cfg(feature = "cookies")]
    if let Some(store) = self.inner.cookies.as_ref() {
      let Ok(url) = url::Url::parse(&self.uri.to_string()) else { return };
      let cookies = headers
        .get_all(http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| cookie_store::RawCookie::parse(v.to_owned()).ok());
      store.lock().store_response_cookies(cookies, &url);
    }
    #[cfg(not(feature = "cookies"))]
    let _ = headers;
  }

  fn idempotent(&self) -> bool {
    matches!(self.method, Method::GET | Method::HEAD | Method::OPTIONS | Method::PUT | Method::DELETE | Method::TRACE)
  }

  /// Whether a failed attempt may be sent again on another connection.
  fn retry(&self, error: &Error, lease: &Lease, saw_head: bool) -> bool {
    if saw_head || (self.sends_body && !self.body.replayable()) {
      return false;
    }
    match error {
      Error::Refused => true,
      Error::Closed | Error::Io(_) => lease.reused && self.idempotent(),
      _ => false,
    }
  }
}

impl Attempt {
  fn again(error: Error) -> Self {
    Attempt::Retry { stale: !matches!(error, Error::Refused), error }
  }
}

enum Attempt {
  Done(Response<BodyState>),
  /// The request failed on a connection and may be sent once more on another. `stale` when the connection turned out closed, which other idle ones may be too.
  Retry { error: Error, stale: bool },
  /// The connection had no room. Waiting for room does not count as an attempt.
  Requeue,
  Fail(Error),
}

impl RequestBuilder<Blocking> {
  /// A body read from `reader`, `length` bytes long when known. With no length it goes out chunked over HTTP/1.1.
  pub fn body_reader(mut self, reader: impl std::io::Read + Send + 'static, length: Option<u64>) -> Self {
    self.body = ReqBody::Reader(Arc::new(parking_lot::Mutex::new(Some(Box::new(reader)))), length);
    self
  }

  pub fn send(self) -> Result<Response<SyncBody>, Error> {
    let mut req = self.prepare()?;
    let mut hops = 0;
    loop {
      let response = send_once_sync(&req)?;
      req.remember(response.headers());
      match req.redirected(response.status(), response.headers(), hops)? {
        Some(next) => {
          response.into_body().drain_sync(REDIRECT_DRAIN);
          req = next;
          hops += 1;
        }
        None => return Ok(response.map_body(SyncBody::from_state)),
      }
    }
  }
}

fn send_once_sync(req: &Prepared) -> Result<Response<BodyState>, Error> {
  {
    let mut attempts = 0;
    let mut fresh = false;
    let mut failed = Error::Closed;
    while attempts < ATTEMPTS {
      let lease = req.inner.pool.checkout_sync(&req.key, &req.inner.dialer, req.deadline, fresh)?;
      match attempt_sync(req, lease) {
        Attempt::Done(r) => return Ok(r),
        Attempt::Retry { error, stale } => {
          attempts += 1;
          failed = error;
          fresh = stale;
        }
        Attempt::Requeue if req.deadline.is_some_and(|d| Instant::now() >= d) => return Err(Error::Timeout),
        Attempt::Requeue => {}
        Attempt::Fail(e) => return Err(e),
      }
    }
    Err(failed)
  }
}

impl RequestBuilder<Async> {
  /// A body from `stream`, `length` bytes long when known. With no length it goes out chunked over HTTP/1.1.
  pub fn body_stream(mut self, stream: impl futures_core::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static, length: Option<u64>) -> Self {
    self.body = ReqBody::Stream(Arc::new(parking_lot::Mutex::new(Some(Box::pin(stream)))), length);
    self
  }

  pub async fn send(self) -> Result<Response<AsyncBody>, Error> {
    let mut req = self.prepare()?;
    let mut hops = 0;
    loop {
      let response = send_once_async(&req).await?;
      req.remember(response.headers());
      match req.redirected(response.status(), response.headers(), hops)? {
        Some(next) => {
          response.into_body().drain_async(REDIRECT_DRAIN).await;
          req = next;
          hops += 1;
        }
        None => return Ok(response.map_body(AsyncBody::from_state)),
      }
    }
  }
}

async fn send_once_async(req: &Prepared) -> Result<Response<BodyState>, Error> {
  {
    let mut attempts = 0;
    let mut fresh = false;
    let mut failed = Error::Closed;
    while attempts < ATTEMPTS {
      let lease = req.inner.pool.checkout_async(&req.key, &req.inner.dialer, req.deadline, fresh).await?;
      match attempt_async(req, lease).await {
        Attempt::Done(r) => return Ok(r),
        Attempt::Retry { error, stale } => {
          attempts += 1;
          failed = error;
          fresh = stale;
        }
        Attempt::Requeue if req.deadline.is_some_and(|d| Instant::now() >= d) => return Err(Error::Timeout),
        Attempt::Requeue => {}
        Attempt::Fail(e) => return Err(e),
      }
    }
    Err(failed)
  }
}

fn opened(req: &Prepared, lease: Lease, result: Result<crate::engine::ExchangeId, OpenError>) -> Result<(Lease, crate::engine::ExchangeId), Attempt> {
  match result {
    Ok(id) => Ok((lease, id)),
    Err(OpenError::Full) | Err(OpenError::GoingAway) => {
      lease.release();
      Err(Attempt::Requeue)
    }
    Err(_) => {
      let retry = lease.reused || !req.sends_body;
      lease.release();
      Err(if retry { Attempt::Retry { error: Error::Closed, stale: true } } else { Attempt::Fail(Error::Closed) })
    }
  }
}

fn on_event(req: &Prepared, lease: Lease, id: crate::engine::ExchangeId, event: Result<Event, Error>) -> Result<(Lease, Option<Attempt>), Attempt> {
  match event {
    Ok(Event::Head(_)) => unreachable!("the caller handles the head"),
    Ok(Event::Informational(_)) | Ok(Event::Data(_)) | Ok(Event::Trailers(_)) | Ok(Event::Writable) => Ok((lease, None)),
    Ok(Event::End) => {
      lease.release();
      Err(Attempt::Fail(Error::Protocol("response ended before its head".into())))
    }
    Ok(Event::Reset(e)) | Err(e) => {
      let retry = req.retry(&e, &lease, false);
      lease.conn.reset(id);
      lease.release();
      Err(if retry { Attempt::again(e) } else { Attempt::Fail(e) })
    }
  }
}

/// What a streamed body still owes the length its request states.
struct Left(Option<u64>);

impl Left {
  fn of(req: &Prepared) -> Self {
    Left(req.headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()))
  }

  /// Counts a piece of `n` bytes, 0 at the end.
  fn take(&mut self, n: usize) -> Result<(), Error> {
    let Some(left) = &mut self.0 else { return Ok(()) };
    match left.checked_sub(n as u64) {
      Some(0) if n == 0 => {}
      Some(rest) if n > 0 => *left = rest,
      Some(rest) => return Err(Error::Protocol(format!("the request body ended {rest} bytes before its content-length"))),
      None => return Err(Error::Protocol("the request body is longer than its content-length".into())),
    }
    Ok(())
  }
}

fn send_request_body_sync(req: &Prepared, lease: &Lease, id: crate::engine::ExchangeId) -> Result<(), Error> {
  match &req.body {
    ReqBody::Full(b) => lease.conn.send_body_sync(id, b.clone(), true, req.deadline).map(|_| ()),
    ReqBody::Reader(slot, _) => {
      let mut reader = slot.lock().take().ok_or_else(|| Error::Protocol("the request body was already read".into()))?;
      let mut buf = vec![0u8; BODY_CHUNK];
      let mut left = Left::of(req);
      loop {
        let n = reader.read(&mut buf)?;
        left.take(n)?;
        if !lease.conn.send_body_sync(id, Bytes::copy_from_slice(&buf[..n]), n == 0, req.deadline)? || n == 0 {
          return Ok(());
        }
      }
    }
    ReqBody::Stream(..) => Err(Error::Protocol("a stream body needs the async client".into())),
  }
}

/// An extended CONNECT's body, sent while its response is read. A failure resets the exchange, which ends the response too.
async fn stream_request_body(conn: Arc<crate::conn::Conn>, id: crate::engine::ExchangeId, body: ReqBody) {
  let sent: Result<(), Error> = async {
    match body {
      ReqBody::Full(b) => conn.send_body_async(id, b, true, None).await.map(|_| ()),
      ReqBody::Stream(slot, _) => {
        let mut stream = slot.lock().take().ok_or_else(|| Error::Protocol("the request body was already read".into()))?;
        loop {
          match std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            Some(Ok(chunk)) if chunk.is_empty() => {}
            Some(Ok(chunk)) => {
              if !conn.send_body_async(id, chunk, false, None).await? {
                return Ok(());
              }
            }
            Some(Err(e)) => return Err(e.into()),
            None => return conn.send_body_async(id, Bytes::new(), true, None).await.map(|_| ()),
          }
        }
      }
      ReqBody::Reader(..) => Err(Error::Protocol("a reader body needs the blocking client".into())),
    }
  }
  .await;
  if sent.is_err() {
    conn.reset(id);
  }
}

/// What is left of a streamed body whose response began while it had nothing to send.
struct Rest {
  stream: BodyStream,
  left: Left,
}

/// Sends the request body. Gives back the rest of a streamed one once its response has begun and the stream has nothing ready: the caller reads the response and sends the rest beside it.
async fn send_request_body_async(req: &Prepared, lease: &Lease, id: crate::engine::ExchangeId) -> Result<Option<Rest>, Error> {
  match &req.body {
    ReqBody::Full(b) => lease.conn.send_body_async(id, b.clone(), true, req.deadline).await.map(|_| None),
    ReqBody::Stream(slot, _) => {
      let mut stream = slot.lock().take().ok_or_else(|| Error::Protocol("the request body was already read".into()))?;
      let mut left = Left::of(req);
      loop {
        let next = {
          let mut begun = std::pin::pin!(lease.conn.answer_begun_async(id, req.deadline));
          std::future::poll_fn(|cx| match stream.as_mut().poll_next(cx) {
            std::task::Poll::Ready(item) => std::task::Poll::Ready(Ok(Some(item))),
            std::task::Poll::Pending => begun.as_mut().poll(cx).map(|begun| begun.map(|()| None)),
          })
          .await?
        };
        match next {
          None => return Ok(Some(Rest { stream, left })),
          Some(Some(Ok(chunk))) if chunk.is_empty() => {}
          Some(Some(Ok(chunk))) => {
            left.take(chunk.len())?;
            if !lease.conn.send_body_async(id, chunk, false, req.deadline).await? {
              return Ok(None);
            }
          }
          Some(Some(Err(e))) => return Err(e.into()),
          Some(None) => {
            left.take(0)?;
            return lease.conn.send_body_async(id, Bytes::new(), true, req.deadline).await.map(|_| None);
          }
        }
      }
    }
    ReqBody::Reader(..) => Err(Error::Protocol("a reader body needs the blocking client".into())),
  }
}

/// The rest of a streamed body, sent while its response is read. A failure resets the exchange, which ends the response too.
async fn send_rest_of_body(conn: Arc<crate::conn::Conn>, id: crate::engine::ExchangeId, rest: Rest, deadline: Option<Instant>) {
  let Rest { mut stream, mut left } = rest;
  let sent: Result<(), Error> = async {
    loop {
      match std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        Some(Ok(chunk)) if chunk.is_empty() => {}
        Some(Ok(chunk)) => {
          left.take(chunk.len())?;
          if !conn.send_body_async(id, chunk, false, deadline).await? {
            return Ok(());
          }
        }
        Some(Err(e)) => return Err(e.into()),
        None => {
          left.take(0)?;
          return conn.send_body_async(id, Bytes::new(), true, deadline).await.map(|_| ());
        }
      }
    }
  }
  .await;
  if sent.is_err() {
    conn.reset(id);
  }
}

fn attempt_sync(req: &Prepared, lease: Lease) -> Attempt {
  if req.protocol.is_some() {
    lease.release();
    return Attempt::Fail(Error::Protocol("an extended CONNECT needs the async client".into()));
  }
  let head = req.head(lease.conn.proto);
  let result = lease.conn.open_sync(head);
  let (lease, id) = match opened(req, lease, result) {
    Ok(pair) => pair,
    Err(a) => return a,
  };
  if req.sends_body {
    if let Err(e) = send_request_body_sync(req, &lease, id) {
      let retry = req.retry(&e, &lease, false);
      lease.conn.reset(id);
      lease.release();
      return if retry { Attempt::again(e) } else { Attempt::Fail(e) };
    }
  }
  let mut lease = lease;
  let mut queued = std::collections::VecDeque::new();
  loop {
    let event = match queued.pop_front() {
      Some(event) => Ok(event),
      None => match lease.conn.next_events_sync(id, req.deadline) {
        Ok(events) => {
          queued = events;
          continue;
        }
        Err(e) => Err(e),
      },
    };
    if let Ok(Event::Head(_)) = &event {
      let Ok(Event::Head(mut head)) = event else { unreachable!() };
      req.note_alt_svc(&head.headers);
      let decoder = req.decoder(&mut head.headers);
      let state = BodyState::new(lease, id, req.deadline, req.method == Method::HEAD, decoder, req.inner.max_response_size, queued);
      return Attempt::Done(Response::new(head.status, head.version, head.headers, state));
    }
    match on_event(req, lease, id, event) {
      Ok((l, None)) => lease = l,
      Ok((_, Some(a))) => return a,
      Err(a) => return a,
    }
  }
}

async fn attempt_async(req: &Prepared, lease: Lease) -> Attempt {
  if req.protocol.is_some() && lease.conn.proto == Proto::H1 {
    lease.release();
    return Attempt::Fail(Error::Protocol("an extended CONNECT needs HTTP/2 or HTTP/3".into()));
  }
  let head = req.head(lease.conn.proto);
  let result = lease.conn.open_async(head).await;
  let (mut lease, id) = match opened(req, lease, result) {
    Ok(pair) => pair,
    Err(a) => return a,
  };
  let mut upload = None;
  let mut unanswered = Unanswered { conn: lease.conn.clone(), id, armed: true };
  if req.protocol.is_some() {
    upload = Some(Upload(tokio::spawn(stream_request_body(lease.conn.clone(), id, req.body.clone()))));
  } else if req.sends_body {
    match send_request_body_async(req, &lease, id).await {
      Ok(None) => {}
      Ok(Some(rest)) => upload = Some(Upload(tokio::spawn(send_rest_of_body(lease.conn.clone(), id, rest, req.deadline)))),
      Err(e) => {
        let retry = req.retry(&e, &lease, false);
        lease.conn.reset(id);
        lease.release();
        return if retry { Attempt::again(e) } else { Attempt::Fail(e) };
      }
    }
  }
  let mut queued = std::collections::VecDeque::new();
  loop {
    let event = match queued.pop_front() {
      Some(event) => Ok(event),
      None => match lease.conn.next_events_async(id, req.deadline).await {
        Ok(events) => {
          queued = events;
          continue;
        }
        Err(e) => Err(e),
      },
    };
    if let Ok(Event::Head(_)) = &event {
      let Ok(Event::Head(mut head)) = event else { unreachable!() };
      req.note_alt_svc(&head.headers);
      let decoder = req.decoder(&mut head.headers);
      unanswered.armed = false;
      let state = BodyState::new(lease, id, req.deadline, req.method == Method::HEAD, decoder, req.inner.max_response_size, queued).with_upload(upload);
      return Attempt::Done(Response::new(head.status, head.version, head.headers, state));
    }
    match on_event(req, lease, id, event) {
      Ok((l, None)) => lease = l,
      Ok((_, Some(a))) => return a,
      Err(a) => return a,
    }
  }
}

/// Resets an exchange whose caller went away before its response head, as when the request's future is dropped. From the head on, the body resets it.
struct Unanswered {
  conn: Arc<crate::conn::Conn>,
  id: crate::engine::ExchangeId,
  armed: bool,
}

impl Drop for Unanswered {
  fn drop(&mut self) {
    if self.armed {
      self.conn.reset(self.id);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::resolve;

  #[test]
  fn resolve_follows_rfc_3986_section_5_4_1() {
    let base: http::Uri = "http://a/b/c/d;p?q".parse().unwrap();
    let cases = [
      ("g", "http://a/b/c/g"),
      ("./g", "http://a/b/c/g"),
      ("g/", "http://a/b/c/g/"),
      ("/g", "http://a/g"),
      ("//g", "http://g/"),
      ("?y", "http://a/b/c/d;p?y"),
      ("g?y", "http://a/b/c/g?y"),
      ("", "http://a/b/c/d;p?q"),
      (".", "http://a/b/c/"),
      ("./", "http://a/b/c/"),
      ("..", "http://a/b/"),
      ("../", "http://a/b/"),
      ("../g", "http://a/b/g"),
      ("../..", "http://a/"),
      ("../../", "http://a/"),
      ("../../g", "http://a/g"),
      ("../../../g", "http://a/g"),
      ("/./g", "http://a/g"),
      ("/../g", "http://a/g"),
      ("https://other.test/x", "https://other.test/x"),
      ("g#s", "http://a/b/c/g"),
      ("#s", "http://a/b/c/d;p?q"),
      ("g?y/./x", "http://a/b/c/g?y/./x"),
      ("./g:h", "http://a/b/c/g:h"),
    ];
    for (reference, expected) in cases {
      assert_eq!(resolve(&base, reference).unwrap().to_string(), expected, "{reference}");
    }
  }
}
