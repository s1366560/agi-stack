//! Disposable PostgreSQL integration test verifying `PgAttachmentMetadataStore::insert`
//! attributes `attachments.tenant_id` on write without misattributing ambiguous sessions.

use agistack_storage_pg::{PgAttachmentMetadataStore, PgStore, StoredPgAttachment};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn isolated_pool(base_url: &str, schema: &str) -> PgPool {
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(base_url)
        .await
        .expect("connect base TEST_DATABASE_URL");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(&admin)
        .await
        .expect("drop schema");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .expect("create schema");
    admin.close().await;

    let schema_owned = schema.to_string();
    PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _meta| {
            let s = schema_owned.clone();
            Box::pin(async move {
                sqlx::query(&format!("SET search_path TO {s}, public"))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(base_url)
        .await
        .expect("connect schema pool")
}

fn sample_attachment(id: &str, session_id: &str, byte_size: u64, now: i64) -> StoredPgAttachment {
    StoredPgAttachment {
        id: id.to_string(),
        session_id: session_id.to_string(),
        filename: format!("{id}.bin"),
        mime_type: "application/octet-stream".to_string(),
        byte_size,
        sha256: format!("sha-{id}"),
        object_key: format!("blobs/{id}"),
        created_at_ms: now,
        tenant_id: None,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_attachment_insert_attributes_tenant_unambiguously() {
    let base_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let schema = format!(
        "att_tid_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    );
    let pool = isolated_pool(&base_url, &schema).await;

    let store = PgStore::from_pool(pool.clone());
    store.migrate().await.expect("run migrations 0001..0018");

    let now = chrono::Utc::now().timestamp_millis();
    for (tid, sid) in [
        ("tenant-alpha", "sess-alpha-only"),
        ("tenant-alpha", "sess-shared-ambig"),
        ("tenant-beta", "sess-shared-ambig"),
    ] {
        sqlx::query(
            "INSERT INTO session_headers (tenant_id, project_id, session_id, created_at_ms, updated_at_ms) \
             VALUES ($1, 'proj-1', $2, $3, $3)",
        )
        .bind(tid)
        .bind(sid)
        .bind(now)
        .execute(&pool)
        .await
        .expect("seed session_header");
    }

    let meta = PgAttachmentMetadataStore::new(pool.clone(), "proj-1");

    // 1. Default insert on unambiguous session automatically populates tenant_id.
    meta.insert(&sample_attachment(
        "att-auto-alpha",
        "sess-alpha-only",
        1024,
        now,
    ))
    .await
    .expect("insert unambiguous attachment");

    // 2. Default insert on ambiguous shared session leaves tenant_id NULL rather than guessing.
    meta.insert(&sample_attachment(
        "att-ambig-null",
        "sess-shared-ambig",
        2048,
        now,
    ))
    .await
    .expect("insert ambiguous attachment");

    // 3. Explicit tenant-scoped store sets tenant_id even on shared session_id.
    meta.clone()
        .with_tenant("tenant-beta")
        .insert(&sample_attachment(
            "att-explicit-beta",
            "sess-shared-ambig",
            4096,
            now,
        ))
        .await
        .expect("insert explicit tenant attachment");

    let auto_tid: Option<String> =
        sqlx::query_scalar("SELECT tenant_id FROM attachments WHERE id = 'att-auto-alpha'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let ambig_tid: Option<String> =
        sqlx::query_scalar("SELECT tenant_id FROM attachments WHERE id = 'att-ambig-null'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let explicit_tid: Option<String> =
        sqlx::query_scalar("SELECT tenant_id FROM attachments WHERE id = 'att-explicit-beta'")
            .fetch_one(&pool)
            .await
            .unwrap();

    assert_eq!(auto_tid.as_deref(), Some("tenant-alpha"));
    assert_eq!(ambig_tid, None);
    assert_eq!(explicit_tid.as_deref(), Some("tenant-beta"));

    // 4. Tenant-scoped reads (get_meta / list_for_session / exists_for_session) enforce strict isolation,
    //    even on colliding session_ids, and fail closed on ambiguous legacy NULL rows.
    let alpha_store = meta.clone().with_tenant("tenant-alpha");
    let beta_store = meta.clone().with_tenant("tenant-beta");

    let alpha_got = alpha_store
        .get_meta("att-auto-alpha")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alpha_got.tenant_id.as_deref(), Some("tenant-alpha"));
    assert!(beta_store
        .get_meta("att-auto-alpha")
        .await
        .unwrap()
        .is_none());

    assert!(beta_store
        .get_meta("att-explicit-beta")
        .await
        .unwrap()
        .is_some());
    assert!(alpha_store
        .get_meta("att-explicit-beta")
        .await
        .unwrap()
        .is_none());
    assert!(!alpha_store
        .exists_for_session("sess-shared-ambig", "att-explicit-beta")
        .await
        .unwrap());
    assert!(beta_store
        .exists_for_session("sess-shared-ambig", "att-explicit-beta")
        .await
        .unwrap());
    assert_eq!(
        beta_store
            .list_for_session("sess-shared-ambig")
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(alpha_store
        .list_for_session("sess-shared-ambig")
        .await
        .unwrap()
        .is_empty());

    // Ambiguous legacy NULL row is not leaked to either tenant.
    assert!(alpha_store
        .get_meta("att-ambig-null")
        .await
        .unwrap()
        .is_none());
    assert!(beta_store
        .get_meta("att-ambig-null")
        .await
        .unwrap()
        .is_none());

    // Unambiguous legacy NULL row (e.g. written by older replica) remains readable ONLY by its owning tenant.
    sqlx::query(
        "INSERT INTO attachments (id, project_id, session_id, filename, mime_type, byte_size, sha256, object_key, created_at_ms, tenant_id) \
         VALUES ('att-legacy-alpha', 'proj-1', 'sess-alpha-only', 'leg.bin', 'application/octet-stream', 128, 'sh', 'ok', $1, NULL)",
    )
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    assert!(alpha_store
        .get_meta("att-legacy-alpha")
        .await
        .unwrap()
        .is_some());
    assert!(beta_store
        .get_meta("att-legacy-alpha")
        .await
        .unwrap()
        .is_none());
    assert!(alpha_store
        .exists_for_session("sess-alpha-only", "att-legacy-alpha")
        .await
        .unwrap());
    assert!(!beta_store
        .exists_for_session("sess-alpha-only", "att-legacy-alpha")
        .await
        .unwrap());

    // 5. PgAuditStore: explicit tenant_id, session-derived tenant_id, and list_recent_for_tenant.
    let audit = store.audit_store("proj-1");
    audit
        .insert(&agistack_storage_pg::StoredPgAuditRow {
            id: "raud-explicit-beta".into(),
            kind: "model_route".into(),
            session_id: Some("sess-shared-ambig".into()),
            agent_id: Some("router".into()),
            tool_name: Some("route_request".into()),
            verdict: "primary".into(),
            rationale: "explicit tenant".into(),
            latency_ms: 5,
            payload_json: serde_json::json!({ "tenant_id": "tenant-beta" }),
            created_at_ms: now + 2,
            tenant_id: Some("tenant-beta".into()),
        })
        .await
        .unwrap();
    audit
        .insert(&agistack_storage_pg::StoredPgAuditRow {
            id: "raud-derived-alpha".into(),
            kind: "supervisor_verdict".into(),
            session_id: Some("sess-alpha-only".into()),
            agent_id: Some("supervisor".into()),
            tool_name: None,
            verdict: "continue".into(),
            rationale: "session derived".into(),
            latency_ms: 3,
            payload_json: serde_json::json!({}),
            created_at_ms: now + 1,
            tenant_id: None,
        })
        .await
        .unwrap();
    audit
        .insert(&agistack_storage_pg::StoredPgAuditRow {
            id: "raud-ambig-null".into(),
            kind: "supervisor_verdict".into(),
            session_id: Some("sess-shared-ambig".into()),
            agent_id: None,
            tool_name: None,
            verdict: "continue".into(),
            rationale: "ambiguous".into(),
            latency_ms: 1,
            payload_json: serde_json::json!({}),
            created_at_ms: now,
            tenant_id: None,
        })
        .await
        .unwrap();

    let all_audit = audit.list_recent(10).await.unwrap();
    assert_eq!(all_audit.len(), 3);
    assert_eq!(
        all_audit
            .iter()
            .find(|r| r.id == "raud-explicit-beta")
            .unwrap()
            .tenant_id
            .as_deref(),
        Some("tenant-beta")
    );
    assert_eq!(
        all_audit
            .iter()
            .find(|r| r.id == "raud-derived-alpha")
            .unwrap()
            .tenant_id
            .as_deref(),
        Some("tenant-alpha")
    );
    assert_eq!(
        all_audit
            .iter()
            .find(|r| r.id == "raud-ambig-null")
            .unwrap()
            .tenant_id,
        None
    );

    let alpha_audit = audit
        .list_recent_for_tenant("tenant-alpha", 10)
        .await
        .unwrap();
    assert_eq!(alpha_audit.len(), 1);
    assert_eq!(alpha_audit[0].id, "raud-derived-alpha");

    let beta_audit = audit
        .list_recent_for_tenant("tenant-beta", 10)
        .await
        .unwrap();
    assert_eq!(beta_audit.len(), 1);
    assert_eq!(beta_audit[0].id, "raud-explicit-beta");

    // 6. PgGraphStore multi-tenant isolation across identical project_id and entity uuid.
    use agistack_core::model::GraphEntity;
    use agistack_core::ports::GraphStore;
    let graph_a = store.graph_store("tenant-alpha");
    let graph_b = store.graph_store("tenant-beta");
    graph_a
        .upsert_entity(GraphEntity {
            uuid: "shared-ent-1".into(),
            project_id: "shared-proj".into(),
            tenant_id: None,
            name: "AlphaSecretNode".into(),
            entity_type: "Service".into(),
            summary: "Owned strictly by tenant-alpha".into(),
            created_at_ms: now,
            name_embedding: None,
        })
        .await
        .unwrap();
    graph_b
        .upsert_entity(GraphEntity {
            uuid: "shared-ent-1".into(),
            project_id: "shared-proj".into(),
            tenant_id: None,
            name: "BetaPublicNode".into(),
            entity_type: "Service".into(),
            summary: "Owned strictly by tenant-beta".into(),
            created_at_ms: now,
            name_embedding: None,
        })
        .await
        .unwrap();

    assert_eq!(
        graph_a
            .get_entity("shared-proj", "shared-ent-1")
            .await
            .unwrap()
            .unwrap()
            .name,
        "AlphaSecretNode"
    );
    assert_eq!(
        graph_b
            .get_entity("shared-proj", "shared-ent-1")
            .await
            .unwrap()
            .unwrap()
            .name,
        "BetaPublicNode"
    );
    assert!(graph_b
        .search_entities("shared-proj", "AlphaSecret", 10)
        .await
        .unwrap()
        .is_empty());
    graph_b
        .delete_entity("shared-proj", "shared-ent-1")
        .await
        .unwrap();
    assert!(
        graph_a
            .get_entity("shared-proj", "shared-ent-1")
            .await
            .unwrap()
            .is_some(),
        "deleting tenant-beta entity must never affect tenant-alpha entity with same project_id/uuid"
    );

    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(&pool)
        .await
        .unwrap();
}
