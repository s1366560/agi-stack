//! Length-prefixed (`u32be`) JSON framing and bounded coalescing outbound queue.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::{timeout_at, Instant};

use crate::messages::{HostToUiMessage, TranscriptSpeaker};
use crate::{ProtocolError, MAX_UI_FRAME_BYTES, VOICE_LEVEL_MIN_INTERVAL_MS};

struct BoundedFrameBuffer {
    bytes: Vec<u8>,
    max_payload: usize,
    attempted_payload: usize,
    overflowed: bool,
}

impl BoundedFrameBuffer {
    fn new(max_payload: usize) -> Self {
        Self {
            bytes: vec![0_u8; 4],
            max_payload,
            attempted_payload: 0,
            overflowed: false,
        }
    }
}

impl io::Write for BoundedFrameBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next_len = self.attempted_payload.saturating_add(buf.len());
        if next_len > self.max_payload {
            self.attempted_payload = next_len;
            self.overflowed = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "frame payload exceeds MAX_UI_FRAME_BYTES",
            ));
        }
        self.attempted_payload = next_len;
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serializes `message` as UTF-8 JSON with a `u32be` length prefix and writes
/// it to `writer`, enforcing [`MAX_UI_FRAME_BYTES`] before touching the stream.
pub async fn write_frame<W, T>(writer: &mut W, message: &T) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut buffer = BoundedFrameBuffer::new(MAX_UI_FRAME_BYTES);
    if let Err(err) = serde_json::to_writer(&mut buffer, message) {
        if buffer.overflowed {
            return Err(ProtocolError::FrameTooLarge {
                len: buffer.attempted_payload,
                max: MAX_UI_FRAME_BYTES,
            });
        }
        return Err(ProtocolError::Serialization(err));
    }

    let payload_len = buffer.bytes.len().saturating_sub(4);
    if payload_len == 0 {
        return Err(ProtocolError::InvalidFrame(
            "serialized frame payload is empty".into(),
        ));
    }
    if payload_len > MAX_UI_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            len: payload_len,
            max: MAX_UI_FRAME_BYTES,
        });
    }
    let header_len = u32::try_from(payload_len).map_err(|_| ProtocolError::FrameTooLarge {
        len: payload_len,
        max: MAX_UI_FRAME_BYTES,
    })?;
    buffer.bytes[..4].copy_from_slice(&header_len.to_be_bytes());
    writer.write_all(&buffer.bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single `u32be` length-prefixed JSON frame, returning `Ok(None)` on
/// a clean EOF between frames.
pub async fn read_frame_optional<R, T>(reader: &mut R) -> Result<Option<T>, ProtocolError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut header = [0_u8; 4];
    let first = reader.read(&mut header).await?;
    if first == 0 {
        return Ok(None);
    }
    if first < 4 {
        reader
            .read_exact(&mut header[first..])
            .await
            .map_err(map_eof_error)?;
    }

    let payload_len = u32::from_be_bytes(header) as usize;
    if payload_len == 0 {
        return Err(ProtocolError::InvalidFrame("empty frame payload".into()));
    }
    if payload_len > MAX_UI_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            len: payload_len,
            max: MAX_UI_FRAME_BYTES,
        });
    }

    let mut payload = vec![0_u8; payload_len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(map_eof_error)?;
    let decoded = serde_json::from_slice(&payload)?;
    Ok(Some(decoded))
}

/// Reads a single `u32be` length-prefixed JSON frame, failing with
/// [`ProtocolError::UnexpectedEof`] when the peer closes the stream.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, ProtocolError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    read_frame_optional(reader)
        .await?
        .ok_or(ProtocolError::UnexpectedEof)
}

fn map_eof_error(err: io::Error) -> ProtocolError {
    if err.kind() == io::ErrorKind::UnexpectedEof {
        ProtocolError::UnexpectedEof
    } else {
        ProtocolError::Io(err)
    }
}

#[derive(Debug)]
struct QueueInner {
    capacity: usize,
    voice_level_min_interval: Duration,
    control: VecDeque<HostToUiMessage>,
    normal: VecDeque<HostToUiMessage>,
    pending_partial: Option<HostToUiMessage>,
    pending_voice_level: Option<HostToUiMessage>,
    last_voice_level_sent: Option<Instant>,
    closed: bool,
}

