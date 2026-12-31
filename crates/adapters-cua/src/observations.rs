//! Read-only observations shared by the desktop plugin and standalone MCP.
use crate::{dsh_engine::CuaEffects, DshCuaEngine, DshCuaError, DshCuaRequest};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use tokio::time::{sleep_until, timeout_at, Duration, Instant};

impl DshCuaEngine {
    /// Each iteration enters normal dispatch separately. Never hold the device
    /// permit or a session lock across sleeps, or retry the preceding write.
    pub(crate) async fn wait_for_element(
        &self,
        session: &str,
        request: &DshCuaRequest,
        effects: &CuaEffects,
    ) -> Result<Value, DshCuaError> {
        let p = &request.params;
        let deadline =
            Instant::now() + Duration::from_millis(p["timeoutMs"].as_u64().unwrap_or(2000));
        let mut params =
            json!({"appHandle":p["appHandle"],"windowId":p["windowId"],"details":true});
        for field in ["maxDepth", "maxElements"] {
            if let Some(value) = p.get(field) {
                params[field] = value.clone();
            }
        }
        let read = DshCuaRequest {
            method: "getState".into(),
            params,
        };
        let selector = p["match"]
            .as_object()
            .ok_or_else(|| DshCuaError::new("INVALID_PARAMS", "expected match"))?;
        let mut delay = Duration::from_millis(50);
        let mut transient = None;
        let mut retries = 0;
        while Instant::now() < deadline {
            let Ok(result) = timeout_at(deadline, self.execute_once(session, &read, effects)).await
            else {
                break;
            };
            let state = result?;
            transient = match match_element(&state, selector) {
                Some(result)
                    if retries < 2
                        && matches!(
                            result["observationStatus"].as_str(),
                            Some("refreshing" | "not_exposed")
                        ) =>
                {
                    retries += 1;
                    Some(result)
                }
                Some(result) => return Ok(result),
                None => None,
            };
            if Instant::now() >= deadline {
                break;
            }
            sleep_until(deadline.min(Instant::now() + delay)).await;
            delay = (delay * 2).min(Duration::from_millis(250));
        }
        Ok(transient.unwrap_or_else(|| json!({"status":"timeout"})))
    }
}

fn match_element(state: &Value, selector: &serde_json::Map<String, Value>) -> Option<Value> {
    let incomplete = || Some(json!({"status":"incomplete"}));
    if let Some(status) = state.get("observationStatus") {
        return match status.as_str() {
            Some(kind @ ("refreshing" | "not_exposed" | "limit")) => {
                Some(json!({"status":"incomplete","observationStatus":kind}))
            }
            _ => incomplete(),
        };
    }
    let Some(elements) = state["elements"].as_array() else {
        return incomplete();
    };
    if state["truncated"] != false || elements.len() > 500 {
        return incomplete();
    }
    let mut found = None;
    let mut ids = BTreeSet::new();
    for el in elements {
        if el["elementId"]
            .as_str()
            .is_none_or(|id| id.is_empty() || !ids.insert(id))
            || el["role"].as_str().is_none_or(str::is_empty)
            || el["role"] == "AXSecureTextField"
            || el["protected"] == true
        {
            return incomplete();
        }
        let mut uncertain = false;
        let possible = selector.iter().all(|(key, expected)| {
            if el[format!("{key}Truncated")] == true {
                uncertain = true;
                return true;
            }
            el.get(key) == Some(expected)
        });
        if !possible {
            continue;
        }
        if uncertain {
            return incomplete();
        }
        if found.replace(el).is_some() {
            return Some(json!({"status":"ambiguous"}));
        }
    }
    found.map(|el| json!({"status":"matched","snapshotId":state["snapshotId"],"element":el}))
}

// Store only structural paths and fingerprints, never retained titles or field
// values. One baseline per session, scoped to a single observation surface.
#[derive(Debug)]
pub(crate) struct Baseline {
    scope: Value,
    rows: BTreeMap<Vec<usize>, Fingerprint>,
}
#[derive(Debug)]
struct Fingerprint {
    role: String,
    digest: [u8; 32],
}

