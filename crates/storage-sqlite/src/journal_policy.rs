//! SQLite policy retention queries and 2-phase policy preparation/settlement,
//! mirroring `crates/storage-pg/src/journal.rs` & `publication.rs`.
use std::collections::BTreeMap;

use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::journal::JournalRetention;
use rusqlite::{params, Connection, OptionalExtension, Transaction};

fn invalid(msg: &str) -> CoreError {
    CoreError::Storage(msg.to_owned())
}

fn db_error(e: rusqlite::Error) -> CoreError {
    CoreError::Storage(format!("SQLite journal policy: {e}"))
}

pub(super) fn policy_key(
    plugin: &str,
    project: Option<&str>,
    artifact: &str,
) -> CoreResult<String> {
    if plugin.is_empty() || project == Some("") || artifact.is_empty() {
        return Err(invalid("invalid policy key"));
    }
    Ok(format!(
        ":policy:{}",
        serde_json::json!([plugin, project, artifact])
    ))
}

fn receipt_key(plugin: &str, spec: &JournalRetention, ticket: &str) -> CoreResult<String> {
    if ticket.len() != 64 || !ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("policy publication unresolved"));
    }
    Ok(format!(
        ":publication:{}",
        serde_json::json!([plugin, spec.project, ticket])
    ))
}

fn insert_if_absent(conn: &Connection, key: &str, body: &str) -> CoreResult<bool> {
    let changed = conn
        .execute(
            "INSERT INTO plugin_journal_state(plugin_id,tenant,owner,rev,body)
             VALUES (?1,'','',1,?2) ON CONFLICT DO NOTHING",
            params![key, body],
        )
        .map_err(db_error)?;
    Ok(changed == 1)
}

fn select_state(conn: &Connection, key: &str) -> CoreResult<String> {
    conn.query_row(
        "SELECT body FROM plugin_journal_state WHERE plugin_id=?1 AND tenant='' AND owner=''",
        params![key],
        |row| row.get(0),
    )
    .map_err(db_error)
}

fn replace_state(conn: &Connection, key: &str, old: &str, new: &str) -> CoreResult<()> {
    let n = conn
        .execute(
            "UPDATE plugin_journal_state SET body=?3, rev=rev+1
             WHERE plugin_id=?1 AND tenant='' AND owner='' AND body=?2",
            params![key, old, new],
        )
        .map_err(db_error)?;
    if n != 1 {
        return Err(invalid("policy publication unresolved"));
    }
    Ok(())
}

pub(super) fn check_policy_admission(
    tx: &Transaction<'_>,
    plugin: &str,
    project: Option<&str>,
    artifact: &str,
) -> CoreResult<bool> {
    let key = policy_key(plugin, project, artifact)?;
    insert_if_absent(tx, &key, "open")?;
    let state = select_state(tx, &key)?;
    Ok(state == "open")
}

pub(super) fn referenced(
    conn: &Connection,
    plugin: &str,
    spec: &JournalRetention,
    artifact: &str,
) -> CoreResult<bool> {
    if artifact.is_empty() || spec.project.as_deref() == Some("") {
        return Err(invalid("invalid policy retention record"));
    }
    let mut stmt = conn
        .prepare(
            "SELECT tenant, owner, channel, seq, body
             FROM plugin_journal_entries
             WHERE plugin_id = ?1 AND category = ?2
             ORDER BY tenant, owner, channel, seq DESC",
        )
        .map_err(db_error)?;
    let rows = stmt
        .query_map(params![plugin, spec.category], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(db_error)?;

    // Track the latest entry per (tenant, owner, channel, project) and the max
    // seq per (tenant, owner, channel) to mirror PG's pre-project suppression.
    type PolicyChannelKey = (String, String, String, Option<String>);
    let mut max_seq_by_channel: BTreeMap<(String, String, String), i64> = BTreeMap::new();
    let mut latest: BTreeMap<PolicyChannelKey, (i64, serde_json::Value)> = BTreeMap::new();

    for row in rows {
        let (tenant, owner, channel, seq, raw_body) = row.map_err(db_error)?;
        let parsed: serde_json::Value = serde_json::from_str(&raw_body)
            .map_err(|_| invalid("invalid policy retention record"))?;
        let chan_key = (tenant.clone(), owner.clone(), channel.clone());
        max_seq_by_channel
            .entry(chan_key)
            .and_modify(|s| *s = (*s).max(seq))
            .or_insert(seq);
        let entry_proj = parsed
            .get("project")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        if let Some(target_proj) = spec.project.as_deref() {
            if let Some(ref ep) = entry_proj {
                if ep != target_proj {
                    continue;
                }
            }
        }
        latest
            .entry((tenant, owner, channel, entry_proj))
            .or_insert((seq, parsed));
    }

    for ((tenant, owner, channel, entry_proj), (seq, row)) in latest {
        if entry_proj.is_none()
            && max_seq_by_channel
                .get(&(tenant, owner, channel.clone()))
                .is_some_and(|max| *max > seq)
        {
            continue;
        }
        if channel.is_empty()
            || row.get("run_id").and_then(serde_json::Value::as_str) != Some(channel.as_str())
        {
            return Err(invalid("invalid policy retention record"));
        }
        let Some(cp) = row.get("checkpoint") else {
            return Err(invalid("invalid policy retention record"));
        };
        if cp.is_null() {
            continue;
        }
        let digest = cp
            .get("artifact")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("invalid policy retention record"))?;
        let status = row
            .get("status")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| invalid("invalid policy retention record"))?;
        if spec.active.iter().any(|s| s == status) {
            if digest == artifact {
                return Ok(true);
            }
        } else if !spec.terminal.iter().any(|s| s == status) {
            return Err(invalid("invalid policy retention record"));
        }
    }
    Ok(false)
}