impl QueueInner {
    fn len(&self) -> usize {
        self.control.len()
            + self.normal.len()
            + usize::from(self.pending_partial.is_some())
            + usize::from(self.pending_voice_level.is_some())
    }

    fn evict_one_non_control(&mut self) -> bool {
        if self.pending_voice_level.take().is_some() {
            return true;
        }
        if self.pending_partial.take().is_some() {
            return true;
        }
        self.normal.pop_front().is_some()
    }

    fn push(&mut self, msg: HostToUiMessage) {
        if self.closed {
            return;
        }

        match msg {
            m if m.is_control_priority() => {
                match &m {
                    HostToUiMessage::HudClearForRecordingRequest { .. } => {
                        self.pending_partial = None;
                        self.normal.retain(|queued| {
                            !matches!(queued, HostToUiMessage::VoiceTranscriptUpdate { .. })
                        });
                    }
                    HostToUiMessage::LifecycleSnapshot(snapshot) if !snapshot.enabled => {
                        self.pending_partial = None;
                        self.pending_voice_level = None;
                    }
                    _ => {}
                }
                while self.len() >= self.capacity && self.evict_one_non_control() {}
                self.control.push_back(m);
            }
            m @ HostToUiMessage::VoiceLevelUpdate { .. } => {
                if self.pending_voice_level.is_some() || self.len() < self.capacity {
                    self.pending_voice_level = Some(m);
                }
            }
            m @ HostToUiMessage::VoiceTranscriptUpdate {
                is_final: false,
                clear: false,
                ..
            } => {
                if self.pending_partial.is_some()
                    || self.len() < self.capacity
                    || self.pending_voice_level.take().is_some()
                {
                    self.pending_partial = Some(m);
                }
            }
            m => {
                if let HostToUiMessage::VoiceTranscriptUpdate {
                    speaker,
                    is_final,
                    clear,
                    ..
                } = &m
                {
                    self.drop_superseded_partial(*speaker, *is_final, *clear);
                }
                while self.len() >= self.capacity {
                    if self.pending_voice_level.take().is_some() {
                        continue;
                    }
                    if self.pending_partial.take().is_some() {
                        continue;
                    }
                    if self.normal.pop_front().is_some() {
                        continue;
                    }
                    // Queue is filled exclusively with control frames; never drop control frames.
                    return;
                }
                self.normal.push_back(m);
            }
        }
    }

    fn drop_superseded_partial(
        &mut self,
        incoming_speaker: TranscriptSpeaker,
        is_final: bool,
        clear: bool,
    ) {
        if clear {
            self.pending_partial = None;
            return;
        }
        if is_final {
            let matches_speaker = matches!(
                self.pending_partial,
                Some(HostToUiMessage::VoiceTranscriptUpdate { speaker, .. })
                    if speaker == incoming_speaker
            );
            if matches_speaker {
                self.pending_partial = None;
            }
        }
    }

    fn try_pop(&mut self, now: Instant) -> PopOutcome {
        if let Some(msg) = self.control.pop_front() {
            return PopOutcome::Ready(msg);
        }
        if let Some(msg) = self.normal.pop_front() {
            return PopOutcome::Ready(msg);
        }
        if let Some(msg) = self.pending_partial.take() {
            return PopOutcome::Ready(msg);
        }
        if self.pending_voice_level.is_some() {
            if !self.closed {
                if let Some(last) = self.last_voice_level_sent {
                    let deadline = last + self.voice_level_min_interval;
                    if now < deadline {
                        return PopOutcome::WaitUntil(deadline);
                    }
                }
            }
            if let Some(msg) = self.pending_voice_level.take() {
                self.last_voice_level_sent = Some(now);
                return PopOutcome::Ready(msg);
            }
        }
        if self.closed {
            PopOutcome::Closed
        } else {
            PopOutcome::Empty
        }
    }
}

