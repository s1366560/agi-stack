import type { SessionSummaryDto } from '@agistack/plugin-contracts/generated/SessionSummaryDto';

// Pure SDK subpath so independently updated plugins can bundle this formatter
// without requiring new runtime exports from the host.
type Summary = Pick<SessionSummaryDto,'title' | 'created_at_ms'>;

export function sessionTitle(id:string, summary?: Summary) {
  const title = typeof summary?.title === 'string' ? summary.title.trim() : '';
  return title === id ? '' : title;
}

/**
 * Always pass the complete navigation snapshot, before filtering or paging.
 * Creation times survive pinning and renames. Include named rows in tie breaks
 * so naming one conversation doesn't rename another from the same second.
 */
export function sessionNames(
  sessions:readonly string[], summaries:Readonly<Record<string,Summary>>, locale:string,
) {
  const base = locale.startsWith('zh') ? '新对话' : 'New chat';
  const clock = (id:string) => {
    const ms = summaries[id]?.created_at_ms;
    if (!(ms > 0)) return '';
    const time = new Date(ms);
    if (!Number.isFinite(time.getTime())) return '';
    return [time.getHours(),time.getMinutes(),time.getSeconds()].map(n => String(n).padStart(2,'0')).join(':');
  };
  const groups = new Map<string,string[]>();
  for (const id of new Set(sessions)) {
    const key = clock(id);
    const group = groups.get(key);
    if (group) group.push(id);
    else groups.set(key,[id]);
  }
  const labels = new Map<string,string>();
  for (const [time,group] of groups) {
    if (group.length > 1) group.sort((a,b) =>
      (summaries[a]?.created_at_ms || 0) - (summaries[b]?.created_at_ms || 0) || (a < b ? -1 : a > b ? 1 : 0));
    group.forEach((id,index) => {
      const number = group.length > 1 || !time ? ' '+(index+1) : '';
      labels.set(id, sessionTitle(id,summaries[id]) || base + number + (time ? ' · '+time : ''));
    });
  }
  return (id:string | null) => id ? labels.get(id) ?? (sessionTitle(id,summaries[id]) || base) : base;
}
