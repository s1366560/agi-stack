//! Revalidate app ownership and the node ancestry every time an opaque token is used.
use crate::atspi::{App, Atspi, Node};
use crate::controls::{Control, Signature};
use crate::input::Inputs;
use crate::x11::Display;
use crate::{token, Failure, Result, STALE, UNSUPPORTED, X_METHODS};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

type Directory = Vec<(String, (Node, String))>;
struct Snapshot {
    id: String,
    window_id: String,
    records: HashMap<String, (Vec<Node>, Signature)>,
}
struct Handle {
    id: String,
    app: App,
    snapshot: Option<Snapshot>,
}

pub struct Session {
    pub generation: String,
    pub inputs: Inputs,
    directories: HashMap<String, Directory>,
    handles: VecDeque<Handle>,
}

impl Session {
    pub fn new() -> Self {
        Self {
            generation: token(),
            inputs: Inputs::default(),
            directories: HashMap::new(),
            handles: VecDeque::new(),
        }
    }

    pub fn clear(&mut self) {
        self.handles.clear();
        self.directories.clear();
    }

    async fn acquire(&mut self, api: &Atspi, p: &Value) -> Result<Value> {
        let apps = api.applications(None).await?;
        let mut matches = apps.iter().filter(|a| p["selector"] == a.id);
        let unavailable = Failure("app_unavailable", "use the exact ID of one running app");
        let app = matches.next().ok_or(unavailable)?;
        if matches.next().is_some() {
            return Err(unavailable);
        }
        let mut retired = Vec::new();
        self.handles.retain(|h| {
            if apps.contains(&h.app) {
                true
            } else {
                retired.push(h.id.clone());
                false
            }
        });
        if self.handles.len() >= 128 {
            if let Some(h) = self.handles.pop_front() {
                retired.push(h.id);
            }
        }
        self.directories
            .retain(|id, _| self.handles.iter().any(|h| h.app.id == *id));
        let id = token();
        self.handles.push_back(Handle {
            id: id.clone(),
            app: app.clone(),
            snapshot: None,
        });
        Ok(json!({"appHandle":id,"appId":app.id,"appName":app.name,"retiredAppHandles":retired}))
    }

    pub async fn dispatch(
        &mut self,
        api: &Atspi,
        x: Option<&mut Display>,
        method: &str,
        p: &Value,
    ) -> Result<Value> {
        if matches!(method, "list_apps" | "listApps" | "findApps") {
            let query = p["query"].as_str().unwrap_or_default().to_lowercase();
            let apps = api
                .applications(None)
                .await?
                .iter()
                .filter(|a| a.id.contains(&query) || a.name.to_lowercase().contains(&query))
                .map(App::row)
                .collect::<Vec<_>>();
            return Ok(if method == "list_apps" {
                json!({"apps":apps})
            } else {
                json!(apps)
            });
        }
        if method == "getApp" {
            return self.acquire(api, p).await;
        }
        let invalid = Failure("invalid_app_handle", "select the running application again");
        let handle = self
            .handles
            .iter_mut()
            .find(|h| p["appHandle"] == h.id)
            .ok_or(invalid)?;
        let current = api.applications(Some(&handle.app.root.0)).await?;
        if current.as_slice() != std::slice::from_ref(&handle.app) {
            return Err(invalid);
        }
        let windows = api.windows(&handle.app).await?;
        let directory = self.directories.entry(handle.app.id.clone()).or_default();
        if method == "listWindows" {
            let old = std::mem::take(directory);
            for record in windows {
                let id = old
                    .iter()
                    .find(|(_, k)| *k == record)
                    .map(|(id, _)| id.clone())
                    .unwrap_or_else(token);
                directory.push((id, record));
            }
            return Ok(Value::Array(
                directory
                    .iter()
                    .map(|(id, (_, title))| json!({"windowId":id,"title":title}))
                    .collect(),
            ));
        }
        let wid = p["windowId"].as_str().unwrap_or_default();
        let Some((_, record)) = directory
            .iter()
            .find(|(k, v)| wid == k && windows.contains(v))
        else {
            handle.snapshot = None;
            self.inputs.maps.remove(wid);
            return Err(Failure(
                "invalid_window",
                "refresh windows and select one exact window",
            ));
        };
        if method == "getState" {
            return handle.observe(api, &record.0, p).await;
        }
        if X_METHODS.contains(&method)
            || method == "getInputCapabilities"
            || matches!(method, "click" | "scroll") && p.get("elementId").is_none()
        {
            let element = if p.get("elementId").is_some() {
                if method != "mouseMove"
                    || ["x", "y", "relative"].iter().any(|k| p.get(k).is_some())
                {
                    return Err(UNSUPPORTED);
                }
                Some(
                    handle
                        .resolve(api, p, "elementId")
                        .await?
                        .0
                        .pop()
                        .ok_or(STALE)?,
                )
            } else {
                None
            };
            if !matches!(method, "getInputCapabilities" | "screenshot") {
                handle.snapshot = None;
            }
            let target = crate::window::Target {
                windows: &windows,
                api,
                pid: handle.app.pid,
                node: &record.0,
                title: &record.1,
            };
            return self
                .inputs
                .dispatch(x, target, method, p, element.as_ref())
                .await;
        }
        if method == "click"
            && (p.get("x").is_some()
                || p.get("y").is_some()
                || p.get("modifiers").is_some_and(|v| v != &json!([]))
                || p.get("holdMs").is_some_and(|v| v != 0)
                || p.get("clickCount").is_some_and(|v| v != 1)
                || p.get("mouseButton").is_some_and(|v| v != "left"))
        {
            return Err(UNSUPPORTED);
        }
        let (path, control) = handle.resolve(api, p, "elementId").await?;
        if method == "listActions" {
            return Ok(control.row["actions"].clone());
        }
        handle.snapshot = None;
        self.inputs.maps.remove(wid);
        api.action(path.last().ok_or(STALE)?, &control, method, p)
            .await
    }
}

