import type { BotCapabilities } from '@agistack/bot-contracts/generated/BotCapabilities';
import type { BotDefinition } from '@agistack/bot-contracts/generated/BotDefinition';

export function availableAgent(target: string, catalog: BotCapabilities) {
  if (!catalog.targets.includes(target)) return false;
  if (target.startsWith('agent:')) return true;
  if (!target.startsWith('acp:')) return false;
  const ep = catalog.endpoints?.find(row => row.target === target);
  return !!ep?.binding && ep.available !== false && ['local_stdio', 'docker_stdio'].includes(ep.transport);
}

export function addedDelegations(base: BotDefinition, value: BotDefinition) {
  return value.targets.filter(target => {
    if (!target.startsWith('agent:') && !target.startsWith('acp:')) return false;
    if (!base.targets.includes(target)) return true;
    const prior = base.acp_grants?.find(g => g.target === target);
    const next = value.acp_grants?.find(g => g.target === target);
    return !!next && (!prior || next.binding !== prior.binding || next.transport !== prior.transport ||
      (next.allow_network && !prior.allow_network) ||
      (next.workspace !== 'none' && next.workspace !== prior.workspace && prior.workspace !== 'changes'));
  });
}

export function canDelegate(value: BotDefinition, target: string, catalog: BotCapabilities) {
  if (!availableAgent(target, catalog)) return false;
  if (target.startsWith('agent:')) return true;
  const ep = catalog.endpoints?.find(e => e.target === target);
  if (!ep) return false;
  const grant = value.acp_grants?.find(g => g.target === target);
  if (ep.transport === 'local_stdio') return !grant;
  return !!grant && grant.transport === ep.transport && grant.binding === ep.binding &&
    (!grant.allow_network || ep.allow_network) &&
    (grant.workspace === 'none' || grant.workspace === ep.workspace ||
      (grant.workspace === 'read' && ep.workspace === 'changes'));
}
