//! The events of an organization that wait for one open stream.
//!
//! The Redis client reads a subscription as fast as Redis sends it, into a queue
//! without an end. A client that stopped reading made the server keep every event
//! of its organization, once per open stream. So a task empties that queue all the
//! time, and what waits for the client is limited: a stream that falls too far
//! behind ends, and its client connects again.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use futures::{Stream, StreamExt};
use tokio::sync::mpsc;
use tracing::warn;

/// Bytes that may wait for one stream. Room for some ten thousand ordinary events:
/// one sweep can settle thousands of jobs in a moment, faster than they are sent.
const MAX_WAITING_PER_STREAM: usize = 4 * 1024 * 1024;
/// Bytes that may wait for all streams of this server.
const MAX_WAITING_ON_SERVER: usize = 64 * 1024 * 1024;
/// A stream with less than this keeps its place also when the server is full, so
/// that those who do not read cannot end the streams of those who do.
const ALWAYS_ALLOWED_PER_STREAM: usize = 128 * 1024;
/// What an event costs besides its text.
const EVENT_OVERHEAD: usize = 128;

static ON_SERVER: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);

/// The place an event takes while it waits.
struct Place {
    bytes: usize,
    stream: Arc<AtomicUsize>,
    server: Arc<AtomicUsize>,
}

impl Place {
    /// `None`: the stream has fallen too far behind.
    fn take(bytes: usize, stream: &Arc<AtomicUsize>, server: &Arc<AtomicUsize>) -> Option<Self> {
        let before = stream.fetch_add(bytes, Ordering::Relaxed);
        let on_server = server.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let place = Self {
            bytes,
            stream: Arc::clone(stream),
            server: Arc::clone(server),
        };
        // An event never waits behind nothing, however large it is.
        let fits = before == 0
            || before + bytes <= ALWAYS_ALLOWED_PER_STREAM
            || (before + bytes <= MAX_WAITING_PER_STREAM && on_server <= MAX_WAITING_ON_SERVER);
        fits.then_some(place)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.stream.fetch_sub(self.bytes, Ordering::Relaxed);
        self.server.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

pub(super) struct OrgEvents(mpsc::UnboundedReceiver<(String, Place)>);

impl OrgEvents {
    pub(super) fn new(
        org_id: &str,
        payloads: impl Stream<Item = String> + Send + Unpin + 'static,
    ) -> Self {
        Self::counted(org_id, payloads, Arc::clone(&ON_SERVER))
    }

    fn counted(
        org_id: &str,
        mut payloads: impl Stream<Item = String> + Send + Unpin + 'static,
        server: Arc<AtomicUsize>,
    ) -> Self {
        // Without a limit of its own: every event in it has its `Place`.
        let (waiting, receiver) = mpsc::unbounded_channel();
        let org_id = org_id.to_string();
        tokio::spawn(async move {
            let stream = Arc::default();
            loop {
                let payload = tokio::select! {
                    // The client is gone: the subscription ends with this task.
                    () = waiting.closed() => return,
                    payload = payloads.next() => payload,
                };
                let Some(payload) = payload else { return };
                let Some(place) = Place::take(payload.len() + EVENT_OVERHEAD, &stream, &server)
                else {
                    warn!(org_id = %org_id, "Ending a realtime stream whose client does not keep up");
                    return;
                };
                if waiting.send((payload, place)).is_err() {
                    return;
                }
            }
        });
        Self(receiver)
    }

    /// The next event; `None` once the channel is closed, or the client was too slow.
    pub(super) async fn next(&mut self) -> Option<String> {
        self.0.recv().await.map(|(payload, _place)| payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream of `events`, which stays open like a subscription.
    fn subscription(
        events: impl IntoIterator<Item = String>,
    ) -> impl Stream<Item = String> + Send + Unpin + 'static {
        let events: Vec<String> = events.into_iter().collect();
        futures::stream::iter(events).chain(futures::stream::pending())
    }

    async fn settled(server: &Arc<AtomicUsize>) -> usize {
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        server.load(Ordering::Relaxed)
    }

    #[tokio::test]
    async fn a_client_that_does_not_read_ends_at_its_limit() {
        let server = Arc::default();
        let event = "x".repeat(60 * 1024);
        let mut events =
            OrgEvents::counted("org", subscription(vec![event; 200]), Arc::clone(&server));
        let waiting = settled(&server).await;
        assert!(waiting > MAX_WAITING_PER_STREAM / 2, "{waiting}");
        assert!(waiting <= MAX_WAITING_PER_STREAM, "{waiting}");

        // It gets what has waited, then the end.
        let mut received = 0;
        while events.next().await.is_some() {
            received += 1;
        }
        assert!((60..200).contains(&received), "{received}");
        assert_eq!(settled(&server).await, 0);
    }

    #[tokio::test]
    async fn a_client_that_reads_gets_everything_also_large_events() {
        let server = Arc::default();
        let (sender, receiver) = mpsc::channel(1);
        let payloads = Box::pin(futures::stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|payload| (payload, receiver))
        }));
        let mut events = OrgEvents::counted("org", payloads, Arc::clone(&server));
        for size in [10, 3 * MAX_WAITING_PER_STREAM, 20] {
            sender.send("x".repeat(size)).await.unwrap();
            assert_eq!(events.next().await.unwrap().len(), size);
        }
        drop(sender);
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn a_full_server_ends_only_streams_that_are_far_behind() {
        let server: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(MAX_WAITING_ON_SERVER));
        let small = || "x".repeat(10 * 1024);
        let mut keeps_up = OrgEvents::counted(
            "org",
            subscription((0..5).map(|_| small())),
            Arc::clone(&server),
        );
        let mut behind = OrgEvents::counted(
            "org",
            subscription((0..50).map(|_| small())),
            Arc::clone(&server),
        );
        settled(&server).await;
        for _ in 0..5 {
            assert!(keeps_up.next().await.is_some());
        }
        let mut received = 0;
        while behind.next().await.is_some() {
            received += 1;
        }
        assert!((1..=12).contains(&received), "{received}");
    }

    #[tokio::test]
    async fn a_client_that_left_frees_its_place() {
        let server = Arc::default();
        let events = OrgEvents::counted(
            "org",
            subscription(vec!["x".repeat(1000); 20]),
            Arc::clone(&server),
        );
        assert!(settled(&server).await > 0);
        drop(events);
        assert_eq!(settled(&server).await, 0);
    }
}
