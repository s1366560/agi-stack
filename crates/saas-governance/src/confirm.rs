//! Replay-safe HMAC-SHA256 double-confirmation challenge and verification for high-risk mutations.
//!
//! Replaces heavy multi-approver queues with a fast, multi-replica-safe, cryptographically bound
//! two-step confirmation (`P1-S7`):
//! 1. Caller requests a challenge bound to `(actor_user_id, actor_session_id, actor_platform_role, action, target_ref, canonical_payload_hash, jti)`.
//! 2. Server computes real impact summary + affected tenants and signs a short-lived token using a >=32-byte HMAC secret.
//! 3. Caller executes the mutation supplying `(confirm_token, confirm_phrase, idempotency_key)` and atomically redeems `(jti, idempotency_key)` via [`ConfirmRedemptionStore`].

use agistack_admin_contracts::{ConfirmChallengeDto, ConfirmSubmissionDto};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use crate::confirm_store::{
    ConfirmRedemptionRecord, ConfirmRedemptionStore, InMemoryConfirmRedemptionStore,
    PgConfirmRedemptionStore,
};
use crate::error::{now_ms, GovernanceError, GovernanceResult};

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

type HmacSha256 = Hmac<Sha256>;

/// Default TTL for double-confirmation challenge tokens (5 minutes).
pub const DEFAULT_CONFIRM_TTL_MS: i64 = 5 * 60 * 1000;

/// Minimum required HMAC signing secret length in bytes (`P1-S7`).
pub const MIN_CONFIRM_SECRET_BYTES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConfirmClaims {
    jti: String,
    actor_user_id: String,
    #[serde(default)]
    actor_session_id: Option<String>,
    actor_platform_role: String,
    action: String,
    target_ref: String,
    payload_sha256: String,
    required_phrase: String,
    expires_at_ms: i64,
}

/// Verified token metadata returned after signature and claim validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedConfirmToken {
    pub jti: String,
    pub actor_user_id: String,
    pub actor_session_id: Option<String>,
    pub actor_platform_role: String,
    pub action: String,
    pub target_ref: String,
    pub expires_at_ms: i64,
}

/// HMAC signer and replay-safe verifier for high-risk action confirmation challenges.
#[derive(Clone)]
pub struct DoubleConfirmService {
    secret: Vec<u8>,
    ttl_ms: i64,
}

/// Structured parameters for issuing a signed double-confirmation challenge.
#[derive(Debug, Clone)]
pub struct ConfirmChallengeInput<'a> {
    pub actor_user_id: &'a str,
    pub actor_session_id: Option<&'a str>,
    pub actor_platform_role: &'a str,
    pub action: &'a str,
    pub target_ref: &'a str,
    pub payload: &'a serde_json::Value,
    pub impact_summary: String,
    pub affected_tenants: Vec<String>,
    pub rollback_guidance: String,
}

/// Live actor and operation context verified against a submitted double-confirmation token.
#[derive(Debug, Clone, Copy)]
pub struct ConfirmVerifyInput<'a> {
    pub actor_user_id: &'a str,
    pub actor_session_id: Option<&'a str>,
    pub actor_platform_role: &'a str,
    pub action: &'a str,
    pub target_ref: &'a str,
    pub payload: &'a serde_json::Value,
}

