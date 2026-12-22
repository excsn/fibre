//! Connections by origin. The pool owns each one from its first connect to its close. Idle HTTP/1 connections wait for the next caller, the last used first. HTTP/2 and HTTP/3 connections are shared while they have room.
//!
//! A connection being opened belongs to the pool too. A caller moves it on while it waits for it and leaves it to the others when it gives up. Requests do all the work except closing connections that sat idle past their timeout, which a thread does. It runs only while the pool holds connections.
//!
//! An origin that advertised HTTP/3 with `Alt-Svc` gets its next connection over QUIC, while its TCP connections keep serving. A QUIC dial that fails marks the alternative broken for a while and the request goes over TCP.

use std::collections::HashMap;
use std::sync::Arc;
use crate::sync::{AtomicBool, AtomicUsize, Mutex, Ordering, Thread, thread};
use std::sync::Weak;
use std::time::{Duration, Instant};

use fibre::sync::HybridMutex;

use crate::Error;
use crate::conn::{Conn, Proto};
use crate::dial::{self, Dialer, H3Target, Opening};
use crate::notify::Notify;

/// The longest a waiter sleeps before looking again even without a notify.
const WAIT_LIMIT: Duration = Duration::from_millis(100);
/// The shortest sleep of the thread that closes idle connections.
const CLOSER_MIN: Duration = Duration::from_millis(50);
/// Blocking callers that share an HTTP/2 connection before the pool opens another. They take turns at its lock, which costs more the more of them wait.
const BLOCKING_PER_CONN: usize = 8;
/// How long an HTTP/3 alternative stays unused after its first failed dial. Each further failure in a row doubles it, up to 64 times.
#[cfg(feature = "http3")]
const H3_BROKEN: Duration = Duration::from_secs(5 * 60);

/// How a connection reaches its origin when a proxy is in the way.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Via {
  pub proxy: crate::proxy::Proxy,
  /// The proxy passes bytes to the origin, as it does for HTTPS and always under SOCKS. Otherwise requests go to the proxy in absolute form.
  pub tunnel: bool,
}

/// What makes a connection one client's rather than another's. Clients share a pool's connections only when all of it is equal.
#[derive(PartialEq, Eq)]
pub(crate) struct Settings {
  pub roots: Vec<Vec<u8>>,
  pub bundled_roots: bool,
  pub identity: Option<(Vec<u8>, Vec<u8>)>,
  pub post_quantum: bool,
  pub native_tls: bool,
  pub h2_prior_knowledge: bool,
  pub h2_keep_alive: Option<(Duration, Duration)>,
  pub h3_prior_knowledge: bool,
  pub h3_alt_svc: bool,
}

/// The clients of one pool with equal settings. Two are the same when they are the same allocation, which `Pool::group` sees to.
#[derive(Clone)]
pub(crate) struct Group(Arc<Settings>);

impl PartialEq for Group {
  fn eq(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.0, &other.0)
  }
}

impl Eq for Group {}

impl std::hash::Hash for Group {
  fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
    Arc::as_ptr(&self.0).hash(state);
  }
}

/// `Settings` holds a private key, so none of it is printed.
impl std::fmt::Debug for Group {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "Group({:p})", Arc::as_ptr(&self.0))
  }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
  pub group: Group,
  pub https: bool,
  pub host: String,
  pub port: u16,
  pub via: Option<Via>,
}

impl Key {
  /// The pool key for `uri`. A forwarded `http://` request keys on the proxy, so its connections serve every origin.
  pub(crate) fn for_target(uri: &http::Uri, proxies: &crate::proxy::Proxies, group: &Group) -> Result<Key, Error> {
    let origin = Key::from_uri(uri, group)?;
    Ok(match proxies.for_target(origin.https, &origin.host)? {
      None => origin,
      Some(proxy) if origin.https || proxy.is_socks() => Key { via: Some(Via { proxy: proxy.clone(), tunnel: true }), ..origin },
      Some(proxy) => Key { group: origin.group, https: false, host: proxy.host.clone(), port: proxy.port, via: Some(Via { proxy: proxy.clone(), tunnel: false }) },
    })
  }

