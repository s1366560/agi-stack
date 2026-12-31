import { resolveEffectiveTimezone } from './localeMatch';
import type { TimezonePreference } from './types';

export type TimestampStyle = 'datetime' | 'date' | 'time';

export function formatTimestamp(
  ms: number | null | undefined,
  locale: string,
  timezone: TimezonePreference = 'local',
  style: TimestampStyle = 'datetime',
): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms <= 0) {
    return '-';
  }
  const tz = resolveEffectiveTimezone(timezone);
  const date = new Date(ms);
  try {
    const options: Intl.DateTimeFormatOptions =
      style === 'date'
        ? { year: 'numeric', month: 'short', day: '2-digit', timeZone: tz }
        : style === 'time'
          ? {
              hour: '2-digit',
              minute: '2-digit',
              second: '2-digit',
              hourCycle: 'h23',
              timeZone: tz,
              timeZoneName: 'short',
            }
          : {
              year: 'numeric',
              month: '2-digit',
              day: '2-digit',
              hour: '2-digit',
              minute: '2-digit',
              second: '2-digit',
              hourCycle: 'h23',
              timeZone: tz,
              timeZoneName: 'short',
            };
    return new Intl.DateTimeFormat(locale, options).format(date);
  } catch {
    return date.toISOString().replace('T', ' ').replace(/\.\d+Z$/, ' UTC');
  }
}

export function formatNumber(
  value: number | bigint | null | undefined,
  locale: string,
  options?: Intl.NumberFormatOptions,
): string {
  if (value === null || value === undefined) return '-';
  try {
    return new Intl.NumberFormat(locale, options).format(value);
  } catch {
    return String(value);
  }
}

export function formatCompactNumber(value: number, locale: string): string {
  try {
    return new Intl.NumberFormat(locale, {
      notation: value >= 10_000 ? 'compact' : 'standard',
      maximumFractionDigits: 1,
    }).format(value);
  } catch {
    return String(value);
  }
}

export function formatBytes(bytes: number | null | undefined, locale: string): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes)) return '-';
  if (Math.abs(bytes) < 1024) {
    return `${formatNumber(Math.round(bytes), locale)} B`;
  }
  const units = ['KB', 'MB', 'GB', 'TB'] as const;
  let n = bytes / 1024;
  let idx = 0;
  while (Math.abs(n) >= 1024 && idx < units.length - 1) {
    n /= 1024;
    idx += 1;
  }
  const formatted = formatNumber(n, locale, {
    minimumFractionDigits: 1,
    maximumFractionDigits: 1,
  });
  return `${formatted} ${units[idx]}`;
}

function formatUnit(locale: string, value: number, unit: 'second' | 'minute' | 'hour'): string {
  try {
    return new Intl.NumberFormat(locale, {
      style: 'unit',
      unit,
      unitDisplay: 'narrow',
      maximumFractionDigits: 0,
    }).format(value);
  } catch {
    const suffix = unit === 'hour' ? 'h' : unit === 'minute' ? 'm' : 's';
    return `${value}${suffix}`;
  }
}

export function formatDuration(locale: string, ms: number): string {
  const sec = Math.max(0, Math.round(ms / 1000));
  if (sec < 60) {
    return formatUnit(locale, sec, 'second');
  }
  const mins = Math.floor(sec / 60);
  const remSec = sec % 60;
  if (mins < 60) {
    return `${formatUnit(locale, mins, 'minute')} ${formatUnit(locale, remSec, 'second')}`;
  }
  const hours = Math.floor(mins / 60);
  const remMin = mins % 60;
  return `${formatUnit(locale, hours, 'hour')} ${formatUnit(locale, remMin, 'minute')}`;
}

export function formatRelativeTime(locale: string, timestampMs: number): string {
  if (!timestampMs || timestampMs <= 0) return '';
  const diffSec = Math.round((timestampMs - Date.now()) / 1000);
  const abs = Math.abs(diffSec);
  try {
    const rtf = new Intl.RelativeTimeFormat(locale, { numeric: 'auto' });
    if (abs < 60) return rtf.format(diffSec, 'second');
    if (abs < 3600) return rtf.format(Math.round(diffSec / 60), 'minute');
    if (abs < 86400) return rtf.format(Math.round(diffSec / 3600), 'hour');
    return rtf.format(Math.round(diffSec / 86400), 'day');
  } catch {
    return '';
  }
}
