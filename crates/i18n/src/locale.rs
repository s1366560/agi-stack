//! BCP-47 locale normalization, RFC 9110 `Accept-Language` negotiation, and the
//! deterministic 4-level SaaS locale fallback chain (`user -> tenant -> Accept-Language -> en`).

use serde::{Deserialize, Serialize};

const MAX_LOCALE_TAG_LEN: usize = 35;
const MAX_ACCEPT_LANGUAGE_ENTRIES: usize = 32;

/// Metadata describing an active platform locale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocaleMetadata {
    pub id: &'static str,
    pub label: &'static str,
    pub native_label: &'static str,
    pub fallback: &'static str,
}

/// Supported server-side rendering locales.
///
/// New locales can be registered here alongside a matching message table while preserving
/// deterministic fallback to [`SupportedLocale::En`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SupportedLocale {
    #[default]
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-CN")]
    ZhCn,
}

const SUPPORTED_LOCALES: &[LocaleMetadata] = &[
    LocaleMetadata {
        id: "en",
        label: "English",
        native_label: "English",
        fallback: "en",
    },
    LocaleMetadata {
        id: "zh-CN",
        label: "Chinese (Simplified)",
        native_label: "简体中文",
        fallback: "en",
    },
];

/// Return metadata for all built-in server-supported locales.
pub fn supported_locales() -> &'static [LocaleMetadata] {
    SUPPORTED_LOCALES
}

impl SupportedLocale {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhCn => "简体中文",
        }
    }

    /// Match a raw or normalized BCP-47 tag (e.g. `zh`, `zh-CN`, `zh-Hans-SG`, `en-US`)
    /// to a built-in [`SupportedLocale`].
    pub fn match_tag(raw: &str) -> Option<Self> {
        let normalized = normalize_locale_tag(raw)?;
        let lower = normalized.to_ascii_lowercase();
        let primary = lower.split('-').next()?;
        match primary {
            "en" => Some(Self::En),
            "zh" => Some(Self::ZhCn),
            _ => None,
        }
    }
}

impl std::fmt::Display for SupportedLocale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validate and canonicalize a BCP-47 locale tag (e.g. `zh_cn` -> `zh-CN`, `en_us` -> `en-US`,
/// `zh-hans-cn` -> `zh-Hans-CN`).
///
/// Accepts arbitrary valid BCP-47 tags (not limited to currently bundled locales) so tenants
/// and users can store future language tags like `ja`, `ko`, or `zh-TW` safely.
pub fn normalize_locale_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LOCALE_TAG_LEN {
        return None;
    }
    let replaced = trimmed.replace('_', "-");
    let parts: Vec<&str> = replaced.split('-').collect();
    if parts.is_empty() || parts.len() > 5 {
        return None;
    }

    let primary = parts[0];
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }

    let mut out = Vec::with_capacity(parts.len());
    out.push(primary.to_ascii_lowercase());

    for (idx, subtag) in parts.iter().enumerate().skip(1) {
        if subtag.is_empty()
            || subtag.len() > 8
            || !subtag.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
        let formatted = if subtag.len() == 4 && subtag.bytes().all(|b| b.is_ascii_alphabetic()) {
            let mut chars = subtag.chars();
            let first = chars.next()?.to_ascii_uppercase();
            let rest: String = chars.map(|c| c.to_ascii_lowercase()).collect();
            format!("{first}{rest}")
        } else if (idx == 1 || idx == 2)
            && subtag.len() == 2
            && subtag.bytes().all(|b| b.is_ascii_alphabetic())
        {
            subtag.to_ascii_uppercase()
        } else {
            subtag.to_ascii_lowercase()
        };
        out.push(formatted);
    }

    Some(out.join("-"))
}