  /// Whether requests on this key's connections are written in absolute form for a forward proxy.
  pub(crate) fn forwarded(&self) -> Option<&crate::proxy::Proxy> {
    self.via.as_ref().filter(|v| !v.tunnel).map(|v| &v.proxy)
  }

  fn from_uri(uri: &http::Uri, group: &Group) -> Result<Key, Error> {
    let (https, host, port) = origin(uri)?;
    Ok(Key { group: group.clone(), https, host: host.to_string(), port, via: None })
  }
}

/// Whether two URLs have the same scheme, host and port.
pub(crate) fn same_origin(a: &http::Uri, b: &http::Uri) -> bool {
  matches!((origin(a), origin(b)), (Ok((https, host, port)), Ok(b)) if https == b.0 && host.eq_ignore_ascii_case(b.1) && port == b.2)
}

fn origin(uri: &http::Uri) -> Result<(bool, &str, u16), Error> {
  let https = match uri.scheme_str() {
    Some("https") => true,
    Some("http") => false,
    other => return Err(Error::Url(format!("unsupported scheme {other:?}"))),
  };
  let host = uri.host().ok_or_else(|| Error::Url("no host".into()))?.trim_start_matches('[').trim_end_matches(']');
  Ok((https, host, uri.port_u16().unwrap_or(if https { 443 } else { 80 })))
}

struct Host {
  state: Mutex<HostState>,
  /// Raised when a connection may have become free: a dial ended, a lease came back or a connection closed.
  notify: Notify,
  /// Another connection for blocking callers is being opened. Kept out of `dialing`, so callers who find every connection full do not wait for it.
  spreading: AtomicBool,
  spread: Mutex<Option<Opening>>,
}

#[derive(Default)]
struct HostState {
  /// HTTP/1 connections nobody is using, the last used at the end.
  idle: Vec<Arc<Conn>>,
  /// Every HTTP/2 and HTTP/3 connection.
  shared: Vec<Arc<Conn>>,
  /// Connections being opened that their callers gave up on.
  left: Vec<Opening>,
  /// Connections open or being opened.
  count: usize,
  dialing: usize,
  /// What the last dial agreed.
  proto: Option<Proto>,
  /// Dials that failed and what the last one failed with. A caller that waited for a dial fails with it.
  failures: u64,
  error: Option<Error>,
  /// Opening another connection for blocking callers failed. They stay on the open ones until a dial succeeds.
  spread_failed: bool,
  /// A QUIC dial is under way, so another caller does not start one.
  h3_dialing: bool,
  #[cfg_attr(not(feature = "http3"), allow(dead_code))]
  alt: Alt,
}

impl HostState {
  fn take_place(&mut self, max: usize) -> bool {
    let room = self.count < max;
    if room {
      self.count += 1;
    }
    room
  }

  /// Drops the attempts nobody finished in time.
  fn drop_overdue(&mut self, now: Instant) {
    let before = self.left.len();
    self.left.retain(|o| now < o.deadline());
    let overdue = before - self.left.len();
    self.count -= overdue;
    self.dialing -= overdue;
  }
}

/// What the origin advertised with `Alt-Svc`.
#[derive(Default)]
#[cfg_attr(not(feature = "http3"), allow(dead_code))]
struct Alt {
  /// The HTTP/3 alternative and when it expires.
  h3: Option<(String, u16, Instant)>,
  /// A dial to the alternative failed. TCP until then.
  broken_until: Option<Instant>,
  failures: u32,
}

impl Alt {
  /// Whether there is still something here to remember.
  fn known(&self, now: Instant) -> bool {
    self.h3.as_ref().is_some_and(|(_, _, expires)| now < *expires)
  }
}

#[derive(Debug, Clone)]
pub struct PoolBuilder {
  max_per_host: usize,
  idle_timeout: Duration,
  peek_after: Duration,
}

