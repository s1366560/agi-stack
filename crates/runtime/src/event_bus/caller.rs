//! Wasm32-clean, work-stealing-safe Host-attested EventBus caller stack.
//!
//! Pushes `(handler_plugin, source_plugin, topic)` onto a thread-local stack
//! only for the synchronous duration of each `Future::poll`, popping via an
//! RAII guard on return or unwind. Allows privileged Host ports (such as
//! `host.plugin_assets`) to attest the immediate outer sender that invoked a
//! broker plugin without trusting guest-supplied `owner_plugin` fields.
use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

#[derive(Clone)]
struct CallerFrame {
    handler_plugin: String,
    source_plugin: String,
    topic: String,
}

thread_local! {
    static ACTIVE_CALLER_STACK: RefCell<Vec<CallerFrame>> = const { RefCell::new(Vec::new()) };
}

struct StackPopGuard;

impl Drop for StackPopGuard {
    fn drop(&mut self) {
        ACTIVE_CALLER_STACK.with(|stack| {
            let _ = stack.borrow_mut().pop();
        });
    }
}

pub(super) struct WithCallerFrame<F> {
    frame: CallerFrame,
    future: F,
}

impl<F> WithCallerFrame<F> {
    pub(super) fn new(
        handler_plugin: String,
        source_plugin: String,
        topic: String,
        future: F,
    ) -> Self {
        Self {
            frame: CallerFrame {
                handler_plugin,
                source_plugin,
                topic,
            },
            future,
        }
    }
}

impl<F: Future> Future for WithCallerFrame<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        ACTIVE_CALLER_STACK.with(|stack| stack.borrow_mut().push(this.frame.clone()));
        let _guard = StackPopGuard;
        let fut = unsafe { Pin::new_unchecked(&mut this.future) };
        fut.poll(cx)
    }
}

/// Inspect the Host-attested immediate outer `(source_plugin, topic)` that
/// invoked `handler_plugin` right before `handler_plugin` called into `"host"`.
pub(super) fn active_caller_for(handler_plugin: &str) -> Option<(String, String)> {
    ACTIVE_CALLER_STACK.with(|stack| {
        let frames = stack.borrow();
        let top = frames.last()?;
        if top.handler_plugin != "host" || top.source_plugin != handler_plugin {
            return None;
        }
        let prev = frames
            .len()
            .checked_sub(2)
            .and_then(|idx| frames.get(idx))?;
        if prev.handler_plugin == handler_plugin {
            Some((prev.source_plugin.clone(), prev.topic.clone()))
        } else {
            None
        }
    })
}
