use crate::config::DriverKind;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

type DriverSlotMap = HashMap<DriverKind, Arc<Mutex<Option<Instant>>>>;

/// Per-driver async rate limiter so concurrent multi-school syncs never burst a single upstream host.
#[derive(Clone)]
pub struct DriverRateLimiter {
    min_interval: Duration,
    slots: Arc<Mutex<DriverSlotMap>>,
}

impl DriverRateLimiter {
    #[must_use]
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            slots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Acquires a per-driver slot, ensuring at least `min_interval` elapses between dispatches.
    pub async fn wait_turn(&self, driver: DriverKind) {
        if self.min_interval.is_zero() {
            return;
        }
        let slot = {
            let mut guard = self.slots.lock().await;
            Arc::clone(
                guard
                    .entry(driver)
                    .or_insert_with(|| Arc::new(Mutex::new(None))),
            )
        };
        let mut last = slot.lock().await;
        if let Some(prev) = *last
            && let Some(remaining) = self.min_interval.checked_sub(prev.elapsed())
            && !remaining.is_zero()
        {
            tokio::time::sleep(remaining).await;
        }
        *last = Some(Instant::now());
    }
}