impl Default for PoolBuilder {
  fn default() -> Self {
    Self { max_per_host: 32, idle_timeout: Duration::from_secs(90), peek_after: Duration::ZERO }
  }
}

impl PoolBuilder {
  /// Connections per origin, for both protocols. Clients with different connection settings have this many each.
  pub fn max_per_host(mut self, n: usize) -> Self {
    self.max_per_host = n.max(1);
    self
  }

  /// An idle connection is closed once it has been idle this long.
  pub fn idle_timeout(mut self, d: Duration) -> Self {
    self.idle_timeout = d;
    self
  }

  /// An idle connection is checked for a server close before reuse once it has been idle this long.
  pub fn peek_after(mut self, d: Duration) -> Self {
    self.peek_after = d;
    self
  }

  pub fn build(self) -> Pool {
    Pool { inner: Arc::new(PoolInner { hosts: HybridMutex::new(HashMap::new()), config: self, groups: Mutex::new(Vec::new()), opened: AtomicUsize::new(0), closer: Mutex::new(None) }) }
  }
}

struct PoolInner {
  hosts: HybridMutex<HashMap<Key, Arc<Host>>>,
  config: PoolBuilder,
  /// The settings of every client the pool has now, each once.
  groups: Mutex<Vec<Weak<Settings>>>,
  opened: AtomicUsize,
  /// The thread that closes idle connections, while it runs.
  closer: Mutex<Option<Thread>>,
}

impl Drop for PoolInner {
  fn drop(&mut self) {
    if let Some(closer) = self.closer.lock().take() {
      closer.unpark();
    }
  }
}

/// Connections shared by every client built from it, blocking and async alike.
#[derive(Clone)]
pub struct Pool {
  inner: Arc<PoolInner>,
}

impl Default for Pool {
  fn default() -> Self {
    Pool::builder().build()
  }
}

pub(crate) struct Lease {
  pub conn: Arc<Conn>,
  host: Arc<Host>,
  pub reused: bool,
  released: bool,
  /// Counted in `Conn::blocking`.
  blocking: bool,
}

impl Lease {
  fn new(conn: Arc<Conn>, host: Arc<Host>, reused: bool) -> Self {
    conn.leases.fetch_add(1, Ordering::AcqRel);
    Self { conn, host, reused, released: false, blocking: false }
  }

  /// Counts the caller among the connection's blocking ones until the lease goes.
  fn blocking(mut self) -> Self {
    self.conn.blocking.fetch_add(1, Ordering::AcqRel);
    self.blocking = true;
    self
  }

  /// Returns an HTTP/1 connection to the idle set, or drops a closed one.
  pub(crate) fn release(mut self) {
    self.released = true;
  }
}

/// A lease dropped without `release` was given up mid-request. Its HTTP/1 connection is not reused: it closes when this last handle goes.
impl Drop for Lease {
  fn drop(&mut self) {
    if self.blocking {
      self.conn.blocking.fetch_sub(1, Ordering::AcqRel);
    }
    self.conn.mark_idle();
    self.conn.leases.fetch_sub(1, Ordering::AcqRel);
    if self.conn.proto == Proto::H1 {
      let mut st = self.host.state.lock();
      if self.released && !self.conn.is_closed() {
        st.idle.push(self.conn.clone());
      } else {
        st.count -= 1;
      }
    }
    self.host.notify.notify_all();
  }
}

/// The place `find` took for a dial that has no `Opening` yet. Dropped, as when the caller's future is dropped, it gives the place back.
struct Reservation<'a> {
  host: &'a Host,
  h3: bool,
}

impl Drop for Reservation<'_> {
  fn drop(&mut self) {
    {
      let mut st = self.host.state.lock();
      if self.h3 {
        st.h3_dialing = false;
      }
      st.count -= 1;
      st.dialing -= 1;
    }
    self.host.notify.notify_all();
  }
}

/// A connection being opened, in the hands of the caller moving it on. A caller that gives up leaves it to the others.
struct Driving<'a> {
  pool: &'a Pool,
  host: &'a Host,
  opening: Option<Opening>,
}

