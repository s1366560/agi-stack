//! Leave large route replies out of the JSON guest ABI. The completion closure
//! owns the only strong reference to the response slot. Dropping the invocation
//! (timeout, cancellation or guest error) drops its bytes immediately. Neither
//! trace IDs nor guest-supplied values can retrieve another request's bytes.
use super::{denied, Arc, Mutex, ResourceOrigin, RuntimeResult, ScopedHostApi, Value, Weak};
use crate::{journal::JournalCaller, PluginHttpRequest, PluginHttpResponse};
use agistack_plugin_abi::PluginHttpResponse as Reply;

// Byte arrays become a JSON number per byte on both sides of the ABI.
// The default guest can exhaust fuel on a session history long before hitting
// the frame limit. Return an invocation-bound receipt for larger responses.
const MAX_INLINE_BYTES: usize = 16 * 1024;

fn marker() -> Reply {
    Reply {
        status: 200,
        headers: [("x-agistack-resource-body".into(), "v1".into())].into(),
        body: Vec::new(),
    }
}

#[derive(Default)]
pub(crate) struct Responses(Mutex<Vec<Pending>>);

struct Pending {
    request: Weak<PluginHttpRequest>,
    reply: Weak<std::sync::OnceLock<Reply>>,
}

impl Responses {
    pub(super) fn begin(
        &self,
        origin: ResourceOrigin,
    ) -> impl FnOnce(Reply) -> PluginHttpResponse + Send + 'static {
        let pending = if let ResourceOrigin::Route(request) = origin {
            let slot = Arc::new(std::sync::OnceLock::new());
            if let Ok(mut active) = self.0.lock() {
                active.retain(|pending| pending.reply.strong_count() != 0);
                active.push(Pending {
                    request: Arc::downgrade(&request),
                    reply: Arc::downgrade(&slot),
                });
            }
            Some(slot)
        } else {
            None
        };
        move |reply| {
            let Some(pending) = pending else {
                return reply.into();
            };
            let original = Arc::into_inner(pending).and_then(std::sync::OnceLock::into_inner);
            match (original, reply == marker()) {
                (Some(original), true) => original.into(),
                (None, false) => reply.into(),
                _ => PluginHttpResponse::error(503, "invalid resource response"),
            }
        }
    }

    pub(super) fn encode(
        &self,
        proof: &Weak<PluginHttpRequest>,
        reply: Reply,
    ) -> RuntimeResult<Value> {
        let inline = if reply.body.len() > MAX_INLINE_BYTES {
            let slot = self
                .0
                .lock()
                .map_err(|_| denied())?
                .iter()
                .find(|slot| slot.request.ptr_eq(proof))
                .and_then(|slot| slot.reply.upgrade())
                .ok_or_else(denied)?;
            slot.set(reply).map_err(|_| denied())?;
            marker()
        } else {
            reply
        };
        serde_json::to_value(inline).map_err(|_| denied())
    }
}

impl ScopedHostApi {
    /// Bind completion to the same proof passed to the in-process guest.
    pub fn resource_response(
        &self,
        caller: &JournalCaller,
    ) -> impl FnOnce(Reply) -> PluginHttpResponse + Send + 'static {
        self.resources.replies.begin(caller.resource_origin())
    }
}
