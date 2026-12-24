//! Tells long-lived connections that the server is going away, and waits for
//! them to say goodbye.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

/// One per process; clones share it.
#[derive(Clone)]
pub struct Shutdown {
    begun: Arc<watch::Sender<bool>>,
    open: Arc<watch::Sender<usize>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self {
            begun: Arc::new(watch::channel(false).0),
            open: Arc::new(watch::channel(0).0),
        }
    }
}

impl Shutdown {
    pub fn begin(&self) {
        self.begun.send_replace(true);
    }

    pub fn has_begun(&self) -> bool {
        *self.begun.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.begun.subscribe()
    }

    /// Resolves once the shutdown has begun.
    pub fn begun(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut begun = self.begun.subscribe();
        // Holds a sender, so the channel cannot close before it says so.
        let sender = Arc::clone(&self.begun);
        async move {
            let _ = begun.wait_for(|begun| *begun).await;
            drop(sender);
        }
    }

    /// Wait for `period`; `true` as soon as the shutdown has begun.
    pub async fn within(&self, period: Duration) -> bool {
        tokio::time::timeout(period, self.begun()).await.is_ok()
    }

    /// Something the end of the process waits for, until it is dropped.
    pub fn hold(&self) -> Hold {
        self.open.send_modify(|open| *open += 1);
        Hold(Arc::clone(&self.open))
    }

    /// Resolves once nothing is held any more.
    pub async fn released(&self) {
        let _ = self.open.subscribe().wait_for(|open| *open == 0).await;
    }
}

/// See [`Shutdown::hold`].
pub struct Hold(Arc<watch::Sender<usize>>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.send_modify(|open| *open -= 1);
    }
}
