// Fixed operator code executed only in the pinned, network-disabled runsc guest.
// Keep the module import warm for a trial, but never reuse a conversation.
import { readFileSync } from "node:fs"
import { createInterface } from "node:readline"
import {
  createAgentSession, createExtensionRuntime, ModelRuntime, SessionManager, SettingsManager,
} from "/opt/pi/node_modules/@earendil-works/pi-coding-agent/dist/index.js"

const pkg = JSON.parse(readFileSync("/opt/pi/node_modules/@earendil-works/pi-coding-agent/package.json"))
if (pkg.version !== "1.10.0" || process.versions.node !== "22.23.3") process.exit(1)
const cwd = "/app"
const agentDir = "/tmp/pi-agent"
const receipt = "Action submitted. End this turn now."

function resources() {
  return {
    getExtensions: () => ({extensions: [], errors: [], runtime: createExtensionRuntime()}),
    getSkills: () => ({skills: [], diagnostics: []}),
    getPrompts: () => ({prompts: [], diagnostics: []}),
    getThemes: () => ({themes: [], diagnostics: []}),
    getAgentsFiles: () => ({agentsFiles: []}),
    getSystemPrompt: () => undefined,
    getSystemPromptSource: () => undefined,
    getAppendSystemPrompt: () => [],
    getAppendSystemPromptSources: () => [],
    extendResources: () => {},
    reload: async () => {},
  }
}

async function run({model: id, prompt, tools}) {
  const runtime = await ModelRuntime.create({authPath: agentDir + "/auth.json", modelsPath: agentDir + "/models.json"})
  runtime.registerProvider("platform", {
    api: "openai-completions", baseUrl: process.env.EVAL_RELAY_URL, apiKey: "$EVAL_RELAY_TOKEN",
    models: [{id, name: id, input: ["text"], reasoning: false, contextWindow: 128000,
      maxTokens: 2048, cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0},
      compat: {supportsDeveloperRole: false}}],
  })
  const model = runtime.getModel("platform", id)
  if (!model || model.provider !== "platform") throw Error("model")
  const names = tools.map(t => t.name)
  const customTools = tools.map(t => ({
    name: t.name, label: t.name, description: t.description, parameters: t.input_schema,
    executionMode: "sequential",
    async execute() { return {content: [{type: "text", text: receipt}], details: {}} },
  }))
  const {session} = await createAgentSession({
    cwd, agentDir, model, modelRuntime: runtime, thinkingLevel: "off",
    customTools, tools: names, resourceLoader: resources(),
    sessionManager: SessionManager.inMemory(cwd),
    settingsManager: SettingsManager.inMemory({
      compaction: {enabled: false},
      retry: {enabled: false, maxRetries: 0, provider: {maxRetries: 0}},
    }),
  })
  try {
    const active = session.getActiveToolNames()
    if (active.length !== names.length || active.some(n => !names.includes(n))) throw Error("tools")
    const calls = []
    let last
    session.subscribe(event => {
      if (event.type === "tool_execution_end") {
        calls.push({name: event.toolName, id: event.toolCallId, is_error: event.isError !== false})
      }
      if (event.type === "message_end" && event.message.role === "assistant") last = event.message
    })
    await session.prompt(prompt, {expandPromptTemplates: false})
    const text = last?.content.filter(c => c.type === "text").map(c => c.text).join("") ?? ""
    return {status: last?.stopReason === "stop" ? "done" : "stopped", final_text: text, tool_calls: calls}
  } finally {
    session.dispose()
  }
}

for await (const line of createInterface({input: process.stdin, terminal: false})) {
  try {
    const result = await run(JSON.parse(line))
    process.stdout.write(JSON.stringify({...result, agent: "pi", version: pkg.version}) + "\n")
  } catch {
    // SDK diagnostics may contain a prompt, arguments or provider credentials.
    process.stdout.write('{"status":"error"}\n')
  }
}
