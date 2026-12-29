//! In-memory sliding-window login brute-force rate limiter and per-IP concurrency guard.
//!
//! Protects `/api/v1/auth/login` against:
//! - Credential stuffing / brute-force per normalized email (default: 10 failures / 60s)
//! - Distributed account spraying from one IP (default: 30 attempts / 60s)
//! - Memory exhaustion under high-cardinality IP/email spray (bounded map eviction)
//! - CPU/semaphore starvation where one attacker IP saturates all global bcrypt permits
//!   and causes `503` for legitimate tenants (per-IP concurrency cap `<= 2` in front of
//!   the global 8-permit semaphore).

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

/// Rejection reason returned by [`LoginRateLimiter::acquire`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginLimitError {
    /// Per-email failure limit, per-IP attempt limit, or per-IP concurrency cap exceeded.
    RateLimited { retry_after_secs: u64 },
    /// Global bcrypt concurrency semaphore exhausted across distinct IPs.
    GlobalConcurrencyExhausted,
}

#[derive(Default)]
struct RateLimitState {
    ip_attempts: HashMap<String, VecDeque<Instant>>,
    email_failures: HashMap<String, VecDeque<Instant>>,
    in_flight_by_ip: HashMap<String, usize>,
}

/// RAII guard releasing both the per-IP in-flight count and global semaphore permit on drop.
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

/// Bounded in-memory sliding-window login rate limiter + concurrency guard.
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
        let global_permits = config.max_in_flight_global.max(1);
        Self {
            config,
            state: Arc::new(Mutex::new(RateLimitState::default())),
            global_semaphore: Arc::new(Semaphore::new(global_permits)),
        }
    }

    /// Clear tracked sliding-window history (intended for tests or manual resets).
    pub fn reset(&self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.ip_attempts.clear();
        g.email_failures.clear();
    }

    /// Enforce sliding-window limits and per-IP/global concurrency caps before running bcrypt.
    pub fn acquire(
        &self,
        client_ip: &str,
        normalized_email: &str,
    ) -> Result<LoginPermitGuard, LoginLimitError> {
        let now = Instant::now();
        let window = self.config.window;
        let max_keys = self.config.max_tracked_keys.max(1);
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());

        // 1. Check per-email failed-attempt sliding window before burning CPU.
        if self.config.max_failures_per_email > 0 {
            if let Some(bucket) = g.email_failures.get_mut(normalized_email) {
                prune_bucket(bucket, now, window);
                if bucket.len() >= self.config.max_failures_per_email {
                    let retry_after_secs = retry_after_from_bucket(bucket, now, window);
                    return Err(LoginLimitError::RateLimited { retry_after_secs });
                }
                if bucket.is_empty() {
                    g.email_failures.remove(normalized_email);
                }
            }
        }

        // 2. Check per-IP attempt sliding window before burning CPU.
        if self.config.max_attempts_per_ip > 0 {
            if let Some(bucket) = g.ip_attempts.get_mut(client_ip) {
                prune_bucket(bucket, now, window);
                if bucket.len() >= self.config.max_attempts_per_ip {
                    let retry_after_secs = retry_after_from_bucket(bucket, now, window);
                    return Err(LoginLimitError::RateLimited { retry_after_secs });
                }
                if bucket.is_empty() {
                    g.ip_attempts.remove(client_ip);
                }
            }
        }

        // 3. Enforce per-IP concurrency cap in front of the global semaphore so one attacker IP
        //    cannot starve legitimate tenants with 503.
        let in_flight = g.in_flight_by_ip.get(client_ip).copied().unwrap_or(0);
        if in_flight >= self.config.max_in_flight_per_ip.max(1) {
            return Err(LoginLimitError::RateLimited {
                retry_after_secs: 1,
            });
        }

        // 4. Acquire a non-blocking global semaphore permit while holding the short mutex so
        //    per-IP and global occupancy stay strictly consistent.
        let permit = Arc::clone(&self.global_semaphore)
            .try_acquire_owned()
            .map_err(|_| LoginLimitError::GlobalConcurrencyExhausted)?;

        // 5. Record attempt in bounded per-IP sliding window and increment per-IP occupancy.
        if self.config.max_attempts_per_ip > 0 {
            record_bounded_hit(&mut g.ip_attempts, client_ip, now, window, max_keys);
        }
        *g.in_flight_by_ip.entry(client_ip.to_string()).or_insert(0) += 1;

        Ok(LoginPermitGuard {
            ip: client_ip.to_string(),
            state: Arc::clone(&self.state),
            _global_permit: permit,
        })
    }

    /// Record a failed credential check for `normalized_email`.
    pub fn record_email_failure(&self, normalized_email: &str) {
        if self.config.max_failures_per_email == 0 {
            return;
        }
        let now = Instant::now();
        let max_keys = self.config.max_tracked_keys.max(1);
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        record_bounded_hit(
            &mut g.email_failures,
            normalized_email,
            now,
            self.config.window,
            max_keys,
        );
    }

    /// Clear recorded failures for `normalized_email` after a valid password check.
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

