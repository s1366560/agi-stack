//! Real local HTTP/1.1 mock-S3 round-trip integration tests with cryptographic
//! AWS SigV4 HMAC-SHA256 verification covering all 8 required scenarios.

mod mock_s3;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use agistack_core::agent::spill::{
    spill_find, spill_grep_lines, spill_if_needed, spill_read, spill_read_lines, SpillStorePort,
    ToolText,
};
use agistack_storage_s3::{
    connect_with_config, validate_bucket_name, validate_endpoint_url, validate_id,
    validate_key_prefix, InMemorySpillReservationLedger, S3Config, S3SpillStore, SpillReservation,
    SpillReservationLedger,
};

use mock_s3::{sha256_hex, MockFault, MockServer, TEST_ACCESS_KEY, TEST_REGION, TEST_SECRET_KEY};

#[tokio::test]
async fn scenario_1_2_roundtrip_core_helpers_sigv4_and_412_idempotency() {
    let srv = MockServer::start(&["spills-bucket"]).await;
    let mut cfg = srv.config("spills-bucket", true);
    cfg.key_prefix = Some("env/prod".into());
    let obj = connect_with_config(&cfg).await.expect("connect mock s3");
    let store = S3SpillStore::new(obj, "tenant_a", "proj_1", "acct_1")
        .unwrap()
        .with_key_prefix(Some("env/prod"))
        .unwrap();

    // Scenario 1: full round-trip through core spill helpers.
    let mut big = String::new();
    for i in 1..=250 {
        big.push_str(&format!("line-{i:03}: payload alpha marker_{i}\n"));
    }
    let spilled = spill_if_needed(&store, "sess-1", "sp-1", &big, 128)
        .await
        .unwrap();
    assert!(matches!(spilled, ToolText::Spilled { .. }));

    let loaded = store.load("sess-1", "sp-1").await.unwrap().expect("loaded");
    assert_eq!(loaded.as_ref(), big.as_str());

    let page = spill_read(&store, "sess-1", "sp-1", 0, 512, 10)
        .await
        .unwrap();
    assert!(page.text.starts_with("line-001:"));
    assert!(page.next_byte.is_some());

    let found = spill_find(&store, "sess-1", "sp-1", 0, "marker_120", 4)
        .await
        .unwrap();
    assert_eq!(found.matches.len(), 1);

    let line_page = spill_read_lines(&store, "sess-1", "sp-1", 9, 5)
        .await
        .unwrap();
    assert_eq!(line_page.start_line, 9);
    assert_eq!(line_page.end_line, 14);

    let grep = spill_grep_lines(&store, "sess-1", "sp-1", "marker_200", 1, 5)
        .await
        .unwrap();
    assert_eq!(grep.len(), 1);
    assert_eq!(grep[0].line_number, 200);

    // Scenario 2: conditional 412 idempotent retry succeeds, conflict fails.
    store.save("sess-1", "sp-1", &big).await.unwrap();
    let conflict = store
        .save("sess-1", "sp-1", "different payload bytes")
        .await
        .unwrap_err();
    assert!(conflict.to_string().contains("conflict"));

    assert!(
        srv.rt.sigv4_verified.load(Ordering::SeqCst) >= 7,
        "every S3 call must pass cryptographic SigV4 verification"
    );
}

