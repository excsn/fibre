//! Span collection for the `tracing` ecosystem.
//!
//! `tracing` is fire and forget: a span goes to the subscriber and nothing
//! comes back. That is right for logs and wrong for the three things that want
//! to read a unit of work whole: an error page showing what this request did
//! before it failed, a test asserting what a body actually called, and a
//! header reporting per-step cost with no collector running.
//!
//! This crate is a layer that keeps them. A span marked as a **root** opens a
//! trace, every span under it joins, and closing the root finishes the trace,
//! offers it to whoever is listening and pushes it into a ring of recent ones.
//!
//! It knows nothing about requests. A web server calls its root a request, a
//! queue worker calls it a job, a build calls it a compilation.
//!
//! ```ignore
//! let (layer, traces) = fibre_tracing::layer();
//! let subscriber = tracing_subscriber::registry().with(fibre_logging_layer).with(layer);
//! tracing::subscriber::set_global_default(subscriber)?;
//!
//! #[tracing::instrument(fields(fibre.root = true))]
//! fn handle() { ... }
//!
//! traces.current();     // inside the root, what has happened so far
//! traces.recent(50);    // the last finished ones
//! ```

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Mutex, RwLock};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// The field that marks a span as the top of a trace. Anything under it joins.
pub const ROOT_FIELD: &str = "fibre.root";

/// The field naming the outcome a span finished with, when it says.
pub const OUTCOME_FIELD: &str = "fibre.outcome";

/// Left on a root span's extensions, so another layer on the same registry can name the trace an event falls in. The id in lowercase hex.
#[derive(Debug, Clone)]
pub struct TraceIdentity(pub Arc<str>);

/// A root's incoming trace id, in hex. A value that does not read as hex is replaced by a new id.
pub const TRACE_ID_FIELD: &str = "fibre.trace_id";

/// A root's parent span in another process, in hex.
pub const PARENT_REF_FIELD: &str = "fibre.parent_ref";

/// How many finished traces the ring keeps by default.
pub const DEFAULT_RING: usize = 256;

/// A field value, in the shapes `tracing` records.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
  Str(String),
  Int(i64),
  UInt(u64),
  Float(f64),
  Bool(bool),
}

impl fmt::Display for Value {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Value::Str(v) => f.write_str(v),
      Value::Int(v) => write!(f, "{v}"),
      Value::UInt(v) => write!(f, "{v}"),
      Value::Float(v) => write!(f, "{v}"),
      Value::Bool(v) => write!(f, "{v}"),
    }
  }
}

/// One span of a trace, as it finished.
#[derive(Debug, Clone)]
pub struct Span {
  pub name: &'static str,
  pub target: String,
  pub level: Level,
  /// Its parent's index in the trace's own list; `None` at the root.
  pub parent: Option<usize>,
  /// How deep it sits, so a caller can print a waterfall without walking.
  pub depth: usize,
  /// When it opened, from the trace's own start.
  pub at: Duration,
  /// How long it was open. Zero while it still is.
  pub duration: Duration,
  pub fields: HashMap<String, Value>,
}

impl Span {
  /// What `fibre.outcome` said, when it said anything.
  pub fn outcome(&self) -> Option<&str> {
    match self.fields.get(OUTCOME_FIELD) {
      Some(Value::Str(s)) => Some(s.as_str()),
      _ => None,
    }
  }
}

/// One unit of work: the root and everything that happened inside it, in the
/// order the spans opened.
#[derive(Debug, Clone)]
pub struct Trace {
  pub id: u64,
  /// Identifies the trace across processes: 16 bytes for a new trace, or whatever length the root adopted.
  pub trace_id: Vec<u8>,
  pub parent_ref: Option<Vec<u8>>,
  pub started_at: SystemTime,
  pub spans: Vec<Span>,
  /// How long the root was open. Zero while the trace is still running.
  pub duration: Duration,
}

impl Trace {
  pub fn root(&self) -> Option<&Span> {
    self.spans.first()
  }

  /// Every span of a name, which is how a caller asks "what calls did this
  /// make" without knowing the shape of the tree.
  pub fn named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Span> + 'a {
    self.spans.iter().filter(move |s| s.name == name)
  }
}

