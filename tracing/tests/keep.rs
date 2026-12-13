use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use fibre_tracing::KeepPolicy;
use parking_lot::Mutex;
use tracing_subscriber::layer::SubscriberExt;

fn under<T>(layer: fibre_tracing::TraceLayer, f: impl FnOnce() -> T) -> T {
  let subscriber = tracing_subscriber::registry().with(layer);
  tracing::subscriber::with_default(subscriber, f)
}

fn listened(traces: &fibre_tracing::Traces) -> Arc<Mutex<Vec<String>>> {
  let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
  let into = seen.clone();
  traces.on_finish(move |trace| into.lock().push(trace.root().unwrap().name.to_owned()));
  seen
}

fn ring_names(traces: &fibre_tracing::Traces) -> Vec<String> {
  traces.recent(usize::MAX).iter().map(|t| t.root().unwrap().name.to_owned()).collect()
}

fn none_but(outcomes: &[&str]) -> KeepPolicy {
  KeepPolicy { outcomes: outcomes.iter().map(|o| o.to_string()).collect(), slower_than: None, rest: 0.0 }
}

#[test]
fn the_default_policy_keeps_every_trace() {
  let policy = KeepPolicy::default();
  assert!(policy.outcomes.is_empty());
  assert_eq!(policy.slower_than, None);
  assert_eq!(policy.rest, 1.0);

  let (layer, traces) = fibre_tracing::with_policy(16, policy);
  let seen = listened(&traces);
  under(layer, || {
    for _ in 0..5 {
      tracing::info_span!("request", fibre.root = true).in_scope(|| {});
    }
  });
  assert_eq!(seen.lock().len(), 5);
  assert_eq!(traces.len(), 5);
  assert_eq!(traces.dropped(), 0);
}

#[test]
fn layer_keeps_every_trace_and_drops_none() {
  let (layer, traces) = fibre_tracing::layer();
  under(layer, || {
    for _ in 0..3 {
      tracing::info_span!("request", fibre.root = true, fibre.outcome = "ok").in_scope(|| {});
    }
  });
  assert_eq!(traces.len(), 3);
  assert_eq!(traces.dropped(), 0);
}

#[test]
fn a_root_whose_outcome_is_listed_is_kept_when_the_rest_are_dropped() {
  let (layer, traces) = fibre_tracing::with_policy(16, none_but(&["error"]));
  let seen = listened(&traces);
  under(layer, || {
    tracing::info_span!("failed", fibre.root = true, fibre.outcome = "error").in_scope(|| {});
    tracing::info_span!("fine", fibre.root = true, fibre.outcome = "ok").in_scope(|| {});
    tracing::info_span!("silent", fibre.root = true).in_scope(|| {});
    let recorded = tracing::info_span!("recorded", fibre.root = true, fibre.outcome = tracing::field::Empty, reason = tracing::field::Empty);
    recorded.in_scope(|| {});
    recorded.record("fibre.outcome", "error");
    recorded.record("reason", "tls_handshake");
    drop(recorded);
  });
  assert_eq!(*seen.lock(), vec!["failed", "recorded"]);
  assert_eq!(ring_names(&traces), vec!["failed", "recorded"]);
  assert_eq!(traces.dropped(), 2);
}

#[test]
fn only_the_roots_outcome_counts() {
  let (layer, traces) = fibre_tracing::with_policy(16, none_but(&["error"]));
  under(layer, || {
    tracing::info_span!("request", fibre.root = true, fibre.outcome = "ok").in_scope(|| {
      tracing::info_span!("call", fibre.outcome = "error").in_scope(|| {});
    });
  });
  assert!(traces.is_empty());
  assert_eq!(traces.dropped(), 1);
}

#[test]
fn a_root_open_longer_than_slower_than_is_kept_when_the_rest_are_dropped() {
  let policy = KeepPolicy { outcomes: Vec::new(), slower_than: Some(Duration::from_millis(20)), rest: 0.0 };
  let (layer, traces) = fibre_tracing::with_policy(16, policy);
  let seen = listened(&traces);
  under(layer, || {
    tracing::info_span!("slow", fibre.root = true).in_scope(|| std::thread::sleep(Duration::from_millis(30)));
    tracing::info_span!("fast", fibre.root = true).in_scope(|| {});
  });
  assert_eq!(*seen.lock(), vec!["slow"]);
  assert_eq!(ring_names(&traces), vec!["slow"]);
  assert_eq!(traces.dropped(), 1);
}

#[test]
fn a_dropped_trace_reaches_no_listener_and_no_ring_and_is_counted() {
  let (layer, traces) = fibre_tracing::with_policy(16, none_but(&[]));
  let seen = listened(&traces);
  under(layer, || {
    for _ in 0..7 {
      tracing::info_span!("request", fibre.root = true).in_scope(|| {
        tracing::info_span!("step").in_scope(|| {});
      });
    }
  });
  assert!(seen.lock().is_empty());
  assert!(traces.is_empty());
  assert_eq!(traces.dropped(), 7);
}

#[test]
fn a_zero_ring_still_counts_dropped_traces() {
  let (layer, traces) = fibre_tracing::with_policy(0, none_but(&["error"]));
  let seen = listened(&traces);
  under(layer, || {
    tracing::info_span!("kept", fibre.root = true, fibre.outcome = "error").in_scope(|| {});
    tracing::info_span!("dropped", fibre.root = true).in_scope(|| {});
  });
  assert_eq!(*seen.lock(), vec!["kept"]);
  assert_eq!(traces.dropped(), 1);
}

