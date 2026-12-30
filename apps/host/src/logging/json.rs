//! Zero-dependency single-line JSON event formatter applying field-name + value
//! redaction, control-character flattening, and JSON-safe bounded line truncation.
//!
//! Because this formatter owns all redaction and length bounding before JSON
//! serialization, `LogFormat::Json` writes directly to stderr without passing
//! serialized JSON back through `RedactingLineWriter` (which would otherwise
//! corrupt JSON-escaped quotes or slice off closing braces on raw truncation).

use std::fmt;

use agistack_plugins::log_redact::{
    is_sensitive_field_name, redact_log_text, DEFAULT_MAX_LOG_LINE_BYTES, REDACTED,
};
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

fn flatten_control_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn truncate_utf8_prefix(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let suffix = "...[truncated]";
    if max_bytes <= suffix.len() {
        let mut end = max_bytes;
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        return input[..end].to_string();
    }
    let mut end = max_bytes - suffix.len();
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &input[..end])
}

#[derive(Default)]
struct RedactingJsonVisitor {
    message: Option<String>,
    fields: Map<String, Value>,
}

impl RedactingJsonVisitor {
    fn record_text(&mut self, field: &Field, raw: &str) {
        let name = field.name();
        let safe = if is_sensitive_field_name(name) {
            REDACTED.to_string()
        } else {
            flatten_control_chars(&redact_log_text(raw))
        };
        if name == "message" {
            self.message = Some(safe);
        } else {
            self.fields.insert(name.to_string(), Value::String(safe));
        }
    }

    fn record_scalar(&mut self, field: &Field, value: Value) {
        let name = field.name();
        if is_sensitive_field_name(name) {
            self.fields
                .insert(name.to_string(), Value::String(REDACTED.to_string()));
        } else if name == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields.insert(name.to_string(), value);
        }
    }
}

impl Visit for RedactingJsonVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_scalar(field, Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_scalar(field, Value::Number(value.into()));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.record_text(field, &value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.record_text(field, &value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(num) = serde_json::Number::from_f64(value) {
            self.record_scalar(field, Value::Number(num));
        } else {
            self.record_text(field, &value.to_string());
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_scalar(field, Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if is_sensitive_field_name(field.name()) {
            self.record_text(field, "");
        } else {
            self.record_text(field, value);
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        if is_sensitive_field_name(field.name()) {
            self.record_text(field, "");
        } else {
            self.record_text(field, &value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if is_sensitive_field_name(field.name()) {
            self.record_text(field, "");
        } else {
            let rendered = format!("{value:?}");
            self.record_text(field, &rendered);
        }
    }
}

/// Zero-dependency single-line JSON event formatter applying field-name + value redaction
/// and JSON-safe bounded line truncation so every emitted line stays valid JSON and never
/// exceeds `max_line_bytes`.
#[derive(Clone, Copy)]
pub(crate) struct RedactingJsonFormatter {
    max_line_bytes: usize,
}

impl Default for RedactingJsonFormatter {
    fn default() -> Self {
        Self::with_max_line_bytes(DEFAULT_MAX_LOG_LINE_BYTES)
    }
}

impl RedactingJsonFormatter {
    pub(crate) fn with_max_line_bytes(max_line_bytes: usize) -> Self {
        Self {
            max_line_bytes: max_line_bytes.max(128),
        }
    }

    fn serialize_bounded(&self, mut obj: Map<String, Value>) -> String {
        if let Ok(line) = serde_json::to_string(&obj) {
            if line.len() <= self.max_line_bytes {
                return line;
            }
        }
        obj.insert("truncated".into(), Value::Bool(true));

        // 1. Shrink overly long string values inside `fields` first.
        if let Some(Value::Object(fields)) = obj.get_mut("fields") {
            for value in fields.values_mut() {
                if let Value::String(s) = value {
                    if s.len() > 64 {
                        *s = truncate_utf8_prefix(s, 64);
                    }
                }
            }
        }
        if let Ok(line) = serde_json::to_string(&obj) {
            if line.len() <= self.max_line_bytes {
                return line;
            }
        }

        // 2. Drop largest fields until within budget.
        loop {
            let next_drop = obj
                .get("fields")
                .and_then(Value::as_object)
                .and_then(|fields| {
                    fields
                        .iter()
                        .max_by_key(|(k, v)| k.len() + v.to_string().len())
                        .map(|(k, _)| k.clone())
                });
            let Some(key) = next_drop else {
                break;
            };
            if let Some(Value::Object(fields)) = obj.get_mut("fields") {
                fields.remove(&key);
            }
            if let Ok(line) = serde_json::to_string(&obj) {
                if line.len() <= self.max_line_bytes {
                    return line;
                }
            }
        }

        // 3. Shrink `message` iteratively down to empty if needed.
        for msg_cap in [128usize, 64, 32, 16, 0] {
            if let Some(Value::String(msg)) = obj.get_mut("message") {
                *msg = truncate_utf8_prefix(msg, msg_cap);
            }
            if let Ok(line) = serde_json::to_string(&obj) {
                if line.len() <= self.max_line_bytes {
                    return line;
                }
            }
        }

        // 4. Shrink `target` iteratively if a long module target still pushes past ceiling.
        for target_cap in [64usize, 32, 16, 8, 0] {
            if let Some(Value::String(target)) = obj.get_mut("target") {
                *target = truncate_utf8_prefix(target, target_cap);
            }
            if let Ok(line) = serde_json::to_string(&obj) {
                if line.len() <= self.max_line_bytes {
                    return line;
                }
            }
        }

        // 5. Fallback to a minimal guaranteed-valid bounded JSON object.
        let level = obj
            .get("level")
            .and_then(Value::as_str)
            .unwrap_or("INFO")
            .to_string();
        let timestamp = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut minimal = Map::with_capacity(3);
        minimal.insert("timestamp".into(), Value::String(timestamp));
        minimal.insert("level".into(), Value::String(level.clone()));
        minimal.insert("truncated".into(), Value::Bool(true));
        if let Ok(line) = serde_json::to_string(&minimal) {
            if line.len() <= self.max_line_bytes {
                return line;
            }
        }
        format!(r#"{{"level":"{level}","truncated":true}}"#)
    }
}

impl<S, N> FormatEvent<S, N> for RedactingJsonFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut visitor = RedactingJsonVisitor::default();
        event.record(&mut visitor);

        let meta = event.metadata();
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let safe_target = flatten_control_chars(&redact_log_text(meta.target()));
        let mut obj = Map::with_capacity(6);
        obj.insert("timestamp".into(), Value::String(timestamp));
        obj.insert("level".into(), Value::String(meta.level().as_str().into()));
        obj.insert("target".into(), Value::String(safe_target));
        obj.insert(
            "message".into(),
            Value::String(visitor.message.unwrap_or_default()),
        );
        obj.insert("fields".into(), Value::Object(visitor.fields));

        let line = self.serialize_bounded(obj);
        writer.write_str(&line)?;
        writer.write_char('\n')
    }
}
