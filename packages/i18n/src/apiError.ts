import type { StructuredApiError, TranslationParams } from './types';

export type TranslateFn = (key: string, params?: TranslationParams) => string;

/**
 * Translate a structured API error (`{ code, params, message }`) using the active i18n
 * catalog. Preserves graceful fallback to the server-provided localized message when a
 * specialized error code is not yet mapped on the client.
 */
export function localizeApiError(
  t: TranslateFn,
  error: unknown,
  keyPrefix = 'errors.',
): string {
  if (error && typeof error === 'object') {
    const err = error as StructuredApiError;
    if (typeof err.code === 'string' && err.code.trim().length > 0) {
      const normalizedCode = err.code.trim().toLowerCase();
      const candidateKey = `${keyPrefix}${normalizedCode}`;
      const translated = t(candidateKey, err.params);
      if (translated && translated !== candidateKey) {
        return translated;
      }
    }
    if (typeof err.message === 'string' && err.message.trim().length > 0) {
      return err.message;
    }
  }
  if (error instanceof Error && error.message) {
    return error.message;
  }
  const fallbackKey = `${keyPrefix}unknown`;
  const unknownTranslated = t(fallbackKey);
  return unknownTranslated !== fallbackKey ? unknownTranslated : String(error);
}
