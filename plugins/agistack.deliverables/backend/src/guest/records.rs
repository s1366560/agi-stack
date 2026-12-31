//! Append-only sequence per session. New releases share one transaction
//! boundary. A cursor counts an immutable prefix until the session is deleted.
use super::*;
use crate::page::Page;
use std::collections::BTreeMap;

async fn records(host: &GuestHostApi, sid: &str) -> Result<(String, Vec<String>), PluginError> {
    let prefix = format!("cards:{}:{sid}:", sid.len());
    let mut keys = host.storage_list(&prefix).await?;
    if keys.iter().any(|k| !k.starts_with(&prefix)) {
        return Err(PluginError::new("storage_decode", "invalid record prefix"));
    }
    keys.sort_unstable();
    Ok((prefix, keys))
}

async fn read_card(
    host: &GuestHostApi,
    sid: &str,
    key: &str,
) -> Result<DeliverableDto, PluginError> {
    host.storage_get(key)
        .await?
        .and_then(|v| serde_json::from_value::<DeliverableDto>(v).ok())
        .filter(|item| item.session_id == sid)
        .ok_or_else(|| PluginError::new("storage_decode", "missing or invalid card"))
}

pub(super) async fn append(
    host: &GuestHostApi,
    item: DeliverableDto,
) -> Result<DeliverableDto, PluginError> {
    let prefix = format!("cards:{}:{}:", item.session_id.len(), item.session_id);
    let encoded = json!(item);
    if prefix.len() + 17 + item.id.len() > 512 || encoded.to_string().len() > 240 * 1024 {
        return Err(PluginError::new(
            "too_large",
            "card exceeds the per-record storage budget",
        ));
    }
    let value = host.storage_append_once(&prefix, &item.id, encoded).await?;
    let saved: DeliverableDto = serde_json::from_value(value)
        .map_err(|_| PluginError::new("storage_decode", "invalid committed card"))?;
    if saved
        != (DeliverableDto {
            created_at_ms: saved.created_at_ms,
            // Preserve the first committed file even when a replay happens
            // after a workspace switch, edit or removal.
            attachment: saved.attachment.clone(),
            ..item
        })
    {
        return Err(PluginError::new(
            "conflict",
            "call_id reused with different arguments",
        ));
    }
    Ok(saved)
}

pub(super) async fn clear(host: &GuestHostApi, sid: &str) -> Result<(), PluginError> {
    let (_, keys) = records(host, sid).await?;
    for chunk in keys.chunks(32) {
        host.storage_delete_many(chunk).await?;
    }
    host.storage_delete(&kv_key(sid)).await?;
    Ok(())
}

pub(super) async fn read(
    host: &GuestHostApi,
    sid: &str,
    query: &BTreeMap<String, String>,
) -> Result<PluginHttpResponse, PluginError> {
    if let Some(id) = query.get("id") {
        let (prefix, keys) = records(host, sid).await?;
        let missing = || error_json(404, "deliverable not found");
        if let Some(key) = keys.iter().find(|key| {
            key.strip_prefix(&prefix)
                .and_then(|suffix| suffix.split_once(':'))
                .is_some_and(|(index, item)| index.len() == 16 && item == id)
        }) {
            let item = read_card(host, sid, key).await?;
            return if item.id == *id {
                ok_json(&item)
            } else {
                Ok(missing())
            };
        }
        return match legacy_items(host, sid)
            .await?
            .into_iter()
            .find(|item| item.session_id == sid && item.id == *id)
        {
            Some(item) => ok_json(&item),
            None => Ok(missing()),
        };
    }
    let newest = query.get("newest").is_some_and(|s| s == "true");
    let paged = newest || query.contains_key("limit") || query.contains_key("cursor");
    let legacy = legacy_items(host, sid).await?;
    let (_, keys) = records(host, sid).await?;
    // Read the most recently appended card directly, even when a full
    // history would exceed the response budget. Keep cursor paging unchanged.
    if !paged && query.get("latest").is_some_and(|value| value == "true") {
        return match keys.last() {
            Some(key) => ok_json(&[read_card(host, sid, key).await?]),
            None => ok_json(&legacy.last().as_slice()),
        };
    }
    let Some(mut page) = Page::new(
        keys.len() + legacy.len(),
        query.get("cursor").map(String::as_str),
        query.get("limit").map(String::as_str),
        newest,
    ) else {
        return Ok(error_json(400, "invalid cursor or limit"));
    };
    while let Some(i) = page.index() {
        let item = match legacy.get(i) {
            Some(item) => item.clone(),
            None => read_card(host, sid, &keys[i - legacy.len()]).await?,
        };
        if !page.push(item) {
            break;
        }
    }
    let page = page.finish();
    if page.next_cursor.is_some() && (!paged || page.items.is_empty()) {
        return Ok(error_json(
            413,
            "use limit and cursor to read large histories",
        ));
    }
    if paged {
        ok_json(&page)
    } else {
        ok_json(&page.items)
    }
}
