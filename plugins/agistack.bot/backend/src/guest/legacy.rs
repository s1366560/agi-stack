use super::*;

pub(super) async fn handle(
    rt: &Runtime,
    ports: &Providers,
    req: &PluginHttpRequest,
) -> Result<PluginHttpResponse, String> {
    let value = ports
        .host
        .events_request("host.journal_worker", json!({"op":"legacy"}))
        .await
        .map_err(|_| "Bot access denied")?;
    if value["stale"] == true {
        return Err("stale legacy assignment".into());
    }
    for field in ["export", "available", "assignment"] {
        if let Some(body) = value.get(field) {
            return Ok(PluginHttpResponse::ok_json(body));
        }
    }
    let row = &value["record"];
    if req.method != "POST" || row["id"] != req.json_body::<Value>()?["id"] {
        return Err("Bot access denied".into());
    }
    let bot = rt
        .import_legacy_bot(
            &ports.caller.owner,
            row["id"].as_str().ok_or("missing id")?,
            row["name"].as_str().ok_or("invalid name")?,
            row["system_prompt"].as_str().unwrap_or_default(),
        )
        .await?;
    Ok(PluginHttpResponse::ok_json(&bot))
}
