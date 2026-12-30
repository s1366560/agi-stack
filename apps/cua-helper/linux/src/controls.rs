//! AT-SPI observations and narrowly scoped, verified control writes.
use crate::atspi::{has, Atspi, Bounds, Node, ACTION, AX, EDIT, PROPS, TEXT, VALUE};
use crate::{receipt, text, Failure, Result, INVALID, STALE, UNSUPPORTED};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

const WRITE: Failure = Failure(
    "ax_write_failed",
    "action unconfirmed, re-observe before continuing",
);
const NO_FOCUS: Failure = Failure("no_focus", "select one writable control with setValue");
const INVALID_POINT: Failure = Failure(
    "invalid_point",
    "use one step on the selected scroll bar axis",
);

#[derive(PartialEq, Eq, Clone)]
pub struct Signature {
    role: String,
    title: [u8; 32],
    actions: BTreeMap<String, i32>,
    shortcuts: BTreeMap<String, i32>,
}
pub struct Control {
    pub row: Value,
    pub signature: Signature,
}

#[derive(PartialEq)]
struct Editor {
    node: Node,
    signature: Signature,
    offset: i32,
    count: i32,
}

fn clip(row: &mut Value, key: &str, s: String) {
    let mut chars = s.chars();
    row[key] = json!(chars.by_ref().take(256).collect::<String>());
    if chars.next().is_some() {
        row[format!("{key}Truncated")] = json!(true);
    }
}

impl Atspi {
    async fn actions(&self, node: &Node, sig: &mut Signature) -> Result<()> {
        let entries: Vec<(String, String, String)> =
            self.call(node, ACTION, "GetActions", &()).await?;
        if entries.len() > 128 {
            return Err(UNSUPPORTED);
        }
        let mut seen = HashSet::new();
        let mut bindings = HashSet::new();
        for (idx, (_, _, binding)) in entries.into_iter().enumerate() {
            let index = idx as i32;
            // GetActions labels may be localized. GetName is the canonical action for DoAction.
            let name: String = self.call(node, ACTION, "GetName", &index).await?;
            if matches!(
                name.as_str(),
                "click" | "activate" | "press" | "toggle" | "expand" | "collapse" | "select"
            ) {
                if seen.insert(name.clone()) {
                    sig.actions.insert(name, index);
                } else {
                    sig.actions.remove(&name);
                }
            }
            for key in binding.split(';').collect::<HashSet<_>>() {
                if key.is_empty() || key.len() > 128 {
                    continue;
                }
                if bindings.insert(key.to_owned()) {
                    sig.shortcuts.insert(key.to_owned(), index);
                } else {
                    sig.shortcuts.remove(key);
                }
            }
        }
        sig.shortcuts
            .retain(|_, i| sig.actions.values().any(|v| v == i));
        Ok(())
    }