pub(super) fn prepare(
    tx: &Transaction<'_>,
    plugin: &str,
    spec: &JournalRetention,
    retire: &[String],
    install: Option<&str>,
    ticket: &str,
) -> CoreResult<bool> {
    let receipt = receipt_key(plugin, spec, ticket)?;
    if !insert_if_absent(tx, &receipt, "preparing")? {
        return Err(invalid("policy publication unresolved"));
    }
    let mut changes = BTreeMap::new();
    for artifact in retire.iter().map(String::as_str).chain(install) {
        let key = policy_key(plugin, spec.project.as_deref(), artifact)?;
        let next = if install == Some(artifact) {
            "open"
        } else {
            "retired"
        };
        if changes.insert(key, next.to_owned()).is_some() {
            return Err(invalid("policy publication unresolved"));
        }
    }
    if changes.is_empty() {
        return Err(invalid("policy publication unresolved"));
    }
    for (key, target) in &mut changes {
        insert_if_absent(tx, key, "open")?;
        let old = select_state(tx, key)?;
        if !matches!(old.as_str(), "open" | "retired") {
            return Err(invalid("policy publication unresolved"));
        }
        *target = format!("pending:{ticket}:{old}:{target}");
        replace_state(tx, key, &old, target)?;
    }
    for artifact in retire {
        if referenced(tx, plugin, spec, artifact)? {
            return Ok(false);
        }
    }
    let body =
        serde_json::to_string(&changes).map_err(|_| invalid("policy publication unresolved"))?;
    replace_state(tx, &receipt, "preparing", &body)?;
    Ok(true)
}

pub(super) fn settle(
    tx: &Transaction<'_>,
    plugin: &str,
    spec: &JournalRetention,
    ticket: &str,
    committed: bool,
) -> CoreResult<()> {
    let receipt = receipt_key(plugin, spec, ticket)?;
    if !committed {
        insert_if_absent(tx, &receipt, "aborted")?;
    }
    let state = select_state(tx, &receipt)?;
    let final_state = if committed { "committed" } else { "aborted" };
    if state != final_state {
        let changes: BTreeMap<String, String> =
            serde_json::from_str(&state).map_err(|_| invalid("policy publication unresolved"))?;
        if changes.is_empty() {
            return Err(invalid("policy publication unresolved"));
        }
        for (key, expected) in changes {
            let parts: Vec<_> = expected.split(':').collect();
            let ["pending", owner, old, target] = parts.as_slice() else {
                return Err(invalid("policy publication unresolved"));
            };
            if *owner != ticket
                || !matches!(*old, "open" | "retired")
                || !matches!(*target, "open" | "retired")
            {
                return Err(invalid("policy publication unresolved"));
            }
            let next = if committed { *target } else { *old };
            replace_state(tx, &key, &expected, next)?;
        }
        replace_state(tx, &receipt, &state, final_state)?;
    }
    Ok(())
}

pub(super) fn transition(
    tx: &Transaction<'_>,
    plugin: &str,
    spec: &JournalRetention,
    retire: &[String],
    install: Option<&str>,
) -> CoreResult<bool> {
    let keys: std::collections::BTreeSet<_> =
        retire.iter().map(String::as_str).chain(install).collect();
    for artifact in keys {
        let state = if install == Some(artifact) {
            "open"
        } else {
            "retired"
        };
        let key = policy_key(plugin, spec.project.as_deref(), artifact)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT body FROM plugin_journal_state WHERE plugin_id=?1 AND tenant='' AND owner=''",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)?;
        if existing.is_some() {
            tx.execute(
                "UPDATE plugin_journal_state SET body=?2, rev=rev+1 WHERE plugin_id=?1 AND tenant='' AND owner=''",
                params![key, state],
            )
            .map_err(db_error)?;
        } else {
            tx.execute(
                "INSERT INTO plugin_journal_state(plugin_id,tenant,owner,rev,body) VALUES (?1,'','',1,?2)",
                params![key, state],
            )
            .map_err(db_error)?;
        }
    }
    for artifact in retire {
        if referenced(tx, plugin, spec, artifact)? {
            return Ok(false);
        }
    }
    Ok(true)
}
