mod common;
use common::*;

use fibre::error::{RecvError, SendError, TryRecvError};
use fibre::spmc::topic as spmc_topic;
use std::sync::Arc;
use tokio::sync::Barrier;
use tokio::time::timeout;

#[tokio::test]
async fn async_topic_single_subscriber_receives() {
  let (tx, rx) = spmc_topic::channel_async::<&str, String>(16);
  rx.subscribe("topic1");

  tx.send("topic1", "hello".to_string()).unwrap();
  tx.send("topic2", "world".to_string()).unwrap(); // This should be ignored

  let received = timeout(SHORT_TIMEOUT, rx.recv()).await.unwrap().unwrap();
  assert_eq!(received, ("topic1", "hello".to_string()));

  // Recv should now pend
  let res = timeout(SHORT_TIMEOUT, rx.recv()).await;
  assert!(
    res.is_err(),
    "Receiver should not have received a second message"
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_topic_multiple_subscribers_same_topic() {
  let (tx, rx1) = spmc_topic::channel_async(16);
  let rx2 = rx1.clone();
  let rx3 = rx1.clone();

  rx1.subscribe("news");
  rx2.subscribe("news");
  rx3.subscribe("news");

  let barrier = Arc::new(Barrier::new(4));

  let h1 = {
    let barrier = barrier.clone();
    tokio::spawn(async move {
      barrier.wait().await;
      assert_eq!(rx1.recv().await.unwrap().1, "breaking news");
    })
  };
  let h2 = {
    let barrier = barrier.clone();
    tokio::spawn(async move {
      barrier.wait().await;
      assert_eq!(rx2.recv().await.unwrap().1, "breaking news");
    })
  };
  let h3 = {
    let barrier = barrier.clone();
    tokio::spawn(async move {
      barrier.wait().await;
      assert_eq!(rx3.recv().await.unwrap().1, "breaking news");
    })
  };

  barrier.wait().await;
  tx.send("news", "breaking news".to_string()).unwrap();

  h1.await.unwrap();
  h2.await.unwrap();
  h3.await.unwrap();
}

#[tokio::test]
async fn async_topic_unsubscribe_works() {
  let (tx, rx) = spmc_topic::channel_async(16);
  rx.subscribe("topic1");

  tx.send("topic1", "first".to_string()).unwrap();
  assert_eq!(rx.recv().await.unwrap().1, "first");

  rx.unsubscribe(&"topic1");
  tx.send("topic1", "second".to_string()).unwrap();

  let res = timeout(SHORT_TIMEOUT, rx.recv()).await;
  assert!(
    res.is_err(),
    "Receiver should have timed out waiting for a message"
  );
}

#[tokio::test]
async fn async_topic_slow_consumer_drops_messages() {
  // Mailbox capacity of 1
  let (tx, rx) = spmc_topic::channel_async(1);
  rx.subscribe("important");

  tx.send("important", "msg1".to_string()).unwrap();
  tx.send("important", "msg2".to_string()).unwrap(); // Dropped
  tx.send("important", "msg3".to_string()).unwrap(); // Dropped

  assert_eq!(rx.recv().await.unwrap().1, "msg1");

  // The mailbox is now empty. msg2 and msg3 were dropped.
  let res = timeout(SHORT_TIMEOUT, rx.recv()).await;
  assert!(
    res.is_err(),
    "Receiver should have timed out, proving other messages were dropped"
  );
}

#[tokio::test]
async fn async_topic_sender_drop_disconnects_receivers() {
  let (tx, rx) = spmc_topic::channel_async(16);
  rx.subscribe("a");
  tx.send("a", 1).unwrap();

  drop(tx);

  assert_eq!(rx.recv().await.unwrap().1, 1);
  assert_eq!(rx.recv().await, Err(RecvError::Disconnected));
}

#[tokio::test]
async fn async_topic_all_receivers_drop_closes_sender() {
  let (tx, rx1) = spmc_topic::channel_async::<&str, i32>(16);
  let rx2 = rx1.clone();

  rx1.subscribe("a");
  rx2.subscribe("b");

  assert!(tx.send("a", 1).is_ok());

  drop(rx1);
  drop(rx2);

  tokio::time::sleep(SHORT_TIMEOUT).await;

  assert_eq!(tx.send("a", 2), Err(SendError::Closed));
  assert!(tx.is_closed());
}

#[tokio::test]
async fn mixed_sync_sender_async_receiver() {
  let (tx_sync, rx_sync) = spmc_topic::channel::<&str, i32>(16);
  let rx_async = rx_sync.to_async();

  rx_async.subscribe("a");

  let send_handle = tokio::task::spawn_blocking(move || {
    tx_sync.send("a", 123).unwrap();
  });

  assert_eq!(rx_async.recv().await.unwrap().1, 123);
  send_handle.await.unwrap();
}

#[tokio::test]
async fn mixed_async_sender_sync_receiver() {
  let (tx_async, rx_async) = spmc_topic::channel_async::<&str, i32>(16);
  let rx_sync = rx_async.to_sync();

  rx_sync.subscribe("b");

  let send_task = tokio::spawn(async move {
    tx_async.send("b", 456).unwrap();
  });

  let recv_handle = tokio::task::spawn_blocking(move || rx_sync.recv().unwrap());

  let result = recv_handle.await.unwrap();
  assert_eq!(result, ("b", 456));
  send_task.await.unwrap();
}

#[tokio::test]
async fn async_topic_send_counted_reports_full_mailboxes() {
  let (tx, roomy) = spmc_topic::channel_async::<&str, u32>(8);
  roomy.subscribe("news");

  assert_eq!(
    tx.send_counted("news", 1).unwrap(),
    spmc_topic::Delivery {
      delivered: 1,
      dropped: 0
    }
  );
  assert_eq!(
    tx.send_counted("nobody listens", 1).unwrap(),
    spmc_topic::Delivery {
      delivered: 0,
      dropped: 0
    }
  );
  for n in 2..=8 {
    tx.send("news", n).unwrap();
  }

  let overflowing = tx.send_counted("news", 9).unwrap();

  assert_eq!(
    overflowing,
    spmc_topic::Delivery {
      delivered: 0,
      dropped: 1
    }
  );
  assert_eq!(roomy.recv().await.unwrap(), ("news", 1));
}

#[tokio::test]
async fn async_topic_send_counted_counts_each_subscriber_on_its_own() {
  let (tx, slow) = spmc_topic::channel_async::<&str, u32>(1);
  let quick = slow.clone();
  slow.subscribe("news");
  quick.subscribe("news");

  tx.send("news", 1).unwrap();
  assert_eq!(quick.recv().await.unwrap(), ("news", 1));

  assert_eq!(
    tx.send_counted("news", 2).unwrap(),
    spmc_topic::Delivery {
      delivered: 1,
      dropped: 1
    }
  );
}

fn delivery(delivered: usize, dropped: usize) -> spmc_topic::Delivery {
  spmc_topic::Delivery { delivered, dropped }
}

#[tokio::test]
async fn async_topic_send_counted_counts_only_the_topics_own_subscribers() {
  let (tx, news) = spmc_topic::channel_async::<&str, u32>(4);
  let weather = news.clone();
  let both = news.clone();
  news.subscribe("news");
  weather.subscribe("weather");
  both.subscribe("news");
  both.subscribe("weather");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(2, 0));
  assert_eq!(tx.send_counted("weather", 2).unwrap(), delivery(2, 0));
  assert_eq!(weather.recv().await.unwrap(), ("weather", 2));
  assert_eq!(weather.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn async_topic_send_counted_stops_counting_a_receiver_that_unsubscribed_or_was_dropped() {
  let (tx, staying) = spmc_topic::channel_async::<&str, u32>(4);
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

#[tokio::test]
async fn async_topic_send_counted_delivers_again_once_a_full_mailbox_is_read() {
  let (tx, rx) = spmc_topic::channel_async::<&str, u32>(1);
  rx.subscribe("news");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(1, 0));
  assert_eq!(tx.send_counted("news", 2).unwrap(), delivery(0, 1));
  assert_eq!(rx.recv().await.unwrap(), ("news", 1));
  assert_eq!(tx.send_counted("news", 3).unwrap(), delivery(1, 0));
  assert_eq!(rx.recv().await.unwrap(), ("news", 3));
}

#[tokio::test]
async fn async_topic_send_counted_drops_every_message_for_a_mailbox_of_no_capacity() {
  let (tx, rx) = spmc_topic::channel_async::<&str, u32>(0);
  rx.subscribe("news");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(0, 1));
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn async_topic_send_counted_on_a_closed_channel_is_an_error() {
  let (closed_by_hand, rx) = spmc_topic::channel_async::<&str, u32>(4);
  rx.subscribe("news");
  closed_by_hand.close().unwrap();
  assert_eq!(closed_by_hand.send_counted("news", 1), Err(SendError::Closed));

  let (left_alone, last_receiver) = spmc_topic::channel_async::<&str, u32>(4);
  last_receiver.subscribe("news");
  drop(last_receiver);
  assert_eq!(left_alone.send_counted("news", 1), Err(SendError::Closed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_topic_send_counted_adds_up_to_what_the_receiver_holds_under_concurrent_senders() {
  const SENDERS: usize = 4;
  const SENT_BY_EACH: usize = 500;
  const TIGHT: usize = 64;

  let (tx, tight) = spmc_topic::channel_async::<&str, usize>(TIGHT);
  tight.subscribe("news");
  let tx = std::sync::Arc::new(tx);

  let senders: Vec<_> = (0..SENDERS)
    .map(|_| {
      let tx = tx.clone();
      tokio::spawn(async move {
        let mut total = delivery(0, 0);
        for n in 0..SENT_BY_EACH {
          let sent = tx.send_counted("news", n).unwrap();
          total.delivered += sent.delivered;
          total.dropped += sent.dropped;
          tokio::task::yield_now().await;
        }
        total
      })
    })
    .collect();
  let mut total = delivery(0, 0);
  for sender in senders {
    let sent = sender.await.unwrap();
    total.delivered += sent.delivered;
    total.dropped += sent.dropped;
  }

  assert_eq!(total, delivery(TIGHT, SENDERS * SENT_BY_EACH - TIGHT));
  let mut held = 0;
  while tight.try_recv().is_ok() {
    held += 1;
  }
  assert_eq!(held, total.delivered);
}

#[tokio::test]
async fn async_topic_send_counted_works_on_a_sender_converted_from_sync() {
  let (sync_tx, sync_rx) = spmc_topic::channel::<&str, u32>(1);
  let tx = sync_tx.to_async();
  let rx = sync_rx.to_async();
  rx.subscribe("news");

  assert_eq!(tx.send_counted("news", 1).unwrap(), delivery(1, 0));
  assert_eq!(tx.send_counted("news", 2).unwrap(), delivery(0, 1));
  assert_eq!(rx.recv().await.unwrap(), ("news", 1));
}

#[tokio::test]
async fn async_topic_send_drops_for_a_full_mailbox_and_still_answers_ok() {
  let (tx, rx) = spmc_topic::channel_async::<&str, u32>(1);
  rx.subscribe("news");

  assert_eq!(tx.send("news", 1), Ok(()));
  assert_eq!(tx.send("news", 2), Ok(()));
  assert_eq!(tx.send("weather", 3), Ok(()));
  assert_eq!(rx.recv().await.unwrap(), ("news", 1));
  assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}
