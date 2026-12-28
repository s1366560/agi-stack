import { translateLocal } from './locale';

export type ResolveApprovalStatus = 'submitted' | 'not_submitted' | 'unconfirmed';

export interface ResolveApprovalOutcome {
  readonly status: ResolveApprovalStatus;
  readonly operationId?: string;
  readonly message?: string;
}

export interface AskUserCopy {
  readonly answerLabel: string;
  readonly answerPlaceholder: string;
  readonly awaitingReply: string;
  readonly submitting: string;
  readonly receivedStatus: string;
  readonly received: string;
  readonly notSubmittedStale: string;
  readonly notSubmittedDenied: string;
  readonly notSubmittedBlocked: string;
  readonly unconfirmed: string;
  readonly dismissNotice: string;
}

export function askUserCopy(locale: string): AskUserCopy {
  return {
    answerLabel: translateLocal('askUser.answerLabel', locale),
    answerPlaceholder: translateLocal('askUser.answerPlaceholder', locale),
    awaitingReply: translateLocal('askUser.awaitingReply', locale),
    submitting: translateLocal('askUser.submitting', locale),
    receivedStatus: translateLocal('askUser.receivedStatus', locale),
    received: translateLocal('askUser.received', locale),
    notSubmittedStale: translateLocal('askUser.notSubmittedStale', locale),
    notSubmittedDenied: translateLocal('askUser.notSubmittedDenied', locale),
    notSubmittedBlocked: translateLocal('askUser.notSubmittedBlocked', locale),
    unconfirmed: translateLocal('askUser.unconfirmed', locale),
    dismissNotice: translateLocal('chat.dismissNotice', locale),
  };
}

function readHttpStatus(err: unknown): number {
  if (!err || typeof err !== 'object' || !('status' in err)) return 0;
  const raw = (err as { status?: unknown }).status;
  return typeof raw === 'number' && Number.isFinite(raw) ? raw : 0;
}

export function classifyAskUserResolveError(
  err: unknown,
  locale: string,
): ResolveApprovalOutcome {
  const copy = askUserCopy(locale);
  const status = readHttpStatus(err);
  if (status === 401 || status === 403) {
    return { status: 'not_submitted', message: copy.notSubmittedDenied };
  }
  if (status === 400 || status === 404 || status === 409 || status === 422) {
    return { status: 'not_submitted', message: copy.notSubmittedStale };
  }
  return { status: 'unconfirmed', message: copy.unconfirmed };
}

export function isResolveApprovalOutcome(value: unknown): value is ResolveApprovalOutcome {
  if (!value || typeof value !== 'object' || !('status' in value)) return false;
  const status = (value as { status?: unknown }).status;
  return status === 'submitted' || status === 'not_submitted' || status === 'unconfirmed';
}
