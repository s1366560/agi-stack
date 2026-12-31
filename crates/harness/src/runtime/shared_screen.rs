//! Origin metadata is assigned at ingestion by the native capture path. A model
//! attempt may use frames from the current sharing period only. History and
//! attachments on disk are not rewritten when the user stops sharing.
use crate::attachments::AttachmentStorePort;
use agistack_core::agent::session::{ContentBlock, DerivedModelMessage};
use agistack_runtime::{EventEnvelope, HostEventBus, PrincipalContext};
use std::time::Duration;

const PREFIX: &str = "opensky-capture-";

pub fn capture_filename(epoch: &str, mime: &str) -> String {
    let extension = if mime == "image/jpeg" { "jpg" } else { "png" };
    let epoch = uuid::Uuid::parse_str(epoch)
        .map(|id| id.to_string())
        .unwrap_or_default();
    format!("{PREFIX}{epoch}.{extension}")
}

/// Reserve the capture namespace for native screenshots. Manual uploads can
/// have the same name and bytes, but receive their own attachment identity.
pub fn user_upload_filename(filename: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    // Check the basename after the local and cloud stores' path handling.
    let base = std::path::Path::new(filename)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(filename)
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(filename)
        .trim();
    let cleaned: Cow<'_, str> = if base.contains(char::is_control) {
        Cow::Owned(base.chars().filter(|ch| !ch.is_control()).collect())
    } else {
        Cow::Borrowed(base)
    };
    if captured_epoch(&cleaned).is_some() {
        Cow::Owned(format!("upload-{cleaned}"))
    } else {
        Cow::Borrowed(filename)
    }
}

fn captured_epoch(filename: &str) -> Option<&str> {
    // Old captures have no generation that can still be confirmed.
    if matches!(
        filename,
        "opensky-screen.png" | "opensky-screenshot.png" | "opensky-screenshot.jpg"
    ) {
        return Some("");
    }
    let suffix = filename.strip_prefix(PREFIX)?;
    let (epoch, ext) = suffix.rsplit_once('.')?;
    (matches!(ext, "png" | "jpg") && (epoch.is_empty() || uuid::Uuid::parse_str(epoch).is_ok()))
        .then_some(epoch)
}

async fn current_epoch(bus: &HostEventBus, principal: &PrincipalContext) -> Option<String> {
    let request = EventEnvelope::new(
        "opensky.sharing.check",
        agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID,
        principal,
        serde_json::json!({}),
    );
    let reply = tokio::time::timeout(
        Duration::from_secs(1),
        bus.request_to("agistack.opensky", request),
    )
    .await
    .ok()?
    .ok()?;
    if reply["enabled"] != true {
        return None;
    }
    Some(
        uuid::Uuid::parse_str(reply["epoch"].as_str()?)
            .ok()?
            .to_string(),
    )
}

pub(super) struct ScreenPermit {
    epoch: String,
    ids: std::collections::BTreeSet<String>,
    bus: HostEventBus,
    principal: PrincipalContext,
}

impl ScreenPermit {
    pub(super) fn check(
        &self,
    ) -> impl Fn() -> futures::future::BoxFuture<'static, bool> + Send + Sync + 'static {
        let (epoch, bus, principal) =
            (self.epoch.clone(), self.bus.clone(), self.principal.clone());
        move || {
            let (epoch, bus, principal) = (epoch.clone(), bus.clone(), principal.clone());
            Box::pin(async move { current_epoch(&bus, &principal).await.as_ref() == Some(&epoch) })
        }
    }

    pub(super) fn remove(&self, messages: &mut [DerivedModelMessage]) {
        for block in messages.iter_mut().flat_map(|m| &mut m.content) {
            if matches!(block, ContentBlock::ImageRef { media_id,.. } if self.ids.contains(media_id))
            {
                *block = omitted();
            }
        }
    }
}

pub(super) async fn filter(
    messages: &mut [DerivedModelMessage],
    store: Option<&dyn AttachmentStorePort>,
    session: &str,
    bus: &HostEventBus,
    principal: &PrincipalContext,
) -> Option<ScreenPermit> {
    let store = store?;
    let mut frames = Vec::new();
    for block in messages.iter_mut().flat_map(|m| &mut m.content) {
        let ContentBlock::ImageRef { media_id, .. } = block else {
            continue;
        };
        match store.get_meta(media_id) {
            Ok(Some(meta)) if meta.session_id == session => {
                if let Some(epoch) = captured_epoch(&meta.filename) {
                    frames.push((block, epoch.to_owned()));
                }
            }
            // Never forward an unclassified ID to a resolver after a failed lookup.
            _ => *block = omitted(),
        }
    }
    if frames.is_empty() {
        return None;
    }
    let current = current_epoch(bus, principal).await;
    let mut ids = std::collections::BTreeSet::new();
    for (block, epoch) in frames {
        if !permitted(&epoch, current.as_deref()) {
            *block = omitted();
        } else if let ContentBlock::ImageRef { media_id, .. } = block {
            ids.insert(media_id.clone());
        }
    }
    if ids.is_empty() {
        return None;
    }
    Some(ScreenPermit {
        epoch: current?,
        ids,
        bus: bus.clone(),
        principal: principal.clone(),
    })
}

fn permitted(epoch: &str, active: Option<&str>) -> bool {
    !epoch.is_empty() && active == Some(epoch)
}

fn omitted() -> ContentBlock {
    ContentBlock::Text {
        text: "[Screen image omitted]".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_uploads_cannot_claim_reserved_capture_names() {
        let name = capture_filename(&uuid::Uuid::new_v4().to_string(), "image/jpeg");
        for filename in [
            name.as_str(),
            "dir/opensky-screen.png",
            r"C:\images\opensky-screenshot.jpg",
            " opensky-screenshot.png ",
            "opensky-\tscreen.png",
            "opensky-capture-.png",
        ] {
            let upload = user_upload_filename(filename);
            assert!(upload.starts_with("upload-"), "{filename:?}");
            assert_eq!(captured_epoch(&upload), None);
        }
        for filename in ["screenshot.png", "opensky-capture-holiday.jpg", "photo.png"] {
            assert_eq!(user_upload_filename(filename), filename);
        }
    }

    #[test]
    fn stopped_or_restarted_sharing_never_replays_screen_frames() {
        let id = uuid::Uuid::new_v4().to_string();
        let name = capture_filename(&id, "image/jpeg");
        let epoch = captured_epoch(&name).unwrap();
        assert!(permitted(epoch, Some(&id)));
        assert!(!permitted(epoch, None));
        assert!(!permitted(epoch, Some(&uuid::Uuid::new_v4().to_string())));
        for legacy in [
            "opensky-screen.png",
            "opensky-screenshot.jpg",
            "opensky-screenshot.png",
        ] {
            assert!(!permitted(captured_epoch(legacy).unwrap(), Some(&id)));
        }
        assert_eq!(captured_epoch("my-upload.png"), None);
        assert_eq!(captured_epoch("opensky-capture-holiday.jpg"), None);
    }
}
