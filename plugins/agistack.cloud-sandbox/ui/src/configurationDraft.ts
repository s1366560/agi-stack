import type { CloudSandboxStatusDto } from '@agistack/cloud-sandbox-contracts/generated/CloudSandboxStatusDto';

export const draftLabels = {
  activeProvider: 'cloudSandbox.activeProviderLabel',
  lifecycle: 'cloudSandbox.lifecycleLabel',
  persistenceMode: 'cloudSandbox.persistenceModeLabel',
  idleTimeout: 'cloudSandbox.idleTimeoutLabel',
  allowInternet: 'cloudSandbox.allowInternet',
  cubeApiUrl: 'cloudSandbox.cubeUrlLabel',
  cubeTemplate: 'cloudSandbox.cubeTemplateLabel',
  cubeDomain: 'cloudSandbox.cubeDomainLabel',
  cubeProxyIp: 'cloudSandbox.cubeProxyIpLabel',
  cubeProxyPort: 'cloudSandbox.cubeProxyPortLabel',
  dockerImage: 'cloudSandbox.dockerImageLabel',
} as const;

export type DraftField = keyof typeof draftLabels;
type Value = string | number | boolean;
export type Draft = Partial<Record<DraftField, Value>> & { base?: string };

export function ordinary(value: unknown): value is Value {
  return typeof value === 'number' || typeof value === 'boolean' ||
    (typeof value === 'string' && !/[@?#]/.test(value));
}

// Local change detection only. Never persist a status response, credentials,
// or a digest of a sensitive URL. An unverifiable target requires comparison.
export function configurationBase(st: CloudSandboxStatusDto) {
  const fields = [
    st.active_provider, st.lifecycle, st.persistence_mode, Number(st.idle_timeout_secs),
    st.allow_internet_access, st.cubesandbox_api_url, st.cubesandbox_domain,
    st.cubesandbox_proxy_node_ip, st.cubesandbox_proxy_port, st.cubesandbox_template_id,
    st.docker_image, st.cubesandbox_has_api_key, st.fallback_enabled, st.fallback_provider,
  ];
  if (fields.some(field => typeof field === 'string' && !ordinary(field))) return '';
  let checksum = 0xcbf29ce484222325n;
  const body = JSON.stringify(fields);
  for (let i = 0; i < body.length; i++) {
    checksum = BigInt.asUintN(64, (checksum ^ BigInt(body.charCodeAt(i))) * 0x100000001b3n);
  }
  return checksum.toString(16);
}

export function readDraft(value: string): Draft {
  if (!value) return {};
  try {
    const data = JSON.parse(value);
    const draft: Draft = {};
    if ('base' in data) draft.base = typeof data.base === 'string' && /^[0-9a-f]{1,16}$/.test(data.base) ? data.base : '';
    for (const field of Object.keys(draftLabels) as DraftField[]) {
      if (ordinary(data[field])) draft[field] = data[field];
    }
    return draft;
  } catch {
    return {};
  }
}
