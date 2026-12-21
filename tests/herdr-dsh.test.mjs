// herdr-dsh end to end, without a model: a fake `dsh` prints the documented
// headless `--json` events, a fake herdr socket records lifecycle reports, and
// the app is driven through its key input like a pane would drive it.
// Set HERDR_DSH_E2E_DSH to a real dsh binary to also run one turn through real
// dsh against a local mock OpenAI endpoint (still no model calls).
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile, chmod } from "node:fs/promises";
import { createServer } from "node:net";
import { createServer as createHttp } from "node:http";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { App, buildOverlay, parseArgs, parseJsonc, resolveDsh, resolveKey } from "../assets/herdr-dsh.mjs";

const SID = "session-11111111-2222-3333-4444-555555555555";

async function fakeDsh(dir) {
  // Records argv and stdin, then behaves per the prompt text.
  const file = join(dir, "dsh");
  await writeFile(file, `#!/usr/bin/env node
const fs = require("node:fs");
const args = process.argv.slice(2);
const input = fs.readFileSync(0, "utf8");
fs.appendFileSync(${JSON.stringify(join(dir, "calls.jsonl"))}, JSON.stringify({ args, input }) + "\\n");
const out = (o) => process.stdout.write(JSON.stringify(o) + "\\n");
if (input.includes("OWNED") && !fs.existsSync(${JSON.stringify(join(dir, "released"))})) {
  fs.writeFileSync(${JSON.stringify(join(dir, "released"))}, "");
  out({ type: "error", message: 'session "${SID}" is already owned by an active write handle' });
  process.exit(1);
}
out({ type: "session", sessionId: "${SID}", cwd: process.cwd() });
out({ type: "status", phase: "turn_start", turn: 1 });
out({ type: "tool_call", callId: "c1", tool: "bash", input: { command: "make check" } });
out({ type: "tool_result", callId: "c1", status: "completed", result: "ok\\n" });
if (input.includes("SLOW")) { setTimeout(() => {}, 60000); process.on("SIGINT", () => process.exit(130)); return; }
if (input.includes("FAIL")) {
  out({ type: "status", phase: "turn_end", turn: 1, reason: { kind: "error", error: { message: "402: Insufficient Balance" } } });
  process.exit(1);
}
out({ type: "text", text: "answer: " + input.trim().split("\\n").pop() });
out({ type: "status", phase: "step_end", turn: 1, step: 1, usage: { inputTokens: 10, outputTokens: 2, totalTokens: 12 } });
out({ type: "status", phase: "turn_end", turn: 1, reason: { kind: "completed" } });
out({ type: "final", sessionId: "${SID}", reason: { kind: "completed" }, text: "done" });
`);
  await chmod(file, 0o755);
  return file;
}

async function fakeHerdr(dir) {
  const path = join(dir, "herdr.sock");
  const reports = [];
  const server = createServer((socket) => {
    let buf = "";
    socket.on("data", (d) => {
      buf += d;
      if (buf.includes("\n")) { reports.push(JSON.parse(buf.trim())); socket.end("{\"result\":{}}\n"); }
    });
  });
  await new Promise((r) => server.listen(path, r));
  return { path, reports, close: () => new Promise((r) => server.close(r)) };
}

function screen() {
  const chunks = [];
  return { write: (s) => { chunks.push(s); return true; }, text: () => chunks.join("").replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "") };
}

const until = async (fn, ms = 5000) => {
  const end = Date.now() + ms;
  while (Date.now() < end) { if (await fn()) return; await new Promise((r) => setTimeout(r, 25)); }
  throw new Error("timed out");
};