impl Driving<'_> {
  /// Moves the opening on. `None` while it is not over.
  fn advance(&mut self) -> Option<Result<Arc<Conn>, Error>> {
    let result = self.opening.as_mut()?.advance().transpose()?;
    self.opening = None;
    Some(result)
  }
}

impl Drop for Driving<'_> {
  fn drop(&mut self) {
    if let Some(opening) = self.opening.take() {
      self.host.state.lock().left.push(opening);
      self.host.notify.notify_all();
      self.pool.tend();
    }
  }
}

/// What a caller is after and what it last waited for.
struct Wanted {
  h3: Option<H3Target>,
  /// Counts among the blocking callers that spread over HTTP/2 connections.
  spreads: bool,
  /// An idle connection just turned out closed, so no idle one will do.
  fresh: bool,
  /// The count of failed dials when the caller started waiting for a dial.
  joined: Option<u64>,
}

enum Found {
  Lease(Lease),
  Dial,
  /// A connection being opened that another caller gave up on. `joined` when this caller was already waiting for it.
  Resume { opening: Box<Opening>, joined: bool },
  Fail(Error),
  /// A lease on an open HTTP/2 connection, with a place taken for another one to open beside it.
  Spread(Lease),
  #[cfg_attr(not(feature = "http3"), allow(dead_code))]
  DialH3(H3Target),
  Wait,
}

impl Pool {
  pub fn builder() -> PoolBuilder {
    PoolBuilder::default()
  }

  /// Connections this pool has opened since it was built.
  pub fn connections_opened(&self) -> usize {
    self.inner.opened.load(Ordering::Relaxed)
  }

  /// The group for a client with `settings`, shared with every client that has the same.
  pub(crate) fn group(&self, settings: Settings) -> Group {
    let mut groups = self.inner.groups.lock();
    groups.retain(|g| g.strong_count() > 0);
    if let Some(same) = groups.iter().filter_map(Weak::upgrade).find(|g| **g == settings) {
      return Group(same);
    }
    let new = Arc::new(settings);
    groups.push(Arc::downgrade(&new));
    Group(new)
  }

  fn host(&self, key: &Key) -> Arc<Host> {
    let mut hosts = self.inner.hosts.lock();
    hosts
      .entry(key.clone())
      .or_insert_with(|| {
        Arc::new(Host { state: Mutex::new(HostState::default()), notify: Notify::default(), spreading: AtomicBool::new(false), spread: Mutex::new(None) })
      })
      .clone()
  }

  /// Whether a connection nobody is using can be handed out.
  fn usable(&self, conn: &Conn) -> bool {
    let idle = conn.idle_for();
    !conn.is_closed() && idle < self.inner.config.idle_timeout && (idle < self.inner.config.peek_after || conn.alive())
  }

  /// Starts another HTTP/2 connection beside `conn`, in the place `find` took for it.
  fn spread(&self, host: &Host, conn: &Conn, key: &Key, dialer: &Dialer) {
    match conn.fd().map(|fd| Opening::beside(dialer, key, fd)) {
      Some(Ok(opening)) => {
        *host.spread.lock() = Some(opening);
        self.advance(host);
      }
      _ => self.spread_done(host, None),
    }
  }

  /// Moves a connection being opened for blocking callers on without waiting for it. Every checkout does, so one that stalls gives its place back at its deadline.
  fn advance(&self, host: &Host) {
    if !host.spreading.load(Ordering::Acquire) {
      return;
    }
    let Some(mut slot) = host.spread.try_lock() else { return };
    let Some(opening) = slot.as_mut() else { return };
    let conn = match opening.advance() {
      Ok(None) => return,
      Ok(conn) => conn.filter(|c| c.proto == Proto::H2),
      Err(_) => None,
    };
    *slot = None;
    self.spread_done(host, conn);
  }

