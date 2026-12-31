//! Sliding-window login brute-force rate limiter and bounded concurrency guard.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Configuration for [`LoginRateLimiter`].
#[derive(Debug, Clone)]
pub struct LoginRateLimitConfig {
    pub window: Duration,
    pub max_failures_per_email: usize,
    pub max_attempts_per_ip: usize,
    pub max_in_flight_per_ip: usize,
    pub max_in_flight_global: usize,
    pub max_tracked_keys: usize,
}

impl Default for LoginRateLimitConfig {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(60),
            max_failures_per_email: 10,
            max_attempts_per_ip: 30,
            max_in_flight_per_ip: 2,
            max_in_flight_global: 8,
            max_tracked_keys: 10_000,
        }
    }
}

/// Rejection returned when a login request violates rate or concurrency caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginLimitError {
    RateLimited { retry_after_secs: u64 },
    GlobalConcurrencyExhausted,
}

#[derive(Default)]
struct RateLimitState {
    ip_attempts: HashMap<String, VecDeque<Instant>>,
    email_failures: HashMap<String, VecDeque<Instant>>,
    in_flight_by_ip: HashMap<String, usize>,
}

/// RAII guard releasing both per-IP occupancy and global semaphore permit on drop.
pub struct LoginPermitGuard {
    ip: String,
    state: Arc<Mutex<RateLimitState>>,
    _global_permit: OwnedSemaphorePermit,
}

impl Drop for LoginPermitGuard {
    fn drop(&mut self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = g.in_flight_by_ip.get_mut(&self.ip) {
            if *count <= 1 {
                g.in_flight_by_ip.remove(&self.ip);
            } else {
                *count -= 1;
            }
        }
    }
}

/// Thread-safe sliding-window login rate limiter.
#[derive(Clone)]
pub struct LoginRateLimiter {
    config: LoginRateLimitConfig,
    state: Arc<Mutex<RateLimitState>>,
    global_semaphore: Arc<Semaphore>,
}

impl Default for LoginRateLimiter {
    fn default() -> Self {
        Self::new(LoginRateLimitConfig::default())
    }
}

impl LoginRateLimiter {
    pub fn new(config: LoginRateLimitConfig) -> Self {
        let permits = config.max_in_flight_global.max(1);
        Self {
            config,
            state: Arc::new(Mutex::new(RateLimitState::default())),
            global_semaphore: Arc::new(Semaphore::new(permits)),
        }
    }

    pub fn acquire(
        &self,
        client_ip: &str,
        normalized_email: &str,
    ) -> Result<LoginPermitGuard, LoginLimitError> {
        let now = Instant::now();
        let window = self.config.window;
        let max_keys = self.config.max_tracked_keys.max(1);
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if self.config.max_failures_per_email > 0 {
            if let Some(bucket) = g.email_failures.get_mut(normalized_email) {
                prune_bucket(bucket, now, window);
                if bucket.len() >= self.config.max_failures_per_email {
                    return Err(LoginLimitError::RateLimited {
                        retry_after_secs: retry_after_secs(bucket, now, window),
                    });
                }
                if bucket.is_empty() {
                    g.email_failures.remove(normalized_email);
                }
            }
        }

        if self.config.max_attempts_per_ip > 0 {
            if let Some(bucket) = g.ip_attempts.get_mut(client_ip) {
                prune_bucket(bucket, now, window);
                if bucket.len() >= self.config.max_attempts_per_ip {
                    return Err(LoginLimitError::RateLimited {
                        retry_after_secs: retry_after_secs(bucket, now, window),
                    });
                }
                if bucket.is_empty() {
                    g.ip_attempts.remove(client_ip);
                }
            }
        }

        let in_flight = g.in_flight_by_ip.get(client_ip).copied().unwrap_or(0);
        if in_flight >= self.config.max_in_flight_per_ip.max(1) {
            return Err(LoginLimitError::RateLimited {
                retry_after_secs: 1,
            });
        }

        let permit = Arc::clone(&self.global_semaphore)
            .try_acquire_owned()
            .map_err(|_| LoginLimitError::GlobalConcurrencyExhausted)?;

        if self.config.max_attempts_per_ip > 0 {
            record_bounded(&mut g.ip_attempts, client_ip, now, window, max_keys);
        }
        *g.in_flight_by_ip.entry(client_ip.to_string()).or_insert(0) += 1;

        Ok(LoginPermitGuard {
            ip: client_ip.to_string(),
            state: Arc::clone(&self.state),
            _global_permit: permit,
        })
    }

    pub fn record_email_failure(&self, normalized_email: &str) {
        if self.config.max_failures_per_email == 0 {
            return;
        }
        let now = Instant::now();
        let max_keys = self.config.max_tracked_keys.max(1);
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        record_bounded(
            &mut g.email_failures,
            normalized_email,
            now,
            self.config.window,
            max_keys,
        );
    }

    pub fn clear_email_failures(&self, normalized_email: &str) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.email_failures.remove(normalized_email);
    }
}

fn prune_bucket(bucket: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while let Some(&front) = bucket.front() {
        if now.saturating_duration_since(front) >= window {
            bucket.pop_front();
        } else {
            break;
        }
    }
}

fn retry_after_secs(bucket: &VecDeque<Instant>, now: Instant, window: Duration) -> u64 {
    let Some(&oldest) = bucket.front() else {
        return 1;
    };
    let rem = window.saturating_sub(now.saturating_duration_since(oldest));
    let secs = rem.as_secs();
    if rem.subsec_nanos() > 0 {
        secs.saturating_add(1).max(1)
    } else {
        secs.max(1)
    }
}

fn record_bounded(
    map: &mut HashMap<String, VecDeque<Instant>>,
    key: &str,
    now: Instant,
    window: Duration,
    max_keys: usize,
) {
    if let Some(bucket) = map.get_mut(key) {
        prune_bucket(bucket, now, window);
        bucket.push_back(now);
        return;
    }
    if map.len() >= max_keys {
        map.retain(|_, b| {
            prune_bucket(b, now, window);
            !b.is_empty()
        });
    }
    while map.len() >= max_keys {
        let oldest = map
            .iter()
            .min_by_key(|(_, b)| b.back().copied().unwrap_or(now))
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                map.remove(&k);
            }
            None => break,
        }
    }
    let mut bucket = VecDeque::with_capacity(4);
    bucket.push_back(now);
    map.insert(key.to_string(), bucket);
}
