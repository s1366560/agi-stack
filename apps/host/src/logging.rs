//! Operational `tracing` stderr subscriber that redacts structured fields before
//! formatting, disables ANSI escape styling for clean redaction and readability,
//! and bounds every emitted line to a fixed byte ceiling.
//!
//! Performs strictly local formatting on `stderr` with zero additional user data
//! collection, remote transmission, or extra filesystem permissions.

use std::fmt::{self, Write as _};
use std::io::{self, Write};

use agistack_harness::profile::TelemetryProfileSection;
use agistack_plugins::log_redact::{
    is_sensitive_field_name, redact_log_text, sanitize_and_bound_line, DEFAULT_MAX_LOG_LINE_BYTES,
    REDACTED,
};
use tracing::field::{Field, Visit};
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FormatFields, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::cli::HostProfile;

mod json;
pub(crate) use json::RedactingJsonFormatter;

/// Operational stderr log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogFormat {
    Pretty,
    Json,
}

/// Resolve operational log format from optional `AGISTACK_LOG_FORMAT` (`json|pretty`),
/// defaulting to [`LogFormat::Json`] in [`HostProfile::Cloud`] and [`LogFormat::Pretty`]
/// in Desktop / Headless / ACP profiles.
pub(crate) fn resolve_log_format(profile: HostProfile, env_override: Option<&str>) -> LogFormat {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.eq_ignore_ascii_case("json") {
            return LogFormat::Json;
        }
        if raw.eq_ignore_ascii_case("pretty") {
            return LogFormat::Pretty;
        }
    }
    match profile {
        HostProfile::Cloud => LogFormat::Json,
        HostProfile::Desktop | HostProfile::Headless | HostProfile::Acp => LogFormat::Pretty,
    }
}

/// Structured `tracing` field formatter that redacts sensitive fields before
/// any styling or serialization occurs while preserving normal scalar telemetry.
#[derive(Clone, Copy, Default)]
pub(crate) struct RedactingFields;

struct RedactingFieldVisitor<'a, 'writer> {
    writer: &'a mut Writer<'writer>,
    has_fields: bool,
    result: fmt::Result,
}

impl<'a, 'writer> RedactingFieldVisitor<'a, 'writer> {
    fn new(writer: &'a mut Writer<'writer>) -> Self {
        Self {
            writer,
            has_fields: false,
            result: Ok(()),
        }
    }

    fn write_separator(&mut self) -> fmt::Result {
        if self.has_fields {
            self.writer.write_char(' ')?;
        }
        self.has_fields = true;
        Ok(())
    }

    fn write_scalar(&mut self, field: &Field, value: fmt::Arguments<'_>) {
        if self.result.is_err() {
            return;
        }
        self.result = (|| {
            self.write_separator()?;
            if is_sensitive_field_name(field.name()) {
                write!(self.writer, "{}={REDACTED}", field.name())
            } else if field.name() == "message" {
                let mut rendered = String::new();
                let _ = rendered.write_fmt(value);
                self.writer.write_str(&redact_log_text(&rendered))
            } else {
                write!(self.writer, "{}={value}", field.name())
            }
        })();
    }

    fn write_redacted_text(&mut self, field: &Field, raw: &str) {
        if self.result.is_err() {
            return;
        }
        self.result = (|| {
            self.write_separator()?;
            if is_sensitive_field_name(field.name()) {
                write!(self.writer, "{}={REDACTED}", field.name())
            } else {
                let safe = redact_log_text(raw);
                if field.name() == "message" {
                    self.writer.write_str(&safe)
                } else {
                    write!(self.writer, "{}={safe}", field.name())
                }
            }
        })();
    }
}

impl Visit for RedactingFieldVisitor<'_, '_> {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.write_scalar(field, format_args!("{value}"));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.write_scalar(field, format_args!("{value}"));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.write_scalar(field, format_args!("{value}"));
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.write_scalar(field, format_args!("{value}"));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.write_scalar(field, format_args!("{value}"));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.write_scalar(field, format_args!("{value}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if is_sensitive_field_name(field.name()) {
            self.write_redacted_text(field, "");
        } else {
            self.write_redacted_text(field, value);
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        if is_sensitive_field_name(field.name()) {
            self.write_redacted_text(field, "");
        } else {
            self.write_redacted_text(field, &value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if is_sensitive_field_name(field.name()) {
            self.write_redacted_text(field, "");
        } else {
            let rendered = format!("{value:?}");
            self.write_redacted_text(field, &rendered);
        }
    }
}

impl<'writer> FormatFields<'writer> for RedactingFields {
    fn format_fields<R: RecordFields>(
        &self,
        mut writer: Writer<'writer>,
        fields: R,
    ) -> fmt::Result {
        let mut visitor = RedactingFieldVisitor::new(&mut writer);
        fields.record(&mut visitor);
        visitor.result
    }
}

/// Line-buffered writer that redacts secrets and bounds each emitted log line.
pub(crate) struct RedactingLineWriter<W: Write> {
    inner: W,
    buf: Vec<u8>,
    max_line_bytes: usize,
    discarding_overflow: bool,
}

impl<W: Write> RedactingLineWriter<W> {
    pub(crate) fn new(inner: W, max_line_bytes: usize) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            max_line_bytes: max_line_bytes.max(64),
            discarding_overflow: false,
        }
    }

    fn flush_line(&mut self, trailing_nl: bool) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let raw = String::from_utf8_lossy(&self.buf);
        let mut safe = sanitize_and_bound_line(&raw, self.max_line_bytes);
        if trailing_nl && !safe.ends_with('\n') {
            safe.push('\n');
        }
        self.buf.clear();
        self.inner.write_all(safe.as_bytes())
    }
}

