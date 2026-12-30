// Reusable E2E harness helpers for compiled `agistack-admin-api` + `agistack-host` tests.

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import crypto from "node:crypto";
import http from "node:http";
import net from "node:net";

export async function allocatePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

export async function startMockS3Server() {
  const objects = new Map();
  const server = http.createServer((req, res) => {
    const urlPath = (req.url || "/").split("?")[0];
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      const body = Buffer.concat(chunks);
      const segments = urlPath.split("/").filter(Boolean);
      if (segments.length <= 1) {
        if (req.method === "GET") {
          res.writeHead(200, { "content-type": "application/xml" });
          res.end('<?xml version="1.0" encoding="UTF-8"?><ListBucketResult></ListBucketResult>');
          return;
        }
        res.writeHead(200, { "x-amz-request-id": "e2e-bucket-ok" });
        res.end();
        return;
      }
      const key = segments.slice(1).join("/");
      if (req.method === "PUT") {
        objects.set(key, body);
        res.writeHead(200, { etag: `"${crypto.createHash("md5").update(body).digest("hex")}"` });
        res.end();
        return;
      }
      if (req.method === "HEAD") {
        const hit = objects.get(key);
        if (!hit) { res.writeHead(404); res.end(); return; }
        res.writeHead(200, { "content-length": String(hit.length) });
        res.end();
        return;
      }
      if (req.method === "GET") {
        const hit = objects.get(key);
        if (!hit) { res.writeHead(404); res.end(); return; }
        res.writeHead(200, { "content-length": String(hit.length) });
        res.end(hit);
        return;
      }
      if (req.method === "DELETE") {
        objects.delete(key);
        res.writeHead(204);
        res.end();
        return;
      }
      res.writeHead(200);
      res.end();
    });
  });

  await new Promise((resolve, reject) => {
    server.on("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const addr = server.address();
  const port = typeof addr === "object" && addr ? addr.port : 0;
  return { server, port, url: `http://127.0.0.1:${port}` };
}

export async function startMockCubeSandboxServer(expectedApiKey) {
  const sandboxes = new Map([
    [
      "sbx-e2e-orphan-1",
      {
        sandboxID: "sbx-e2e-orphan-1",
        templateID: "tpl-python-312",
        state: "running",
        cpuCount: 2,
        memoryMB: 2048,
      },
    ],
  ]);
  const templates = [
    {
      templateID: "tpl-python-312",
      alias: "python-3.12",
      status: "ready",
      cpuCount: 2,
      memoryMB: 2048,
      diskSizeMB: 4096,
    },
  ];
  const terminatedIds = [];

  const server = http.createServer((req, res) => {
    const apiKey = req.headers["x-api-key"];
    const urlPath = (req.url || "/").split("?")[0];
    if (urlPath === "/health") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ status: "ok" }));
      return;
    }
    if (apiKey !== expectedApiKey) {
      res.writeHead(401, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: "unauthorized" }));
      return;
    }
    if (req.method === "GET" && urlPath === "/templates") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify(templates));
      return;
    }
    if (req.method === "GET" && urlPath === "/sandboxes") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify([...sandboxes.values()]));
      return;
    }
    if (req.method === "DELETE" && urlPath.startsWith("/sandboxes/")) {
      const id = decodeURIComponent(urlPath.slice("/sandboxes/".length));
      sandboxes.delete(id);
      terminatedIds.push(id);
      res.writeHead(204);
      res.end();
      return;
    }
    res.writeHead(404, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: "not_found" }));
  });

  await new Promise((resolve, reject) => {
    server.on("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const addr = server.address();
  const port = typeof addr === "object" && addr ? addr.port : 0;
  return { server, port, url: `http://127.0.0.1:${port}`, terminatedIds };
}

export function spawnLogged(cwd, bin, args, env, label) {
  const logs = [];
  const child = spawn(bin, args, {
    cwd,
    env: { ...process.env, ...env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  const push = (chunk) => {
    logs.push(chunk.toString("utf8"));
    if (logs.length > 200) logs.shift();
  };
  child.stdout?.on("data", push);
  child.stderr?.on("data", push);
  return { child, logs, label };
}

export async function stopChild(proc) {
  if (!proc || !proc.child || proc.child.exitCode !== null) return;
  proc.child.kill("SIGTERM");
  await new Promise((resolve) => {
    const timer = setTimeout(() => {
      if (proc.child.exitCode === null) proc.child.kill("SIGKILL");
      resolve();
    }, 4000);
    proc.child.once("exit", () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

export async function waitForHttpOk(url, proc, timeoutMs = 25000) {
  const deadline = Date.now() + timeoutMs;
  let lastError = "no response";
  while (Date.now() < deadline) {
    if (proc.child.exitCode !== null) {
      throw new Error(`${proc.label} exited early (${proc.child.exitCode}):\n${proc.logs.join("")}`);
    }
    try {
      const resp = await fetch(url);
      if (resp.ok) return;
      lastError = `HTTP ${resp.status}`;
    } catch (err) {
      lastError = err instanceof Error ? err.message : String(err);
    }
    await new Promise((r) => setTimeout(r, 200));
  }
  throw new Error(`Timed out waiting for ${proc.label} at ${url} (${lastError}):\n${proc.logs.join("")}`);
}

export async function apiJson(baseUrl, pathAndQuery, options = {}) {
  const headers = new Headers(options.headers || {});
  if (options.token) headers.set("authorization", `Bearer ${options.token}`);
  if (options.body !== undefined && !headers.has("content-type")) {
    headers.set("content-type", "application/json");
  }
  const resp = await fetch(`${baseUrl}${pathAndQuery}`, {
    method: options.method || "GET",
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
  });
  const text = await resp.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = { raw: text };
  }
  return { status: resp.status, headers: resp.headers, json, text };
}

export async function hostLogin(hostUrl, email, password, tenantId) {
  const res = await apiJson(hostUrl, "/api/v1/auth/login", {
    method: "POST",
    body: { email, password, tenant_id: tenantId },
  });
  assert.equal(res.status, 200, `Host login failed for ${email}: HTTP ${res.status} ${res.text}`);
  assert.ok(typeof res.json?.token === "string" && res.json.token.length > 0, "Host login must return token");
  return { ...res.json, access_token: res.json.token };
}

export async function adminLogin(adminUrl, email, password, tenantId = "tenant-alpha") {
  const res = await apiJson(adminUrl, "/admin/api/v1/auth/login", {
    method: "POST",
    body: { email, password, tenant_id: tenantId },
  });
  assert.equal(res.status, 200, `Admin login failed for ${email}: HTTP ${res.status} ${res.text}`);
  return res.json;
}

export async function mintWsAndConnect(hostUrl, token) {
  const ticketRes = await apiJson(hostUrl, "/api/v1/ws/ticket", { method: "POST", token });
  assert.equal(ticketRes.status, 200, `Mint WS ticket failed: ${ticketRes.text}`);
  const wsUrl =
    hostUrl.replace(/^http/, "ws") +
    `/api/v1/ws?ticket=${encodeURIComponent(ticketRes.json.ticket)}`;
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(wsUrl);
    const timer = setTimeout(() => {
      ws.close();
      reject(new Error("Timed out connecting WebSocket"));
    }, 5000);
    ws.addEventListener("open", () => { clearTimeout(timer); resolve(ws); });
    ws.addEventListener("error", (ev) => {
      clearTimeout(timer);
      reject(new Error(`WebSocket connection error: ${ev.type}`));
    });
  });
}

export async function expectWsRejectedOnCommand(ws, command, timeoutMs = 5000) {
  return new Promise((resolve, reject) => {
    const messages = [];
    let settled = false;
    const finish = (result) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve(result);
    };
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        ws.close();
        reject(new Error(`Expected WS close after revocation; messages=${JSON.stringify(messages)}`));
      }
    }, timeoutMs);
    ws.addEventListener("message", (ev) => messages.push(String(ev.data)));
    ws.addEventListener("close", (ev) => finish({ code: ev.code, reason: ev.reason, messages }));
    ws.send(JSON.stringify(command));
  });
}

export async function openSseAndReadConnected(hostUrl, token, topics = "e2e.*") {
  const controller = new AbortController();
  const resp = await fetch(
    `${hostUrl}/api/v1/events/stream?topics=${encodeURIComponent(topics)}`,
    { headers: { authorization: `Bearer ${token}` }, signal: controller.signal },
  );
  assert.equal(resp.status, 200, `SSE stream failed to open: HTTP ${resp.status}`);
  const reader = resp.body.getReader();
  const decoder = new TextDecoder();
  let buf = "";
  const deadline = Date.now() + 5000;
  while (Date.now() < deadline) {
    const { done, value } = await reader.read();
    if (done) throw new Error("SSE stream closed before connected event");
    buf += decoder.decode(value, { stream: true });
    if (buf.includes("connected")) return { reader, decoder, controller };
  }
  controller.abort();
  throw new Error(`Timed out waiting for SSE connected banner; got: ${buf}`);
}

export async function expectSseClosedWithoutLeaking(sse, forbiddenSubstring, timeoutMs = 20000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const remaining = Math.max(50, deadline - Date.now());
    const result = await Promise.race([
      sse.reader.read(),
      new Promise((_, reject) =>
        setTimeout(() => reject(new Error("SSE did not terminate before timeout")), remaining),
      ),
    ]);
    if (result.done) return;
    const chunk = sse.decoder.decode(result.value, { stream: true });
    assert.equal(
      chunk.includes(forbiddenSubstring),
      false,
      `Revoked SSE leaked forbidden payload: ${chunk}`,
    );
  }
  throw new Error("SSE did not close within deadline");
}

export async function mintAssetCookie(hostUrl, token) {
  const resp = await fetch(`${hostUrl}/api/v1/ui/boot-graph`, {
    headers: { authorization: `Bearer ${token}` },
  });
  assert.equal(resp.status, 200, `boot-graph failed: HTTP ${resp.status}`);
  const setCookie = resp.headers.get("set-cookie");
  assert.ok(setCookie, "Expected Set-Cookie header from /api/v1/ui/boot-graph");
  return setCookie.split(";")[0];
}

export async function issueChallenge(adminUrl, token, req) {
  const res = await apiJson(adminUrl, "/admin/api/v1/confirm-challenges", {
    method: "POST",
    token,
    body: req,
  });
  assert.equal(res.status, 200, `Challenge issuance failed: HTTP ${res.status} ${res.text}`);
  return res.json;
}
