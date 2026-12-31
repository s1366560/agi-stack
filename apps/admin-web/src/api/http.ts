import { adminI18n } from '@/i18n';

export class AdminApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly params?: Record<string, string | number>;

  constructor(
    status: number,
    code: string,
    message: string,
    params?: Record<string, string | number>,
  ) {
    super(message);
    this.name = 'AdminApiError';
    this.status = status;
    this.code = code;
    this.params = params;
  }
}

let activeTokenProvider: () => string | null = () => null;
let unauthorizedHandler: (() => void) | null = null;

export function configureAdminHttp(
  tokenProvider: () => string | null,
  onUnauthorized?: () => void,
): void {
  activeTokenProvider = tokenProvider;
  unauthorizedHandler = onUnauthorized ?? null;
}

export interface RequestOptions {
  method?: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';
  body?: unknown;
  query?: Record<string, string | number | boolean | null | undefined>;
  skipAuth?: boolean;
  idempotencyKey?: string;
}

function buildUrl(path: string, query?: RequestOptions['query']): string {
  const base = `/admin/api/v1${path}`;
  if (!query) return base;
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) {
    if (value !== undefined && value !== null && String(value).length > 0) {
      params.set(key, String(value));
    }
  }
  const qs = params.toString();
  return qs ? `${base}?${qs}` : base;
}

function extractErrorParams(raw: unknown): Record<string, string | number> | undefined {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined;
  const out: Record<string, string | number> = {};
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof v === 'string' || typeof v === 'number') {
      out[k] = v;
    }
  }
  return Object.keys(out).length > 0 ? out : undefined;
}

export async function adminRequest<T>(path: string, options: RequestOptions = {}): Promise<T> {
  const method = options.method ?? 'GET';
  const headers: Record<string, string> = {
    Accept: 'application/json',
    'Accept-Language': adminI18n.getAcceptLanguageHeader(),
  };

  if (!options.skipAuth) {
    const token = activeTokenProvider();
    if (token) {
      headers.Authorization = `Bearer ${token}`;
    }
  }
  if (options.idempotencyKey) {
    headers['Idempotency-Key'] = options.idempotencyKey;
  }
  if (options.body !== undefined) {
    headers['Content-Type'] = 'application/json';
  }

  const response = await fetch(buildUrl(path, options.query), {
    method,
    headers,
    body: options.body !== undefined ? JSON.stringify(options.body) : undefined,
  });

  const text = await response.text();
  let parsed: unknown = null;
  if (text.length > 0) {
    try {
      parsed = JSON.parse(text);
    } catch {
      parsed = { raw: text };
    }
  }

  if (!response.ok) {
    const errObj =
      parsed && typeof parsed === 'object' && 'error' in parsed
        ? (parsed as { error?: { code?: string; message?: string; params?: unknown } }).error
        : undefined;
    const code = errObj?.code ?? `http_${response.status}`;
    const message = errObj?.message ?? `Request failed with status ${response.status}`;
    const params = extractErrorParams(errObj?.params);
    if (response.status === 401 && !options.skipAuth && unauthorizedHandler) {
      unauthorizedHandler();
    }
    throw new AdminApiError(response.status, code, message, params);
  }

  return parsed as T;
}