async function setup(t, opts = {}) {
  const dir = await mkdtemp(join(tmpdir(), "herdr-dsh-"));
  const dsh = await fakeDsh(dir);
  const herdr = await fakeHerdr(dir);
  const hook = join(dir, "hook.cjs");
  await writeFile(hook, `const e = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
    console.log(JSON.stringify({ additionalContext: "progress:" + e.hook_event_name }));`);
  const env = {
    PATH: process.env.PATH, HOME: dir, XDG_STATE_HOME: join(dir, "state"), XDG_CONFIG_HOME: join(dir, "config"),
    HERDR_ENV: "1", HERDR_PANE_ID: "w9:p1", HERDR_SOCKET_PATH: herdr.path,
    HERDR_DSH_HOOK: JSON.stringify([process.execPath, hook]),
  };
  const out = screen();
  const app = new App({ prompt: [], dsh, permissionMode: "danger-full-access", ...opts }, { out, env });
  app.onExit = () => {};
  t.after(async () => { app.exit(0); await herdr.close(); await rm(dir, { recursive: true, force: true }); });
  const calls = async () => (await readFile(join(dir, "calls.jsonl"), "utf8").catch(() => "")).trim().split("\n").filter(Boolean).map(JSON.parse);
  const type = (text) => { app.onData(Buffer.from(text)); };
  return { dir, app, out, herdr, calls, type };
}

test("a turn runs headless dsh, reports to herdr, and the next turn resumes the session", async (t) => {
  const { app, out, herdr, calls, type } = await setup(t, { model: "mock/m1", effort: "high" });
  type("first task\r");
  await until(() => app.state === "idle" && app.queue.length === 0 && app.sessionId);
  type("second task\r");
  await until(async () => (await calls()).length === 2 && app.state === "idle");

  const [first, second] = await calls();
  assert.ok(first.args.includes("--json") && first.args.at(-1) === "-");
  assert.deepEqual(first.args.slice(0, 2), ["--profile", "headless"]);
  assert.ok(!first.args.includes("--session-id"), "a new session has no id yet");
  assert.equal(first.args[first.args.indexOf("--permission-mode") + 1], "danger-full-access");
  assert.equal(second.args[second.args.indexOf("--session-id") + 1], SID);
  // herdr-projects progress context rides in front of the prompt.
  assert.match(first.input, /progress:SessionStart[\s\S]*progress:UserPromptSubmit[\s\S]*first task$/);
  assert.match(second.input, /progress:UserPromptSubmit[\s\S]*second task$/);
  assert.doesNotMatch(second.input, /SessionStart/);

  const text = out.text();
  assert.match(text, /⎿ bash: make check/);
  assert.match(text, /answer: second task/);
  assert.match(text, /dsh ❯/);

  const params = herdr.reports.map((r) => [r.method, r.params.state, r.params.agent_session_id]);
  assert.ok(herdr.reports.every((r) => r.params.source === "herdr:dsh" && r.params.agent === "dsh" && r.params.pane_id === "w9:p1"));
  assert.deepEqual(params.find(([m]) => m === "pane.report_agent_session"), ["pane.report_agent_session", undefined, SID]);
  // Herdr keeps a full-lifecycle session only with a recognised start source.
  assert.equal(herdr.reports.find((r) => r.method === "pane.report_agent_session").params.session_start_source, "startup");
  const states = params.filter(([m]) => m === "pane.report_agent").map(([, s]) => s);
  assert.deepEqual(states.slice(-2), ["working", "idle"]);
  assert.ok(states.includes("working"));
});

test("a pane started on an existing session reports it to herdr as resumed", async (t) => {
  const { app, herdr } = await setup(t, { sessionId: SID });
  app.announce();
  await until(() => herdr.reports.some((r) => r.method === "pane.report_agent_session"));
  const r = herdr.reports.find((r) => r.method === "pane.report_agent_session");
  assert.equal(r.params.agent_session_id, SID);
  assert.equal(r.params.session_start_source, "resume");
  assert.ok(Number.isSafeInteger(r.params.seq), "herdr ignores unsequenced full-lifecycle reports");
});

test("Esc stops a running turn and the pane goes idle", async (t) => {
  const { app, out, herdr, type } = await setup(t);
  type("SLOW job\r");
  await until(() => app.child && out.text().includes("make check"));
  type("\x1b");
  await until(() => app.state === "idle" && !app.child);
  assert.match(out.text(), /interrupted/);
  assert.equal(herdr.reports.at(-1).params.state, "idle");
});

