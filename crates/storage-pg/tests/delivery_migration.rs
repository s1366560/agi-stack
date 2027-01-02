//! Upgrade populated pre-retirement databases using the actual shipping migrator.
//! Run only on fresh, isolated CI databases, before creating the historical projects.
use sqlx::{Connection, Executor, PgConnection};
use std::{env, process::Command};

async fn upgrade(url: &str, version: i64) -> Result<(), sqlx::Error> {
    let mut db = PgConnection::connect(url).await?;
    let empty: bool = sqlx::query_scalar(
        "SELECT to_regclass('_sqlx_migrations') IS NULL AND to_regclass('plugin_scoped_kv') IS NULL",
    )
    .fetch_one(&mut db)
    .await?;
    assert!(empty, "a fresh history database is required");
    let mut migrations = sqlx::migrate!("./migrations");
    migrations
        .migrations
        .to_mut()
        .retain(|m| m.version <= version);
    migrations.run(&mut db).await?;
    let before: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&mut db)
        .await?;
    assert_eq!(before, version);
    db.execute(
        "INSERT INTO plugin_scoped_kv VALUES ('old','fixture.tenant','item','{\"value\":7}',1);
         INSERT INTO plugin_cluster_head(project_id,profile_name,desired_revision,updated_at_ms)
           VALUES ('fixture','cloud',41,1);
         INSERT INTO plugin_desired_rows(project_id,profile_name,row_id,plugin_id,source,enabled,
           config_json,granted_permissions_json,updated_at_ms)
           VALUES ('fixture','cloud','fixture.tenant-second','fixture.tenant','installed',false,
           '{\"key\":3}','[\"ui:notify\"]',1);",
    )
    .await?;
    if version == 21 {
        db.execute("INSERT INTO plugin_data_retirements(plugin_id,project_id,profile_name,version,data_write,desired_revision)
                    VALUES ('fixture.retired','fixture','cloud','0.1.0',1,37)").await?;
    }
    // A failed deployment may retry the same migration before starting the readers.
    for _ in 0..2 {
        let mut command = if let Ok(image) = env::var("AGISTACK_DELIVERY_IMAGE") {
            assert!(image.starts_with("sha256:"));
            let mut cmd = Command::new("docker");
            cmd.args([
                "run",
                "--rm",
                "--network",
                "host",
                "-e",
                "DATABASE_URL",
                &image,
            ]);
            cmd
        } else {
            assert_ne!(
                env::var("AGISTACK_DELIVERY_BUILD").as_deref(),
                Ok("release")
            );
            Command::new(env::var("AGISTACK_HOST_BIN").expect("supply the local host binary"))
        };
        assert!(command
            .env("DATABASE_URL", url)
            .arg("migrate")
            .status()
            .expect("run migrator")
            .success());
        let intact: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM _sqlx_migrations WHERE version=22 AND success)
             AND EXISTS(SELECT FROM plugin_scoped_kv WHERE tenant_id='old' AND plugin_id='fixture.tenant'
               AND key='item' AND value_json='{\"value\":7}')
             AND EXISTS(SELECT FROM plugin_desired_rows JOIN plugin_cluster_head USING(project_id,profile_name)
               WHERE project_id='fixture' AND profile_name='cloud' AND desired_revision=41 AND NOT enabled
               AND row_id='fixture.tenant-second' AND plugin_id='fixture.tenant'
               AND config_json='{\"key\":3}' AND granted_permissions_json='[\"ui:notify\"]')"
        ).fetch_one(&mut db).await?;
        assert!(intact);
        if version == 21 {
            let last: i64 = sqlx::query_scalar(
                "SELECT last_revision FROM plugin_release_fences JOIN plugin_data_retirements
                 USING(project_id,profile_name,plugin_id) WHERE project_id='fixture'
                 AND profile_name='cloud' AND plugin_id='fixture.retired' AND NOT purged",
            )
            .fetch_one(&mut db)
            .await?;
            assert_eq!(last, 37);
        }
    }
    if version == 21 {
        let rejected = db
            .execute(
                "INSERT INTO plugin_scoped_kv VALUES
                     ('old','fixture.retired','item','{}',2)",
            )
            .await
            .unwrap_err();
        assert_eq!(
            rejected.as_database_error().unwrap().code().as_deref(),
            Some("55000")
        );
        // A reinstall after an old retirement cannot reuse the old rollback revision.
        db.execute(
            "DELETE FROM plugin_data_retirements WHERE plugin_id='fixture.retired';
             INSERT INTO plugin_artifacts(project_id,archive_sha256,gc_state,dir_sha256,
               plugin_id,version,schema_version,runtime_kind,s3_object_key,archive_bytes,created_at_ms)
               VALUES ('fixture',repeat('a',64),'active',repeat('b',64),'fixture.retired',
                 '0.2.0','2.1','declarative','fixture',1,1)"
        ).await?;
        let revision: i64 = sqlx::query_scalar(
            "INSERT INTO plugin_desired_packages(project_id,profile_name,plugin_id,installation_id,
             current_archive_sha256,current_dir_sha256,current_version,source,updated_at_ms)
             VALUES ('fixture','cloud','fixture.retired','reinstall',repeat('a',64),
             repeat('b',64),'0.2.0','local:fixture',2) RETURNING parallel_revision",
        )
        .fetch_one(&mut db)
        .await?;
        assert_eq!(revision, 38);
    }
    println!("Upgraded populated database from {version:04} through 0022 twice");
    Ok(())
}

#[tokio::test]
#[ignore = "requires two fresh delivery databases and a host migrator"]
async fn shipping_host_migrates_populated_plugin_databases() -> Result<(), sqlx::Error> {
    let a = env::var("TEST_HISTORY_DATABASE_URL").expect("history database");
    let b = env::var("TEST_RETIREMENT_DATABASE_URL").expect("retirement database");
    assert!(a != b);
    upgrade(&a, 20).await?;
    upgrade(&b, 21).await
}
