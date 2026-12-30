//! Cloud `/ready` readiness probes: dedicated PostgreSQL `lease_pool` probe and
//! single-flight TTL-cached S3 `head_bucket` probe.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agistack_api::state::ReadinessCheck;
use agistack_storage_pg::PgStore;
use agistack_storage_s3::S3ObjectStore;
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::Mutex;

pub const DEFAULT_S3_READINESS_TTL: Duration = Duration::from_secs(15);
pub const DEFAULT_READINESS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Resolve optional `AGISTACK_S3_READINESS_TTL_SECS` override (clamped 1..=300s, default 15s).
pub fn resolve_s3_readiness_ttl() -> Duration {
    std::env::var("AGISTACK_S3_READINESS_TTL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.clamp(1, 300)))
        .unwrap_or(DEFAULT_S3_READINESS_TTL)
}

/// Bounded 2-second PostgreSQL `SELECT 1` readiness probe on the dedicated `lease_pool`
/// so general query pool saturation does not falsely fail `/ready`.
#[derive(Clone)]
pub struct PgReadinessCheck {
    pg: PgStore,
}

impl PgReadinessCheck {
    pub fn new(pg: PgStore) -> Self {
        Self { pg }
    }
}

#[async_trait]
impl ReadinessCheck for PgReadinessCheck {
    async fn check(&self) -> Result<(), String> {
        tokio::time::timeout(
            DEFAULT_READINESS_PROBE_TIMEOUT,
            self.pg.check_lease_health(),
        )
        .await
        .map_err(|_| "database readiness probe timed out".to_string())?
        .map_err(|_| "database readiness probe failed".to_string())
    }
}

type S3ProbeFn = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

struct CachedS3State {
    last_checked: Option<Instant>,
    last_result: Result<(), String>,
}

/// Single-flight TTL-cached S3 `head_bucket` readiness probe so kubelet `/ready` checks
/// verify S3 bucket reachability without hammering S3 on every probe tick.
#[derive(Clone)]
pub struct CachedS3ReadinessProbe {
    ttl: Duration,
    probe_timeout: Duration,
    probe: S3ProbeFn,
    cache: Arc<Mutex<CachedS3State>>,
}

impl CachedS3ReadinessProbe {
    /// Production S3 readiness probe executing `HeadBucket` with bounded TTL and timeout.
    pub fn for_s3(s3: S3ObjectStore, ttl: Duration) -> Self {
        let s3 = Arc::new(s3);
        Self::with_probe(
            ttl,
            DEFAULT_READINESS_PROBE_TIMEOUT,
            Arc::new(move || {
                let store = Arc::clone(&s3);
                Box::pin(async move {
                    store
                        .head_bucket()
                        .await
                        .map_err(|_| "s3 readiness probe failed".to_string())
                })
            }),
        )
    }

    /// Construct a cached probe with an injectable async check function (used by unit tests).
    pub fn with_probe(ttl: Duration, probe_timeout: Duration, probe: S3ProbeFn) -> Self {
        Self {
            ttl,
            probe_timeout,
            probe,
            cache: Arc::new(Mutex::new(CachedS3State {
                last_checked: None,
                last_result: Ok(()),
            })),
        }
    }

    /// Return the cached S3 probe verdict within `ttl`, or refresh it under a single-flight lock.
    pub async fn check(&self) -> Result<(), String> {
        let mut guard = self.cache.lock().await;
        if let Some(checked_at) = guard.last_checked {
            if checked_at.elapsed() < self.ttl {
                return guard.last_result.clone();
            }
        }
        let outcome = match tokio::time::timeout(self.probe_timeout, (self.probe)()).await {
            Ok(res) => res,
            Err(_) => Err("s3 readiness probe timed out".to_string()),
        };
        guard.last_checked = Some(Instant::now());
        guard.last_result = outcome.clone();
        outcome
    }
}

/// Composite Cloud readiness probe verifying both PostgreSQL (`lease_pool`) and cached S3 reachability.
#[derive(Clone)]
pub struct CloudReadinessCheck {
    pg: PgReadinessCheck,
    s3: Option<CachedS3ReadinessProbe>,
}

impl CloudReadinessCheck {
    pub fn new(pg: PgStore, s3: Option<CachedS3ReadinessProbe>) -> Self {
        Self {
            pg: PgReadinessCheck::new(pg),
            s3,
        }
    }
}

#[async_trait]
impl ReadinessCheck for CloudReadinessCheck {
    async fn check(&self) -> Result<(), String> {
        self.pg.check().await?;
        if let Some(ref s3) = self.s3 {
            s3.check().await?;
        }
        Ok(())
    }
}
