//! `agistack-i18n`: wasm32-clean BCP-47 locale negotiation, IANA timezone validation,
//! and typed server-side user-facing message catalogs (`en`, `zh-CN`) for AGI Stack SaaS.

pub mod catalog;
pub mod locale;
mod messages_en;
mod messages_zh_cn;
pub mod timezone;

pub use catalog::{render_audit_summary, render_message, ServerMessageKey};
pub use locale::{
    normalize_locale_tag, parse_accept_language, resolve_effective_locale, supported_locales,
    LocaleMetadata, SupportedLocale,
};
pub use timezone::{resolve_effective_timezone, validate_iana_timezone, DEFAULT_TIMEZONE};
