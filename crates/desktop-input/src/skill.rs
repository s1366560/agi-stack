//! Runtime `computer-use` skill registered dynamically with `agistack.skills-rules`
//! when desktop Computer Use activates.

use agistack_plugin_sdk::native::{PrincipalContext, ScopedHostApi};
use agistack_skills_rules_contracts::TOPIC_SKILLS_REGISTER_RUNTIME;
use serde_json::json;

pub(crate) const COMPUTER_USE_SKILL_NAME: &str = "computer-use";

const COMPUTER_USE_SKILL_BODY: &str = r#"# Desktop Computer Use Guide

Use the `cua_run_code` object API to inspect and control desktop applications safely with per-application user consent.

## Workflow
1. Read `const caps = await cua.getCapabilities()`. For an unspecified smoke test, report the capabilities checked and stop. Do not probe private apps or protected settings. Use `cua.findApps(query)` or `cua.listApps()` only when needed and permitted. No running match does not establish that an app is missing.
2. Explain the purpose briefly. For viewing use `await cua.getApp(id)`. For a task requiring input, request `await cua.getApp(id,{access:"control"})` from the outset. Only add `launchIfNeeded:true` for an explicit request to open that exact app when caps.launchIfNeeded is true. This may start it in the background. Inspect running instances after an uncertain launch. Never launch through a shell or retry a refused request. Let the desktop handle consent in the conversation. Do not ask users to type IDs or report back after granting access.
3. Require one matching window in `await app.getWindows()`. After any pause check the target, user activity and current content again. Use `await win.getSnapshot()` before acting. Check truncated and per-field truncation. Every observation replaces element IDs. For observationStatus limit, use `{rootElementId}` to inspect one supported subtree. For refreshing or not_exposed, use bounded read-only `win.waitForElement(match)` before a new observation. A stale element needs fresh identification. Never infer absence, uniqueness or an empty field from incomplete data.
4. Prefer a blank window or read-only check. Preserve existing expressions, drafts and user edits. App access does not authorize discarding work. If overwriting is necessary, explain the loss and ask for specific confirmation before acting. When caps.expectedField is true, pass `{expectedField:{elementId:field.elementId,value:expected}}` as the final option to `win.invoke(buttonId, options)` or `win.setValue(fieldId, text, options)`. Use the complete value you verified and the latest same-window snapshot. Stop on a mismatch or changed focus.
5. Check `await win.getInputCapabilities()` when available. Use native controls first and background input only. Never activate or switch to system input after refusal. For pixels, use local `await win.getText({region})` or `inspect(await win.getScreenshot({region}))` when supported. OCR and cropped screenshots are read-only. Do not loop over raw image bytes. Use one fresh full screenshot for each coordinate gesture. Pair down/up in try/finally for sendKeyEvent or toggleMouse.
6. Write only once. A dispatch receipt alone cannot establish success. Wait for the expected field and result with `await win.waitForElement({role,value})` or fresh targeted observations. A delayed input may have taken effect even if its immediate receipt says unchanged. Check execution.status and report partial failures. On a timeout, budget exhaustion or uncertain delivery, release held inputs, report unverified work and observe before deciding the next action. Never replay a submission.
7. When finished with an image, pass `screenshotHistory: {release:[attachmentId]}` alongside code to omit it in future requests. Use restore instead of release to revisit an earlier image. Use `cua_reset` to release inputs and clear retained handles.
"#;

/// Best-effort registration of the `computer-use` runtime skill.
/// Succeeds silently if `agistack.skills-rules` is not active yet.
pub(crate) async fn register_computer_use_skill(host: &ScopedHostApi) {
    let activation = host.execution_activation(host.plugin_id());
    let payload = json!({
        "name": COMPUTER_USE_SKILL_NAME,
        "description": "Operate desktop applications safely via cua_run_code with accessibility-first observation and per-app consent.",
        "when_to_use": "Use before controlling native desktop windows, menus, or GUI applications.",
        "body": COMPUTER_USE_SKILL_BODY,
        "allowed_tools": ["cua_run_code", "cua", "cua_reset", "cua_get_api_reference"],
        "activation_id": activation,
    });
    let _ = host
        .events_request(
            &PrincipalContext::system(),
            TOPIC_SKILLS_REGISTER_RUNTIME,
            payload,
        )
        .await;
}
