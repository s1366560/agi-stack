import type { TeamTaskDto } from '@agistack/plugin-contracts/generated/TeamTaskDto';

// The projection represents dependency waits as pending + prerequisite IDs.
// Keep the original lineage for the detail view, even after a dependency closes.
export function boardTasks(tasks: TeamTaskDto[]) {
  const completed = new Set(tasks.filter(task => task.status === 'completed').map(task => task.id));
  return tasks.map(task => {
    if (task.status !== 'pending') return task;
    const unmet = task.blocked_by.filter(id => !completed.has(id));
    return unmet.length ? { ...task, status: 'blocked', blocked_by: unmet } : task;
  });
}
