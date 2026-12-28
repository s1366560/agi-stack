import type { ScheduleTiming } from '@agistack/orchestration-contracts/generated/ScheduleTiming';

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

export function timeError(kind:Kind,zh:boolean) {
  if(kind==='after' || kind==='every') {
    const minimum=kind==='after'?1:60;
    return zh ? '请输入 '+minimum+' 至 4294967295 之间的整数秒。'
      : 'Enter a whole number of seconds from '+minimum+' to 4294967295.';
  }
  if(kind==='weekly') return zh?'请至少选择一个有效的星期，并填写时间。':'Select a valid weekday and enter a time.';
  if(kind==='cron') return zh?'需要五段 Cron 表达式。':'Enter a five-field cron expression.';
  if(kind==='at') return zh?'请选择未来的日期和时间。':'Choose a future date and time.';
  return zh?'请输入有效时间，如 09:00。':'Enter a valid time such as 09:00.';
}