fn normalize_session_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl DoubleConfirmService {
    /// Construct a new [`DoubleConfirmService`], rejecting secrets shorter than
    /// [`MIN_CONFIRM_SECRET_BYTES`] (32 bytes).
    pub fn new(secret: impl Into<Vec<u8>>) -> GovernanceResult<Self> {
        let bytes = secret.into();
        if bytes.len() < MIN_CONFIRM_SECRET_BYTES {
            return Err(GovernanceError::Validation(format!(
                "double-confirm HMAC secret must be at least {MIN_CONFIRM_SECRET_BYTES} bytes (got {})",
                bytes.len()
            )));
        }
        Ok(Self {
            secret: bytes,
            ttl_ms: DEFAULT_CONFIRM_TTL_MS,
        })
    }

    pub fn with_ttl_ms(mut self, ttl_ms: i64) -> Self {
        self.ttl_ms = ttl_ms.max(1_000);
        self
    }

    /// Compute a canonical deterministic SHA-256 hex digest of a JSON payload.
    pub fn canonical_payload_hash(payload: &serde_json::Value) -> String {
        let canonical = canonicalize_json(payload);
        let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
        let digest = Sha256::digest(&bytes);
        hex_lower(&digest)
    }

    /// Build a deterministic human-readable confirmation phrase bound to action and target.
    pub fn required_phrase(action: &str, target_ref: &str) -> String {
        let clean_action = action.trim().to_ascii_uppercase().replace([' ', '/'], "_");
        format!("CONFIRM {clean_action} {}", target_ref.trim())
    }

    /// Issue a signed challenge containing the server-computed blast radius and rollback hint.
    pub fn issue_challenge(
        &self,
        input: ConfirmChallengeInput<'_>,
    ) -> GovernanceResult<ConfirmChallengeDto> {
        self.issue_challenge_at(input, now_ms())
    }

    pub fn issue_challenge_at(
        &self,
        input: ConfirmChallengeInput<'_>,
        issued_at_ms: i64,
    ) -> GovernanceResult<ConfirmChallengeDto> {
        if input.actor_user_id.trim().is_empty()
            || input.actor_platform_role.trim().is_empty()
            || input.action.trim().is_empty()
            || input.target_ref.trim().is_empty()
        {
            return Err(GovernanceError::Validation(
                "actor_user_id, actor_platform_role, action, and target_ref must be non-empty"
                    .into(),
            ));
        }
        let required_phrase = Self::required_phrase(input.action, input.target_ref);
        let expires_at_ms = issued_at_ms.saturating_add(self.ttl_ms);
        let claims = ConfirmClaims {
            jti: Uuid::new_v4().to_string(),
            actor_user_id: input.actor_user_id.trim().to_string(),
            actor_session_id: normalize_session_id(input.actor_session_id),
            actor_platform_role: input.actor_platform_role.trim().to_string(),
            action: input.action.trim().to_string(),
            target_ref: input.target_ref.trim().to_string(),
            payload_sha256: Self::canonical_payload_hash(input.payload),
            required_phrase: required_phrase.clone(),
            expires_at_ms,
        };
        let encoded =
            URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&claims).map_err(|e| {
                    GovernanceError::Storage(format!("encode confirm claims: {e}"))
                })?);
        let sig = self.sign(&encoded)?;
        let confirm_token = format!("{encoded}.{sig}");

        Ok(ConfirmChallengeDto {
            confirm_token,
            required_phrase,
            action: claims.action,
            target_ref: claims.target_ref,
            impact_summary: input.impact_summary,
            affected_tenants: input.affected_tenants,
            rollback_guidance: input.rollback_guidance,
            expires_at_ms,
        })
    }

    /// Statelessly verify a submitted double-confirmation against the live actor, session,
    /// platform role, action, target, and payload. Prefer [`Self::verify_and_redeem`] for
    /// mutation execution to prevent single-TTL token replay.
    pub fn verify_submission(
        &self,
        input: &ConfirmVerifyInput<'_>,
        submission: &ConfirmSubmissionDto,
    ) -> GovernanceResult<VerifiedConfirmToken> {
        self.verify_submission_at(input, submission, now_ms())
    }

    pub fn verify_submission_at(
        &self,
        input: &ConfirmVerifyInput<'_>,
        submission: &ConfirmSubmissionDto,
        current_ms: i64,
    ) -> GovernanceResult<VerifiedConfirmToken> {
        if submission.idempotency_key.trim().is_empty() {
            return Err(GovernanceError::Validation(
                "idempotency_key is required for high-risk mutations".into(),
            ));
        }
        let (encoded, sig_b64) =
            submission
                .confirm_token
                .trim()
                .split_once('.')
                .ok_or_else(|| {
                    GovernanceError::ConfirmationInvalid("malformed confirm_token format".into())
                })?;
        let expected_sig = self.sign(encoded)?;
        if !constant_time_eq(sig_b64.as_bytes(), expected_sig.as_bytes()) {
            return Err(GovernanceError::ConfirmationInvalid(
                "invalid confirm_token signature".into(),
            ));
        }
        let raw = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| {
            GovernanceError::ConfirmationInvalid("corrupt confirm_token encoding".into())
        })?;
        let claims: ConfirmClaims = serde_json::from_slice(&raw).map_err(|_| {
            GovernanceError::ConfirmationInvalid("corrupt confirm_token claims".into())
        })?;
        if claims.jti.trim().is_empty() {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token is missing required jti claim".into(),
            ));
        }
        if current_ms > claims.expires_at_ms {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token has expired; request a fresh impact preview".into(),
            ));
        }
        if claims.actor_user_id != input.actor_user_id.trim() {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token belongs to a different actor".into(),
            ));
        }
        let expected_session = normalize_session_id(input.actor_session_id);
        if claims.actor_session_id != expected_session {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token session mismatch".into(),
            ));
        }
        if claims.actor_platform_role != input.actor_platform_role.trim() {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token platform role mismatch".into(),
            ));
        }
        if claims.action != input.action.trim() {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token action mismatch".into(),
            ));
        }
        if claims.target_ref != input.target_ref.trim() {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token target mismatch".into(),
            ));
        }
        let actual_hash = Self::canonical_payload_hash(input.payload);
        if !constant_time_eq(actual_hash.as_bytes(), claims.payload_sha256.as_bytes()) {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token payload digest mismatch".into(),
            ));
        }
        if submission.confirm_phrase.trim() != claims.required_phrase {
            return Err(GovernanceError::ConfirmationInvalid(format!(
                "confirm_phrase must match '{}'",
                claims.required_phrase
            )));
        }
        Ok(VerifiedConfirmToken {
            jti: claims.jti,
            actor_user_id: claims.actor_user_id,
            actor_session_id: claims.actor_session_id,
            actor_platform_role: claims.actor_platform_role,
            action: claims.action,
            target_ref: claims.target_ref,
            expires_at_ms: claims.expires_at_ms,
        })
    }

    /// Verify all cryptographic and context claims AND atomically consume `(jti, idempotency_key)`
    /// in `store` so a valid token can never be replayed within its TTL.
    pub async fn verify_and_redeem(
        &self,
        store: &dyn ConfirmRedemptionStore,
        input: &ConfirmVerifyInput<'_>,
        submission: &ConfirmSubmissionDto,
    ) -> GovernanceResult<ConfirmRedemptionRecord> {
        self.verify_and_redeem_at(store, input, submission, now_ms())
            .await
    }

    pub async fn verify_and_redeem_at(
        &self,
        store: &dyn ConfirmRedemptionStore,
        input: &ConfirmVerifyInput<'_>,
        submission: &ConfirmSubmissionDto,
        current_ms: i64,
    ) -> GovernanceResult<ConfirmRedemptionRecord> {
        let verified = self.verify_submission_at(input, submission, current_ms)?;
        let record = ConfirmRedemptionRecord {
            jti: verified.jti,
            idempotency_key: submission.idempotency_key.trim().to_string(),
            action: verified.action,
            actor_user_id: verified.actor_user_id,
            consumed_at_ms: current_ms,
            expires_at_ms: verified.expires_at_ms,
        };
        store.redeem(&record).await?;
        Ok(record)
    }

    fn sign(&self, message: &str) -> GovernanceResult<String> {
        let mut mac = HmacSha256::new_from_slice(&self.secret)
            .map_err(|e| GovernanceError::Storage(format!("init confirm hmac: {e}")))?;
        mac.update(b"agistack-admin-confirm-v1:");
        mac.update(message.as_bytes());
        Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
    }
}

fn canonicalize_json(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for k in keys {
                out.insert(k.clone(), canonicalize_json(&map[k]));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json).collect())
        }
        other => other.clone(),
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