impl Baseline {
    pub(crate) fn project(
        previous: Option<Self>,
        params: &Value,
        state: &mut Value,
    ) -> Option<Self> {
        if state["truncated"] != false
            || state.get("observationStatus").is_some()
            || params.get("rootElementId").is_some()
        {
            return None;
        }
        let elements = state["elements"].as_array()?;
        if elements.len() > 500 {
            return None;
        }
        let scope = json!([
            params["appHandle"],
            params["windowId"],
            params["maxDepth"],
            params["maxElements"],
            params["includeMenus"]
        ]);
        let mut current = Self {
            scope,
            rows: BTreeMap::new(),
        };
        let mut parents = BTreeMap::<&str, Vec<usize>>::new();
        let mut indices = BTreeMap::<Option<&str>, usize>::new();
        for element in elements {
            let id = element["elementId"].as_str()?;
            let role = element["role"].as_str()?;
            if id.is_empty()
                || role.len() > 128
                || parents.contains_key(id)
                || role == "AXSecureTextField"
                || element["protected"] == true
            {
                return None;
            }
            let parent = element["parentId"].as_str();
            let mut path = match parent {
                None => Vec::new(),
                Some(id) => parents.get(id)?.clone(),
            };
            if path.len() > 30 {
                return None;
            }
            let index = indices.entry(parent).or_default();
            path.push(*index);
            *index += 1;
            parents.insert(id, path.clone());
            // A helper can serialize dictionary keys in a different order on
            // every read. Sort nested objects even with preserve_order enabled.
            let mut stable = element.clone();
            stable.sort_all_objects();
            let fields = stable.as_object_mut()?;
            fields.remove("elementId");
            fields.remove("parentId");
            if fields
                .iter()
                .any(|(name, value)| name.ends_with("Truncated") && value == true)
            {
                return None;
            }
            let digest = Sha256::digest(serde_json::to_vec(&fields).ok()?).into();
            current.rows.insert(
                path,
                Fingerprint {
                    role: role.into(),
                    digest,
                },
            );
        }
        let Some(before) =
            previous.filter(|prev| prev.scope == current.scope && params["showDiff"] == true)
        else {
            return Some(current);
        };
        let mut added = Vec::new();
        let mut updated = Vec::new();
        let mut removed = Vec::new();
        for el in elements {
            let path = &parents[el["elementId"].as_str()?];
            let new = &current.rows[path];
            match before.rows.get(path) {
                Some(old) if new.role == old.role => {
                    if new.digest != old.digest {
                        updated.push(el)
                    }
                }
                _ => added.push(el),
            }
        }
        for (path, old) in &before.rows {
            if current
                .rows
                .get(path)
                .is_none_or(|row| row.role != old.role)
            {
                removed.push(json!({"path":path,"role":old.role}));
            }
        }
        let unchanged = added.is_empty() && updated.is_empty() && removed.is_empty();
        let delta = json!({"added":added,"updated":updated,"removed":removed});
        let fields = state.as_object_mut()?;
        fields.remove("tree");
        fields.remove("elements");
        fields.insert("delta".into(), delta);
        fields.insert("unchanged".into(), json!(unchanged));
        Some(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_dsh_request;

    #[test]
    fn a_partial_or_unexposed_desktop_must_not_confirm_an_empty_search() {
        let selector = json!({"role":"AXTextField","value":""});
        let selector = selector.as_object().unwrap();
        let mut snapshot = json!({"truncated":false,"snapshotId":"current",
            "elements":[{"elementId":"one","role":"AXTextField","value":""}]});
        assert_eq!(
            match_element(&snapshot, selector).unwrap()["status"],
            "matched"
        );
        for status in ["refreshing", "not_exposed", "limit"] {
            snapshot["observationStatus"] = json!(status);
            assert_eq!(
                match_element(&snapshot, selector).unwrap(),
                json!({"status":"incomplete","observationStatus":status})
            );
            assert!(Baseline::project(None, &json!({}), &mut snapshot).is_none());
        }
        snapshot
            .as_object_mut()
            .unwrap()
            .remove("observationStatus");
        snapshot["elements"][0]
            .as_object_mut()
            .unwrap()
            .remove("value");
        assert_eq!(match_element(&snapshot, selector), None);
        snapshot["elements"][0]["valueTruncated"] = json!(true);
        assert_eq!(
            match_element(&snapshot, selector).unwrap()["status"],
            "incomplete"
        );
    }

    #[test]
    fn wait_never_returns_protected_or_ambiguous_native_references() {
        let selector = json!({"title":"Submit"});
        for field in [
            json!({"protected":true}),
            json!({"role":"AXSecureTextField"}),
            json!({"elementId":"root-a"}),
        ] {
            let mut observation = state("a");
            observation["elements"][1]
                .as_object_mut()
                .unwrap()
                .extend(field.as_object().unwrap().clone());
            assert_eq!(
                match_element(&observation, selector.as_object().unwrap()),
                Some(json!({"status":"incomplete"}))
            );
        }
    }

    fn state(id: &str) -> Value {
        json!({"snapshotId":id,"truncated":false,"tree":"old text","elements":[
            {"elementId":format!("root-{id}"),"role":"Window"},
            {"elementId":format!("child-{id}"),"parentId":format!("root-{id}"),"role":"Button","title":"Submit"}
        ]})
    }

    #[test]
    fn changing_ids_are_not_changes_and_unrelated_reads_never_imply_removal() {
        let params = json!({"appHandle":"a","windowId":"w","showDiff":true});
        let mut first = state("1");
        let baseline = Baseline::project(None, &params, &mut first);
        let mut second = state("2");
        let baseline = Baseline::project(baseline, &params, &mut second);
        assert_eq!(second["unchanged"], true);
        let mut third = state("3");
        let other = json!({"appHandle":"a","windowId":"w2","showDiff":true});
        let baseline = Baseline::project(baseline, &other, &mut third);
        assert!(third.get("delta").is_none());
        let mut clipped = state("4");
        clipped["elements"][1]["titleTruncated"] = json!(true);
        assert!(Baseline::project(baseline, &other, &mut clipped).is_none());
        assert!(clipped.get("unchanged").is_none());
    }

    #[test]
    fn rejects_invalid_observation_parameters_before_dispatch() {
        for (method, extra) in [
            ("waitForElement", json!({"match":{}})),
            (
                "waitForElement",
                json!({"match":{"role":"Button"},"timeoutMs":10_001}),
            ),
            (
                "waitForElement",
                json!({"match":{"role":"Button"},"timeoutMs":0}),
            ),
            ("waitForElement", json!({"match":{"action":"Submit"}})),
            (
                "getText",
                json!({"region":{"x":0,"y":0,"width":0,"height":2}}),
            ),
            ("getState", json!({"rootElementId":"r"})),
            (
                "getState",
                json!({"rootElementId":"r","snapshotId":"s","showDiff":true}),
            ),
            ("screenshot", json!({"region":{"x":0,"y":0,"height":2}})),
            (
                "scroll",
                json!({"elementId":"r","x":0,"y":0,"deltaLinesY":1}),
            ),
        ] {
            let mut params = json!({"appHandle":"a","windowId":"w"});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let req = DshCuaRequest {
                method: method.into(),
                params,
            };
            assert_eq!(
                validate_dsh_request(&req, Default::default())
                    .unwrap_err()
                    .code,
                "INVALID_PARAMS",
                "{req:?}"
            );
        }
    }

    #[test]
    fn compiled_large_snapshot_projection_benchmark() {
        let params = json!({"appHandle":"a","windowId":"w","showDiff":true});
        let elements=(0..500).map(|i|json!({"role":"Button","title":format!("row {i}"),"elementId":format!("el-{i}")})).collect::<Vec<_>>();
        let input = json!({"snapshotId":"one","truncated":false,"elements":elements});
        let bytes = input.to_string().len();
        let mut baseline = Baseline::project(None, &params, &mut input.clone());
        let start = std::time::Instant::now();
        for _ in 0..20 {
            let mut next = input.clone();
            next["snapshotId"] = json!("two");
            baseline = Baseline::project(baseline, &params, &mut next);
            assert_eq!(next["unchanged"], true);
            assert!(next.to_string().len() * 100 < bytes);
            std::hint::black_box(next);
        }
        eprintln!(
            "500-element snapshot comparison including clone, mean {:?}",
            start.elapsed() / 20
        );
    }
}
