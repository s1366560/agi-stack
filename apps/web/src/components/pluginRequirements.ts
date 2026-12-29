import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { PluginInspectDto } from '@/generated/PluginInspectDto';

export function desktopOnly(platforms: readonly string[] | undefined, profile?:string) {
  return !!profile && profile!=='desktop' && platforms?.length===1 && platforms[0]==='desktop';
}

export function missingDependencies(report:PluginInspectDto,installed?:readonly InstalledPluginDto[]) {
  if (!installed || !report.dependencies?.length) return [];
  const names = new Set(installed.flatMap(row => [row.id, ...(row.provides ?? [])]));
  return report.dependencies.filter(target=>!names.has(target));
}