    pub async fn describe(&self, node: &Node, include_text: bool) -> Result<Option<Control>> {
        // Never request the name, text, actions or children of a protected element.
        let Some(role) = self.role(node).await? else {
            return Ok(None);
        };
        let state: Vec<u32> = self.call(node, AX, "GetState", &()).await?;
        if has(&state, 6) || has(&state, 27) {
            return Err(STALE);
        }
        let interfaces: Vec<String> = self.call(node, AX, "GetInterfaces", &()).await?;
        let supports = |name: &str| interfaces.iter().any(|v| v == name);
        let title: String = self.prop(node, AX, "Name").await?;
        let mut signature = Signature {
            role,
            title: Sha256::digest(&title).into(),
            actions: BTreeMap::new(),
            shortcuts: BTreeMap::new(),
        };
        let enabled = has(&state, 8);
        if enabled && supports(ACTION) {
            self.actions(node, &mut signature).await?;
        }
        let text_role = matches!(
            signature.role.as_str(),
            "entry" | "text" | "paragraph" | "label" | "static"
        );
        let writable = enabled && text_role && supports(EDIT) && has(&state, 7) && !has(&state, 43);
        let mut row = json!({"role":signature.role,"canSetValue":writable,"canPress":signature.actions.len()==1,
            "actions":signature.actions.keys().collect::<Vec<_>>(),"selected":has(&state,23)});
        if enabled
            && signature.role == "scroll bar"
            && supports(VALUE)
            && has(&state, 29) != has(&state, 14)
        {
            row["scrollAxis"] = json!(if has(&state, 29) { "Y" } else { "X" });
        }
        if !signature.shortcuts.is_empty() {
            row["actions"]
                .as_array_mut()
                .expect("action list")
                .push(json!("AccessKey"));
            row["accessKeys"] = json!(signature.shortcuts.keys().collect::<Vec<_>>());
        }
        if !title.is_empty() {
            clip(&mut row, "title", title);
        }
        if include_text && text_role && supports(TEXT) {
            let count: i32 = self.prop(node, TEXT, "CharacterCount").await?;
            if count >= 0 {
                clip(
                    &mut row,
                    "value",
                    self.call(node, TEXT, "GetText", &(0, count.min(257)))
                        .await?,
                );
            }
        }
        Ok(Some(Control { row, signature }))
    }

    async fn verify(&self, node: &Node, signature: &Signature) -> Result<Value> {
        let control = self.describe(node, false).await?.ok_or(STALE)?;
        if &control.signature != signature {
            return Err(STALE);
        }
        Ok(control.row)
    }