  fn spread_done(&self, host: &Host, conn: Option<Arc<Conn>>) {
    {
      let mut st = host.state.lock();
      match conn {
        Some(conn) => {
          self.inner.opened.fetch_add(1, Ordering::Relaxed);
          st.shared.push(conn);
        }
        None => {
          st.count -= 1;
          st.spread_failed = true;
        }
      }
    }
    host.spreading.store(false, Ordering::Release);
    host.notify.notify_all();
  }

  /// Starts the thread that closes idle connections, unless it is running.
  fn tend(&self) {
    let mut closer = self.inner.closer.lock();
    if closer.is_none() {
      let pool = Arc::downgrade(&self.inner);
      // Without the thread an expired connection still closes when the next request to its host finds it.
      *closer = thread::Builder::new().name("fibre_http idle".into()).spawn(move || close_idle(pool)).ok().map(|t| t.thread().clone());
    }
  }

  /// Closes what has expired and forgets hosts with nothing left. Returns when to look again. `None` when the pool holds nothing, with the thread's end recorded.
  fn sweep(&self) -> Option<Duration> {
    let now = Instant::now();
    let timeout = self.inner.config.idle_timeout;
    let mut next = timeout;
    let hosts: Vec<_> = self.inner.hosts.lock().values().cloned().collect();
    for host in hosts {
      let mut expired = Vec::new();
      {
        let mut st = host.state.lock();
        let mut keep = |conn: &Arc<Conn>| {
          if conn.leases.load(Ordering::Acquire) > 0 {
            return true;
          }
          let idle = conn.idle_for();
          let keep = idle < timeout && !conn.is_closed();
          if keep {
            next = next.min(timeout - idle);
          } else {
            expired.push(conn.clone());
          }
          keep
        };
        st.idle.retain(&mut keep);
        st.shared.retain(&mut keep);
        st.count -= expired.len();
        st.drop_overdue(now);
        next = st.left.iter().map(|o| o.deadline().saturating_duration_since(now)).fold(next, Duration::min);
      }
      if !expired.is_empty() {
        host.notify.notify_all();
      }
    }
    let mut closer = self.inner.closer.lock();
    let mut hosts = self.inner.hosts.lock();
    let mut held = false;
    hosts.retain(|_, host| {
      let st = host.state.lock();
      held |= st.count > 0;
      st.count > 0 || Arc::strong_count(host) > 1 || st.alt.known(now)
    });
    if !held {
      *closer = None;
      return None;
    }
    Some(next.max(CLOSER_MIN))
  }

  /// Where an HTTP/3 connection for `key` would go: everywhere with prior knowledge, otherwise to a fresh Alt-Svc alternative not marked broken.
  #[cfg_attr(not(feature = "http3"), allow(unused_variables))]
  fn h3_target(&self, host: &Host, key: &Key, dialer: &Dialer) -> Option<H3Target> {
    #[cfg(feature = "http3")]
    {
      let h3 = dialer.h3.as_ref()?;
      if !key.https || key.via.is_some() {
        return None;
      }
      if h3.prior_knowledge {
        return Some(H3Target { host: key.host.clone(), port: key.port, fallback: false });
      }
      if !h3.alt_svc {
        return None;
      }
      let st = host.state.lock();
      let alt = &st.alt;
      let now = Instant::now();
      if alt.broken_until.is_some_and(|t| now < t) {
        return None;
      }
      return alt.h3.as_ref().filter(|(_, _, expires)| now < *expires).map(|(h, p, _)| H3Target { host: h.clone(), port: *p, fallback: true });
    }
    #[cfg(not(feature = "http3"))]
    None
  }

  /// A lease on the open connection `pick` chooses, dropping the idle ones it chooses that have closed or expired.
  fn lease_shared(&self, host: &Arc<Host>, st: &mut HostState, fresh: bool, pick: impl Fn(&[Arc<Conn>], &dyn Fn(&Conn) -> bool) -> Option<usize>) -> Option<Lease> {
    let idle = |c: &Conn| c.leases.load(Ordering::Acquire) == 0;
    let open = |c: &Conn| c.has_room() && !(fresh && idle(c));
    loop {
      let i = pick(&st.shared, &open)?;
      if !idle(&st.shared[i]) || self.usable(&st.shared[i]) {
        return Some(Lease::new(st.shared[i].clone(), host.clone(), true));
      }
      st.shared.remove(i);
      st.count -= 1;
    }
  }