impl Handle {
    async fn resolve(&self, api: &Atspi, p: &Value, key: &str) -> Result<(Vec<Node>, Control)> {
        let saved = self
            .snapshot
            .as_ref()
            .filter(|s| p["snapshotId"] == s.id && p["windowId"] == s.window_id)
            .ok_or(STALE)?;
        let (path, signature) = saved
            .records
            .get(p[key].as_str().ok_or(STALE)?)
            .ok_or(STALE)?;
        for pair in path.windows(2) {
            if api.role(&pair[0]).await?.is_none() {
                return Err(STALE);
            }
            api.check_parent(&pair[1], &pair[0]).await?;
        }
        let control = api
            .describe(path.last().ok_or(STALE)?, false)
            .await?
            .ok_or(STALE)?;
        if control.signature != *signature {
            return Err(STALE);
        }
        Ok((path.clone(), control))
    }

    async fn observe(&mut self, api: &Atspi, window: &Node, p: &Value) -> Result<Value> {
        let initial = if p.get("rootElementId").is_some() {
            self.resolve(api, p, "rootElementId")
                .await
                .map(|(path, _)| path)
        } else {
            Ok(vec![window.clone()])
        };
        self.snapshot = None;
        let maximum = p["maxElements"].as_u64().unwrap_or(150).clamp(1, 500) as usize;
        let max_depth = p["maxDepth"].as_u64().unwrap_or(12).clamp(1, 30) as usize;
        let mut saved = Snapshot {
            id: token(),
            window_id: p["windowId"].as_str().ok_or(STALE)?.into(),
            records: HashMap::new(),
        };
        let mut rows = vec![];
        let mut lines = vec![];
        let mut seen = HashSet::new();
        let mut truncated = false;
        let mut stack = vec![(initial?, None::<String>, 0)];
        while let Some((path, parent, depth)) = stack.pop() {
            let node = path.last().ok_or(STALE)?;
            if seen.len() >= maximum || !seen.insert(node.clone()) {
                truncated = true;
                continue;
            }
            let indent = "  ".repeat(depth);
            let Some(Control { mut row, signature }) = api.describe(node, true).await? else {
                lines.push(format!("{indent}(redacted)"));
                continue;
            };
            let id = format!("el-{}-{}", saved.id, seen.len());
            row["elementId"] = json!(id);
            if let Some(parent) = parent {
                row["parentId"] = json!(parent);
            }
            let labels = ["title", "value"]
                .iter()
                .filter_map(|key| row.get(key))
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let role = row["role"].as_str().unwrap_or_default();
            lines.push(format!("{indent}[{id}] {role} {labels}"));
            rows.push(row);
            let capacity = if depth >= max_depth {
                0
            } else {
                maximum - seen.len()
            };
            let (children, clipped) = api.children(node, capacity).await?;
            truncated |= clipped;
            for child in children.into_iter().rev() {
                let mut child_path = path.clone();
                child_path.push(child);
                stack.push((child_path, Some(id.clone()), depth + 1));
            }
            saved.records.insert(id, (path, signature));
        }
        let mut result = json!({"appHandle":self.id,"windowId":saved.window_id,"snapshotId":saved.id,
            "tree":lines.join("\n"),"truncated":truncated});
        if p["details"] == true {
            result["elements"] = Value::Array(rows);
        }
        self.snapshot = Some(saved);
        Ok(result)
    }
}
