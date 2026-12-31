// Fetch only. Each caller verifies the detached signature before using either file.
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

export async function fetchLiveIndex(request = fetch) {
  const base = 'https://s1366560.github.io/agi-stack';
  const get = (url) => request(url, { signal: AbortSignal.timeout(30000) });
  for (const version of [3, 2]) {
    const url = `${base}/v${version}/index.json`;
    const response = await get(url);
    // Bootstrap existing markets only. Never retry an invalid v3 payload or signature as v2.
    if (version === 3 && [404, 410].includes(response.status)) continue;
    if (!response.ok) throw new Error(`${url} returned ${response.status}`);
    const index = Buffer.from(await response.arrayBuffer());
    if (JSON.parse(index.toString('utf8')).version !== version) throw new Error(`Wrong version at ${url}`);
    const signature = await get(`${url}.sig`);
    if (!signature.ok) throw new Error(`${url}.sig returned ${signature.status}`);
    return { index, sig: Buffer.from(await signature.arrayBuffer()) };
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { index, sig } = await fetchLiveIndex();
  writeFileSync(join(process.argv[2], 'index.json'), index);
  writeFileSync(join(process.argv[2], 'index.json.sig'), sig);
}
