#!/usr/bin/env node
// herdr-dsh: a small terminal front-end for DeepSeek Harness (dsh) in a herdr pane.
//
// dsh ships no terminal UI (Web, headless, ACP and SDK only). This wrapper keeps
// a fixed composer at the bottom of the pane and runs one official
// `dsh --profile headless --json` turn per prompt, resuming the same Session with
// `--session-id`. Between turns no dsh process runs. It reports its lifecycle and
// Session id to herdr over HERDR_SOCKET_PATH (source "herdr:dsh", agent "dsh").
//
// Installed by `herdr-projects configure` as an executable named `herdr-dsh`.
// Node >= 20; no dependencies besides dsh itself.

import { spawn, execFile } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync, existsSync, rmSync, realpathSync } from "node:fs";
import { fileURLToPath } from "node:url";
import net from "node:net";
import { homedir } from "node:os";
import { dirname, join } from "node:path";

export const VERSION = "0.1.0";
const SOURCE = "herdr:dsh";
const AGENT = "dsh";
const OWNED = "already owned by an active write handle";

// ---------- arguments ----------

export function parseArgs(argv) {
  const opts = { prompt: [], permissionMode: undefined, approvalPolicy: undefined };
  const takes = new Set(["--model", "-m", "--effort", "--permission-mode", "--approval-policy",
    "--session-id", "--resume", "--dsh", "--profile", "--patch", "--add-dir"]);
  for (let i = 0; i < argv.length; i++) {
    let arg = argv[i];
    let value;
    const eq = arg.startsWith("--") ? arg.indexOf("=") : -1;
    if (eq > 0) { value = arg.slice(eq + 1); arg = arg.slice(0, eq); }
    if (takes.has(arg) && value === undefined) {
      value = argv[++i];
      if (value === undefined) throw new Error(`${arg} needs a value`);
    }
    switch (arg) {
      case "--model": case "-m": opts.model = value; break;
      case "--effort": opts.effort = value; break;
      case "--permission-mode": opts.permissionMode = value; break;
      case "--approval-policy": opts.approvalPolicy = value; break;
      case "--session-id": case "--resume": opts.sessionId = value; break;
      case "--dsh": opts.dsh = value; break;
      case "--profile": opts.profile = value; break;
      case "--patch": (opts.patches ??= []).push(value); break;
      case "--add-dir": (opts.addDirs ??= []).push(value); break;
      case "--check": opts.check = true; break;
      case "--version": case "-V": opts.version = true; break;
      case "--help": case "-h": opts.help = true; break;
      case "--": opts.prompt.push(...argv.slice(i + 1)); i = argv.length; break;
      default:
        if (arg.startsWith("-")) throw new Error(`unknown option ${arg}`);
        opts.prompt.push(argv[i]);
    }
  }
  return opts;
}

const HELP = `Usage: herdr-dsh [options] [prompt...]

A terminal front-end for DeepSeek Harness: one headless dsh turn per prompt.

Options:
  --model, -m <provider/model>  model route; the provider comes from dsh, or from
                                an OpenCode provider (base URL and key) of that id
  --effort <level>              reasoning effort sent to the model
  --permission-mode <preset>    dsh permission preset (danger-full-access = bypass)
  --approval-policy <policy>    ask | never
  --session-id, --resume <id>   resume this dsh Session
  --add-dir <path>              extra writable directory (repeatable)
  --patch <file>                extra dsh patch overlay (repeatable)
  --profile <name>              dsh profile (default: headless)
  --dsh <path>                  dsh executable (default: HERDR_DSH_BIN, then
                                ~/.local/share/herdr-dsh/node_modules/.bin/dsh, then dsh)
  --check                       check dsh and the model's key, print JSON, exit
  -V, --version                 print the version

Keys: Enter sends, Alt+Enter or a paste adds a line, Esc stops a running turn,
Ctrl+C clears the draft (or stops a turn), Ctrl+D on an empty draft or /exit quits.`;

// ---------- OpenCode provider table (reuse, so profiles stay one line) ----------

export function parseJsonc(text) {
  let out = "";
  let inString = false;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (inString) {
      out += c;
      if (c === "\\") { out += text[++i] ?? ""; continue; }
      if (c === "\"") inString = false;
      continue;
    }
    if (c === "\"") { inString = true; out += c; continue; }
    if (c === "/" && text[i + 1] === "/") { while (i < text.length && text[i] !== "\n") i++; out += "\n"; continue; }
    if (c === "/" && text[i + 1] === "*") { i += 2; while (i < text.length && !(text[i] === "*" && text[i + 1] === "/")) i++; i++; continue; }
    out += c;
  }
  return JSON.parse(out.replace(/,(\s*[}\]])/g, "$1"));
}

