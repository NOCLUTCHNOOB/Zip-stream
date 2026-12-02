//! A global cap on concurrent requests, shared by every reader.

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zs_core::{Error, Result};

#[derive(Clone)]
pub struct ConnectionGate(Arc<Semaphore>);

impl ConnectionGate {
    pub fn new(permits: usize) -> Self {
        Self(Arc::new(Semaphore::new(permits.max(1))))
    }

    /// Waits for a permit; it is held for the duration of one `read_range` call.
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit> {
        self.0
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Cancelled)
    }

    pub fn available(&self) -> usize {
        self.0.available_permits()
    }
}