impl<W: Write> Write for RedactingLineWriter<W> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        // Keep lookahead past `max_line_bytes` so secrets straddling the
        // truncation boundary are still redacted before the line is truncated.
        let overflow_limit = self.max_line_bytes.saturating_add(2_048);
        let mut idx = 0usize;
        while idx < input.len() {
            if self.discarding_overflow {
                if let Some(nl) = input[idx..].iter().position(|&b| b == b'\n') {
                    self.discarding_overflow = false;
                    idx += nl + 1;
                    continue;
                }
                return Ok(input.len());
            }
            if let Some(nl) = input[idx..].iter().position(|&b| b == b'\n') {
                let end = idx + nl;
                let space = overflow_limit.saturating_sub(self.buf.len());
                let take = (end - idx).min(space);
                self.buf.extend_from_slice(&input[idx..idx + take]);
                self.flush_line(true)?;
                idx = end + 1;
            } else {
                let space = overflow_limit.saturating_sub(self.buf.len());
                let take = (input.len() - idx).min(space);
                self.buf.extend_from_slice(&input[idx..idx + take]);
                idx += take;
                if self.buf.len() >= overflow_limit {
                    self.flush_line(true)?;
                    self.discarding_overflow = true;
                }
            }
        }
        Ok(input.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_line(false)?;
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingLineWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush_line(false);
    }
}

#[derive(Clone, Copy)]
struct RedactingStderrMakeWriter {
    max_line_bytes: usize,
}

impl Default for RedactingStderrMakeWriter {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LOG_LINE_BYTES,
        }
    }
}

impl<'a> MakeWriter<'a> for RedactingStderrMakeWriter {
    type Writer = RedactingLineWriter<io::StderrLock<'a>>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingLineWriter::new(io::stderr().lock(), self.max_line_bytes)
    }
}

fn build_env_filter() -> EnvFilter {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "agistack=info,warn".to_string());
    EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new("agistack=info,warn"))
}

/// Initialize plain-text redacted stderr logging for standalone CLI subcommands (`plugin`, `migrate`).
pub(crate) fn init_host_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(build_env_filter())
        .with_ansi(false)
        .with_target(true)
        .fmt_fields(RedactingFields)
        .with_writer(RedactingStderrMakeWriter::default())
        .try_init();
}