  /// Takes a place for a dial. A caller that wants a fresh connection closes an idle one when there is no place left.
  fn reserve(&self, st: &mut HostState, fresh: bool) -> bool {
    let max = self.inner.config.max_per_host;
    if fresh && st.count >= max {
      let idle = st.shared.iter().position(|c| c.leases.load(Ordering::Acquire) == 0);
      if st.idle.pop().or_else(|| idle.map(|i| st.shared.remove(i))).is_some() {
        st.count -= 1;
      }
    }
    let taken = st.take_place(max);
    if taken {
      st.dialing += 1;
    }
    taken
  }

  fn find(&self, host: &Arc<Host>, wanted: &mut Wanted) -> Found {
    let mut guard = host.state.lock();
    let st = &mut *guard;
    let before = st.shared.len();
    st.shared.retain(|c| !c.is_closed());
    st.count -= before - st.shared.len();
    let joined = wanted.joined.take();
    if joined.is_some_and(|seen| seen != st.failures) && st.shared.is_empty() && st.idle.is_empty() {
      return Found::Fail(st.error.clone().unwrap_or(Error::Closed));
    }
    let fresh = wanted.fresh;
    let waits_for_dial = |st: &HostState| (st.dialing > 0 && st.shared.is_empty()).then_some(st.failures);
    if let Some(lease) = self.lease_shared(host, st, fresh, |all, open| all.iter().position(|c| c.proto == Proto::H3 && open(c))) {
      return Found::Lease(lease);
    }
    if let Some(target) = &wanted.h3 {
      let first = !st.shared.iter().any(|c| c.proto == Proto::H3) && !st.h3_dialing;
      let another = !target.fallback && st.dialing == 0;
      if (first || another) && self.reserve(st, fresh) {
        st.h3_dialing = true;
        return Found::DialH3(target.clone());
      }
      if !target.fallback {
        wanted.joined = waits_for_dial(st);
        return Found::Wait;
      }
    }
    if wanted.spreads {
      let callers = |c: &Conn| c.blocking.load(Ordering::Acquire);
      let least = |all: &[Arc<Conn>], open: &dyn Fn(&Conn) -> bool| (0..all.len()).filter(|&i| all[i].proto == Proto::H2 && open(&all[i])).min_by_key(|&i| callers(&all[i]));
      if let Some(lease) = self.lease_shared(host, st, fresh, least) {
        let alone = !host.spreading.load(Ordering::Acquire) && st.dialing == 0;
        let crowded = callers(&lease.conn) >= BLOCKING_PER_CONN && alone && !st.spread_failed;
        let lease = lease.blocking();
        if crowded && st.take_place(self.inner.config.max_per_host) {
          host.spreading.store(true, Ordering::Release);
          return Found::Spread(lease);
        }
        return Found::Lease(lease);
      }
    }
    if let Some(lease) = self.lease_shared(host, st, fresh, |all, open| all.iter().position(|c| open(c))) {
      return Found::Lease(lease);
    }
    while !fresh && let Some(conn) = st.idle.pop() {
      if self.usable(&conn) {
        return Found::Lease(Lease::new(conn, host.clone(), true));
      }
      st.count -= 1;
    }
    st.drop_overdue(Instant::now());
    if let Some(opening) = st.left.pop() {
      return Found::Resume { opening: Box::new(opening), joined: joined.is_some() };
    }
    if st.proto != Some(Proto::H1) && st.dialing > 0 {
      wanted.joined = waits_for_dial(st);
      return Found::Wait;
    }
    if self.reserve(st, fresh) { Found::Dial } else { Found::Wait }
  }