enum PopOutcome {
    Ready(HostToUiMessage),
    WaitUntil(Instant),
    Empty,
    Closed,
}

#[derive(Debug)]
struct QueueState {
    inner: Mutex<QueueInner>,
    notify: Notify,
}

/// Cloneable producer handle feeding a [`CoalescingOutboundQueue`].
#[derive(Debug, Clone)]
pub struct CoalescingOutboundSender {
    state: Arc<QueueState>,
}

impl CoalescingOutboundSender {
    /// Pushes a host-to-UI frame using priority and coalescing rules.
    pub fn push(&self, msg: HostToUiMessage) {
        {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.push(msg);
        }
        self.state.notify.notify_one();
    }

    /// Marks the queue closed so `recv` returns `None` after draining queued frames.
    pub fn close(&self) {
        {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.closed = true;
        }
        self.state.notify.notify_one();
        self.state.notify.notify_waiters();
    }

    /// Returns the total number of currently queued frames across all buckets.
    pub fn len(&self) -> usize {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Returns `true` if no frames are currently queued.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Bounded outbound Host-to-UI queue that prioritizes control, consent, and
/// shutdown frames while coalescing `VoiceLevelUpdate` and non-final
/// `VoiceTranscriptUpdate` frames.
#[derive(Debug)]
pub struct CoalescingOutboundQueue {
    state: Arc<QueueState>,
}

impl CoalescingOutboundQueue {
    /// Creates a bounded queue with the default [`VOICE_LEVEL_MIN_INTERVAL_MS`]
    /// voice level throttle interval.
    pub fn new(capacity: usize) -> Self {
        Self::with_voice_level_interval(
            capacity,
            Duration::from_millis(VOICE_LEVEL_MIN_INTERVAL_MS),
        )
    }

    /// Creates a bounded queue with a custom `VoiceLevelUpdate` throttle interval.
    pub fn with_voice_level_interval(capacity: usize, voice_level_min_interval: Duration) -> Self {
        let state = Arc::new(QueueState {
            inner: Mutex::new(QueueInner {
                capacity: capacity.max(1),
                voice_level_min_interval,
                control: VecDeque::new(),
                normal: VecDeque::new(),
                pending_partial: None,
                pending_voice_level: None,
                last_voice_level_sent: None,
                closed: false,
            }),
            notify: Notify::new(),
        });
        Self { state }
    }

    /// Returns a cloneable sender handle sharing this queue.
    pub fn sender(&self) -> CoalescingOutboundSender {
        CoalescingOutboundSender {
            state: Arc::clone(&self.state),
        }
    }

    /// Pushes a host-to-UI frame using priority and coalescing rules.
    pub fn push(&self, msg: HostToUiMessage) {
        {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.push(msg);
        }
        self.state.notify.notify_one();
    }

    /// Closes the queue so [`Self::recv`] drains remaining frames and then yields `None`.
    pub fn close(&self) {
        {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.closed = true;
        }
        self.state.notify.notify_one();
        self.state.notify.notify_waiters();
    }

    /// Returns the total number of currently queued frames across all buckets.
    pub fn len(&self) -> usize {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Returns `true` if no frames are currently queued.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Attempts to dequeue the next ready frame without awaiting.
    pub fn try_recv(&mut self) -> Option<HostToUiMessage> {
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match inner.try_pop(Instant::now()) {
            PopOutcome::Ready(msg) => Some(msg),
            PopOutcome::WaitUntil(_) | PopOutcome::Empty | PopOutcome::Closed => None,
        }
    }

    /// Awaits the next highest-priority frame, returning `None` after the queue
    /// is closed and completely drained.
    pub async fn recv(&mut self) -> Option<HostToUiMessage> {
        loop {
            let notified = self.state.notify.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();

            let outcome = {
                let mut inner = self
                    .state
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inner.try_pop(Instant::now())
            };

            match outcome {
                PopOutcome::Ready(msg) => return Some(msg),
                PopOutcome::Closed => return None,
                PopOutcome::Empty => notified.await,
                PopOutcome::WaitUntil(deadline) => {
                    let _ = timeout_at(deadline, notified).await;
                }
            }
        }
    }
}