function expandHome(path) {
  return path.startsWith("~/") ? join(homedir(), path.slice(2)) : path;
}

export function opencodeProviders(env = process.env) {
  const dir = env.OPENCODE_CONFIG_DIR ?? join(env.XDG_CONFIG_HOME ?? join(homedir(), ".config"), "opencode");
  for (const name of ["opencode.jsonc", "opencode.json"]) {
    const file = join(dir, name);
    if (!existsSync(file)) continue;
    try { return parseJsonc(readFileSync(file, "utf8")).provider ?? {}; } catch { return {}; }
  }
  return {};
}

// Resolve an OpenCode `apiKey` value: `{file:path}`, `{env:VAR}` or a literal.
export function resolveKey(value, env = process.env) {
  if (typeof value !== "string" || !value) return undefined;
  const file = value.match(/^\{file:(.+)\}$/);
  if (file) {
    try { return readFileSync(expandHome(file[1].trim()), "utf8").trim() || undefined; } catch { return undefined; }
  }
  const envRef = value.match(/^\{env:(.+)\}$/);
  if (envRef) return env[envRef[1].trim()] || undefined;
  return value;
}

export function splitModel(model) {
  if (!model) return {};
  const slash = model.indexOf("/");
  return slash > 0 ? { provider: model.slice(0, slash), model: model.slice(slash + 1) } : { model };
}

export function keyEnvName(provider) {
  return `HERDR_DSH_KEY_${provider.toUpperCase().replace(/[^A-Z0-9]/g, "_")}`;
}

// The dsh patch overlay for this launch: model route, effort, and no hidden
// title request (dsh otherwise spends one extra model call per new Session).
export function buildOverlay(opts, providers = opencodeProviders(), env = process.env) {
  const entries = [{ id: "session-title-llm", disabled: true }];
  const childEnv = {};
  const { provider, model } = splitModel(opts.model);
  const route = provider ? providers[provider] : undefined;
  if (route && model) {
    const options = route.options ?? {};
    const known = route.models?.[model] ?? {};
    const spec = { id: model };
    if (known.limit?.context) spec.contextWindow = known.limit.context;
    if (known.limit?.output) spec.maxTokens = known.limit.output;
    if (opts.effort && opts.effort !== "off") spec.reasoningEfforts = { off: null, [opts.effort]: opts.effort };
    const providerConfig = {
      api: "openai-completions",
      baseURL: options.baseURL,
      compat: { maxTokensField: "max_tokens" },
      models: [spec],
    };
    const key = resolveKey(options.apiKey, env);
    if (key) {
      providerConfig.apiKeyEnv = keyEnvName(provider);
      childEnv[providerConfig.apiKeyEnv] = key;
    }
    entries.push({ id: "llm-pi-ai", config: { providers: { [provider]: providerConfig } } });
  }
  if (model) {
    const config = { provider: provider ?? "deepseek", model };
    if (opts.effort) config.reasoningEffort = opts.effort;
    entries.push({ id: "agent-default-model", config });
  }
  return { entries, childEnv, routed: Boolean(route) };
}

// dsh itself: --dsh, HERDR_DSH_BIN, the private install herdr-projects
// documents (`npm install --prefix ~/.local/share/herdr-dsh @deepseek-ai/dsh`),
// then `dsh` on PATH. The private prefix keeps dsh off the user's PATH.
export function resolveDsh(opts, env = process.env) {
  if (opts.dsh) return opts.dsh;
  if (env.HERDR_DSH_BIN) return env.HERDR_DSH_BIN;
  const data = env.XDG_DATA_HOME ?? join(env.HOME ?? homedir(), ".local", "share");
  // bin/dsh: an optional launcher in the private install that runs dsh under
  // a pinned Node, for machines whose default Node is older than dsh needs.
  const launcher = join(data, "herdr-dsh", "bin", "dsh");
  if (existsSync(launcher)) return launcher;
  const local = join(data, "herdr-dsh", "node_modules", ".bin", "dsh");
  return existsSync(local) ? local : "dsh";
}

// ---------- herdr reporting ----------

