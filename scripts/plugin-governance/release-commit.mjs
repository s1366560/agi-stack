export function verifyExistingReleaseForIdempotentReuse(existing, built, trustedKeyIds) {
  if (existing.draft === true) {
    return {
      ok: false,
      code: 'BLOCK_INCOMPLETE_RELEASE',
      message: `Existing release '${built.tag}' is an unpublished draft; refusing to treat as published or advance market index`,
    };
  }
  if (Array.isArray(existing.missing_assets) && existing.missing_assets.length > 0) {
    return {
      ok: false,
      code: 'BLOCK_INCOMPLETE_RELEASE',
      message: `Existing release '${built.tag}' is missing required assets: ${existing.missing_assets.join(', ')}`,
    };
  }
  if (Array.isArray(built.variants) && built.variants.length > 0 && existing.variant_digests) {
    const missingVariants = built.variants.filter((v) => !existing.variant_digests[v]);
    if (missingVariants.length > 0) {
      return {
        ok: false,
        code: 'BLOCK_INCOMPLETE_RELEASE',
        message: `Existing release '${built.tag}' is missing platform variant(s): ${missingVariants.join(', ')}`,
      };
    }
  }
  if (existing.corrupted) {
    return {
      ok: false,
      code: 'BLOCK_CORRUPTED_BASELINE',
      message: `Existing release '${built.tag}' is corrupted or failed integrity checks`,
    };
  }
  if (!existing.signer_key_id || !trustedKeyIds.has(existing.signer_key_id)) {
    return {
      ok: false,
      code: 'BLOCK_SIGNER_MISMATCH',
      message: `Existing release '${built.tag}' signer '${String(existing.signer_key_id)}' is untrusted`,
    };
  }
  const samePayload = existing.payload_digest === built.payload_digest
    && existing.checksums_sha256 === built.checksums_sha256;
  if (!samePayload) {
    return {
      ok: false,
      code: 'BLOCK_IMMUTABILITY_VIOLATION',
      message: `Existing release '${built.tag}' has different payload than candidate build (--same-payload-as rejected)`,
    };
  }
  return { ok: true };
}

// The mock market and the real GitHub workflow share the same commit and
// lost-receipt recovery path. A retry always starts with a successful read.
export function commitRelease(adapter, built, trustedKeyIds, maxTransientRetries = 1) {
  for (let attempt = 0; ; attempt += 1) {
    if (attempt > 0) {
      const existing = adapter.getExistingRelease(built.tag);
      if (existing) {
        const check = verifyExistingReleaseForIdempotentReuse(existing, built, trustedKeyIds);
        if (!check.ok) throw Object.assign(new Error(check.message), { code: check.code });
        return existing;
      }
    }
    try {
      adapter.publishRelease(built);
      return null;
    } catch (err) {
      if (err?.retryable !== true || err.cancelled || attempt >= maxTransientRetries) throw err;
    }
  }
}