/// Parse an HTTP `Accept-Language` header into canonical `(locale_tag, quality)` pairs
/// ordered by descending quality weight (`q`), preserving header order on ties.
pub fn parse_accept_language(header: &str) -> Vec<(String, f32)> {
    let mut entries: Vec<(usize, String, f32)> = Vec::new();
    for (idx, raw_item) in header
        .split(',')
        .take(MAX_ACCEPT_LANGUAGE_ENTRIES)
        .enumerate()
    {
        let mut segments = raw_item.split(';');
        let Some(raw_tag) = segments.next().map(str::trim) else {
            continue;
        };
        if raw_tag.is_empty() || raw_tag == "*" {
            continue;
        }
        let Some(tag) = normalize_locale_tag(raw_tag) else {
            continue;
        };
        let mut quality: f32 = 1.0;
        let mut valid_q = true;
        for param in segments {
            let param = param.trim();
            if let Some((k, v)) = param.split_once('=') {
                if k.trim().eq_ignore_ascii_case("q") {
                    match v.trim().parse::<f32>() {
                        Ok(q) if q.is_finite() && (0.0..=1.0).contains(&q) => {
                            quality = q;
                        }
                        _ => {
                            valid_q = false;
                        }
                    }
                }
            }
        }
        if !valid_q || quality <= 0.0 {
            continue;
        }
        entries.push((idx, tag, quality));
    }

    entries.sort_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    entries.into_iter().map(|(_, tag, q)| (tag, q)).collect()
}

/// Resolve the effective server-rendering locale using the 4-level SaaS fallback chain:
/// `user_preferred -> tenant_default -> Accept-Language -> SupportedLocale::En`.
pub fn resolve_effective_locale(
    user_preferred: Option<&str>,
    tenant_default: Option<&str>,
    accept_language: Option<&str>,
) -> SupportedLocale {
    for candidate in [user_preferred, tenant_default].into_iter().flatten() {
        if let Some(matched) = SupportedLocale::match_tag(candidate) {
            return matched;
        }
    }
    if let Some(header) = accept_language {
        for (tag, _q) in parse_accept_language(header) {
            if let Some(matched) = SupportedLocale::match_tag(&tag) {
                return matched;
            }
        }
    }
    SupportedLocale::En
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_locale_tag_canonicalizes_and_rejects_invalid_inputs() {
        assert_eq!(normalize_locale_tag("zh_cn").as_deref(), Some("zh-CN"));
        assert_eq!(
            normalize_locale_tag("zh-hans-sg").as_deref(),
            Some("zh-Hans-SG")
        );
        assert_eq!(normalize_locale_tag("EN-us").as_deref(), Some("en-US"));
        assert_eq!(normalize_locale_tag("ja").as_deref(), Some("ja"));
        assert_eq!(normalize_locale_tag("  ko-kr ").as_deref(), Some("ko-KR"));

        assert_eq!(normalize_locale_tag(""), None);
        assert_eq!(normalize_locale_tag("a"), None);
        assert_eq!(normalize_locale_tag("en--US"), None);
        assert_eq!(normalize_locale_tag("en-US;drop table"), None);
        assert_eq!(normalize_locale_tag(&"a".repeat(40)), None);
    }

    #[test]
    fn parse_accept_language_respects_weights_order_and_zero_q() {
        let parsed =
            parse_accept_language("fr-FR;q=0.5, zh-CN;q=0.9, en-US;q=0.9, de;q=0, *;q=0.1");
        assert_eq!(
            parsed,
            vec![
                ("zh-CN".to_string(), 0.9),
                ("en-US".to_string(), 0.9),
                ("fr-FR".to_string(), 0.5),
            ]
        );
    }

    #[test]
    fn resolve_effective_locale_enforces_four_level_fallback() {
        // 1. User preference beats tenant default and Accept-Language.
        assert_eq!(
            resolve_effective_locale(Some("en-US"), Some("zh-CN"), Some("zh-CN,en;q=0.8")),
            SupportedLocale::En
        );
        // 2. Tenant default beats Accept-Language when user has no preference.
        assert_eq!(
            resolve_effective_locale(None, Some("zh-CN"), Some("en-US,en;q=0.9")),
            SupportedLocale::ZhCn
        );
        // 3. Accept-Language used when neither user nor tenant sets a supported locale.
        assert_eq!(
            resolve_effective_locale(None, None, Some("ja-JP;q=1.0, zh-TW;q=0.8, en;q=0.5")),
            SupportedLocale::ZhCn
        );
        // 4. Fallback to English when nothing matches.
        assert_eq!(
            resolve_effective_locale(Some("fr-FR"), Some("de-DE"), Some("ja-JP")),
            SupportedLocale::En
        );
    }
}
