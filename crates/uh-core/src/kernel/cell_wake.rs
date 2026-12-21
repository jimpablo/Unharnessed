//! The cell wake: the session's signal that a call waiting on a running
//! cell should return early, because a message for the running turn
//! arrived (a steer). The cell itself is never signalled: it keeps running
//! in the kernel, and its completion comes later, like any cell that
//! outlived its call's wait.

use std::sync::Arc;

use tokio::sync::watch;

/// The level behind the wake: `true` while a message for the running turn
/// waits, so a wait that subscribed after it arrived still ends early.
pub type CellWakePending = Arc<dyn Fn() -> bool + Send + Sync>;

/// A shared wake source: [`CellWake::request`] fires every subscription made
/// before it, and the optional [`CellWake::pending`] level covers a request
/// made before a subscription.
#[derive(Clone)]
pub struct CellWake {
    sender: Arc<watch::Sender<u64>>,
    pending: Option<CellWakePending>,
}

impl std::fmt::Debug for CellWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CellWake")
            .field("pending", &self.pending.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for CellWake {
    fn default() -> Self {
        Self::new(None)
    }
}

impl CellWake {
    /// A wake whose level, when given, says a message is already waiting.
    #[must_use]
    pub fn new(pending: Option<CellWakePending>) -> Self {
        Self {
            sender: Arc::new(watch::channel(0_u64).0),
            pending,
        }
    }

    /// Fire every live subscription once.
    pub fn request(&self) {
        self.sender
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Whether a message is already waiting (the level; `false` without one).
    #[must_use]
    pub fn pending(&self) -> bool {
        self.pending.as_ref().is_some_and(|pending| pending())
    }

    /// A subscription that fires on the next request.
    #[must_use]
    pub fn subscribe(&self) -> CellWakeReceiver {
        let mut receiver = self.sender.subscribe();
        receiver.borrow_and_update();
        CellWakeReceiver { receiver }
    }
}

/// One wait's subscription.
#[derive(Debug)]
pub struct CellWakeReceiver {
    receiver: watch::Receiver<u64>,
}

impl CellWakeReceiver {
    /// Resolve on the next request (never, once every sender is gone).
    pub async fn awakened(&mut self) {
        if self.receiver.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