/// Initialize profile-aware redacted stderr logging (`Json` by default in `Cloud`, `Pretty`
/// elsewhere, overridable via `AGISTACK_LOG_FORMAT=json|pretty`) and optional `--features otel`
/// OTLP/HTTP JSON trace export with honest startup diagnostics.
pub(crate) fn init_host_logging_for_profile(
    profile: HostProfile,
    telemetry: &TelemetryProfileSection,
) -> Option<crate::otel::OtelGuard> {
    let env_fmt = std::env::var("AGISTACK_LOG_FORMAT").ok();
    let format = resolve_log_format(profile, env_fmt.as_deref());
    let otel_cfg = crate::otel::OtelConfig::from_profile_and_env(telemetry);
    let otel_status = crate::otel::evaluate_otel_startup(&otel_cfg, cfg!(feature = "otel"));

    #[cfg(feature = "otel")]
    let (otel_layer, guard): (
        Option<crate::otel::OtlpJsonLayer>,
        Option<crate::otel::OtelGuard>,
    ) = match &otel_status {
        crate::otel::OtelStartupStatus::Active {
            endpoint,
            service_name,
        } => {
            let (layer, g) = crate::otel::init_otel_layer(endpoint.clone(), service_name.clone());
            (Some(layer), Some(g))
        }
        _ => (None, None),
    };
    #[cfg(not(feature = "otel"))]
    let guard: Option<crate::otel::OtelGuard> = None;

    let filter = build_env_filter();
    let registry = tracing_subscriber::registry().with(filter);
    #[cfg(feature = "otel")]
    let registry = registry.with(otel_layer);

    match format {
        LogFormat::Json => {
            // `RedactingJsonFormatter` owns all field/value redaction, control-char
            // flattening, and JSON-safe length bounding; never re-pipe serialized JSON
            // through `RedactingLineWriter` (which corrupts escaped quotes or slices `}`).
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .event_format(RedactingJsonFormatter::default())
                .with_writer(io::stderr);
            let _ = registry.with(layer).try_init();
        }
        LogFormat::Pretty => {
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .fmt_fields(RedactingFields)
                .with_writer(RedactingStderrMakeWriter::default());
            let _ = registry.with(layer).try_init();
        }
    }

    crate::otel::emit_otel_startup_log(&otel_status);
    guard
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    struct LockedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for LockedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct SharedMakeWriter {
        buf: SharedBuf,
        max_line_bytes: usize,
    }

    impl<'a> MakeWriter<'a> for SharedMakeWriter {
        type Writer = RedactingLineWriter<LockedBuf>;

        fn make_writer(&'a self) -> Self::Writer {
            RedactingLineWriter::new(LockedBuf(Arc::clone(&self.buf.0)), self.max_line_bytes)
        }
    }

    #[derive(Clone)]
    struct DirectSharedMakeWriter(SharedBuf);

    impl<'a> MakeWriter<'a> for DirectSharedMakeWriter {
        type Writer = LockedBuf;

        fn make_writer(&'a self) -> Self::Writer {
            LockedBuf(Arc::clone(&self.0 .0))
        }
    }

    #[test]
    fn structured_fields_are_redacted_before_formatting_for_plain_and_styled_subscribers() {
        for ansi in [false, true] {
            let sink = SharedBuf::default();
            let make = SharedMakeWriter {
                buf: sink.clone(),
                max_line_bytes: 320,
            };
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(ansi)
                .with_target(true)
                .fmt_fields(RedactingFields)
                .with_writer(make)
                .finish();

            tracing::subscriber::with_default(subscriber, || {
                tracing::warn!(
                    uri = "postgres://admin:opaque_db_placeholder@db.local:5432/agi",
                    api_key = "opaque_key_placeholder",
                    password = "opaque_pw_placeholder",
                    prompt_tokens = 1200u64,
                    latency_ms = 14u64,
                    "connection check failed"
                );
                let huge = format!("overflow {} token=opaque_tail_placeholder", "a".repeat(600));
                tracing::info!(payload = %huge, "bounded operational event");
            });

            let output = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
            for placeholder in [
                "opaque_db_placeholder",
                "opaque_key_placeholder",
                "opaque_pw_placeholder",
                "opaque_tail_placeholder",
            ] {
                assert!(
                    !output.contains(placeholder),
                    "ansi={ansi}: placeholder '{placeholder}' remained in output: {output}"
                );
            }
            assert!(
                !output.contains('\x1b'),
                "ansi={ansi}: raw escape remained: {output}"
            );
            assert!(output.contains("api_key=[REDACTED]"));
            assert!(output.contains("password=[REDACTED]"));
            assert!(output.contains("prompt_tokens=1200"));
            assert!(output.contains("latency_ms=14"));
            assert!(output.contains("connection check failed"));
            assert!(output.contains("...[truncated]"));
            for line in output.lines() {
                assert!(
                    line.len() <= 320,
                    "ansi={ansi}: line exceeded bound ({} > 320): {line}",
                    line.len()
                );
            }
        }
    }

    #[test]
    fn log_format_defaults_cloud_to_json_and_respects_env_override() {
        assert_eq!(
            resolve_log_format(HostProfile::Cloud, None),
            LogFormat::Json
        );
        assert_eq!(
            resolve_log_format(HostProfile::Desktop, None),
            LogFormat::Pretty
        );
        assert_eq!(
            resolve_log_format(HostProfile::Headless, None),
            LogFormat::Pretty
        );
        assert_eq!(
            resolve_log_format(HostProfile::Acp, None),
            LogFormat::Pretty
        );
        assert_eq!(
            resolve_log_format(HostProfile::Cloud, Some("pretty")),
            LogFormat::Pretty
        );
        assert_eq!(
            resolve_log_format(HostProfile::Desktop, Some("JSON")),
            LogFormat::Json
        );
    }

    #[test]
    fn redacting_json_formatter_emits_valid_json_and_redacts_secrets_under_tight_bounds() {
        let sink = SharedBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .event_format(RedactingJsonFormatter::with_max_line_bytes(512))
            .with_writer(DirectSharedMakeWriter(sink.clone()))
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                uri = "postgres://admin:opaque_db_pw@db.local:5432/agi",
                password = "opaque_password_val",
                api_key = "opaque_api_key_val",
                "x-api-key" = "opaque_header_key_val",
                bearer_msg = "Authorization: Bearer opaque_bearer_jwt_token",
                sk_msg = "key=as_sk_opaque_live_secret_999",
                prompt_tokens = 256u64,
                latency_ms = 12u64,
                "cloud json redaction check"
            );
            let huge = format!("overflow {} token=opaque_tail_secret_777", "z".repeat(600));
            tracing::info!(payload = %huge, "bounded json event");
        });

        let output = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "expected 2 single-line JSON entries: {output}"
        );

        for secret in [
            "opaque_db_pw",
            "opaque_password_val",
            "opaque_api_key_val",
            "opaque_header_key_val",
            "opaque_bearer_jwt_token",
            "as_sk_opaque_live_secret_999",
            "opaque_tail_secret_777",
        ] {
            assert!(
                !output.contains(secret),
                "secret '{secret}' leaked into JSON log output: {output}"
            );
        }

        let first: serde_json::Value =
            serde_json::from_str(lines[0]).expect("line 0 must be valid JSON");
        assert_eq!(first["level"], "WARN");
        assert!(first["timestamp"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(first["target"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(first["message"], "cloud json redaction check");
        assert_eq!(first["fields"]["password"], REDACTED);
        assert_eq!(first["fields"]["api_key"], REDACTED);
        assert_eq!(first["fields"]["x-api-key"], REDACTED);
        assert_eq!(first["fields"]["prompt_tokens"], 256);
        assert_eq!(first["fields"]["latency_ms"], 12);
        assert!(lines[0].len() <= 512);

        let second: serde_json::Value =
            serde_json::from_str(lines[1]).expect("truncated line 1 must still be valid JSON");
        assert_eq!(second["level"], "INFO");
        assert_eq!(second["message"], "bounded json event");
        assert_eq!(second["truncated"], true);
        assert!(
            lines[1].len() <= 512,
            "bounded JSON line exceeded ceiling ({} > 512): {}",
            lines[1].len(),
            lines[1]
        );
    }

    #[test]
    fn json_logging_preserves_valid_json_for_debug_structs_and_long_targets_under_extreme_bounds() {
        #[derive(Debug)]
        struct Foo {
            token: String,
            api_key: String,
        }

        let sink = SharedBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .event_format(RedactingJsonFormatter::with_max_line_bytes(512))
            .with_writer(DirectSharedMakeWriter(sink.clone()))
            .finish();

        let creds = Foo {
            token: "opaque_debug_tok_111".to_string(),
            api_key: "opaque_debug_key_222".to_string(),
        };
        assert!(!creds.token.is_empty() && !creds.api_key.is_empty());
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                debug_obj = ?creds,
                inline = r#"password="opaque_quoted_pw_333""#,
                "debug struct and quoted secret"
            );
        });

        let output = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        let line = output.lines().next().expect("single JSON line");
        let parsed: serde_json::Value = serde_json::from_str(line)
            .expect("Debug struct with escaped quotes must be valid JSON");
        for secret in [
            "opaque_debug_tok_111",
            "opaque_debug_key_222",
            "opaque_quoted_pw_333",
        ] {
            assert!(
                !output.contains(secret),
                "secret '{secret}' leaked into Debug JSON line: {line}"
            );
        }
        assert!(parsed["fields"]["debug_obj"]
            .as_str()
            .is_some_and(|s| s.contains(REDACTED)));
        assert!(parsed["fields"]["inline"]
            .as_str()
            .is_some_and(|s| s.contains(REDACTED)));

        // Extreme tight bound (128 bytes) with a very long target must still emit valid JSON <= 128 bytes.
        let tight_sink = SharedBuf::default();
        let tight_sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .event_format(RedactingJsonFormatter::with_max_line_bytes(128))
            .with_writer(DirectSharedMakeWriter(tight_sink.clone()))
            .finish();

        tracing::subscriber::with_default(tight_sub, || {
            tracing::error!(
                target: "agistack::extremely::deeply::nested::module::hierarchy::that::exceeds::one::hundred::twenty::eight::bytes::all::by::itself::component::handler",
                detail = "token=opaque_tight_secret_444",
                "a very long error message that also exceeds the tight 128 byte line limit"
            );
        });

        let tight_out = String::from_utf8(tight_sink.0.lock().unwrap().clone()).unwrap();
        let tight_line = tight_out.lines().next().expect("tight bounded JSON line");
        assert!(
            tight_line.len() <= 128,
            "tight JSON line exceeded 128 bytes ({} > 128): {tight_line}",
            tight_line.len()
        );
        assert!(
            !tight_out.contains("opaque_tight_secret_444"),
            "secret leaked in tight line: {tight_line}"
        );
        let tight_parsed: serde_json::Value =
            serde_json::from_str(tight_line).expect("tight bounded line must parse as valid JSON");
        assert_eq!(tight_parsed["truncated"], true);
    }
}