/// A trace being built.
struct Open {
  id: u64,
  trace_id: Vec<u8>,
  parent_ref: Option<Vec<u8>>,
  started_at: SystemTime,
  started: Instant,
  spans: Vec<Span>,
  /// Span id to its index in `spans`, so a child finds its parent.
  index: HashMap<u64, usize>,
  /// Every span id the trace took, so the root's close can clear them all
  /// out of `belongs` rather than leaking one per span that outlives it.
  ids: Vec<u64>,
  /// How many spans are still open, so the root closing is unambiguous.
  root: u64,
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
  if text.is_empty() || !text.len().is_multiple_of(2) || !text.is_ascii() {
    return None;
  }
  (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok()).collect()
}

/// `RandomState` is seeded from the OS per process, and the counter separates traces within one.
/// 16 bytes, the size W3C trace context uses: the start in milliseconds since the epoch as 48 bits, then 80 random bits.
fn fresh_trace_id(counter: u64) -> Vec<u8> {
  let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64);
  let random = |salt: u64| {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(counter ^ salt);
    hasher.finish().to_be_bytes()
  };
  let mut id = Vec::with_capacity(16);
  id.extend_from_slice(&millis.to_be_bytes()[2..]);
  id.extend_from_slice(&random(0));
  id.extend_from_slice(&random(u64::MAX)[..2]);
  id
}

/// Which finished traces reach the listeners and the ring. Judged once, when the root closes.
#[derive(Debug, Clone, PartialEq)]
pub struct KeepPolicy {
  /// A trace whose root's `fibre.outcome` is one of these is always kept.
  pub outcomes: Vec<String>,
  /// A trace whose root was open longer than this is always kept.
  pub slower_than: Option<Duration>,
  /// The fraction of every other trace kept, from 0.0 to 1.0, chosen by trace id.
  pub rest: f64,
}

impl Default for KeepPolicy {
  fn default() -> Self {
    KeepPolicy { outcomes: Vec::new(), slower_than: None, rest: 1.0 }
  }
}

impl KeepPolicy {
  /// Whether a finished trace is kept.
  pub fn keeps(&self, trace: &Trace) -> bool {
    if let Some(outcome) = trace.root().and_then(Span::outcome)
      && self.outcomes.iter().any(|kept| kept == outcome)
    {
      return true;
    }
    if self.slower_than.is_some_and(|limit| trace.duration > limit) {
      return true;
    }
    self.rest >= 1.0 || unit_of(&trace.trace_id) < self.rest
  }
}

/// A trace id mapped to `[0, 1)` by FNV-1a and the SplitMix64 finaliser, both fixed, so every process agrees.
fn unit_of(trace_id: &[u8]) -> f64 {
  let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
  for byte in trace_id {
    hash ^= *byte as u64;
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
  }
  hash ^= hash >> 30;
  hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
  hash ^= hash >> 27;
  hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
  hash ^= hash >> 31;
  (hash >> 11) as f64 / (1u64 << 53) as f64
}

/// The handle a caller reads through, and what the layer writes into.
#[derive(Clone)]
pub struct Traces {
  inner: Arc<Inner>,
}

struct Inner {
  next_id: AtomicU64,
  /// Traces still running, by the id of their root span.
  open: Mutex<HashMap<u64, Open>>,
  /// Every open span's root, so a deep span finds its trace in one lookup.
  belongs: Mutex<HashMap<u64, u64>>,
  finished: Mutex<Vec<Trace>>,
  ring: usize,
  policy: RwLock<KeepPolicy>,
  dropped: AtomicU64,
  listeners: Mutex<Vec<Arc<dyn Fn(&Trace) + Send + Sync>>>,
}

impl Traces {
  /// The trace the current span belongs to, as far as it has got. `None`
  /// outside a root.
  pub fn current(&self) -> Option<Trace> {
    let id = tracing::Span::current().id()?;
    self.of_span(id.into_u64())
  }

  /// The current trace's id, without copying its spans. `None` outside a root.
  pub fn current_trace_id(&self) -> Option<Vec<u8>> {
    let span = tracing::Span::current().id()?.into_u64();
    let root = *self.inner.belongs.lock().get(&span)?;
    self.inner.open.lock().get(&root).map(|held| held.trace_id.clone())
  }