fn retry_after_from_bucket(bucket: &VecDeque<Instant>, now: Instant, window: Duration) -> u64 {
    let Some(&oldest) = bucket.front() else {
        return 1;
    };
    let elapsed = now.saturating_duration_since(oldest);
    let remaining = window.saturating_sub(elapsed);
    let secs = remaining.as_secs();
    if remaining.subsec_nanos() > 0 {
        secs.saturating_add(1).max(1)
    } else {
        secs.max(1)
    }
}

fn record_bounded_hit(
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
        map.retain(|_, bucket| {
            prune_bucket(bucket, now, window);
            !bucket.is_empty()
        });
    }
    while map.len() >= max_keys {
        let oldest_key = map
            .iter()
            .min_by_key(|(_, bucket)| bucket.back().copied().unwrap_or(now))
            .map(|(k, _)| k.clone());
        match oldest_key {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_map_eviction_caps_ip_and_email_buckets_under_spray_attack() {
        let limiter = LoginRateLimiter::new(LoginRateLimitConfig {
            window: Duration::from_secs(60),
            max_failures_per_email: 10,
            max_attempts_per_ip: 30,
            max_in_flight_per_ip: 2,
            max_in_flight_global: 8,
            max_tracked_keys: 8,
        });

        for i in 0..50 {
            let ip = format!("198.51.100.{i}");
            let email = format!("user-{i}@acme.test");
            let permit = limiter.acquire(&ip, &email).unwrap();
            drop(permit);
            limiter.record_email_failure(&email);
        }

        let g = limiter.state.lock().unwrap();
        assert!(
            g.ip_attempts.len() <= 8,
            "ip_attempts must stay bounded at <= 8, got {}",
            g.ip_attempts.len()
        );
        assert!(
            g.email_failures.len() <= 8,
            "email_failures must stay bounded at <= 8, got {}",
            g.email_failures.len()
        );
        assert!(g.in_flight_by_ip.is_empty());
    }

    #[test]
    fn global_concurrency_exhaustion_returns_503_and_does_not_leak_in_flight_counts() {
        let limiter = LoginRateLimiter::new(LoginRateLimitConfig {
            window: Duration::from_secs(60),
            max_failures_per_email: 10,
            max_attempts_per_ip: 30,
            max_in_flight_per_ip: 2,
            max_in_flight_global: 3,
            max_tracked_keys: 64,
        });

        let p1a = limiter.acquire("10.0.0.1", "a@acme.test").unwrap();
        let p1b = limiter.acquire("10.0.0.1", "a2@acme.test").unwrap();
        let p2 = limiter.acquire("10.0.0.2", "b@acme.test").unwrap();

        // Same IP hitting per-IP cap gets RateLimited before touching global cap.
        let p1c = limiter.acquire("10.0.0.1", "a3@acme.test");
        assert_eq!(
            p1c.err(),
            Some(LoginLimitError::RateLimited {
                retry_after_secs: 1
            })
        );

        // Distinct IP hitting global cap gets GlobalConcurrencyExhausted (503).
        let p3 = limiter.acquire("10.0.0.3", "c@acme.test");
        assert_eq!(p3.err(), Some(LoginLimitError::GlobalConcurrencyExhausted));

        drop(p1a);
        drop(p1b);
        drop(p2);

        // After drops, in-flight map is completely clean and new acquires succeed.
        assert!(limiter.state.lock().unwrap().in_flight_by_ip.is_empty());
        assert!(limiter.acquire("10.0.0.3", "c@acme.test").is_ok());

        // Reset clears window history cleanly.
        limiter.record_email_failure("c@acme.test");
        limiter.reset();
        let g = limiter.state.lock().unwrap();
        assert!(g.ip_attempts.is_empty());
        assert!(g.email_failures.is_empty());
    }
}
