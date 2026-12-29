mod common;
use common::*;

use fibre::error::{RecvError, SendError, TryRecvError};
use fibre::spmc::topic as spmc_topic;
use std::collections::HashSet;
use std::sync::{Arc, Barrier};
use std::thread;

#[test]
fn sync_topic_single_subscriber_receives() {
  let (tx, rx) = spmc_topic::channel::<&str, String>(16);
  rx.subscribe("topic1");

  tx.send("topic1", "hello".to_string()).unwrap();
  tx.send("topic2", "world".to_string()).unwrap(); // This should be ignored

  assert_eq!(rx.recv().unwrap(), ("topic1", "hello".to_string()));
  // Receiver's mailbox should now be empty
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn sync_topic_multiple_subscribers_same_topic() {
  let (tx, rx1) = spmc_topic::channel(16);
  let rx2 = rx1.clone();
  let rx3 = rx1.clone();

  rx1.subscribe("news");
  rx2.subscribe("news");
  rx3.subscribe("news");

  let barrier = Arc::new(Barrier::new(4));
  let mut handles = vec![];

  let t1_barrier = barrier.clone();
  handles.push(thread::spawn(move || {
    t1_barrier.wait();
    assert_eq!(rx1.recv().unwrap().1, "breaking news");
  }));
  let t2_barrier = barrier.clone();
  handles.push(thread::spawn(move || {
    t2_barrier.wait();
    assert_eq!(rx2.recv().unwrap().1, "breaking news");
  }));
  let t3_barrier = barrier.clone();
  handles.push(thread::spawn(move || {
    t3_barrier.wait();
    assert_eq!(rx3.recv().unwrap().1, "breaking news");
  }));

  barrier.wait();
  tx.send("news", "breaking news".to_string()).unwrap();

  for h in handles {
    h.join().unwrap();
  }
}

#[test]
fn sync_topic_unsubscribe_works() {
  let (tx, rx) = spmc_topic::channel(16);
  rx.subscribe("topic1");

  tx.send("topic1", "first".to_string()).unwrap();
  assert_eq!(rx.recv().unwrap().1, "first");

  rx.unsubscribe(&"topic1");
  tx.send("topic1", "second".to_string()).unwrap();

  // Give a moment for the message to be (not) delivered
  thread::sleep(SHORT_TIMEOUT);

  // Should be empty as we are no longer subscribed
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn sync_topic_slow_consumer_drops_messages() {
  // Mailbox capacity of 1
  let (tx, rx) = spmc_topic::channel(1);
  rx.subscribe("important");

  // First message fills the mailbox
  tx.send("important", "msg1".to_string()).unwrap();

  // These next two messages should be dropped because the consumer is slow
  // and the mailbox is full. The sender does NOT block.
  tx.send("important", "msg2".to_string()).unwrap();
  tx.send("important", "msg3".to_string()).unwrap();

  // Check internal dropped count (test-only helper would be nice, but we can infer)

  // Consumer finally receives the first message
  assert_eq!(rx.recv().unwrap().1, "msg1");

  // The mailbox is now empty. msg2 and msg3 were dropped.
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn sync_topic_sender_drop_disconnects_receivers() {
  let (tx, rx) = spmc_topic::channel(16);
  rx.subscribe("a");
  tx.send("a", 1).unwrap();

  // Drop the sender
  drop(tx);

  assert_eq!(rx.recv().unwrap().1, 1);
  // Now that the buffer is empty and sender is gone, it's disconnected
  assert_eq!(rx.recv(), Err(RecvError::Disconnected));
}

#[test]
fn sync_topic_all_receivers_drop_closes_sender() {
  let (tx, rx1) = spmc_topic::channel::<&str, i32>(16);
  let rx2 = rx1.clone();

  rx1.subscribe("a");
  rx2.subscribe("b");

  // Senders can still send
  assert!(tx.send("a", 1).is_ok());

  drop(rx1);
  drop(rx2);

  // Give a moment for the drop to propagate
  thread::sleep(SHORT_TIMEOUT);

  // Now all receivers are gone, send should fail
  assert_eq!(tx.send("a", 2), Err(SendError::Closed));
  assert!(tx.is_closed());
}

#[test]
fn sync_topic_clone_receiver_inherits_subscriptions() {
  let (tx, rx1) = spmc_topic::channel(16);
  rx1.subscribe("a");
  rx1.subscribe("b");

  // Clone should get a copy of the subscriptions
  let rx2 = rx1.clone();

  // Unsubscribe original from "b", should not affect clone
  rx1.unsubscribe(&"b");

  tx.send("a", 10).unwrap();
  tx.send("b", 20).unwrap();

  // rx1 only gets "a"
  assert_eq!(rx1.recv().unwrap(), ("a", 10));
  assert_eq!(rx1.try_recv(), Err(TryRecvError::Empty));

  // rx2 gets both
  let mut results = HashSet::new();
  results.insert(rx2.recv().unwrap());
  results.insert(rx2.recv().unwrap());

  let expected: HashSet<(&str, i32)> = [("a", 10), ("b", 20)].iter().cloned().collect();
  assert_eq!(results, expected);
}

#[test]
fn sync_topic_send_counted_reports_full_mailboxes() {
  let (tx, rx) = spmc_topic::channel::<&str, u32>(1);
  rx.subscribe("news");

  assert_eq!(
    tx.send_counted("news", 1).unwrap(),
    spmc_topic::Delivery {
      delivered: 1,
      dropped: 0
    }
  );
  assert_eq!(
    tx.send_counted("news", 2).unwrap(),
    spmc_topic::Delivery {
      delivered: 0,
      dropped: 1
    }
  );
  assert_eq!(rx.recv().unwrap(), ("news", 1));
}

fn delivery(delivered: usize, dropped: usize) -> spmc_topic::Delivery {
  spmc_topic::Delivery { delivered, dropped }
}

#[test]
fn sync_topic_send_counted_to_a_topic_nobody_subscribed_to_counts_nothing() {
  let (tx, rx) = spmc_topic::channel::<&str, u32>(4);
  rx.subscribe("news");

  assert_eq!(tx.send_counted("weather", 1).unwrap(), delivery(0, 0));
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn sync_topic_send_counted_counts_each_subscriber_on_its_own() {
  let (tx, slow) = spmc_topic::channel::<&str, u32>(1);
  let quick = slow.clone();
  slow.subscribe("news");
  quick.subscribe("news");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(2, 0));
  assert_eq!(quick.recv().unwrap(), ("news", 1));

  assert_eq!(tx.send_counted("news", 2).unwrap(), delivery(1, 1));
  assert_eq!(quick.recv().unwrap(), ("news", 2));
  assert_eq!(slow.recv().unwrap(), ("news", 1));
  assert_eq!(slow.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn sync_topic_send_counted_counts_only_the_topics_own_subscribers() {
  let (tx, news) = spmc_topic::channel::<&str, u32>(4);
  let weather = news.clone();
  let both = news.clone();
  news.subscribe("news");
  weather.subscribe("weather");
  both.subscribe("news");
  both.subscribe("weather");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(2, 0));
  assert_eq!(tx.send_counted("weather", 2).unwrap(), delivery(2, 0));
  assert_eq!(weather.recv().unwrap(), ("weather", 2));
  assert_eq!(weather.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn sync_topic_send_counted_stops_counting_a_receiver_that_unsubscribed_or_was_dropped() {
  let (tx, staying) = spmc_topic::channel::<&str, u32>(4);
  let leaving = staying.clone();
  let dropped = staying.clone();
  for rx in [&staying, &leaving, &dropped] {
    rx.subscribe("news");
  }
  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(3, 0));

  leaving.unsubscribe(&"news");
  assert_eq!(tx.send_counted("news", 2).unwrap(), delivery(2, 0));

  drop(dropped);
  assert_eq!(tx.send_counted("news", 3).unwrap(), delivery(1, 0));
}

#[test]
fn sync_topic_send_counted_delivers_again_once_a_full_mailbox_is_read() {
  let (tx, rx) = spmc_topic::channel::<&str, u32>(1);
  rx.subscribe("news");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(1, 0));
  assert_eq!(tx.send_counted("news", 2).unwrap(), delivery(0, 1));
  assert_eq!(rx.recv().unwrap(), ("news", 1));
  assert_eq!(tx.send_counted("news", 3).unwrap(), delivery(1, 0));
  assert_eq!(rx.recv().unwrap(), ("news", 3));
}

#[test]
fn sync_topic_send_counted_drops_every_message_for_a_mailbox_of_no_capacity() {
  let (tx, rx) = spmc_topic::channel::<&str, u32>(0);
  rx.subscribe("news");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(0, 1));
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn sync_topic_send_counted_on_a_closed_channel_is_an_error() {
  let (closed_by_hand, rx) = spmc_topic::channel::<&str, u32>(4);
  rx.subscribe("news");
  closed_by_hand.close().unwrap();
  assert_eq!(closed_by_hand.send_counted("news", 1), Err(SendError::Closed));

  let (left_alone, last_receiver) = spmc_topic::channel::<&str, u32>(4);
  last_receiver.subscribe("news");
  drop(last_receiver);
  assert_eq!(left_alone.send_counted("news", 1), Err(SendError::Closed));
}

#[test]
fn sync_topic_send_counted_adds_up_to_what_the_receivers_hold_under_concurrent_senders() {
  const SENDERS: usize = 4;
  const SENT_BY_EACH: usize = 500;
  const ROOMY: usize = SENDERS * SENT_BY_EACH;
  const TIGHT: usize = 64;

  let (tx, roomy) = spmc_topic::channel::<&str, usize>(ROOMY);
  roomy.subscribe("news");
  let (tight_tx, tight) = spmc_topic::channel::<&str, usize>(TIGHT);
  tight.subscribe("news");
  let tx = Arc::new(tx);
  let tight_tx = Arc::new(tight_tx);
  let start = Arc::new(Barrier::new(SENDERS));

  let senders: Vec<_> = (0..SENDERS)
    .map(|sender| {
      let (tx, tight_tx, start) = (tx.clone(), tight_tx.clone(), start.clone());
      thread::spawn(move || {
        start.wait();
        let mut totals = (delivery(0, 0), delivery(0, 0));
        for n in 0..SENT_BY_EACH {
          let to_roomy = tx.send_counted("news", sender * SENT_BY_EACH + n).unwrap();
          let to_tight = tight_tx.send_counted("news", n).unwrap();
          totals.0.delivered += to_roomy.delivered;
          totals.0.dropped += to_roomy.dropped;
          totals.1.delivered += to_tight.delivered;
          totals.1.dropped += to_tight.dropped;
        }
        totals
      })
    })
    .collect();
  let mut to_roomy = delivery(0, 0);
  let mut to_tight = delivery(0, 0);
  for sender in senders {
    let (roomy_total, tight_total) = sender.join().unwrap();
    to_roomy.delivered += roomy_total.delivered;
    to_roomy.dropped += roomy_total.dropped;
    to_tight.delivered += tight_total.delivered;
    to_tight.dropped += tight_total.dropped;
  }

  assert_eq!(to_roomy, delivery(ROOMY, 0));
  let mut received = HashSet::new();
  while let Ok((_, value)) = roomy.try_recv() {
    received.insert(value);
  }
  assert_eq!(received.len(), ROOMY);

  assert_eq!(to_tight, delivery(TIGHT, ROOMY - TIGHT));
  let mut held = 0;
  while tight.try_recv().is_ok() {
    held += 1;
  }
  assert_eq!(held, to_tight.delivered);
}

#[test]
fn sync_topic_send_counted_works_on_a_sender_converted_from_async() {
  let (async_tx, async_rx) = spmc_topic::channel_async::<&str, u32>(1);
  let tx = async_tx.to_sync();
  let rx = async_rx.to_sync();
  rx.subscribe("news");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(1, 0));
  assert_eq!(tx.send_counted("news", 2).unwrap(), delivery(0, 1));
  assert_eq!(rx.recv().unwrap(), ("news", 1));
}

#[test]
fn sync_topic_send_drops_for_a_full_mailbox_and_still_answers_ok() {
  let (tx, rx) = spmc_topic::channel::<&str, u32>(1);
  rx.subscribe("news");

  assert_eq!(tx.send("news", 1), Ok(()));
  assert_eq!(tx.send("news", 2), Ok(()));
  assert_eq!(tx.send("weather", 3), Ok(()));
  assert_eq!(rx.recv().unwrap(), ("news", 1));
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}
