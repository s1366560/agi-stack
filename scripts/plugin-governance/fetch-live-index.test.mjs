import assert from 'node:assert/strict';
import test from 'node:test';
import { fetchLiveIndex } from './fetch-live-index.mjs';

test('live index bootstrap falls back only on v3 index 404/410, never on signature or transport failure', async () => {
  const requests = [];
  function fetchMock(status, signature = 200) {
    return (url) => {
      requests.push(url);
      if (url.endsWith('.sig')) return new Response('{}', { status: signature });
      const version = url.includes('/v3/') ? 3 : 2;
      return new Response(JSON.stringify({ version }), { status: version === 3 ? status : 200 });
    };
  }
  assert.equal(JSON.parse((await fetchLiveIndex(fetchMock(404))).index).version, 2);
  assert.equal(JSON.parse((await fetchLiveIndex(fetchMock(410))).index).version, 2);
  requests.length = 0;
  assert.equal(JSON.parse((await fetchLiveIndex(fetchMock(200))).index).version, 3);
  await assert.rejects(fetchLiveIndex(fetchMock(503)), /503/);
  await assert.rejects(fetchLiveIndex(fetchMock(200, 404)), /sig returned 404/);
  assert.ok(requests.every(url => url.includes('/v3/')));
});
