//! Runtime `computer-use` skill registered dynamically with `agistack.skills-rules`
//! when desktop Computer Use activates.

use agistack_plugin_sdk::native::{PrincipalContext, ScopedHostApi};
use agistack_skills_rules_contracts::TOPIC_SKILLS_REGISTER_RUNTIME;
use serde_json::json;

pub(crate) const COMPUTER_USE_SKILL_NAME: &str = "computer-use";

const COMPUTER_USE_SKILL_BODY: &str = r#"# Desktop Computer Use Guide

Use the `cua_run_code` object API to inspect and control desktop applications safely with per-application user consent.

## Workflow
1. Read `await cua.getCapabilities()` and check methods. Select the exact authorized ID with `await cua.getApp(id)`. Discover apps with `cua.listApps()` only if needed and permitted. Stop on consent denial.
2. Require a single matching window from `await app.getWindows()`. Read `await win.getSnapshot()` first. Check truncated and per-field truncation. Use current element IDs in this program. Request `{showDiff:true}` on subsequent reads or `{rootElementId}` for a supported subtree.
3. When advertised, call `await win.getInputCapabilities()`. Check the exact window's pointer, keyboard, screenshot, overlay and limitations. Use background input only. Never activate or switch to system input after refusal. Prefer native controls. For pixels, prefer local `await win.getText()` if supported, or `inspect(await win.getScreenshot())`. Use a region for fine detail. OCR is read-only. Resolve ambiguities from evidence before acting. Never silently correct identifiers.
4. For background gestures use `win.mouseMove`, `win.click`, `win.scroll` or `win.drag` with the latest full screenshot of this window. Use `win.pressKey(key, modifiers)` for shortcuts and `win.typeText(text)` for supported inputs. Always pair down/up in try/finally for sendKeyEvent or toggleMouse. Stop on uncertain delivery or changed focus.
5. Write only once using supported actions such as `win.setValue(elementId, text)` or `win.invoke(elementId)`. A dispatch receipt alone cannot establish success. Read back with `await win.waitForElement({role, value})` or a fresh observation. On timeout or uncertain delivery, observe again before deciding what to do. Never automatically repeat a submission.
6. When finished with an image, pass `screenshotHistory: {release:[attachmentId]}` alongside code to omit it in future requests. Use restore instead of release to revisit an earlier image. Use `cua_reset` to release inputs and clear retained handles.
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
