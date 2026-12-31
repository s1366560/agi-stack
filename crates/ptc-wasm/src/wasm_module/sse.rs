//! Each SSE poll enters the same release with the same host-bound request.
//! The transport owns timing and disconnection. Guests own cursors and frames.
use super::{abi, Mount};
use agistack_runtime::{PluginHttpRequest, PluginHttpResponse};
use std::{sync::Arc, time::Duration};

struct Poll {
    mount: Arc<Mount>,
    request: PluginHttpRequest,
    permission: Option<String>,
}

fn continuation(response: &abi::PluginHttpResponse) -> Option<(&str, Duration)> {
    let cursor = response.headers.get("x-agistack-stream-cursor")?;
    if cursor.len() > 256 || cursor.chars().any(char::is_control) {
        return None;
    }
    let ms = response
        .headers
        .get("x-agistack-stream-delay-ms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1000)
        .clamp(250, 15000);
    Some((cursor, Duration::from_millis(ms)))
}

impl Poll {
    fn allowed(&self) -> bool {
        self.permission.as_ref().is_none_or(|p| {
            self.mount
                .host
                .check_principal_permission(&self.request.principal, p)
                .is_ok()
        })
    }

    async fn frame(&self) -> Option<abi::PluginHttpResponse> {
        if !self.allowed() {
            return None;
        }
        let caller = self.mount.host.guest_caller_from_request(&self.request);
        let result = self
            .mount
            .invoke(
                self.request.principal.clone(),
                caller,
                2,
                &abi::PluginHttpRequest::from(&self.request),
            )
            .await
            .ok()?;
        self.allowed().then_some(result)
    }
}

pub(super) async fn open(
    mount: Arc<Mount>,
    request: PluginHttpRequest,
    permission: Option<String>,
) -> PluginHttpResponse {
    let state = Poll {
        mount,
        request,
        permission,
    };
    let Some(first) = state.frame().await else {
        return PluginHttpResponse::error(503, "stream unavailable");
    };
    if first.status != 200 {
        return first.into();
    }
    PluginHttpResponse::sse(Box::pin(futures::stream::unfold(
        (state, Some(first), Duration::ZERO),
        |(mut poll, first, delay)| async move {
            let response = match first {
                Some(first) => first,
                None => {
                    tokio::time::sleep(delay).await;
                    poll.frame().await?
                }
            };
            if response.status != 200 {
                return None;
            }
            let (cursor, delay) = continuation(&response)?;
            poll.request.query.insert("after".into(), cursor.into());
            Some((Ok(response.body), (poll, None, delay)))
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_bounded_guest_cursors_and_poll_intervals_are_accepted() {
        let mut frame = abi::PluginHttpResponse::not_found();
        assert!(continuation(&frame).is_none());
        frame
            .headers
            .insert("x-agistack-stream-cursor".into(), "10".into());
        frame
            .headers
            .insert("x-agistack-stream-delay-ms".into(), "0".into());
        assert_eq!(
            continuation(&frame),
            Some(("10", Duration::from_millis(250)))
        );
        frame
            .headers
            .insert("x-agistack-stream-cursor".into(), "bad\ndata".into());
        assert!(continuation(&frame).is_none());
    }
}
