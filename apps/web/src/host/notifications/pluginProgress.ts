import type { PluginTaskDto } from '@/generated/PluginTaskDto';

export const inProgress = (task: PluginTaskDto) => task.status === 'pending' || task.status === 'running';

/** A submission starts before the queue has an ID. Once accepted, only that
 * receipt can finish it. A spec can become a plugin ID after inspection. */
export class PluginProgress {
  private reservations = new Map<string,string>();
  private aliases = new Map<string,string>();
  private records = new Map<string,PluginTaskDto>();
  private listeners = new Set<()=>void>();
  private revision = 0;

  subscribe = (fn:()=>void) => {
    this.listeners.add(fn);
    return () => { this.listeners.delete(fn); };
  };
  snapshot = () => this.revision;
  private change() {
    this.revision++;
    this.listeners.forEach(fn=>fn());
  }
  receipt = (id:string) => this.records.get(id);
  lookup(id:string, spec?:string) {
    return this.active().find(row=>row.plugin_id===id || (!!spec && row.spec===spec));
  }
  active() {
    return Array.from(this.records.values()).filter(inProgress);
  }
  all() {
    return Array.from(this.records.values()).sort((a, b) => b.created_at_ms - a.created_at_ms);
  }
  locked(id:string,spec?:string) {
    return this.reservations.has(id) || !!this.lookup(id,spec);
  }
  reserve(id:string,spec:string) {
    if (this.locked(id,spec)) return;
    this.reservations.set(id,spec);
    this.change();
    return () => {
      this.reservations.delete(id);
      this.change();
    };
  }
  reserveBatch(ids:string[]) {
    if (ids.some(id=>this.locked(id))) return;
    const releases=ids.map(id=>this.reserve(id,id));
    return () => releases.forEach(release=>release?.());
  }
  private normalize(task: PluginTaskDto): PluginTaskDto {
    for (const [id, spec] of this.reservations) {
      if (spec && (task.spec === spec || task.plugin_id === spec)) this.aliases.set(task.id, id);
    }
    const id = this.aliases.get(task.id);
    return id && (task.plugin_id === task.spec || !task.plugin_id) ? { ...task, plugin_id: id } : task;
  }
  applyEvent(task: PluginTaskDto): boolean {
    if (!task.id) return false;
    const previous = this.records.get(task.id);
    if (previous) {
      if (!inProgress(previous)) return false;
      if (inProgress(task)) {
        const prevRank = previous.status === 'running' ? 1 : 0;
        const nextRank = task.status === 'running' ? 1 : 0;
        if (nextRank < prevRank) return false;
        if (nextRank === prevRank) {
          if (task.progress < previous.progress) return false;
          if (task.progress === previous.progress && task.lines.length < previous.lines.length) {
            return false;
          }
        }
      }
    }
    this.records.set(task.id, this.normalize(task));
    this.change();
    return true;
  }
  accept(tasks:PluginTaskDto[],snapshot:boolean) {
    const next = snapshot ? new Map<string,PluginTaskDto>() : new Map(this.records);
    for (const task of tasks) {
      if (!task.id) continue;
      const previous = this.records.get(task.id);
      if (previous && (!inProgress(previous) || (!snapshot && inProgress(task)))) {
        next.set(task.id,previous);
        continue;
      }
      next.set(task.id, this.normalize(task));
    }
    if (snapshot) for (const id of this.aliases.keys()) if (!next.has(id)) this.aliases.delete(id);
    this.records=next;
    this.change();
  }
}
