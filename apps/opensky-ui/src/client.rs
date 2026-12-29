//! Authenticated local IPC client and zeroizing stdin bootstrap reader.

use std::fmt;
use std::io::BufRead;

use agistack_desktop_surface_protocol::{
    read_frame_optional, write_frame, BootstrapConfig, HostToUiMessage, ProtocolError,
    SurfaceIpcStream, UiSurfaceCapabilities, UiToHostMessage, PROTOCOL_VERSION,
};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use zeroize::Zeroize;

const MAX_BOOTSTRAP_LINE_BYTES: usize = 64 * 1024;
const OUTBOUND_CHANNEL_CAP: usize = 128;
const INBOUND_CHANNEL_CAP: usize = 256;

/// Errors returned during bootstrap parsing or authenticated IPC connection.
#[derive(Debug)]
pub enum ClientError {
    BootstrapIo(std::io::Error),
    BootstrapTooLarge(usize),
    BootstrapInvalidUtf8,
    Protocol(ProtocolError),
    UnexpectedFirstFrame(String),
    Disconnected,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BootstrapIo(err) => write!(f, "failed reading bootstrap stdin: {err}"),
            Self::BootstrapTooLarge(len) => {
                write!(f, "bootstrap stdin line ({len} bytes) exceeds safety limit")
            }
            Self::BootstrapInvalidUtf8 => f.write_str("bootstrap stdin line is not valid UTF-8"),
            Self::Protocol(err) => write!(f, "local IPC protocol error: {err}"),
            Self::UnexpectedFirstFrame(desc) => {
                write!(f, "expected Welcome as first IPC frame, got {desc}")
            }
            Self::Disconnected => f.write_str("local IPC channel disconnected"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<ProtocolError> for ClientError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

/// Reads one bounded UTF-8 JSON [`BootstrapConfig`] line from `reader`,
/// unconditionally zeroizing both raw byte and string buffers before returning.
pub fn read_bootstrap_from_reader<R: BufRead>(
    reader: &mut R,
) -> Result<BootstrapConfig, ClientError> {
    let mut raw_bytes = Vec::with_capacity(512);
    loop {
        let available = reader.fill_buf().map_err(|err| {
            raw_bytes.zeroize();
            ClientError::BootstrapIo(err)
        })?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if raw_bytes.len().saturating_add(take) > MAX_BOOTSTRAP_LINE_BYTES {
                let total = raw_bytes.len().saturating_add(take);
                raw_bytes.zeroize();
                return Err(ClientError::BootstrapTooLarge(total));
            }
            raw_bytes.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        if raw_bytes.len().saturating_add(available.len()) > MAX_BOOTSTRAP_LINE_BYTES {
            let total = raw_bytes.len().saturating_add(available.len());
            raw_bytes.zeroize();
            return Err(ClientError::BootstrapTooLarge(total));
        }
        raw_bytes.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }

    match String::from_utf8(raw_bytes) {
        Ok(mut text) => BootstrapConfig::from_json_line_zeroizing(&mut text).map_err(Into::into),
        Err(err) => {
            let mut invalid = err.into_bytes();
            invalid.zeroize();
            Err(ClientError::BootstrapInvalidUtf8)
        }
    }
}

/// Authenticated async IPC client communicating with `NativeSurfaceSupervisor`.
pub struct SurfaceIpcClient {
    outbound_tx: mpsc::Sender<UiToHostMessage>,
    inbound_rx: mpsc::Receiver<HostToUiMessage>,
    reader_abort: AbortHandle,
    writer_abort: AbortHandle,
}

impl Drop for SurfaceIpcClient {
    fn drop(&mut self) {
        self.reader_abort.abort();
        self.writer_abort.abort();
    }
}

impl SurfaceIpcClient {
    /// Connects to `bootstrap.endpoint`, verifies peer identity, sends `Hello`
    /// with the one-shot CSPRNG nonce, awaits `Welcome`, and spawns background
    /// reader/writer loops on the current Tokio runtime.
    pub async fn connect_and_hello(
        bootstrap: &BootstrapConfig,
        platform: &str,
        capabilities: UiSurfaceCapabilities,
    ) -> Result<(Self, HostToUiMessage), ClientError> {
        let mut stream = SurfaceIpcStream::connect(&bootstrap.endpoint).await?;
        let mut hello = UiToHostMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            nonce: bootstrap.nonce.clone(),
            pid: std::process::id(),
            platform: platform.to_owned(),
            capabilities,
        };
        let write_res = write_frame(&mut stream, &hello).await;
        if let UiToHostMessage::Hello { ref mut nonce, .. } = hello {
            nonce.zeroize();
        }
        write_res?;

        let welcome = match read_frame_optional::<_, HostToUiMessage>(&mut stream).await? {
            Some(msg @ HostToUiMessage::Welcome { .. }) => msg,
            Some(other) => {
                return Err(ClientError::UnexpectedFirstFrame(format!("{other:?}")));
            }
            None => return Err(ClientError::Disconnected),
        };

        let (mut reader, mut writer) = tokio::io::split(stream);
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<UiToHostMessage>(OUTBOUND_CHANNEL_CAP);
        let (inbound_tx, inbound_rx) = mpsc::channel::<HostToUiMessage>(INBOUND_CHANNEL_CAP);

        let writer_abort = tokio::spawn(async move {
            while let Some(msg) = outbound_rx.recv().await {
                if write_frame(&mut writer, &msg).await.is_err() {
                    break;
                }
            }
        })
        .abort_handle();

        let reader_abort = tokio::spawn(async move {
            while let Ok(Some(msg)) = read_frame_optional::<_, HostToUiMessage>(&mut reader).await {
                if inbound_tx.send(msg).await.is_err() {
                    break;
                }
            }
        })
        .abort_handle();

        Ok((
            Self {
                outbound_tx,
                inbound_rx,
                reader_abort,
                writer_abort,
            },
            welcome,
        ))
    }

    pub async fn send(&self, msg: UiToHostMessage) -> Result<(), ClientError> {
        self.outbound_tx
            .send(msg)
            .await
            .map_err(|_| ClientError::Disconnected)
    }

    pub async fn recv(&mut self) -> Option<HostToUiMessage> {
        self.inbound_rx.recv().await
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn bootstrap_reader_parses_valid_config_and_rejects_oversized_or_bad_version() {
        let valid_json = format!(
            "{{\"protocol_version\":{PROTOCOL_VERSION},\"endpoint\":\"/tmp/s.sock\",\"nonce\":\"{}\",\"plugin_id\":\"agistack.opensky\",\"locale\":\"ko\",\"initial_enabled\":true}}\n",
            "c".repeat(64)
        );
        let mut cursor = Cursor::new(valid_json.as_bytes());
        let parsed = read_bootstrap_from_reader(&mut cursor).expect("parse bootstrap");
        assert_eq!(parsed.plugin_id, "agistack.opensky");
        assert_eq!(parsed.locale, "ko");
        assert!(parsed.initial_enabled);

        let bad_version = format!(
            "{{\"protocol_version\":99,\"endpoint\":\"/tmp/s.sock\",\"nonce\":\"{}\",\"plugin_id\":\"agistack.opensky\",\"locale\":\"en\",\"initial_enabled\":true}}\n",
            "c".repeat(64)
        );
        let mut bad_cursor = Cursor::new(bad_version.as_bytes());
        assert!(read_bootstrap_from_reader(&mut bad_cursor).is_err());

        let huge = "x".repeat(MAX_BOOTSTRAP_LINE_BYTES + 16);
        let mut huge_cursor = Cursor::new(huge.as_bytes());
        assert!(matches!(
            read_bootstrap_from_reader(&mut huge_cursor),
            Err(ClientError::BootstrapTooLarge(_))
        ));
    }
}