let reportSeq = Date.now() * 1000;
let reportChain = Promise.resolve();

export function report(method, params, env = process.env) {
  const paneId = env.HERDR_PANE_ID;
  const socketPath = env.HERDR_SOCKET_PATH;
  if (env.HERDR_ENV !== "1" || !paneId || !socketPath) return Promise.resolve();
  const body = {
    id: `${SOURCE}:${Date.now()}:${Math.floor(Math.random() * 1e6)}`,
    method,
    params: { pane_id: paneId, source: SOURCE, agent: AGENT, seq: ++reportSeq, ...params },
  };
  const once = () => new Promise((resolve) => {
    const client = net.createConnection(socketPath, () => client.write(`${JSON.stringify(body)}\n`));
    const finish = () => { client.destroy(); resolve(); };
    client.setTimeout(500, finish);
    client.on("data", finish);
    client.on("error", finish);
    client.on("end", finish);
    client.on("close", resolve);
  });
  reportChain = reportChain.then(once, once);
  return reportChain;
}

// ---------- progress hook (herdr-projects) ----------

function hookCommand(env = process.env) {
  if (env.HERDR_DSH_HOOK) {
    try { return JSON.parse(env.HERDR_DSH_HOOK); } catch { return undefined; }
  }
  const file = join(env.XDG_CONFIG_HOME ?? join(homedir(), ".config"), "herdr-dsh", "config.json");
  try { return JSON.parse(readFileSync(file, "utf8")).hook; } catch { return undefined; }
}

function runHook(command, hook_event_name, session_id) {
  if (!Array.isArray(command) || !command.length) return Promise.resolve(undefined);
  const [binary, ...args] = command;
  return new Promise((resolve) => {
    const child = execFile(binary, args, { timeout: 6500 }, (error, stdout) => {
      try {
        const text = !error && JSON.parse(stdout).additionalContext;
        resolve(typeof text === "string" && text ? text : undefined);
      } catch { resolve(undefined); }
    });
    child.stdin.on("error", () => {});
    child.stdin.end(JSON.stringify({ hook_event_name, session_id }));
  });
}

// ---------- terminal rendering ----------

const ESC = "\x1b";
const dim = (s) => `${ESC}[2m${s}${ESC}[22m`;
const red = (s) => `${ESC}[31m${s}${ESC}[39m`;
const cyan = (s) => `${ESC}[36m${s}${ESC}[39m`;
const SPIN = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";
export const PROMPT = "dsh ❯ ";

function width() { return Math.max(20, process.stdout.columns || 80); }

export function visibleLength(s) { return [...s.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "")].length; }

function wrap(line, cols) {
  const chars = [...line];
  if (chars.length <= cols) return [line];
  const out = [];
  for (let i = 0; i < chars.length; i += cols) out.push(chars.slice(i, i + cols).join(""));
  return out;
}

function shorten(value, max = 160) {
  const text = typeof value === "string" ? value : JSON.stringify(value);
  const flat = (text ?? "").replace(/\s+/g, " ").trim();
  return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}

export function describeToolInput(tool, input) {
  if (input && typeof input === "object") {
    for (const key of ["command", "path", "file_path", "pattern", "url", "query"]) {
      if (typeof input[key] === "string") return `${tool}: ${shorten(input[key], 120)}`;
    }
  }
  return `${tool}${input === undefined ? "" : `: ${shorten(input, 120)}`}`;
}

// ---------- the app ----------

export class App {
  constructor(opts, io = {}) {
    this.opts = opts;
    this.out = io.out ?? process.stdout;
    this.env = io.env ?? process.env;
    this.dsh = resolveDsh(opts, this.env);
    this.sessionId = opts.sessionId;
    this.draft = "";
    this.queue = [];
    this.state = "idle";
    this.child = undefined;
    this.composerRows = 0;
    this.spin = 0;
    this.tokens = { input: 0, output: 0, cacheRead: 0 };
    this.hook = hookCommand(this.env);
    this.started = false;
    this.overlayFile = undefined;
    this.statusNote = "";
  }

