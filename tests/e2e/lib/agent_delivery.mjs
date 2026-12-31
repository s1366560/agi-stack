import assert from 'node:assert/strict';

// The signed Agent advertises current-turn result IDs, newest first. Only
// scripted success cases call this after checking the expected tool results.
export function reportDelivered(body, id, count = 1) {
  const tool = body.tools?.find(entry => entry.function?.name === 'report_delivery');
  const ids = tool?.function.parameters.properties.evidence.items.enum;
  assert.ok(ids?.length >= count, 'expected delivery evidence from the private Agent');
  const evidence = ids.slice(0, count);
  return {toolCalls:[{id, name:'report_delivery', arguments:{outcome:'delivered', evidence, remaining:''}}]};
}