fn kept_ids(rest: f64, count: u64) -> HashSet<u64> {
  let policy = KeepPolicy { outcomes: Vec::new(), slower_than: None, rest };
  let (layer, traces) = fibre_tracing::with_policy(0, policy);
  let kept: Arc<Mutex<HashSet<u64>>> = Arc::new(Mutex::new(HashSet::new()));
  let into = kept.clone();
  traces.on_finish(move |trace| {
    let bytes: [u8; 8] = trace.trace_id[8..].try_into().unwrap();
    into.lock().insert(u64::from_be_bytes(bytes));
  });
  under(layer, || {
    for n in 0..count {
      let id = format!("{:016x}{n:016x}", 0x0123_4567_89ab_cdefu64);
      tracing::info_span!("request", fibre.root = true, fibre.trace_id = id.as_str()).in_scope(|| {});
    }
  });
  assert_eq!(traces.dropped() + kept.lock().len() as u64, count);
  let kept = kept.lock().clone();
  kept
}

#[test]
fn rest_keeps_about_that_fraction_of_other_traces() {
  for rest in [0.1, 0.25, 0.5, 0.9] {
    let kept = kept_ids(rest, 10_000).len() as f64 / 10_000.0;
    assert!((kept - rest).abs() < 0.03, "rest {rest} kept {kept}");
  }
  assert!(kept_ids(0.0, 1_000).is_empty());
  assert_eq!(kept_ids(1.0, 1_000).len(), 1_000);
}

#[test]
fn rest_judges_the_same_trace_id_the_same_way_every_time() {
  let first = kept_ids(0.3, 2_000);
  let second = kept_ids(0.3, 2_000);
  assert_eq!(first, second);
  let wider = kept_ids(0.6, 2_000);
  assert!(first.is_subset(&wider), "a trace kept at a smaller fraction is kept at a larger one");
}

#[test]
fn rest_keeps_about_that_fraction_of_fresh_ids() {
  let policy = KeepPolicy { outcomes: Vec::new(), slower_than: None, rest: 0.5 };
  let (layer, traces) = fibre_tracing::with_policy(0, policy);
  under(layer, || {
    for _ in 0..4_000 {
      tracing::info_span!("request", fibre.root = true).in_scope(|| {});
    }
  });
  let dropped = traces.dropped() as f64 / 4_000.0;
  assert!((dropped - 0.5).abs() < 0.05, "dropped {dropped}");
}

#[test]
fn keeps_judges_a_finished_trace_by_the_same_rules() {
  let (layer, traces) = fibre_tracing::layer();
  under(layer, || {
    tracing::info_span!("failed", fibre.root = true, fibre.outcome = "error").in_scope(|| {});
    tracing::info_span!("fine", fibre.root = true, fibre.outcome = "ok").in_scope(|| {});
  });
  let held = traces.recent(2);
  let policy = none_but(&["error"]);
  assert!(policy.keeps(&held[0]));
  assert!(!policy.keeps(&held[1]));
  assert!(KeepPolicy::default().keeps(&held[1]));
}

#[test]
fn a_policy_set_through_the_handle_judges_every_root_that_closes_after_it() {
  let (layer, traces) = fibre_tracing::layer();
  let seen = listened(&traces);
  under(layer, || {
    tracing::info_span!("before", fibre.root = true, fibre.outcome = "ok").in_scope(|| {});
    traces.set_policy(none_but(&["error"]));
    tracing::info_span!("fine", fibre.root = true, fibre.outcome = "ok").in_scope(|| {});
    tracing::info_span!("failed", fibre.root = true, fibre.outcome = "error").in_scope(|| {});
  });
  assert_eq!(*seen.lock(), vec!["before", "failed"]);
  assert_eq!(ring_names(&traces), vec!["before", "failed"]);
  assert_eq!(traces.dropped(), 1);
}

#[test]
fn a_root_open_while_the_policy_changes_is_judged_by_the_new_policy() {
  let (layer, traces) = fibre_tracing::layer();
  under(layer, || {
    tracing::info_span!("spanning", fibre.root = true, fibre.outcome = "ok").in_scope(|| {
      traces.set_policy(none_but(&["error"]));
    });
  });
  assert!(traces.is_empty());
  assert_eq!(traces.dropped(), 1);
}

#[test]
fn the_dropped_count_carries_across_a_policy_change() {
  let (layer, traces) = fibre_tracing::with_policy(16, none_but(&[]));
  under(layer, || {
    tracing::info_span!("first", fibre.root = true).in_scope(|| {});
    traces.set_policy(KeepPolicy::default());
    tracing::info_span!("second", fibre.root = true).in_scope(|| {});
    traces.set_policy(none_but(&[]));
    tracing::info_span!("third", fibre.root = true).in_scope(|| {});
  });
  assert_eq!(ring_names(&traces), vec!["second"]);
  assert_eq!(traces.dropped(), 2);
}

#[test]
fn every_clone_of_the_handle_reads_back_the_policy_set_through_any_of_them() {
  let (_layer, traces) = fibre_tracing::layer();
  assert_eq!(traces.policy(), KeepPolicy::default());
  let policy = KeepPolicy { outcomes: vec!["error".to_string()], slower_than: Some(Duration::from_millis(250)), rest: 0.1 };
  traces.clone().set_policy(policy.clone());
  assert_eq!(traces.policy(), policy);
}