#[tokio::test]
async fn scenario_3_virtual_hosted_style_routing_works_over_localhost() {
    let resolved = tokio::net::lookup_host("vhost-bucket.localhost:0")
        .await
        .ok()
        .and_then(|mut iter| iter.next())
        .map(|sa| sa.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let srv = MockServer::start_on(resolved, &["vhost-bucket"]).await;
    let mut cfg = S3Config::new(
        "vhost-bucket",
        TEST_REGION,
        TEST_ACCESS_KEY,
        TEST_SECRET_KEY,
    );
    cfg.endpoint = Some(format!("http://localhost:{}", srv.addr.port()));
    cfg.force_path_style = false;
    cfg.ensure_bucket = false;

    let obj = connect_with_config(&cfg).await.expect("connect vhost s3");
    let store = S3SpillStore::new(obj, "t1", "p1", "a1").unwrap();
    store
        .save("s1", "sp-vh", "virtual host body")
        .await
        .unwrap();
    let got = store.load("s1", "sp-vh").await.unwrap().unwrap();
    assert_eq!(got.as_ref(), "virtual host body");
    assert!(*srv.rt.saw_virtual_host.lock().unwrap());
    assert!(srv.rt.sigv4_verified.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn scenario_4_5_http_error_mapping_bounded_streaming_and_utf8_rejection() {
    let srv = MockServer::start(&["err-bucket"]).await;
    let obj = connect_with_config(&srv.config("err-bucket", true))
        .await
        .unwrap();
    let store = S3SpillStore::new(obj.clone(), "t1", "p1", "a1")
        .unwrap()
        .with_max_blob_bytes(4_096);

    // 404 NoSuchKey -> Ok(None).
    assert!(store.load("s1", "missing-key").await.unwrap().is_none());

    // 404 NoSuchBucket -> Err (NOT Ok(None)).
    let missing_cfg = srv.config("missing-bucket", true);
    let missing_client = missing_cfg.build_sdk_client().unwrap();
    let missing_store = S3SpillStore::new(
        agistack_storage_s3::S3ObjectStore::new(missing_client, "missing-bucket"),
        "t1",
        "p1",
        "a1",
    )
    .unwrap();
    let no_bucket_err = missing_store.load("s1", "k1").await.unwrap_err();
    assert!(no_bucket_err.to_string().contains("NoSuchBucket"));

    // 403 AccessDenied -> Err.
    srv.set_fault(MockFault::Force403);
    let err403 = store.load("s1", "k1").await.unwrap_err();
    assert!(err403.to_string().contains("403"));

    // 500 InternalError -> Err.
    srv.set_fault(MockFault::Force500);
    let err500 = store.save("s1", "k1", "hi").await.unwrap_err();
    assert!(err500.to_string().contains("500"));

    // Oversized write rejected locally before S3.
    srv.set_fault(MockFault::None);
    let puts_before = srv.rt.put_count.load(Ordering::SeqCst);
    let too_big = "a".repeat(4_097);
    assert!(store.save("s1", "big", &too_big).await.is_err());
    assert_eq!(srv.rt.put_count.load(Ordering::SeqCst), puts_before);

    // Oversized Content-Length rejected before buffering.
    srv.set_fault(MockFault::OversizedContentLength(8_192));
    let cl_err = store.load("s1", "big").await.unwrap_err();
    assert!(cl_err.to_string().contains("byte limit"));

    // Oversized chunked stream rejected mid-stream.
    srv.set_fault(MockFault::OversizedChunkedStream(8_192));
    let chunk_err = store.load("s1", "big").await.unwrap_err();
    assert!(chunk_err.to_string().contains("byte limit"));

    // Invalid UTF-8 rejected cleanly.
    srv.set_fault(MockFault::InvalidUtf8Body);
    let utf8_err = store.load("s1", "bad-utf8").await.unwrap_err();
    assert!(utf8_err.to_string().contains("UTF-8"));

    // S3ObjectStore::get_bounded enforces byte ceiling cleanly.
    srv.set_fault(MockFault::None);
    store.save("s1", "k-ok", "0123456789").await.unwrap();
    let key = store.object_key("s1", "k-ok").unwrap();
    assert!(obj.get_bounded(&key, 5).await.is_err());
    assert_eq!(obj.get_bounded(&key, 10).await.unwrap().unwrap().len(), 10);
}

#[test]
fn scenario_6_sanitization_imds_blocking_and_redacted_debug() {
    for bad_bucket in [
        "ab",
        "UPPER",
        "a..b",
        "a/b",
        "-abc",
        "abc-",
        "169.254.169.254",
        "192.168.1.1",
        "127.0.0.1",
        "0177.0.0.1",
        "0169.254.169.254",
        "999.999.999.999",
        &"a".repeat(64),
    ] {
        assert!(
            validate_bucket_name(bad_bucket).is_err(),
            "expected invalid bucket: {bad_bucket}"
        );
    }
    assert!(validate_bucket_name("agistack-spills.prod-1").is_ok());
    assert!(validate_bucket_name("1.2.3.a").is_ok());

    for bad_prefix in ["", "/lead", "trail/", "a/../b", "a/b/c/d/e/f/g/h/i"] {
        assert!(validate_key_prefix(bad_prefix).is_err());
    }
    assert!(validate_key_prefix("env/us-east").is_ok());

    for bad_id in ["", "../etc", "a/b", "a\\b", "has space"] {
        assert!(validate_id(bad_id).is_err());
    }

    for blocked in [
        "http://169.254.169.254",
        "http://169.254.170.2:80",
        "http://[::ffff:169.254.169.254]",
        "http://[fd00:ec2::254]",
        "http://[fe80::1]",
        "http://metadata.google.internal",
        "http://sub.metadata.google.internal",
        "http://metadata.goog",
        "http://sub.metadata.goog",
        "http://instance-data",
        "http://sub.instance-data",
        "http://100.100.100.200",
        "http://100.64.0.1:9000",
        "http://0.0.0.0:9000",
        "http://[::]:9000",
        "http://[::169.254.169.254]",
        "http://[::ffff:0:169.254.169.254]",
        "http://[64:ff9b::169.254.169.254]",
        "http://[64:ff9b:1::1]",
        "http://[2002:a9fe:a9fe::1]",
        "http://[2001:0::1]",
        "http://192.88.99.1",
        "http://198.18.0.1",
        "http://198.19.255.254",
        "http://[fec0::1]",
        "http://[100::1]",
        "http://[2001:db8::1]",
        "http://127.0.0.1\n:9000",
        "http://127.0.0.1\r:9000",
        "http://127.0.0.1\t:9000",
        "http://127.0.0.1\0:9000",
        "ftp://127.0.0.1:9000",
        "http://user:pass@127.0.0.1:9000",
        "http://127.0.0.1:9000/bucket",
        "http://127.0.0.1:9000?x=1",
    ] {
        assert!(
            validate_endpoint_url(blocked).is_err(),
            "expected blocked endpoint: {blocked:?}"
        );
    }
    for (allowed, expected_canonical) in [
        ("http://127.0.0.1:9000", "http://127.0.0.1:9000"),
        ("http://[::1]:9000/", "http://[::1]:9000"),
        ("http://localhost:9000/", "http://localhost:9000"),
        ("http://10.0.0.5:9000", "http://10.0.0.5:9000"),
        ("http://192.168.1.20:9000", "http://192.168.1.20:9000"),
        ("http://minio:9000", "http://minio:9000"),
        ("https://minio.internal:9000", "https://minio.internal:9000"),
    ] {
        let got = validate_endpoint_url(allowed)
            .unwrap_or_else(|e| panic!("expected allowed endpoint {allowed}: {e}"));
        assert_eq!(got, expected_canonical);
    }

    let mut cfg = S3Config::new("my-bucket", "us-east-1", "AKIASECRET1", "SUPERSECRET2");
    cfg.session_token = Some("TOKENSECRET3".into());
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("AKIASECRET1"));
    assert!(!dbg.contains("SUPERSECRET2"));
    assert!(!dbg.contains("TOKENSECRET3"));
    assert!(dbg.contains("[REDACTED]"));
}

#[tokio::test]
async fn scenario_7_8_multi_tenant_prefix_safe_delete_and_reservation_ledger() {
    let srv = MockServer::start(&["ledger-bucket"]).await;
    let obj = connect_with_config(&srv.config("ledger-bucket", true))
        .await
        .unwrap();
    let ledger = Arc::new(InMemorySpillReservationLedger::new());
    let base = S3SpillStore::new(obj, "default", "proj1", "acct1")
        .unwrap()
        .with_ledger(Arc::clone(&ledger) as Arc<dyn SpillReservationLedger>);

    let tenant_a = base.scoped_for_tenant("tenant_a").unwrap().unwrap();
    let tenant_b = base.scoped_for_tenant("tenant_b").unwrap().unwrap();
    tenant_a.save("sess-1", "sp-1", "alpha-1").await.unwrap();
    tenant_a.save("sess-10", "sp-1", "alpha-10").await.unwrap();
    tenant_b.save("sess-1", "sp-1", "beta-1").await.unwrap();

    assert_eq!(
        tenant_a
            .load("sess-1", "sp-1")
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        "alpha-1"
    );
    assert_eq!(
        tenant_b
            .load("sess-1", "sp-1")
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        "beta-1"
    );

    let removed = tenant_a.delete_session_spills("sess-1").await.unwrap();
    assert!(removed >= 1);
    assert!(tenant_a.load("sess-1", "sp-1").await.unwrap().is_none());
    assert_eq!(
        tenant_a
            .load("sess-10", "sp-1")
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        "alpha-10"
    );
    assert_eq!(
        tenant_b
            .load("sess-1", "sp-1")
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        "beta-1"
    );

    // Rollback ledger reservation when S3 PUT fails.
    srv.set_fault(MockFault::Force500);
    assert!(tenant_a.save("sess-2", "sp-fail", "body").await.is_err());
    assert!(ledger
        .lookup("tenant_a", "proj1", "sess-2", "sp-fail")
        .await
        .unwrap()
        .is_none());

    // Crash-recovery self-heal on pre-existing reservation.
    srv.set_fault(MockFault::None);
    let rec = SpillReservation {
        tenant_id: "tenant_a".into(),
        project_id: "proj1".into(),
        session_id: "sess-2".into(),
        spill_id: "sp-heal".into(),
        object_key: "agistack-spills/v1/tenant_a/proj1/acct1/sess-2/sp-heal".into(),
        byte_len: 11,
        sha256_hex: sha256_hex(b"heal-me-now"),
        created_at_ms: 100,
    };
    ledger.reserve(&rec).await.unwrap();
    let puts_before = srv.rt.put_count.load(Ordering::SeqCst);
    assert!(tenant_a
        .save("sess-2", "sp-heal", "wrong-body!")
        .await
        .is_err());
    assert_eq!(srv.rt.put_count.load(Ordering::SeqCst), puts_before);
    tenant_a
        .save("sess-2", "sp-heal", "heal-me-now")
        .await
        .unwrap();
    assert_eq!(
        tenant_a
            .load("sess-2", "sp-heal")
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        "heal-me-now"
    );

    // Tamper detection when S3 bytes disagree with ledger SHA-256.
    srv.overwrite_raw_object(
        "ledger-bucket",
        "agistack-spills/v1/tenant_a/proj1/acct1/sess-2/sp-heal",
        b"tampered!!!".to_vec(),
    );
    let tamper_err = tenant_a.load("sess-2", "sp-heal").await.unwrap_err();
    assert!(tamper_err.to_string().contains("integrity"));
}

#[derive(Default)]
struct MockSpillQuotaState {
    limit: u64,
    committed_bytes: u64,
    active: std::collections::BTreeMap<String, u64>,
    commits: usize,
    releases: usize,
    seq: u64,
}

struct MockSpillQuota {
    state: std::sync::Mutex<MockSpillQuotaState>,
}

impl MockSpillQuota {
    fn with_limit(limit: u64) -> Self {
        Self {
            state: std::sync::Mutex::new(MockSpillQuotaState {
                limit,
                ..Default::default()
            }),
        }
    }
}

#[async_trait::async_trait]
impl agistack_storage_s3::SpillQuotaPort for MockSpillQuota {
    async fn reserve_storage_bytes(
        &self,
        _tenant_id: &str,
        byte_len: u64,
        _resource_ref: &str,
        _idempotency_key: &str,
    ) -> agistack_core::ports::CoreResult<Option<String>> {
        let mut g = self.state.lock().unwrap();
        let in_flight: u64 = g.active.values().sum();
        if g.committed_bytes + in_flight + byte_len > g.limit {
            return Err(agistack_core::ports::CoreError::TurnQuotaExceeded(
                "storage_bytes quota exceeded".into(),
            ));
        }
        g.seq += 1;
        let id = format!("sq-{}", g.seq);
        g.active.insert(id.clone(), byte_len);
        Ok(Some(id))
    }

    async fn commit_storage_reservation(
        &self,
        reservation_id: &str,
    ) -> agistack_core::ports::CoreResult<()> {
        let mut g = self.state.lock().unwrap();
        if let Some(bytes) = g.active.remove(reservation_id) {
            g.committed_bytes += bytes;
            g.commits += 1;
        }
        Ok(())
    }

    async fn release_storage_reservation(&self, reservation_id: &str) {
        let mut g = self.state.lock().unwrap();
        if g.active.remove(reservation_id).is_some() {
            g.releases += 1;
        }
    }
}

#[tokio::test]
async fn scenario_9_storage_bytes_quota_enforcement_commit_release_and_idempotency() {
    let srv = MockServer::start(&["quota-bucket"]).await;
    let obj = connect_with_config(&srv.config("quota-bucket", true))
        .await
        .unwrap();
    let ledger = Arc::new(InMemorySpillReservationLedger::new());
    let quota = Arc::new(MockSpillQuota::with_limit(20));

    let store = S3SpillStore::new(obj, "tenant_q", "proj1", "acct1")
        .unwrap()
        .with_ledger(ledger.clone())
        .with_quota(quota.clone());

    // 1. 12-byte spill fits within 20-byte budget and commits reservation.
    store.save("sess-q", "sp-1", "123456789012").await.unwrap();
    {
        let g = quota.state.lock().unwrap();
        assert_eq!(g.committed_bytes, 12);
        assert_eq!(g.commits, 1);
        assert_eq!(g.releases, 0);
        assert!(g.active.is_empty());
    }

    // 2. Idempotent retry for existing ledger row skips double-charging quota.
    store.save("sess-q", "sp-1", "123456789012").await.unwrap();
    {
        let g = quota.state.lock().unwrap();
        assert_eq!(g.committed_bytes, 12);
        assert_eq!(g.commits, 1);
    }

    // 3. 10-byte spill exceeds remaining 8-byte budget -> rejected before any S3 PUT or ledger write.
    let puts_before = srv.rt.put_count.load(Ordering::SeqCst);
    let err = store
        .save("sess-q", "sp-2", "1234567890")
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        agistack_core::ports::CoreError::TurnQuotaExceeded(_)
    ));
    assert_eq!(srv.rt.put_count.load(Ordering::SeqCst), puts_before);
    assert!(ledger
        .lookup("tenant_q", "proj1", "sess-q", "sp-2")
        .await
        .unwrap()
        .is_none());

    // 4. S3 500 failure releases the quota reservation and deletes the ledger row.
    srv.set_fault(MockFault::Force500);
    assert!(store.save("sess-q", "sp-3", "123456").await.is_err());
    assert!(ledger
        .lookup("tenant_q", "proj1", "sess-q", "sp-3")
        .await
        .unwrap()
        .is_none());
    {
        let g = quota.state.lock().unwrap();
        assert_eq!(g.committed_bytes, 12);
        assert_eq!(g.releases, 1);
        assert!(g.active.is_empty());
    }

    // 5. After fault clears, 8-byte upload succeeds cleanly using the freed quota.
    srv.set_fault(MockFault::None);
    store.save("sess-q", "sp-3", "12345678").await.unwrap();
    {
        let g = quota.state.lock().unwrap();
        assert_eq!(g.committed_bytes, 20);
        assert_eq!(g.commits, 2);
    }
}