  /// Ends a dial, whose place the connection keeps.
  fn dialed(&self, host: &Arc<Host>, result: Result<Arc<Conn>, Error>) -> Result<Lease, Error> {
    let opened = result.is_ok();
    let lease = {
      let mut st = host.state.lock();
      st.dialing -= 1;
      match result {
        Ok(conn) => {
          self.inner.opened.fetch_add(1, Ordering::Relaxed);
          st.proto = Some(conn.proto);
          st.spread_failed = false;
          if conn.proto != Proto::H1 {
            st.shared.push(conn.clone());
          }
          Ok(Lease::new(conn, host.clone(), false))
        }
        Err(e) => {
          st.count -= 1;
          st.failures += 1;
          st.error = Some(e.clone());
          Err(e)
        }
      }
    };
    host.notify.notify_all();
    if opened {
      self.tend();
    }
    lease
  }

  /// Ends a QUIC dial. A failed one learnt from Alt-Svc marks the alternative broken and gives `None`, so the caller looks again and goes over TCP.
  #[cfg(feature = "http3")]
  fn dialed_h3(&self, host: &Arc<Host>, target: &H3Target, result: Result<Arc<Conn>, Error>) -> Option<Result<Lease, Error>> {
    {
      let mut st = host.state.lock();
      st.h3_dialing = false;
      match &result {
        Ok(_) => st.alt.failures = 0,
        Err(_) if target.fallback => {
          st.alt.broken_until = Some(Instant::now() + H3_BROKEN * (1u32 << st.alt.failures.min(6)));
          st.alt.failures += 1;
          st.count -= 1;
          st.dialing -= 1;
          drop(st);
          host.notify.notify_all();
          return None;
        }
        Err(_) => {}
      }
    }
    Some(self.dialed(host, result))
  }

  /// Records the `Alt-Svc` values of a response from `key`'s origin.
  #[cfg(feature = "http3")]
  pub(crate) fn alt_svc(&self, key: &Key, headers: &http::HeaderMap) {
    if !key.https || key.via.is_some() {
      return;
    }
    let mut values = headers.get_all(http::header::ALT_SVC).iter().filter_map(|v| v.to_str().ok()).peekable();
    if values.peek().is_none() {
      return;
    }
    let host = self.host(key);
    let mut st = host.state.lock();
    let alt = &mut st.alt;
    for value in values {
      match crate::altsvc::parse(value) {
        crate::altsvc::AltSvc::Clear => alt.h3 = None,
        crate::altsvc::AltSvc::H3 { host: h, port, max_age } => {
          let h = if h.is_empty() { key.host.clone() } else { h };
          alt.h3 = Some((h, port, crate::after(Instant::now(), max_age)));
        }
        crate::altsvc::AltSvc::Other => {}
      }
    }
  }

  fn limit(deadline: Option<Instant>) -> Result<Duration, Error> {
    match deadline {
      Some(d) => {
        let now = Instant::now();
        if now >= d {
          return Err(Error::Timeout);
        }
        Ok((d - now).min(WAIT_LIMIT))
      }
      None => Ok(WAIT_LIMIT),
    }
  }