test("a turn error is shown and keeps the provider's message for credit checks", async (t) => {
  const { app, out, type } = await setup(t);
  type("FAIL please\r");
  await until(() => app.state === "idle" && out.text().includes("✗"));
  assert.match(out.text(), /✗ 402: Insufficient Balance/);
});

test("a session held by dsh web blocks, keeps the prompt, and retries", async (t) => {
  const { app, herdr, calls, type } = await setup(t, { sessionId: SID });
  app.blockOnOwner = function () {
    this.setState("blocked", "another dsh app (dsh web?) holds this session; retrying, Esc to cancel");
    this.retry = setTimeout(() => { this.retry = undefined; this.pump(); }, 50);
  };
  type("OWNED retry me\r");
  await until(() => herdr.reports.some((r) => r.params.state === "blocked"));
  await until(async () => (await calls()).length === 2 && app.state === "idle");
  const [held, again] = await calls();
  assert.equal(held.input, again.input, "the same prompt is sent again");
  assert.equal(again.args[again.args.indexOf("--session-id") + 1], SID);
});

test("paste keeps newlines and Ctrl+D or /exit quit", async (t) => {
  const { app, type } = await setup(t);
  type("\x1b[200~line one\nline two\x1b[201~");
  assert.equal(app.draft, "line one\nline two");
  type("\x15");
  assert.equal(app.draft, "");
  let code;
  app.onExit = (c) => { code = c; };
  type("/exit\r");
  await until(() => code === 0);
});

