use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// Lightweight per-hostname request spacer preventing aggressive burst scraping.
pub(crate) struct HostRateLimiter {
    min_interval: Duration,
    next_allowed: Mutex<HashMap<String, Instant>>,
}

impl HostRateLimiter {
    #[must_use]
    pub(crate) fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            next_allowed: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn acquire(&self, host: &str) {
        if self.min_interval.is_zero() {
            return;
        }
        let key = host.to_ascii_lowercase();
        let sleep_until = {
            let mut guard = self.next_allowed.lock().await;
            let now = Instant::now();
            // Bound map size to prevent unbounded growth across thousands of distinct domains.
            if guard.len() > 2048 {
                guard.retain(|_, ts| *ts > now);
            }
            match guard.get(&key).copied() {
                Some(scheduled) if scheduled > now => {
                    let next = scheduled + self.min_interval;
                    guard.insert(key, next);
                    Some(scheduled)
                }
                _ => {
                    guard.insert(key, now + self.min_interval);
                    None
                }
            }
        };

        if let Some(deadline) = sleep_until {
            tokio::time::sleep_until(deadline).await;
        }
    }
}