    async fn confirm(
        &self,
        node: &Node,
        sig: &Signature,
        expected: &str,
        offset: i32,
        old_count: i32,
    ) -> Result<&'static str> {
        if self.verify(node, sig).await?["canSetValue"] != true || expected.chars().count() > 4096 {
            return Err(STALE);
        }
        let len = expected.chars().count() as i32;
        let count: i32 = self.prop(node, TEXT, "CharacterCount").await?;
        if old_count.checked_add(len) != Some(count) {
            return Err(STALE);
        }
        let actual: String = self
            .call(node, TEXT, "GetText", &(offset, offset + len))
            .await?;
        if actual != expected {
            return Err(STALE);
        }
        Ok("matched")
    }

    async fn editor(&self, window: &Node, frame: Bounds, s: &str) -> Result<Option<Editor>> {
        let (masks, mut editors) = self.scan(window, frame, true).await?;
        if !masks.is_empty() {
            return Err(UNSUPPORTED);
        }
        if editors.len() > 1 {
            return Err(NO_FOCUS);
        }
        let Some(node) = editors.pop() else {
            return Ok(None);
        };
        let state: Vec<u32> = self.call(&node, AX, "GetState", &()).await?;
        let control = self.describe(&node, false).await?.ok_or(NO_FOCUS)?;
        if control.row["canSetValue"] != true || !has(&state, 25) {
            return Err(NO_FOCUS);
        }
        if s.contains(['\n', '\r']) && !has(&state, 17) {
            return Err(INVALID);
        }
        let offset: i32 = self.prop(&node, TEXT, "CaretOffset").await?;
        let count: i32 = self.prop(&node, TEXT, "CharacterCount").await?;
        let selections: i32 = self.call(&node, TEXT, "GetNSelections", &()).await?;
        if offset < 0 || offset > count || selections != 0 {
            return Err(Failure(
                "invalid_selection",
                "need a caret without a selection",
            ));
        }
        Ok(Some(Editor {
            node,
            signature: control.signature,
            offset,
            count,
        }))
    }

    pub async fn insert(
        &self,
        window: &Node,
        frame: Bounds,
        s: &str,
    ) -> Result<Option<&'static str>> {
        let Some(editor) = self.editor(window, frame, s).await? else {
            return Ok(None);
        };
        if self.editor(window, frame, s).await?.as_ref() != Some(&editor) {
            return Err(STALE);
        }
        let ok: bool = self
            .call(
                &editor.node,
                EDIT,
                "InsertText",
                &(editor.offset, s, s.len() as i32),
            )
            .await?;
        if !ok {
            return Err(WRITE);
        }
        Ok(Some(
            self.confirm(
                &editor.node,
                &editor.signature,
                s,
                editor.offset,
                editor.count,
            )
            .await
            .unwrap_or("unverified"),
        ))
    }

    async fn scroll(&self, node: &Node, control: &Control, p: &Value) -> Result<&'static str> {
        let axis = text(&control.row, "scrollAxis").map_err(|_| UNSUPPORTED)?;
        let other = if axis == "Y" { "X" } else { "Y" };
        let delta = p[format!("deltaLines{axis}")]
            .as_f64()
            .ok_or(INVALID_POINT)?;
        if delta.abs() != 1.0
            || p.get(format!("deltaLines{other}"))
                .is_some_and(|v| v.as_f64() != Some(0.0))
            || ["x", "y", "relative"]
                .iter()
                .any(|key| p.get(key).is_some())
        {
            return Err(INVALID_POINT);
        }
        let lo: f64 = self.prop(node, VALUE, "MinimumValue").await?;
        let hi: f64 = self.prop(node, VALUE, "MaximumValue").await?;
        let step: f64 = self.prop(node, VALUE, "MinimumIncrement").await?;
        let now: f64 = self.prop(node, VALUE, "CurrentValue").await?;
        if ![lo, hi, step, now].into_iter().all(f64::is_finite)
            || step <= 0.0
            || !(lo..=hi).contains(&now)
        {
            return Err(UNSUPPORTED);
        }
        let target = (now + delta * step).clamp(lo, hi);
        if now == target {
            return Err(INVALID_POINT);
        }
        self.call::<()>(
            node,
            PROPS,
            "Set",
            &(VALUE, "CurrentValue", zbus::Variant::from(target)),
        )
        .await?;
        if self
            .verify(node, &control.signature)
            .await
            .is_ok_and(|v| v["scrollAxis"] == axis)
        {
            if let Ok(value) = self.prop::<f64>(node, VALUE, "CurrentValue").await {
                if value == now {
                    return Ok("unchanged");
                }
                if value.is_finite() && (value - now) * delta > 0.0 {
                    return Ok("matched");
                }
            }
        }
        Ok("unverified")
    }

    pub async fn action(
        &self,
        node: &Node,
        control: &Control,
        method: &str,
        p: &Value,
    ) -> Result<Value> {
        let sig = &control.signature;
        if method == "scroll" {
            return Ok(receipt(self.scroll(node, control, p).await?));
        }
        if method == "setValue" {
            let s = text(p, "value")?;
            if control.row["canSetValue"] != true || s.contains('\0') {
                return Err(INVALID);
            }
            let ok: bool = self.call(node, EDIT, "SetTextContents", &s).await?;
            if !ok {
                return Err(WRITE);
            }
            return Ok(receipt(
                self.confirm(node, sig, s, 0, 0)
                    .await
                    .unwrap_or("unverified"),
            ));
        }
        let index = match method {
            "performAction" if p["action"] == "AccessKey" => sig
                .shortcuts
                .get(text(p, "argument").map_err(|_| UNSUPPORTED)?),
            "performAction" if p.get("argument").is_none() => sig.actions.get(text(p, "action")?),
            "click" | "invoke" if sig.actions.len() == 1 => sig.actions.values().next(),
            "click" | "invoke" => {
                return Err(Failure("not_pressable", "select one advertised action"))
            }
            _ => None,
        }
        .ok_or(UNSUPPORTED)?;
        let ok: bool = self.call(node, ACTION, "DoAction", index).await?;
        if !ok {
            return Err(WRITE);
        }
        Ok(receipt("unverified"))
    }
}