  /// The trace a span id belongs to, for a caller holding one.
  pub fn of_span(&self, span: u64) -> Option<Trace> {
    let root = *self.inner.belongs.lock().get(&span)?;
    let open = self.inner.open.lock();
    let held = open.get(&root)?;
    Some(Trace { id: held.id, trace_id: held.trace_id.clone(), parent_ref: held.parent_ref.clone(), started_at: held.started_at, spans: held.spans.clone(), duration: Duration::ZERO })
  }

  /// The most recently finished traces, newest last, at most `n`.
  pub fn recent(&self, n: usize) -> Vec<Trace> {
    let held = self.inner.finished.lock();
    let from = held.len().saturating_sub(n);
    held[from..].to_vec()
  }

  /// How many traces the ring is holding.
  pub fn len(&self) -> usize {
    self.inner.finished.lock().len()
  }

  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// How many finished traces the policy has dropped.
  pub fn dropped(&self) -> u64 {
    self.inner.dropped.load(Ordering::Relaxed)
  }

  /// The policy judging each trace as its root closes.
  pub fn policy(&self) -> KeepPolicy {
    self.inner.policy.read().clone()
  }

  /// Replaces the policy. Every root that closes afterwards is judged by it, including one already open.
  pub fn set_policy(&self, policy: KeepPolicy) {
    *self.inner.policy.write() = policy;
  }

  /// Drops every finished trace. What a test calls between cases.
  pub fn clear(&self) {
    self.inner.finished.lock().clear();
  }

  /// Called with each kept trace as its root closes, before it enters the ring.
  /// This is where an exporter goes. A trace the layer's `KeepPolicy` drops
  /// never reaches it.
  pub fn on_finish(&self, f: impl Fn(&Trace) + Send + Sync + 'static) {
    self.inner.listeners.lock().push(Arc::new(f));
  }
}

/// The layer and the handle to read it through. Compose the layer into a
/// registry beside whatever else is listening.
pub fn layer() -> (TraceLayer, Traces) {
  with_ring(DEFAULT_RING)
}

/// `layer` with the ring sized. Zero keeps nothing, which is what a process
/// that only exports wants.
pub fn with_ring(ring: usize) -> (TraceLayer, Traces) {
  with_policy(ring, KeepPolicy::default())
}

/// `with_ring` with a policy deciding which finished traces are kept.
pub fn with_policy(ring: usize, policy: KeepPolicy) -> (TraceLayer, Traces) {
  let traces = Traces {
    inner: Arc::new(Inner {
      next_id: AtomicU64::new(1),
      open: Mutex::new(HashMap::new()),
      belongs: Mutex::new(HashMap::new()),
      finished: Mutex::new(Vec::new()),
      ring,
      policy: RwLock::new(policy),
      dropped: AtomicU64::new(0),
      listeners: Mutex::new(Vec::new()),
    }),
  };
  (TraceLayer { traces: traces.clone() }, traces)
}

pub struct TraceLayer {
  traces: Traces,
}

