import crypto from 'node:crypto';
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import path from 'node:path';
import type { MessageBoxOptions, MessageBoxReturnValue } from 'electron';

export const SAFE_MODE_HOST_FLAG = '--disable-external-plugins';
export const DEFAULT_LOG_BUFFER_LINES = 500;
export const MAX_LOG_LINE_CHARS = 2048;
export const CRASH_REPORTS_RETAINED = 10;

export const RECOVERY_BUTTON_INDEX = {
  RETRY: 0,
  SAFE_MODE: 1,
  EXPORT_LOGS: 2,
  QUIT: 3,
} as const;

export type RecoveryAction = 'retry' | 'safe-mode' | 'quit';

export interface HostFailureContext {
  readonly phase: 'startup' | 'runtime';
  readonly safeMode: boolean;
  readonly errorMessage: string;
  readonly exitCode?: number | null;
  readonly signal?: NodeJS.Signals | string | null;
  readonly recentLogs: readonly string[];
  readonly secretsToRedact?: readonly string[];
  readonly appVersion?: string;
}

export interface HostRecoveryDeps {
  readonly dataDir: string;
  readonly showMessageBox: (options: MessageBoxOptions) => Promise<MessageBoxReturnValue>;
  readonly revealPath: (targetPath: string) => void | Promise<void>;
  readonly stopHost: () => Promise<void>;
  readonly restartHost: (opts: { disableExternalPlugins: boolean }) => Promise<void>;
  readonly quitApp: (exitCode: number) => void;
  readonly getRecentLogs?: () => readonly string[];
  readonly now?: () => Date;
  readonly locale?: () => string;
  readonly autoRetryRuntimeOnce?: boolean;
}

