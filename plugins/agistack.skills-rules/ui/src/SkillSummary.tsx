import { useEffect, useState } from 'react';
import type { SkillSummaryDto } from '@agistack/skills-rules-contracts/generated/SkillSummaryDto';
import { useSkillWorkspace } from './SkillsProvider';
import { createSkillsT } from './locale';

type Workspace = NonNullable<ReturnType<typeof useSkillWorkspace>>;

export function SkillSummary({workspace, open}: {workspace: Workspace; open: () => void}) {
  const {owner, skillsRevision, locale, text} = workspace;
  const tr = createSkillsT(locale);
  const [attempt, setAttempt] = useState(0);
  const [loaded, setLoaded] = useState<{
    owner: Workspace['owner']; revision: number; attempt: number;
    count?: {enabled: number; total: number};
  }>();
  useEffect(() => {
    let active = true;
    const request = {owner, revision:skillsRevision, attempt};
    void owner.sdk.routes.fetch<SkillSummaryDto[]>('/skills').then(rows => {
      if (!Array.isArray(rows) || rows.some(row=>typeof row?.enabled !== 'boolean')) throw Error();
      if (active) setLoaded({...request, count:{enabled:rows.filter(row=>row.enabled).length,total:rows.length}});
    }).catch(() => { if (active) setLoaded(request); });
    return () => { active = false; };
  }, [owner, skillsRevision, attempt]);
  const result = loaded?.owner === owner && loaded.revision === skillsRevision && loaded.attempt === attempt ? loaded : undefined;
  return <section className="card">
    <div className="card-title" style={{flexWrap:'wrap'}}>
      <span className="card-title-left">{tr('skillsTitle')}</span>
      {result?.count && <span className="count-badge">{tr('enabledSummary',result.count)}</span>}
      <button type="button" className="btn sm" onClick={open}>{tr('openSkills')}</button>
    </div>
    {result && !result.count && <div role="status">
      {tr('summaryUnavailable')} <button type="button" className="btn ghost sm" onClick={()=>setAttempt(n=>n+1)}>{text.refresh}</button>
    </div>}
  </section>;
}