impl<S> tracing_subscriber::Layer<S> for TraceLayer
where
  S: Subscriber + for<'a> LookupSpan<'a>,
{
  /// Never clamp what reaches the registry: a collector wants every span a
  /// caller opened, whatever the log appenders are configured to write.
  fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
    Some(tracing::level_filters::LevelFilter::TRACE)
  }

  fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
    let mut fields = Fields::default();
    attrs.record(&mut fields);
    let is_root = matches!(fields.map.get(ROOT_FIELD), Some(Value::Bool(true)));

    let this = id.into_u64();
    let parent_span = ctx.span(id).and_then(|s| s.parent().map(|p| p.id().into_u64()));
    let root = match is_root {
      true => this,
      false => match parent_span.and_then(|p| self.traces.inner.belongs.lock().get(&p).copied()) {
        Some(root) => root,
        // Not under any root: nothing to collect it into.
        None => return,
      },
    };

    let mut open = self.traces.inner.open.lock();
    if is_root {
      let trace_id = self.traces.inner.next_id.fetch_add(1, Ordering::Relaxed);
      let incoming = |field: &str| match fields.map.get(field) {
        Some(Value::Str(text)) => from_hex(text),
        _ => None,
      };
      let adopted = incoming(TRACE_ID_FIELD).unwrap_or_else(|| fresh_trace_id(trace_id));
      let parent_ref = incoming(PARENT_REF_FIELD);
      if let Some(span) = ctx.span(id) {
        let text: String = adopted.iter().map(|byte| format!("{byte:02x}")).collect();
        span.extensions_mut().insert(TraceIdentity(text.into()));
      }
      open.insert(this, Open { id: trace_id, trace_id: adopted, parent_ref, started_at: SystemTime::now(), started: Instant::now(), spans: Vec::new(), index: HashMap::new(), ids: Vec::new(), root: this });
    }
    let Some(held) = open.get_mut(&root) else { return };
    let parent = parent_span.and_then(|p| held.index.get(&p).copied());
    let depth = parent.map(|i| held.spans[i].depth + 1).unwrap_or(0);
    let metadata = attrs.metadata();
    held.index.insert(this, held.spans.len());
    held.ids.push(this);
    held.spans.push(Span {
      name: metadata.name(),
      target: metadata.target().to_owned(),
      level: *metadata.level(),
      parent,
      depth,
      at: held.started.elapsed(),
      duration: Duration::ZERO,
      fields: fields.map,
    });
    drop(open);
    self.traces.inner.belongs.lock().insert(this, root);
  }

  fn on_record(&self, id: &Id, values: &Record<'_>, _ctx: Context<'_, S>) {
    let this = id.into_u64();
    let Some(root) = self.traces.inner.belongs.lock().get(&this).copied() else { return };
    let mut fields = Fields::default();
    values.record(&mut fields);
    let mut open = self.traces.inner.open.lock();
    let Some(held) = open.get_mut(&root) else { return };
    let Some(at) = held.index.get(&this).copied() else { return };
    held.spans[at].fields.extend(fields.map);
  }

  fn on_close(&self, id: Id, _ctx: Context<'_, S>) {
    let this = id.into_u64();
    let Some(root) = self.traces.inner.belongs.lock().remove(&this) else { return };
    let mut open = self.traces.inner.open.lock();
    let Some(held) = open.get_mut(&root) else { return };
    if let Some(at) = held.index.get(&this).copied() {
      held.spans[at].duration = held.started.elapsed().saturating_sub(held.spans[at].at);
    }
    if held.root != this {
      return;
    }
    let Some(held) = open.remove(&root) else { return };
    drop(open);
    {
      let mut belongs = self.traces.inner.belongs.lock();
      for id in &held.ids {
        belongs.remove(id);
      }
    }
    let trace = Trace { id: held.id, trace_id: held.trace_id, parent_ref: held.parent_ref, started_at: held.started_at, duration: held.started.elapsed(), spans: held.spans };
    if !self.traces.inner.policy.read().keeps(&trace) {
      self.traces.inner.dropped.fetch_add(1, Ordering::Relaxed);
      return;
    }
    for listener in self.traces.inner.listeners.lock().iter() {
      listener(&trace);
    }
    if self.traces.inner.ring == 0 {
      return;
    }
    let mut finished = self.traces.inner.finished.lock();
    finished.push(trace);
    let ring = self.traces.inner.ring;
    if finished.len() > ring {
      let over = finished.len() - ring;
      finished.drain(..over);
    }
  }
}

#[derive(Default)]
struct Fields {
  map: HashMap<String, Value>,
}

impl Visit for Fields {
  fn record_str(&mut self, field: &Field, value: &str) {
    self.map.insert(field.name().to_owned(), Value::Str(value.to_owned()));
  }
  fn record_i64(&mut self, field: &Field, value: i64) {
    self.map.insert(field.name().to_owned(), Value::Int(value));
  }
  fn record_u64(&mut self, field: &Field, value: u64) {
    self.map.insert(field.name().to_owned(), Value::UInt(value));
  }
  fn record_bool(&mut self, field: &Field, value: bool) {
    self.map.insert(field.name().to_owned(), Value::Bool(value));
  }
  fn record_f64(&mut self, field: &Field, value: f64) {
    self.map.insert(field.name().to_owned(), Value::Float(value));
  }
  fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
    self.map.insert(field.name().to_owned(), Value::Str(format!("{value:?}")));
  }
}
