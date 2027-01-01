// Exercise an additive, authenticated guest-only operation on a signed patch.
// Returning the marker requires observing the projected request in Wasm.
import assert from 'node:assert/strict';

const path = '/guest/delivery';
export const publicGrant = 'route:register:' + path;
export const projectsInputs = id => ['agent-runtime', 'evals'].includes(id);

export function publicManifest(id, text) {
  if (!projectsInputs(id)) return text;
  const changed = text.replace(/^(\s*)"route:register:/m, '$1"' + publicGrant + '",\n    "route:register:');
  assert.notEqual(changed, text);
  return changed + `
[[routes]]
method = "POST"
path = "${path}"
auth = "required"
permission = "agistack.${id}:${id === 'agent-runtime' ? 'write' : 'read'}"
request_schema = { x-agistack-public-input = { body = ["public_count"], query = ["public_unit"], headers = ["accept-language"] } }
`;
}

export function publicProbe(id, version) {
  if (!projectsInputs(id)) return null;
  return `if req.relative_path == "${path}" {
      let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
      let visible = body == serde_json::json!({"public_count":7})
          && req.query.len() == 1 && req.headers.len() == 1
          && req.query.get("public_unit").map(String::as_str) == Some("ms")
          && req.headers.get("accept-language").map(String::as_str) == Some("fr")
          && req.full_path == "/api/v1/p/agistack.${id}${path}";
      return Ok(agistack_plugin_sdk::PluginHttpResponse {
          status: if visible {200} else {422}, headers: Default::default(),
          body: b"agistack.${id}@${version}".to_vec(),
      });
  }`;
}

export async function probeInputs(host, auth, manifest, version, patched) {
  const response = await host.request('POST', '/api/v1/p/' + manifest.id + path, {
    auth, query:{public_unit:'ms', other:'omitted'},
    headers:{'accept-language':'fr', 'x-internal-test':'omitted'},
    json:{public_count:7, other:'omitted'},
  });
  if (patched) {
    assert.equal(response.status, 200, manifest.id + ' public input projection');
    assert.equal(response.text, manifest.id + '@' + version);
  } else {
    assert.equal(response.status, 404, manifest.id + ' unregistered operation');
  }
  return response.status;
}
