//! IANA timezone validation and SaaS fallback resolution (`user -> tenant -> UTC`).

use std::str::FromStr;

use chrono_tz::Tz;

/// Canonical backend fallback timezone.
pub const DEFAULT_TIMEZONE: &str = "UTC";

/// Validate an IANA timezone identifier (e.g. `UTC`, `Asia/Shanghai`, `America/New_York`)
/// and return its canonical `chrono-tz` spelling.
pub fn validate_iana_timezone(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("timezone must be a non-empty IANA identifier".to_string());
    }
    if trimmed.eq_ignore_ascii_case("UTC") || trimmed.eq_ignore_ascii_case("Etc/UTC") {
        return Ok(DEFAULT_TIMEZONE.to_string());
    }
    Tz::from_str(trimmed)
        .map(|tz| tz.name().to_string())
        .map_err(|_| format!("invalid IANA timezone '{trimmed}'"))
}

/// Resolve the effective backend timezone using `user_preferred -> tenant_default -> UTC`.
pub fn resolve_effective_timezone(
    user_preferred: Option<&str>,
    tenant_default: Option<&str>,
) -> String {
    for candidate in [user_preferred, tenant_default].into_iter().flatten() {
        if let Ok(valid) = validate_iana_timezone(candidate) {
            return valid;
        }
    }
    DEFAULT_TIMEZONE.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_iana_timezone_accepts_canonical_and_rejects_invalid() {
        assert_eq!(validate_iana_timezone("UTC").unwrap(), "UTC");
        assert_eq!(validate_iana_timezone("utc").unwrap(), "UTC");
        assert_eq!(validate_iana_timezone("Etc/UTC").unwrap(), "UTC");
        assert_eq!(
            validate_iana_timezone("Asia/Shanghai").unwrap(),
            "Asia/Shanghai"
        );
        assert_eq!(
            validate_iana_timezone("America/Los_Angeles").unwrap(),
            "America/Los_Angeles"
        );
        assert!(validate_iana_timezone("").is_err());
        assert!(validate_iana_timezone("Mars/Olympus_Mons").is_err());
        assert!(validate_iana_timezone("UTC+8").is_err());
    }

    #[test]
    fn resolve_effective_timezone_follows_user_tenant_utc_order() {
        assert_eq!(
            resolve_effective_timezone(Some("Asia/Tokyo"), Some("Asia/Shanghai")),
            "Asia/Tokyo"
        );
        assert_eq!(
            resolve_effective_timezone(None, Some("Asia/Shanghai")),
            "Asia/Shanghai"
        );
        assert_eq!(
            resolve_effective_timezone(Some("Invalid/Zone"), Some("Europe/London")),
            "Europe/London"
        );
        assert_eq!(resolve_effective_timezone(None, None), "UTC");
    }
}
