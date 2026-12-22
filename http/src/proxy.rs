//! Proxies: which requests go through one and the `CONNECT` or SOCKS5 tunnel through it.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};

use crate::Error;
use crate::wait::Interest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
  Http,
  /// HTTP over TLS to the proxy.
  Https,
  /// SOCKS5 (RFC 1928), given an address looked up here.
  Socks5,
  /// SOCKS5, given the name to look up itself.
  Socks5h,
}

/// A proxy at `[http|https|socks5|socks5h]://[user:pass@]host[:port]`. No scheme is `http`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Proxy {
  pub(crate) kind: Kind,
  pub(crate) host: String,
  pub(crate) port: u16,
  /// The user and the password, percent-decoded.
  credentials: Option<(Vec<u8>, Vec<u8>)>,
}

/// The credentials are left out.
impl std::fmt::Debug for Proxy {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Proxy").field("kind", &self.kind).field("host", &self.host).field("port", &self.port).finish_non_exhaustive()
  }
}

impl Proxy {
  /// The error never quotes `url`, which may hold a password.
  pub fn parse(url: &str) -> Result<Proxy, Error> {
    Proxy::read(url).map_err(|why| Error::Url(format!("proxy: {why}")))
  }

  fn read(url: &str) -> Result<Proxy, &'static str> {
    let (scheme, rest) = url.trim().split_once("://").unwrap_or(("http", url.trim()));
    let (kind, default_port) = match scheme.to_ascii_lowercase().as_str() {
      "http" => (Kind::Http, 80),
      "https" => (Kind::Https, 443),
      "socks5" => (Kind::Socks5, 1080),
      "socks5h" => (Kind::Socks5h, 1080),
      _ => return Err("the scheme is not http, https, socks5 or socks5h"),
    };
    let rest = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (userinfo, hostport) = match rest.rsplit_once('@') {
      Some((u, h)) => (Some(u), h),
      None => (None, rest),
    };
    let (host, port) = match hostport.strip_prefix('[') {
      Some(v6) => {
        let (h, after) = v6.split_once(']').ok_or("unclosed [")?;
        (h, after.strip_prefix(':'))
      }
      None => match hostport.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (hostport, None),
      },
    };
    if host.is_empty() {
      return Err("no host");
    }
    let port = match port {
      Some(p) => p.parse().map_err(|_| "bad port")?,
      None => default_port,
    };
    let credentials = userinfo.map(credentials);
    if matches!(kind, Kind::Socks5 | Kind::Socks5h) && credentials.as_ref().is_some_and(|(u, p)| u.is_empty() || u.len() > 255 || p.len() > 255) {
      return Err("a SOCKS user is 1 to 255 bytes and a password at most 255");
    }
    Ok(Proxy { kind, host: host.to_owned(), port, credentials })
  }

  pub(crate) fn is_socks(&self) -> bool {
    matches!(self.kind, Kind::Socks5 | Kind::Socks5h)
  }

  /// The value of `Proxy-Authorization`.
  pub(crate) fn authorization(&self) -> Option<String> {
    self.credentials.as_ref().map(|(user, pass)| basic_value(user, pass))
  }
}

/// The user and password of a URL's userinfo.
fn credentials(userinfo: &str) -> (Vec<u8>, Vec<u8>) {
  let (user, pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
  (percent_decode(user), percent_decode(pass))
}

fn basic_value(user: &[u8], pass: &[u8]) -> String {
  format!("Basic {}", base64(&[user, b":", pass].concat()))
}

/// Basic credentials (RFC 7617) from a URL's userinfo.
pub(crate) fn basic(userinfo: &str) -> String {
  let (user, pass) = credentials(userinfo);
  basic_value(&user, &pass)
}

/// Hosts that bypass the proxy, from `NO_PROXY`.
#[derive(Debug, Clone, Default)]
pub(crate) struct NoProxy {
  all: bool,
  entries: Vec<String>,
}

impl NoProxy {
  pub(crate) fn parse(list: &str) -> NoProxy {
    let mut no = NoProxy::default();
    for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
      if entry == "*" {
        no.all = true;
      }
      no.entries.push(entry.trim_start_matches('.').trim_start_matches("*.").to_ascii_lowercase());
    }
    no
  }

  /// Whether `host` matches an entry: the same host, or a subdomain of a domain entry.
  pub(crate) fn matches(&self, host: &str) -> bool {
    if self.all {
      return true;
    }
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    self.entries.iter().any(|e| {
      let e = e.trim_start_matches('[').trim_end_matches(']');
      let e = match e.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
        _ => e,
      };
      host == e || host.ends_with(&format!(".{e}"))
    })
  }
}