test("arguments, overlay and OpenCode provider reuse", async (t) => {
  assert.deepEqual(parseArgs(["--model=cerobi/qwen", "--session-id", "s1", "hi", "there"]).prompt, ["hi", "there"]);
  assert.equal(parseArgs(["--resume", "s2"]).sessionId, "s2");
  assert.throws(() => parseArgs(["--bogus"]), /unknown option/);
  assert.deepEqual(parseJsonc('{ // c\n "a": "x//y", /* b */ "b": [1,], }'), { a: "x//y", b: [1] });

  const dir = await mkdtemp(join(tmpdir(), "herdr-dsh-key-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await writeFile(join(dir, "k"), "sk-test\n");
  assert.equal(resolveKey(`{file:${join(dir, "k")}}`), "sk-test");
  assert.equal(resolveKey("{env:X}", { X: "v" }), "v");

  const providers = { relay: { options: { baseURL: "https://relay.example/v1", apiKey: `{file:${join(dir, "k")}}` },
    models: { "ds-flash": { limit: { context: 1000000, output: 32000 } } } } };
  const { entries, childEnv, routed } = buildOverlay({ model: "relay/ds-flash", effort: "high" }, providers, {});
  assert.ok(routed);
  assert.deepEqual(entries[0], { id: "session-title-llm", disabled: true }, "no hidden title request");
  const route = entries.find((e) => e.id === "llm-pi-ai").config.providers.relay;
  assert.equal(route.baseURL, "https://relay.example/v1");
  assert.equal(route.api, "openai-completions");
  assert.deepEqual(route.models[0], { id: "ds-flash", contextWindow: 1000000, maxTokens: 32000, reasoningEfforts: { off: null, high: "high" } });
  assert.equal(childEnv[route.apiKeyEnv], "sk-test");
  assert.ok(!JSON.stringify(entries).includes("sk-test"), "the key never lands in the overlay file");
  assert.deepEqual(entries.at(-1), { id: "agent-default-model", config: { provider: "relay", model: "ds-flash", reasoningEffort: "high" } });

  const builtin = buildOverlay({ model: "deepseek/deepseek-v4-flash" }, {}, {});
  assert.ok(!builtin.routed);
  assert.deepEqual(builtin.entries.at(-1).config, { provider: "deepseek", model: "deepseek-v4-flash" });
});

test("a private install's bin/dsh launcher wins, so a machine can pin dsh's Node", () => {
  const data = mkdtempSync(join(tmpdir(), "herdr-dsh-data-"));
  const env = { HOME: "/nonexistent", XDG_DATA_HOME: data };
  assert.equal(resolveDsh({}, env), "dsh");
  const modules = join(data, "herdr-dsh", "node_modules", ".bin");
  mkdirSync(modules, { recursive: true });
  writeFileSync(join(modules, "dsh"), "");
  assert.equal(resolveDsh({}, env), join(modules, "dsh"));
  const launcher = join(data, "herdr-dsh", "bin", "dsh");
  mkdirSync(dirname(launcher), { recursive: true });
  writeFileSync(launcher, "");
  assert.equal(resolveDsh({}, env), launcher);
  assert.equal(resolveDsh({}, { ...env, HERDR_DSH_BIN: "/x/dsh" }), "/x/dsh");
  assert.equal(resolveDsh({ dsh: "/y/dsh" }, env), "/y/dsh");
  rmSync(data, { recursive: true, force: true });
});

test("real dsh: one turn and a resume against a mock OpenAI endpoint", { skip: !process.env.HERDR_DSH_E2E_DSH }, async (t) => {
  const requests = [];
  const http = createHttp((req, res) => {
    let body = "";
    req.on("data", (d) => { body += d; });
    req.on("end", () => {
      requests.push(JSON.parse(body || "{}"));
      res.writeHead(200, { "Content-Type": "text/event-stream" });
      const base = { id: "c1", object: "chat.completion.chunk", created: 1, model: "mock-model" };
      const ev = (o) => res.write(`data: ${JSON.stringify(o)}\n\n`);
      ev({ ...base, choices: [{ index: 0, delta: { role: "assistant", content: "pong" } }] });
      ev({ ...base, choices: [{ index: 0, delta: {}, finish_reason: "stop" }] });
      ev({ ...base, choices: [], usage: { prompt_tokens: 9, completion_tokens: 1, total_tokens: 10 } });
      res.end("data: [DONE]\n\n");
    });
  });
  await new Promise((r) => http.listen(0, "127.0.0.1", r));
  const port = http.address().port;
  const dir = await mkdtemp(join(tmpdir(), "herdr-dsh-real-"));
  const herdr = await fakeHerdr(dir);
  await writeFile(join(dir, "opencode.jsonc"), JSON.stringify({ provider: { mock: { options: { baseURL: `http://127.0.0.1:${port}/v1`, apiKey: "x" } } } }));
  const out = screen();
  const env = { ...process.env, DSH_HOME: join(dir, "dsh"), OPENCODE_CONFIG_DIR: dir, XDG_STATE_HOME: join(dir, "state"),
    HERDR_ENV: "1", HERDR_PANE_ID: "w9:p2", HERDR_SOCKET_PATH: herdr.path, HERDR_DSH_HOOK: "[]" };
  const app = new App({ prompt: [], dsh: process.env.HERDR_DSH_E2E_DSH, model: "mock/mock-model", permissionMode: "danger-full-access" }, { out, env });
  app.onExit = () => {};
  t.after(async () => { app.exit(0); http.close(); await herdr.close(); await rm(dir, { recursive: true, force: true }); });
  app.onData(Buffer.from("say pong\r"));
  await until(() => app.state === "idle" && app.sessionId && !app.child, 60000);
  app.onData(Buffer.from("again\r"));
  await until(() => requests.length >= 2 && app.state === "idle" && !app.child, 60000);
  assert.match(out.text(), /● pong/);
  assert.match(app.sessionId, /^session-[0-9a-f-]{36}$/);
  assert.equal(requests.length, 2, "two turns, no title request");
  assert.ok(requests[1].messages.length > requests[0].messages.length, "the second turn resumed the first");
  assert.ok(herdr.reports.some((r) => r.method === "pane.report_agent_session" && r.params.agent_session_id === app.sessionId));
});