  // ----- screen -----
  composerLines() {
    const cols = width();
    const model = this.opts.model ?? "default model";
    const effort = this.opts.effort ? ` · ${this.opts.effort}` : "";
    const head = `── dsh · ${model}${effort} `;
    const lines = [dim(head + "─".repeat(Math.max(2, cols - visibleLength(head))))];
    if (this.state === "working") {
      lines.push(`${cyan(SPIN[this.spin % SPIN.length])} Working… ${dim("(esc to interrupt)")}`);
    } else if (this.state === "blocked" && this.statusNote) {
      lines.push(red(`! ${this.statusNote}`));
    }
    const waiting = this.queue.length - (this.state === "working" || this.child ? 1 : 0);
    if (waiting > 0) lines.push(dim(`  ${waiting} queued`));
    const draftLines = this.draft.split("\n");
    draftLines.forEach((text, i) => {
      for (const part of wrap((i === 0 ? PROMPT : "      ") + text, cols)) lines.push(part);
    });
    const sid = this.sessionId ? ` ${this.sessionId} ` : " new session ";
    lines.push(dim("─".repeat(Math.max(2, cols - sid.length - 2)) + sid + "──"));
    return lines;
  }

  clearComposer() {
    if (!this.composerRows) return "";
    const up = this.composerRows - 1;
    return `\r${up ? `${ESC}[${up}A` : ""}${ESC}[J`;
  }

  render() {
    if (this.exiting) return;
    const lines = this.composerLines();
    this.out.write(this.clearComposer() + lines.join("\n"));
    this.composerRows = lines.length;
  }

  print(text) {
    if (this.exiting) return;
    const body = text.endsWith("\n") ? text : `${text}\n`;
    this.out.write(this.clearComposer() + body);
    this.composerRows = 0;
    this.render();
  }

  // ----- state -----
  setState(state, message) {
    this.state = state;
    this.statusNote = message ?? "";
    const params = { state };
    if (message) params.message = message;
    if (this.sessionId) params.agent_session_id = this.sessionId;
    report("pane.report_agent", params, this.env);
    this.render();
  }

  // ----- input -----
  onData(chunk) {
    let s = chunk.toString("utf8");
    while (s.length) {
      if (this.pasting) {
        const end = s.indexOf(`${ESC}[201~`);
        const part = end < 0 ? s : s.slice(0, end);
        this.draft += part.replace(/\r\n?/g, "\n");
        if (end < 0) { s = ""; break; }
        this.pasting = false;
        s = s.slice(end + 6);
        continue;
      }
      if (s.startsWith(`${ESC}[200~`)) { this.pasting = true; s = s.slice(6); continue; }
      if (s.startsWith(`${ESC}\r`) || s.startsWith(`${ESC}\n`)) { this.draft += "\n"; s = s.slice(2); continue; }
      if (s.startsWith(`${ESC}[`) || s.startsWith(`${ESC}O`)) {
        const m = s.match(/^\x1b[[O][0-9;?]*[ -/]*[@-~]/);
        s = s.slice(m ? m[0].length : 2);
        continue;
      }
      const c = s[0];
      s = s.slice(1);
      if (c === ESC) { this.interrupt(); continue; }
      if (c === "\r" || c === "\n") { this.submit(); continue; }
      if (c === "\x7f" || c === "\b") { this.draft = [...this.draft].slice(0, -1).join(""); continue; }
      if (c === "\x03") { if (this.draft) this.draft = ""; else this.interrupt(); continue; }
      if (c === "\x04") { if (!this.draft) { this.exit(0); return; } continue; }
      if (c === "\x15") { this.draft = ""; continue; }
      if (c === "\x17") { this.draft = this.draft.replace(/\S+\s*$/, ""); continue; }
      if (c < " " && c !== "\t") continue;
      this.draft += c;
    }
    this.render();
  }

  submit() {
    const text = this.draft.trim();
    this.draft = "";
    if (!text) return;
    if (text === "/exit" || text === "/quit") { this.exit(0); return; }
    if (text === "/session") { this.print(dim(`session: ${this.sessionId ?? "(none yet)"}`)); return; }
    if (text === "/help") { this.print(dim(HELP)); return; }
    this.print(`${cyan("❯")} ${text.split("\n").join("\n  ")}`);
    this.queue.push(text);
    this.pump();
  }

  interrupt() {
    if (this.child) {
      this.queue = [];
      this.child.kill("SIGINT");
      this.interrupted = true;
    } else if (this.state === "blocked") {
      this.queue = [];
      clearTimeout(this.retry);
      this.setState("idle");
    }
  }

  // ----- turns -----
  pump() {
    if (this.child || this.retry || !this.queue.length) return;
    this.runTurn(this.queue[0]);
  }

  overlay() {
    if (this.overlayFile) return this.overlayFile;
    const built = buildOverlay(this.opts, opencodeProviders(this.env), this.env);
    this.childEnv = built.childEnv;
    const dir = join(this.env.XDG_STATE_HOME ?? join(homedir(), ".local", "state"), "herdr-dsh", "overlays");
    mkdirSync(dir, { recursive: true, mode: 0o700 });
    this.overlayFile = join(dir, `${process.pid}.json`);
    // YAML 1.2 is a superset of JSON, so dsh reads this file as a patch list.
    writeFileSync(this.overlayFile, JSON.stringify(built.entries, null, 2), { mode: 0o600 });
    return this.overlayFile;
  }

  turnArgs() {
    const args = ["--profile", this.opts.profile ?? "headless", "--patch", this.overlay()];
    for (const p of this.opts.patches ?? []) args.push("--patch", p);
    args.push("--json");
    if (this.sessionId) args.push("--session-id", this.sessionId);
    if (this.opts.permissionMode) args.push("--permission-mode", this.opts.permissionMode);
    if (this.opts.approvalPolicy) args.push("--approval-policy", this.opts.approvalPolicy);
    for (const d of this.opts.addDirs ?? []) args.push("--add-dir", d);
    args.push("-");
    return args;
  }

  async runTurn(text) {
    this.setState("working");
    this.ticker ??= setInterval(() => { this.spin++; if (this.state === "working") this.render(); }, 120);
    let context = [];
    if (!this.started) {
      const start = await runHook(this.hook, "SessionStart", this.sessionId ?? "");
      if (start) context.push(start);
    }
    const submit = await runHook(this.hook, "UserPromptSubmit", this.sessionId ?? "");
    if (submit) context.push(submit);
    const prompt = context.length
      ? `${context.map((c) => `<system-reminder>\n${c}\n</system-reminder>`).join("\n")}\n\n${text}`
      : text;

    let errorText = "";
    let owned = false;
    let buffer = "";
    const child = spawn(this.dsh, this.turnArgs(), {
      env: { ...this.env, ...this.childEnv },
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.child = child;
    child.stdin.on("error", () => {});
    child.stdin.end(prompt);
    child.stdout.on("data", (chunk) => {
      buffer += chunk.toString("utf8");
      let nl;
      while ((nl = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, nl);
        buffer = buffer.slice(nl + 1);
        if (line.trim()) this.onEvent(line, (e) => {
          if (String(e).includes(OWNED)) owned = true;
          else errorText = String(e);
        });
      }
    });
    child.stderr.on("data", (chunk) => {
      const text = chunk.toString("utf8");
      if (text.includes(OWNED)) owned = true;
    });
    child.on("error", (error) => {
      errorText = `cannot run ${this.dsh}: ${error.message}`;
    });
    child.on("close", (code) => {
      this.child = undefined;
      const interrupted = this.interrupted;
      this.interrupted = false;
      if (owned) {
        this.blockOnOwner();
        return;
      }
      this.started = true;
      this.queue.shift();
      if (interrupted) this.print(red("■ interrupted"));
      else if (errorText) this.print(red(`✗ ${errorText}`));
      else if (code !== 0 && code !== null) this.print(red(`✗ dsh exited with code ${code}`));
      this.setState("idle");
      this.pump();
    });
  }

  blockOnOwner() {
    this.setState("blocked", "another dsh app (dsh web?) holds this session; retrying, Esc to cancel");
    this.retry = setTimeout(() => { this.retry = undefined; this.pump(); }, 5000);
  }

  onEvent(line, onError) {
    let event;
    try { event = JSON.parse(line); } catch { this.print(dim(line)); return; }
    switch (event.type) {
      case "session":
        if (event.sessionId && event.sessionId !== this.sessionId) {
          this.sessionId = event.sessionId;
          report("pane.report_agent_session", { agent_session_id: this.sessionId, session_start_source: "startup" }, this.env);
          this.render();
        }
        break;
      case "text":
        if (event.text) this.print(`${cyan("●")} ${event.text}`);
        break;
      case "tool_call":
        this.print(dim(`  ⎿ ${describeToolInput(event.tool, event.input)}`));
        break;
      case "tool_result":
        this.print(dim(`    ↳ ${event.status ?? "done"}${event.result ? `: ${shorten(event.result, 100)}` : ""}`));
        break;
      case "status":
        if (event.usage) {
          this.tokens.input += event.usage.inputTokens ?? 0;
          this.tokens.output += event.usage.outputTokens ?? 0;
          this.tokens.cacheRead += event.usage.cacheReadTokens ?? 0;
        }
        if (event.phase === "turn_end" && event.reason?.kind === "error") onError(event.reason.error?.message ?? "turn failed");
        break;
      case "error":
        onError(event.message ?? "error");
        break;
      case "final":
        if (event.sessionId && !this.sessionId) this.sessionId = event.sessionId;
        break;
      default:
        this.print(dim(`[${event.type}] ${shorten(event, 140)}`));
    }
  }

  start() {
    const stdin = process.stdin;
    if (stdin.isTTY) stdin.setRawMode(true);
    this.out.write(`${ESC}[?2004h`);
    stdin.on("data", (chunk) => this.onData(chunk));
    stdin.on("end", () => this.exit(0));
    process.stdout.on("resize", () => this.render());
    process.on("SIGTERM", () => this.exit(143));
    process.on("SIGHUP", () => this.exit(129));
    this.announce();
    if (this.opts.prompt.length) { this.draft = this.opts.prompt.join(" "); this.submit(); }
  }

  announce() {
    this.print(dim(`herdr-dsh ${VERSION} · DeepSeek Harness · ${this.sessionId ? `resuming ${this.sessionId}` : "new session"} · /help`));
    // Herdr keeps a full-lifecycle session only with a recognised start source.
    if (this.sessionId) report("pane.report_agent_session", { agent_session_id: this.sessionId, session_start_source: "resume" }, this.env);
    this.setState("idle");
  }

  exit(code) {
    if (this.exiting) return;
    this.exiting = true;
    if (this.child) this.child.kill("SIGINT");
    clearInterval(this.ticker);
    clearTimeout(this.retry);
    if (this.overlayFile) rmSync(this.overlayFile, { force: true });
    this.out.write(`${this.clearComposer()}${ESC}[?2004l`);
    if (!this.onExit && process.stdin.isTTY) process.stdin.setRawMode(false);
    const quit = this.onExit ?? ((c) => process.exit(c));
    reportChain.finally(() => quit(code));
    if (!this.onExit) setTimeout(() => process.exit(code), 800).unref();
  }
}

// ---------- --check ----------

export async function check(opts, env = process.env) {
  const dsh = resolveDsh(opts, env);
  const result = { ok: true, dsh, problems: [] };
  result.dshVersion = await new Promise((resolve) => {
    execFile(dsh, ["--version"], { timeout: 20000 }, (error, stdout) => resolve(error ? undefined : stdout.trim()));
  });
  if (!result.dshVersion) result.problems.push(`dsh not runnable: ${dsh}`);
  const { provider, model } = splitModel(opts.model);
  if (model) {
    const providers = opencodeProviders(env);
    const route = provider ? providers[provider] : undefined;
    result.provider = provider ?? "deepseek";
    result.model = model;
    if (route) {
      result.source = "opencode";
      if (!route.options?.baseURL) result.problems.push(`provider ${provider} has no baseURL`);
      if (route.options?.apiKey && !resolveKey(route.options.apiKey, env)) result.problems.push(`provider ${provider} key is not readable`);
    } else if ((provider ?? "deepseek") === "deepseek") {
      result.source = "dsh";
      const credentials = join(env.DSH_HOME ?? join(homedir(), ".dsh"), ".credentials.yaml");
      if (!env.DEEPSEEK_API_KEY && !existsSync(credentials)) result.problems.push("no DEEPSEEK_API_KEY and no dsh credentials");
    } else {
      result.source = "dsh";
    }
  }
  result.ok = result.problems.length === 0;
  return result;
}

// ---------- main ----------

async function main() {
  let opts;
  try { opts = parseArgs(process.argv.slice(2)); } catch (error) {
    process.stderr.write(`herdr-dsh: ${error.message}\n`);
    process.exit(2);
  }
  if (opts.help) { process.stdout.write(`${HELP}\n`); return; }
  if (opts.version) { process.stdout.write(`herdr-dsh ${VERSION}\n`); return; }
  if (opts.check) {
    const result = await check(opts);
    process.stdout.write(`${JSON.stringify(result)}\n`);
    process.exit(result.ok ? 0 : 1);
  }
  new App(opts).start();
}

function invokedDirectly() {
  try { return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url)); } catch { return false; }
}
const invoked = invokedDirectly();
if (invoked || process.env.HERDR_DSH_MAIN === "1") main();
