import type { ScheduleTiming } from '@agistack/orchestration-contracts/generated/ScheduleTiming';
import type { OrchestrationTranslator } from './locale';

type Kind = ScheduleTiming['kind'];
export type Form = {
  title: string;
  prompt: string;
  kind: Kind;
  specValue: string;
  timeZone: string;
  session: string;
};

export const defaultTime: Record<Kind, string> = {
  after: '60',
  at: '',
  every: '300',
  daily: '09:00',
  weekly: '1,3,5@09:00',
  cron: '0 9 * * 1-5',
  rrule: 'WEEKLY@09:00',
};
export const kinds = Object.keys(defaultTime) as Kind[];
export const initial: Form = {
  title:'', prompt:'', session:'', kind:'every', specValue:defaultTime.every,
  timeZone:Intl.DateTimeFormat().resolvedOptions().timeZone,
};

// Persist only ordinary text. URLs, command options and key assignments stay in memory.
export function plainInstruction(text:string) {
  return /^[\p{L}\p{M}\p{N} \n，。！？、；“”‘’（）,.!?]*$/u.test(text) &&
    !/^\s*bearer\s/im.test(text);
}
export function ordinaryFields({title, kind, specValue, timeZone, session, prompt}:Form) {
  if (/(?:[=\\/?&@]|--\w|^\s*bearer\s)/i.test(title) ||
    !/^[\w*,.:+@? /#-]*$/.test(specValue) || specValue.includes('//') ||
    !/^[\w+./-]*$/.test(timeZone) || timeZone.includes('//') ||
    /[=\\/?&@]/.test(session)) return '';
  return JSON.stringify({title,kind,specValue,timeZone,session,prompt:plainInstruction(prompt)?prompt:undefined});
}

export function readSchedule(raw:string):Form {
  if (!raw) return initial;
  try {
    const {title,kind,specValue,timeZone,session='',prompt=''}=JSON.parse(raw);
    const form={title,kind,specValue,timeZone,session,prompt:typeof prompt==='string'&&plainInstruction(prompt)?prompt:''};
    if (kinds.includes(kind) && [title,specValue,timeZone,session].every(s=>typeof s==='string') &&
      ordinaryFields(form)) return form;
  } catch { /* Ignore damaged local drafts. */ }
  return initial;
}

export function weekdays(value:string): number[] | null {
  if (value === '') return [];
  if (!/^[1-7](,[1-7])*$/.test(value)) return null;
  const days=value.split(',').map(Number);
  return new Set(days).size===days.length ? days : null;
}

export function timing({kind,specValue}:Form):ScheduleTiming | null {
  const value=specValue.trim();
  if (kind==='after' || kind==='every') {
    const seconds=Number(value);
    return /^\d+$/.test(value) && Number.isSafeInteger(seconds) && seconds <= 4294967295 &&
      seconds >= (kind==='every'?60:1) ? {kind,seconds} : null;
  }
  if (kind==='at') return value ? {kind,timestamp:value} : null;
  if (kind==='cron') return value.split(/\s+/).length===5 ? {kind,expression:value} : null;
  const parts=value.split('@');
  const time=parts.at(-1) ?? '';
  if (!/^([01]\d|2[0-3]):[0-5]\d(:[0-5]\d)?$/.test(time)) return null;
  if (kind==='daily') return parts.length===1 ? {kind,time} : null;
  if (parts.length!==2) return null;
  if (kind==='weekly') {
    const days=weekdays(parts[0]);
    return days?.length ? {kind,time,weekdays:days} : null;
  }
  const frequency=parts[0].toLowerCase();
  return ['daily','weekly','monthly'].includes(frequency) ? {kind,frequency,time} : null;
}

export function timeError(kind:Kind,tr:OrchestrationTranslator) {
  if(kind==='after' || kind==='every') {
    const minimum=kind==='after'?1:60;
    return tr('orchestration.invalidSeconds', { minimum });
  }
  if(kind==='weekly') return tr('orchestration.invalidWeekday');
  if(kind==='cron') return tr('orchestration.invalidCron');
  if(kind==='at') return tr('orchestration.futureDate');
  return tr('orchestration.invalidTime');
}