/// The proxies a client sends through. One that does not parse is kept as its error, for the requests that would have gone through it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Proxies {
  pub http: Option<Result<Proxy, Error>>,
  pub https: Option<Result<Proxy, Error>>,
  pub no_proxy: NoProxy,
}

impl Proxies {
  /// From `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY`, read through `lookup`, lowercase first. Uppercase `HTTP_PROXY` is ignored when `REQUEST_METHOD` is set, since a CGI request can set it (httpoxy).
  pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Proxies {
    let get = |names: &[&'static str]| names.iter().find_map(|name| lookup(name).filter(|v| !v.trim().is_empty()).map(|v| (*name, v)));
    let proxy = |names: &[&'static str]| get(names).map(|(name, url)| Proxy::read(&url).map_err(|why| Error::Url(format!("{name}: {why}"))));
    let cgi = lookup("REQUEST_METHOD").is_some();
    Proxies {
      http: proxy(if cgi { &["http_proxy", "all_proxy", "ALL_PROXY"] } else { &["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] }),
      https: proxy(&["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]),
      no_proxy: NoProxy::parse(&get(&["no_proxy", "NO_PROXY"]).map(|(_, v)| v).unwrap_or_default()),
    }
  }

  pub(crate) fn from_env() -> Proxies {
    Proxies::from_lookup(|name| std::env::var(name).ok())
  }

  /// Whether any connection is TLS to a proxy.
  pub(crate) fn uses_tls(&self) -> bool {
    [&self.http, &self.https].into_iter().any(|p| matches!(p, Some(Ok(p)) if p.kind == Kind::Https))
  }

  /// The proxy for a request to `host`, if any.
  pub(crate) fn for_target(&self, https: bool, host: &str) -> Result<Option<&Proxy>, Error> {
    match if https { &self.https } else { &self.http } {
      Some(proxy) if !self.no_proxy.matches(host) => proxy.as_ref().map(Some).map_err(Clone::clone),
      _ => Ok(None),
    }
  }
}

fn connect_request(proxy: &Proxy, host: &str, port: u16, user_agent: &str) -> String {
  let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
  let mut request = format!("CONNECT {authority} HTTP/1.1\r\nhost: {authority}\r\nuser-agent: {user_agent}\r\n");
  if let Some(auth) = proxy.authorization() {
    request.push_str(&format!("proxy-authorization: {auth}\r\n"));
  }
  request.push_str("\r\n");
  request
}

fn connect_status(head: &[u8]) -> Result<(), Error> {
  let line = String::from_utf8_lossy(head);
  let status: u16 = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
  match status {
    200..=299 => Ok(()),
    407 => Err(Error::ProxyAuth),
    other => Err(Error::Protocol(format!("proxy refused CONNECT with {other}"))),
  }
}

/// The most a `CONNECT` reply's head may hold.
const MAX_REPLY: usize = 16 * 1024;

/// The reply a tunnel waits for next.
enum Reply {
  /// The head of the answer to `CONNECT`.
  Connect,
  /// The SOCKS authentication method. The request to send once that is settled.
  Method { login: Option<Vec<u8>>, request: Vec<u8> },
  Login { request: Vec<u8> },
  Request,
}

/// A tunnel being opened over a stream to the proxy that does not block.
pub(crate) struct Tunnel {
  out: Vec<u8>,
  sent: usize,
  input: Vec<u8>,
  reply: Reply,
}

/// Why a tunnel did not open.
pub(crate) struct Refusal {
  pub error: Error,
  /// The proxy could not reach the target, so another address of it is worth trying.
  pub unreachable: bool,
}

impl<E: Into<Error>> From<E> for Refusal {
  fn from(e: E) -> Self {
    Refusal { error: e.into(), unreachable: false }
  }
}

impl Tunnel {
  /// A tunnel to `addr` where the proxy is given an address looked up here and to `host` otherwise.
  pub(crate) fn new(proxy: &Proxy, host: &str, port: u16, addr: Option<SocketAddr>, user_agent: &str) -> Result<Self, Error> {
    let (out, reply) = if proxy.is_socks() {
      let request = socks_request(host, port, addr)?;
      match &proxy.credentials {
        None => (vec![5, 1, 0], Reply::Method { login: None, request }),
        Some((user, pass)) => {
          let login = [&[1, user.len() as u8][..], user, &[pass.len() as u8], pass].concat();
          (vec![5, 2, 0, 2], Reply::Method { login: Some(login), request })
        }
      }
    } else {
      (connect_request(proxy, host, port, user_agent).into_bytes(), Reply::Connect)
    };
    Ok(Self { out, sent: 0, input: Vec::new(), reply })
  }

  fn send(&mut self, out: Vec<u8>, reply: Reply) {
    *self = Self { out, sent: 0, input: Vec::new(), reply };
  }

  /// How much more of the reply to read, never past its end since the origin's bytes follow. An address of unknown kind, as some refusals carry, is left unread.
  fn wants(&self) -> usize {
    let whole = match self.reply {
      Reply::Connect if self.input.ends_with(b"\r\n\r\n") => self.input.len(),
      Reply::Connect => self.input.len() + 1,
      Reply::Method { .. } | Reply::Login { .. } => 2,
      Reply::Request => match self.input[..] {
        [_, _, _, 1, ..] => 4 + 4 + 2,
        [_, _, _, 4, ..] => 4 + 16 + 2,
        [_, _, _, 3, len, ..] => 5 + len as usize + 2,
        [_, _, _, 3] => 5,
        _ => 4,
      },
    };
    whole - self.input.len()
  }

  /// Does what can be done without waiting. Returns what to wait for, or `None` once the tunnel is open.
  pub(crate) fn advance(&mut self, stream: &mut (impl Read + Write)) -> Result<Option<Interest>, Refusal> {
    loop {
      while self.sent < self.out.len() {
        match stream.write(&self.out[self.sent..]) {
          Ok(n) => self.sent += n,
          Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Some(Interest::WRITE)),
          Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
          Err(e) => return Err(e.into()),
        }
      }
      match stream.flush() {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Some(Interest::WRITE)),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
        r => r?,
      }
      loop {
        let mut part = [0u8; 300];
        let wants = self.wants().min(part.len());
        if wants == 0 {
          break;
        }
        if self.input.len() > MAX_REPLY {
          return Err(Error::Protocol("proxy CONNECT reply head too large".into()).into());
        }
        match stream.read(&mut part[..wants]) {
          Ok(0) => return Err(Error::Protocol("proxy closed before the tunnel was open".into()).into()),
          Ok(n) => self.input.extend_from_slice(&part[..n]),
          Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Some(Interest::READ)),
          Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
          Err(e) => return Err(e.into()),
        }
      }
      match std::mem::replace(&mut self.reply, Reply::Connect) {
        Reply::Connect => {
          connect_status(&self.input)?;
          return Ok(None);
        }
        Reply::Method { login, request } => match (&self.input[..], login) {
          ([5, 0], _) => self.send(request, Reply::Request),
          ([5, 2], Some(login)) => self.send(login, Reply::Login { request }),
          ([5, 0xff], _) => return Err(Error::ProxyAuth.into()),
          _ => return Err(Error::Protocol("not a SOCKS5 proxy".into()).into()),
        },
        Reply::Login { request } => match self.input[1] {
          0 => self.send(request, Reply::Request),
          _ => return Err(Error::ProxyAuth.into()),
        },
        Reply::Request => {
          return match self.input[1] {
            0 => Ok(None),
            code => Err(Refusal { error: Error::Protocol(format!("SOCKS proxy could not connect: {}", socks_failure(code))), unreachable: true }),
          };
        }
      }
    }
  }
}

/// A SOCKS5 `CONNECT`.
fn socks_request(host: &str, port: u16, addr: Option<SocketAddr>) -> Result<Vec<u8>, Error> {
  let mut request = vec![5, 1, 0];
  match addr.map(|a| a.ip()).or_else(|| host.parse().ok()) {
    Some(IpAddr::V4(ip)) => {
      request.push(1);
      request.extend_from_slice(&ip.octets());
    }
    Some(IpAddr::V6(ip)) => {
      request.push(4);
      request.extend_from_slice(&ip.octets());
    }
    None => {
      let len = u8::try_from(host.len()).map_err(|_| Error::Url("a host over 255 bytes cannot go through a SOCKS proxy".into()))?;
      request.extend_from_slice(&[3, len]);
      request.extend_from_slice(host.as_bytes());
    }
  }
  request.extend_from_slice(&port.to_be_bytes());
  Ok(request)
}

/// The reply codes of RFC 1928 section 6.
fn socks_failure(code: u8) -> String {
  let known = match code {
    1 => "general failure",
    2 => "not allowed by its rules",
    3 => "network unreachable",
    4 => "host unreachable",
    5 => "connection refused",
    6 => "TTL expired",
    7 => "command not supported",
    8 => "address type not supported",
    _ => return format!("code {code}"),
  };
  known.into()
}

fn percent_decode(s: &str) -> Vec<u8> {
  let bytes = s.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    let digit = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
    if let (b'%', Some(high), Some(low)) = (bytes[i], digit(i + 1), digit(i + 2)) {
      out.push((high * 16 + low) as u8);
      i += 3;
      continue;
    }
    out.push(bytes[i]);
    i += 1;
  }
  out
}

pub(crate) fn base64(input: &[u8]) -> String {
  const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
  for chunk in input.chunks(3) {
    let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
    let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
    out.push(T[(n >> 18) as usize & 63] as char);
    out.push(T[(n >> 12) as usize & 63] as char);
    out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
    out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn proxy_urls_parse_with_credentials_and_ports() {
    let p = Proxy::parse("http://al%40ice:s3cr%3At@proxy.test:3128").unwrap();
    assert_eq!((p.host.as_str(), p.port), ("proxy.test", 3128));
    assert_eq!(p.authorization(), Some(format!("Basic {}", base64(b"al@ice:s3cr:t"))));
    let p = Proxy::parse("proxy.test").unwrap();
    assert_eq!((p.kind, p.host.as_str(), p.port, p.authorization()), (Kind::Http, "proxy.test", 80, None));
    let p = Proxy::parse("http://[::1]:8080/").unwrap();
    assert_eq!((p.host.as_str(), p.port), ("::1", 8080));
    for (url, kind, port) in [("https://p.test", Kind::Https, 443), ("SOCKS5://p.test", Kind::Socks5, 1080), ("socks5h://p.test:9?x", Kind::Socks5h, 9)] {
      let p = Proxy::parse(url).unwrap();
      assert_eq!((p.kind, p.host.as_str(), p.port), (kind, "p.test", port), "{url}");
    }
    let long = "x".repeat(256);
    for bad in ["socks4://p.test", "http://", "http://[::1", "http://p.test:99999", "socks5://:pw@p.test", &format!("socks5://{long}@p.test"), &format!("socks5://a:{long}@p.test")] {
      assert!(Proxy::parse(bad).is_err(), "{bad}");
    }
  }

  #[test]
  fn base64_matches_rfc_4648_vectors() {
    for (input, out) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
      assert_eq!(base64(input.as_bytes()), out);
    }
  }

  #[test]
  fn no_proxy_matches_hosts_and_subdomains() {
    let no = NoProxy::parse("example.com, .internal.test,10.0.0.1, [::1], localhost:8080");
    assert!(no.matches("example.com"));
    assert!(no.matches("api.example.com"));
    assert!(!no.matches("notexample.com"));
    assert!(no.matches("svc.internal.test"));
    assert!(no.matches("internal.test"));
    assert!(no.matches("10.0.0.1"));
    assert!(!no.matches("10.0.0.2"));
    assert!(no.matches("[::1]"));
    assert!(no.matches("localhost"));
    assert!(NoProxy::parse("*").matches("anything.test"));
    assert!(!NoProxy::parse("").matches("anything.test"));
  }

  #[test]
  fn environment_variables_pick_the_proxies() {
    let env = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string());
    let p = Proxies::from_lookup(env(&[("HTTP_PROXY", "http://h:1"), ("https_proxy", "http://s:2"), ("NO_PROXY", "skip.test")]));
    assert_eq!(p.for_target(false, "a.test").unwrap().map(|p| p.port), Some(1));
    assert_eq!(p.for_target(true, "a.test").unwrap().map(|p| p.port), Some(2));
    assert!(p.for_target(true, "skip.test").unwrap().is_none());
    let p = Proxies::from_lookup(env(&[("ALL_PROXY", "http://all:3")]));
    assert_eq!(p.for_target(false, "a.test").unwrap().map(|p| p.port), Some(3));
    assert_eq!(p.for_target(true, "a.test").unwrap().map(|p| p.port), Some(3));
    let p = Proxies::from_lookup(env(&[("HTTP_PROXY", "http://evil:1"), ("REQUEST_METHOD", "GET")]));
    assert!(p.for_target(false, "a.test").unwrap().is_none());
    let p = Proxies::from_lookup(env(&[("https_proxy", "ftp://s:2"), ("ALL_PROXY", "http://all:3"), ("no_proxy", "skip.test")]));
    assert!(p.for_target(true, "a.test").is_err(), "a bad value does not fall through to ALL_PROXY");
    assert!(p.for_target(true, "skip.test").unwrap().is_none());
    assert_eq!(p.for_target(false, "a.test").unwrap().map(|p| p.port), Some(3));
    let p = Proxies::from_lookup(env(&[("http_proxy", "http://ok:4"), ("REQUEST_METHOD", "GET")]));
    assert_eq!(p.for_target(false, "a.test").unwrap().map(|p| p.port), Some(4));
  }
}