export function redactSecrets(input: string, extraSecrets: readonly string[] = []): string {
  let out = input;
  const sortedSecrets = [...extraSecrets]
    .filter((s) => s.length > 0)
    .sort((a, b) => b.length - a.length);
  for (const secret of sortedSecrets) {
    out = out.split(secret).join('[REDACTED]');
  }

  out = out
    .replace(/\b(AGISTACK_IPC_SECRET\s*=\s*)[^\s"'`]+/gi, '$1[REDACTED]')
    .replace(/\b(AGISTACK_DESKTOP_SURFACE_TOKEN\s*=\s*)[^\s"'`]+/gi, '$1[REDACTED]')
    .replace(/\b(AGISTACK_DESKTOP_BRIDGE_TOKEN\s*=\s*)[^\s"'`]+/gi, '$1[REDACTED]')
    .replace(/\b(SECRET_KEY\s*=\s*)[^\s"'`]+/gi, '$1[REDACTED]')
    .replace(/(X-AgiStack-IPC-Secret\s*:\s*)[^\r\n\s]+/gi, '$1[REDACTED]')
    .replace(/(X-API-Key\s*:\s*)[^\r\n\s]+/gi, '$1[REDACTED]')
    .replace(/(Authorization\s*:\s*Bearer\s+)[^\r\n\s]+/gi, '$1[REDACTED]')
    .replace(/\b(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}\b/gi, '$1[REDACTED]')
    .replace(/\bas_(?:sk|dev)_[A-Za-z0-9_-]+\b/g, '[REDACTED]')
    .replace(/\bsk-[A-Za-z0-9_-]{12,}\b/g, '[REDACTED]')
    .replace(/([?&](?:ticket|token|api_key|access_token)=)[^&\s"']+/gi, '$1[REDACTED]')
    .replace(
      /((?:"?(?:api_key|apiKey|access_token|refresh_token|password|secret|token|client_secret|ipc_secret)"?\s*[:=]\s*)"?)([^\s"',}\r\n]+)/gi,
      '$1[REDACTED]',
    )
    .replace(/([a-z][a-z0-9+.-]*:\/\/[^/\s:@]+:)([^/\s@]+)(@)/gi, '$1[REDACTED]$3');

  return out;
}

function redactAndTruncate(line: string, secrets: readonly string[]): string {
  const redacted = redactSecrets(line, secrets);
  if (redacted.length <= MAX_LOG_LINE_CHARS) {
    return redacted;
  }
  return `${redacted.slice(0, MAX_LOG_LINE_CHARS)}...[truncated]`;
}

export class BoundedLogBuffer {
  private readonly maxLines: number;
  private readonly lines: string[] = [];
  private readonly pending: Record<'stdout' | 'stderr', string> = {
    stdout: '',
    stderr: '',
  };
  private readonly discardingOverflow: Record<'stdout' | 'stderr', boolean> = {
    stdout: false,
    stderr: false,
  };

  constructor(maxLines = DEFAULT_LOG_BUFFER_LINES) {
    this.maxLines = Math.max(1, maxLines);
  }

  pushChunk(
    stream: 'stdout' | 'stderr',
    chunk: string | Buffer,
    secrets: readonly string[] = [],
  ): void {
    let text = typeof chunk === 'string' ? chunk : chunk.toString('utf8');
    if (this.discardingOverflow[stream]) {
      const nlIdx = text.indexOf('\n');
      if (nlIdx === -1) {
        return;
      }
      this.discardingOverflow[stream] = false;
      text = text.slice(nlIdx + 1);
      if (text.length === 0) {
        return;
      }
    }

    const combined = this.pending[stream] + text;
    const parts = combined.split(/\r?\n/);
    this.pending[stream] = parts.pop() ?? '';
    for (const part of parts) {
      if (part.length > 0) {
        this.pushLine(`[${stream}] ${part}`, secrets);
      }
    }
    const maxSecretLen = secrets.reduce((max, s) => (s.length > max ? s.length : max), 0);
    const lookahead = Math.max(MAX_LOG_LINE_CHARS, Math.min(maxSecretLen, MAX_LOG_LINE_CHARS * 4));
    if (this.pending[stream].length > MAX_LOG_LINE_CHARS + lookahead) {
      const overflow = this.pending[stream];
      this.pending[stream] = '';
      this.discardingOverflow[stream] = true;
      this.pushLine(`[${stream}] ${overflow}`, secrets);
    }
  }

  pushLine(line: string, secrets: readonly string[] = []): void {
    const safeLine = redactAndTruncate(line, secrets);
    this.lines.push(safeLine);
    if (this.lines.length > this.maxLines) {
      this.lines.splice(0, this.lines.length - this.maxLines);
    }
  }

  flushPending(secrets: readonly string[] = []): void {
    for (const stream of ['stdout', 'stderr'] as const) {
      const rem = this.pending[stream];
      this.pending[stream] = '';
      this.discardingOverflow[stream] = false;
      if (rem.length > 0) {
        this.pushLine(`[${stream}] ${rem}`, secrets);
      }
    }
  }

  snapshot(): readonly string[] {
    return [...this.lines];
  }

  clear(): void {
    this.lines.length = 0;
    this.pending.stdout = '';
    this.pending.stderr = '';
    this.discardingOverflow.stdout = false;
    this.discardingOverflow.stderr = false;
  }
}

export function crashReportFileName(now: Date, suffix?: string): string {
  const iso = now.toISOString().replace(/[:.]/g, '-');
  return suffix ? `crash-${iso}-${suffix}.log` : `crash-${iso}.log`;
}

export function renderHostCrashReport(ctx: HostFailureContext, now: Date): string {
  const secrets = ctx.secretsToRedact ?? [];
  const safeError = redactSecrets(ctx.errorMessage, secrets);
  const safeLogs = ctx.recentLogs.map((line) => redactSecrets(line, secrets));
  const header = [
    '=== AGI Stack Desktop Host Crash Report ===',
    `timestamp: ${now.toISOString()}`,
    `diagnostic_id: ${crypto.randomUUID()}`,
    `phase: ${ctx.phase}`,
    `safe_mode: ${ctx.safeMode}`,
    `exit_code: ${ctx.exitCode ?? 'none'}`,
    `signal: ${ctx.signal ?? 'none'}`,
    `app_version: ${ctx.appVersion ?? 'unknown'}`,
    `platform: ${process.platform}`,
    `arch: ${process.arch}`,
    `electron_version: ${process.versions.electron ?? 'none'}`,
    `node_version: ${process.versions.node}`,
    `pid: ${process.pid}`,
    '',
    '--- Error ---',
    safeError,
    '',
    `--- Host Logs (last ${safeLogs.length} lines) ---`,
    ...safeLogs,
    '',
  ];
  return header.join('\n');
}

export async function pruneCrashReports(
  crashDir: string,
  retained = CRASH_REPORTS_RETAINED,
): Promise<void> {
  try {
    const entries = await fsp.readdir(crashDir);
    const crashFiles = entries.filter((name) => /^crash-.*\.log$/.test(name)).sort();
    if (crashFiles.length <= retained) {
      return;
    }
    const toRemove = crashFiles.slice(0, crashFiles.length - retained);
    await Promise.all(
      toRemove.map((name) => fsp.unlink(path.join(crashDir, name)).catch(() => undefined)),
    );
  } catch {
    // Ignore directory read/prune errors
  }
}

export async function writeHostCrashReport(
  dataDir: string,
  ctx: HostFailureContext,
  now = new Date(),
): Promise<string | null> {
  const crashDir = path.join(dataDir, 'crash-reports');
  const content = renderHostCrashReport(ctx, now);
  try {
    await fsp.mkdir(crashDir, { recursive: true, mode: 0o700 });
    let reportPath = path.join(crashDir, crashReportFileName(now));
    try {
      await fsp.writeFile(reportPath, content, { encoding: 'utf8', mode: 0o600, flag: 'wx' });
    } catch (err) {
      const code = (err as NodeJS.ErrnoException).code;
      if (code !== 'EEXIST') {
        throw err;
      }
      const suffix = crypto.randomBytes(4).toString('hex');
      reportPath = path.join(crashDir, crashReportFileName(now, suffix));
      await fsp.writeFile(reportPath, content, { encoding: 'utf8', mode: 0o600, flag: 'wx' });
    }
    if (process.platform !== 'win32') {
      await fsp.chmod(reportPath, 0o600).catch(() => undefined);
    }
    await pruneCrashReports(crashDir, CRASH_REPORTS_RETAINED);
    return reportPath;
  } catch (err) {
    process.stderr.write(`[agistack-desktop] failed to write crash report: ${String(err)}\n`);
    return null;
  }
}

const AUTO_RETRY_COOLDOWN_MS = 60_000;

interface RecoveryCopy {
  readonly startupTitle: string;
  readonly runtimeTitle: string;
  readonly startupMessage: string;
  readonly runtimeMessage: string;
  readonly summaryLabel: string;
  readonly logSavedAt: (reportPath: string) => string;
  readonly logHint: string;
  readonly buttons: [string, string, string, string];
  readonly revealedNote: (reportPath: string) => string;
  readonly writeFailedNote: string;
  readonly safeModeFailedNote: string;
  readonly retryFailedNote: string;
}

function isChineseLocale(locale?: string): boolean {
  return Boolean(locale && /^zh\b/i.test(locale.trim()));
}

function recoveryCopy(locale?: string): RecoveryCopy {
  if (isChineseLocale(locale)) {
    return {
      startupTitle: 'AGI Stack 启动失败',
      runtimeTitle: 'AGI Stack 本地服务意外停止',
      startupMessage: '本地运行环境未能正常启动。你可以重试，或在安全模式下启动以禁用外部插件。',
      runtimeMessage: '本地运行环境已停止。你可以重新启动，或打开安全模式排查外部插件问题。',
      summaryLabel: '原因',
      logSavedAt: (reportPath) => `详细诊断报告已保存至：${reportPath}`,
      logHint: '完整脱敏日志可通过“导出 / 查看日志”打开。',
      buttons: ['重试', '安全模式重启（禁用外部插件）', '导出 / 查看日志', '退出'],
      revealedNote: (reportPath) => `已在文件夹中显示日志：${reportPath}`,
      writeFailedNote: '无法将崩溃诊断报告写入磁盘。',
      safeModeFailedNote: '安全模式重启失败。你可以重试、导出日志或退出。',
      retryFailedNote: '重试失败。建议尝试“安全模式重启”以禁用外部插件。',
    };
  }
  return {
    startupTitle: 'AGI Stack Failed to Start',
    runtimeTitle: 'AGI Stack Stopped Unexpectedly',
    startupMessage:
      'The local AGI Stack runtime could not start. You can retry or restart in Safe Mode.',
    runtimeMessage:
      'The local AGI Stack runtime stopped unexpectedly. You can restart now or use Safe Mode.',
    summaryLabel: 'Reason',
    logSavedAt: (reportPath) => `Diagnostic report saved to: ${reportPath}`,
    logHint: 'Full redacted logs are available via "Export / Reveal Logs".',
    buttons: [
      'Retry',
      'Restart in Safe Mode (Disable External Plugins)',
      'Export / Reveal Logs',
      'Quit',
    ],
    revealedNote: (reportPath) => `Crash logs revealed at: ${reportPath}`,
    writeFailedNote: 'Unable to write crash report to disk.',
    safeModeFailedNote: 'Restart in Safe Mode failed. You can retry, export logs, or quit.',
    retryFailedNote: 'Retry failed. Try restarting in Safe Mode to disable external plugins.',
  };
}

function formatDialogDetail(
  ctx: HostFailureContext,
  reportPath: string | null,
  copy: RecoveryCopy,
  statusNote?: string,
): string {
  const secrets = ctx.secretsToRedact ?? [];
  const parts: string[] = [];
  if (statusNote) {
    parts.push(statusNote);
  }
  parts.push(`${copy.summaryLabel}: ${redactSecrets(ctx.errorMessage, secrets)}`);
  if (reportPath) {
    parts.push(copy.logSavedAt(reportPath));
  }
  if (ctx.recentLogs.length > 0) {
    parts.push(copy.logHint);
  }
  const joined = parts.join('\n');
  return joined.length > 1000 ? `${joined.slice(0, 997)}...` : joined;
}

export class HostRecoveryController {
  private readonly deps: HostRecoveryDeps;
  private active = false;
  private lastAutoRetryAtMs: number | null = null;

  constructor(deps: HostRecoveryDeps) {
    this.deps = deps;
  }

  get isActive(): boolean {
    return this.active;
  }

  async handleFailure(ctx: HostFailureContext): Promise<RecoveryAction | 'ignored'> {
    if (this.active) {
      return 'ignored';
    }
    this.active = true;

    const getNow = this.deps.now ?? (() => new Date());
    let currentCtx = ctx;
    const nowDate = getNow();
    let reportPath = await writeHostCrashReport(this.deps.dataDir, currentCtx, nowDate);
    let statusNote: string | undefined;

    try {
      const canSilentRetry =
        this.deps.autoRetryRuntimeOnce === true &&
        currentCtx.phase === 'runtime' &&
        (this.lastAutoRetryAtMs === null ||
          nowDate.getTime() - this.lastAutoRetryAtMs >= AUTO_RETRY_COOLDOWN_MS);
      if (canSilentRetry) {
        this.lastAutoRetryAtMs = nowDate.getTime();
        try {
          await this.deps.stopHost().catch(() => undefined);
          await this.deps.restartHost({ disableExternalPlugins: currentCtx.safeMode });
          return 'retry';
        } catch (autoRetryErr) {
          currentCtx = {
            ...currentCtx,
            phase: 'startup',
            errorMessage: String(autoRetryErr),
            recentLogs: this.deps.getRecentLogs ? this.deps.getRecentLogs() : currentCtx.recentLogs,
          };
          reportPath = await writeHostCrashReport(this.deps.dataDir, currentCtx, getNow());
        }
      }

      while (true) {
        const copy = recoveryCopy(this.deps.locale?.());
        const title = currentCtx.phase === 'startup' ? copy.startupTitle : copy.runtimeTitle;
        const message = currentCtx.phase === 'startup' ? copy.startupMessage : copy.runtimeMessage;

        const result = await this.deps.showMessageBox({
          type: 'error',
          title,
          message,
          detail: formatDialogDetail(currentCtx, reportPath, copy, statusNote),
          buttons: copy.buttons,
          defaultId: RECOVERY_BUTTON_INDEX.RETRY,
          cancelId: RECOVERY_BUTTON_INDEX.QUIT,
          noLink: true,
        });

        if (result.response === RECOVERY_BUTTON_INDEX.EXPORT_LOGS) {
          if (!reportPath || !fs.existsSync(reportPath)) {
            reportPath = await writeHostCrashReport(this.deps.dataDir, currentCtx, getNow());
          }
          if (reportPath) {
            await this.deps.revealPath(reportPath);
            statusNote = copy.revealedNote(reportPath);
          } else {
            statusNote = copy.writeFailedNote;
          }
          continue;
        }

        if (result.response === RECOVERY_BUTTON_INDEX.QUIT) {
          await this.deps.stopHost().catch(() => undefined);
          this.deps.quitApp(currentCtx.phase === 'startup' ? 1 : 0);
          return 'quit';
        }

        const disableExternalPlugins = result.response === RECOVERY_BUTTON_INDEX.SAFE_MODE;
        try {
          await this.deps.stopHost().catch(() => undefined);
          await this.deps.restartHost({ disableExternalPlugins });
          return disableExternalPlugins ? 'safe-mode' : 'retry';
        } catch (restartErr) {
          currentCtx = {
            ...currentCtx,
            phase: 'startup',
            safeMode: disableExternalPlugins,
            errorMessage: String(restartErr),
            recentLogs: this.deps.getRecentLogs ? this.deps.getRecentLogs() : currentCtx.recentLogs,
          };
          reportPath = await writeHostCrashReport(this.deps.dataDir, currentCtx, getNow());
          statusNote = disableExternalPlugins ? copy.safeModeFailedNote : copy.retryFailedNote;
        }
      }
    } finally {
      this.active = false;
    }
  }
}