  /// A connection for `key`. `fresh` leaves out the idle ones, after one of them turned out closed.
  pub(crate) fn checkout_sync(&self, key: &Key, dialer: &Dialer, deadline: Option<Instant>, fresh: bool) -> Result<Lease, Error> {
    let host = self.host(key);
    let spreads = !key.via.as_ref().is_some_and(|via| via.tunnel);
    let mut wanted = Wanted { h3: None, spreads, fresh, joined: None };
    loop {
      self.advance(&host);
      let seen = host.notify.epoch();
      wanted.h3 = self.h3_target(&host, key, dialer);
      let (opening, retry) = match self.find(&host, &mut wanted) {
        Found::Lease(lease) => return Ok(lease),
        Found::Fail(e) => return Err(e),
        Found::Spread(lease) => {
          self.spread(&host, &lease.conn, key, dialer);
          return Ok(lease);
        }
        #[cfg(feature = "http3")]
        Found::DialH3(target) => {
          let reservation = Reservation { host: &host, h3: true };
          let dialed = dial::dial_h3_sync(dialer, key, &target, deadline);
          std::mem::forget(reservation);
          match self.dialed_h3(&host, &target, dialed) {
            Some(r) => return r,
            None => continue,
          }
        }
        #[cfg(not(feature = "http3"))]
        Found::DialH3(_) => unreachable!("no HTTP/3 target without the http3 feature"),
        Found::Wait => {
          host.notify.wait_sync(seen, Self::limit(deadline)?);
          continue;
        }
        Found::Resume { opening, joined } => (*opening, !joined),
        Found::Dial => {
          let reservation = Reservation { host: &host, h3: false };
          let since = Instant::now();
          let routes = dial::resolve_sync(key);
          std::mem::forget(reservation);
          match routes {
            Ok(routes) => (Opening::new(dialer, key, routes, since), false),
            Err(e) => return self.dialed(&host, Err(e)),
          }
        }
      };
      let mut driving = Driving { pool: self, host: &host, opening: Some(opening) };
      let result = loop {
        if let Some(result) = driving.advance() {
          break result;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
          return Err(Error::Timeout);
        }
        if let Some(opening) = &driving.opening {
          opening.wait_sync(deadline)?;
        }
      };
      match self.dialed(&host, result) {
        Err(_) if retry => {}
        r => return r.map(|lease| if spreads { lease.blocking() } else { lease }),
      }
    }
  }

  /// [`Pool::checkout_sync`] on the tokio runtime.
  pub(crate) async fn checkout_async(&self, key: &Key, dialer: &Dialer, deadline: Option<Instant>, fresh: bool) -> Result<Lease, Error> {
    let host = self.host(key);
    let mut wanted = Wanted { h3: None, spreads: false, fresh, joined: None };
    loop {
      self.advance(&host);
      let seen = host.notify.epoch();
      wanted.h3 = self.h3_target(&host, key, dialer);
      let (opening, retry) = match self.find(&host, &mut wanted) {
        Found::Lease(lease) => return Ok(lease),
        Found::Fail(e) => return Err(e),
        Found::Spread(_) => unreachable!("only blocking callers spread"),
        #[cfg(feature = "http3")]
        Found::DialH3(target) => {
          let reservation = Reservation { host: &host, h3: true };
          let dialed = dial::dial_h3_async(dialer, key, &target, deadline).await;
          std::mem::forget(reservation);
          match self.dialed_h3(&host, &target, dialed) {
            Some(r) => return r,
            None => continue,
          }
        }
        #[cfg(not(feature = "http3"))]
        Found::DialH3(_) => unreachable!("no HTTP/3 target without the http3 feature"),
        Found::Wait => {
          host.notify.wait_async(seen, Self::limit(deadline)?).await;
          continue;
        }
        Found::Resume { opening, joined } => (*opening, !joined),
        Found::Dial => {
          let reservation = Reservation { host: &host, h3: false };
          let since = Instant::now();
          let routes = dial::resolve_async(dialer, key, deadline).await;
          if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Error::Timeout);
          }
          std::mem::forget(reservation);
          match routes {
            Ok(routes) => (Opening::new(dialer, key, routes, since), false),
            Err(e) => return self.dialed(&host, Err(e)),
          }
        }
      };
      let mut driving = Driving { pool: self, host: &host, opening: Some(opening) };
      let result = loop {
        if let Some(result) = driving.advance() {
          break result;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
          return Err(Error::Timeout);
        }
        if let Some(opening) = &driving.opening {
          opening.wait_async(deadline).await?;
        }
      };
      match self.dialed(&host, result) {
        Err(_) if retry => {}
        r => return r,
      }
    }
  }
}

/// Closes a pool's idle connections as they expire, until it holds none or is gone.
fn close_idle(pool: Weak<PoolInner>) {
  while let Some(inner) = pool.upgrade() {
    let Some(sleep) = (Pool { inner }).sweep() else { return };
    thread::park_timeout(sleep);
  }
}
