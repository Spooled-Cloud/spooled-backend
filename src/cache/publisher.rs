//! Realtime events on their way to Redis.
//!
//! One task per process sends them, in the order they were handed over, many in
//! one round trip. A request used to wait for each of its events (a hundred
//! round trips for a bulk enqueue), and for half a second each when Redis hung.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tracing::warn;

use super::RedisCache;

/// Bytes that may wait. A `job.completed` carries the job's result, so a count
/// of events would not bound the memory.
const ROOM_BYTES: usize = 32 * 1024 * 1024;

/// Bytes and events of one round trip.
const BATCH_BYTES: usize = 1024 * 1024;
const BATCH_EVENTS: usize = 256;

enum Handed {
    Event {
        channel: String,
        message: String,
        room: OwnedSemaphorePermit,
    },
    /// Everything handed over before this has been sent.
    Flush(oneshot::Sender<()>),
}

pub(super) struct Publisher {
    queue: mpsc::UnboundedSender<Handed>,
    room: Arc<Semaphore>,
    dropped: Arc<AtomicU64>,
}

impl Publisher {
    pub(super) fn start(cache: RedisCache) -> Self {
        let (queue, handed) = mpsc::unbounded_channel();
        let dropped = Arc::new(AtomicU64::new(0));
        tokio::spawn(send_all(cache, handed, Arc::clone(&dropped)));
        Self {
            queue,
            room: Arc::new(Semaphore::new(ROOM_BYTES)),
            dropped,
        }
    }

    pub(super) fn publish(&self, channel: String, message: String) {
        let size = u32::try_from(message.len()).unwrap_or(u32::MAX);
        match Arc::clone(&self.room).try_acquire_many_owned(size) {
            Ok(room) => {
                let _ = self.queue.send(Handed::Event {
                    channel,
                    message,
                    room,
                });
            }
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(super) async fn flush(&self, limit: Duration) {
        let (done, sent) = oneshot::channel();
        if self.queue.send(Handed::Flush(done)).is_ok() {
            let _ = tokio::time::timeout(limit, sent).await;
        }
    }
}

async fn send_all(
    cache: RedisCache,
    mut handed: mpsc::UnboundedReceiver<Handed>,
    dropped: Arc<AtomicU64>,
) {
    let mut failing = false;
    while let Some(mut next) = handed.recv().await {
        let mut events = redis::pipe();
        let mut rooms = Vec::new();
        let mut bytes = 0;
        let mut flushed = None;
        loop {
            match next {
                Handed::Event {
                    channel,
                    message,
                    room,
                } => {
                    bytes += message.len();
                    events.publish(channel, message).ignore();
                    rooms.push(room);
                }
                Handed::Flush(done) => {
                    flushed = Some(done);
                    break;
                }
            }
            if bytes >= BATCH_BYTES || rooms.len() >= BATCH_EVENTS {
                break;
            }
            match handed.try_recv() {
                Ok(more) => next = more,
                Err(_) => break,
            }
        }
        if !rooms.is_empty() {
            // Two lines per outage, not one per batch.
            match cache.publish_pipeline(&events).await {
                Ok(()) => {
                    failing = false;
                    let lost = dropped.swap(0, Ordering::Relaxed);
                    if lost > 0 {
                        warn!(lost, "Realtime events were lost");
                    }
                }
                Err(e) => {
                    dropped.fetch_add(rooms.len() as u64, Ordering::Relaxed);
                    if !failing {
                        warn!(error = %e, "Realtime events cannot be published");
                    }
                    failing = true;
                }
            }
        }
        if let Some(done) = flushed {
            let _ = done.send(());
        }
    }
}
