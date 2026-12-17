import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

test("OpenCode injects progress in model context for the selected root session", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "hp-opencode-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const log = join(dir, "events.jsonl");
  const fakeHook = join(dir, "fake hook.cjs");
  await writeFile(fakeHook, `
    const fs = require("node:fs");
    const event = JSON.parse(fs.readFileSync(0, "utf8"));
    fs.appendFileSync(process.argv[2], JSON.stringify(event) + "\\n");
    console.log(JSON.stringify({ additionalContext: event.hook_event_name }));
  `);
  const command = JSON.stringify([process.execPath, fakeHook, log]);
  const source = await readFile(new URL("../assets/opencode-progress.js", import.meta.url), "utf8");
  const pluginURL = new URL(`data:text/javascript,${encodeURIComponent(`const hookCommand = ${command};\n${source}`)}`);
  const { default: plugin } = await import(pluginURL.href);
  const client = {
    session: {
      get: async ({ path: { id } }) => ({ data: { id, parentID: id === "child" ? "main" : undefined } }),
    },
  };

  t.mock.property(process, "argv", ["opencode", "opencode", "--log-level", "INFO", "serve"]);
  t.mock.property(process, "env", {
    ...process.env, HERDR_ENV: "1", HERDR_PANE_ID: "w1:p1", HERDR_SOCKET_PATH: "/fake.sock",
  });
  assert.deepEqual(await plugin({ client }), {});
  process.argv = ["opencode", "opencode", "run"];
  const hooks = await plugin({ client });
  const send = (sessionID) => hooks["chat.message"]({ sessionID }, { message: { id: "prompt" } });
  const tool = (sessionID) => hooks["tool.execute.after"]({ sessionID, args: { command: "ls" } });
  const context = async (sessionID, messageID = "prompt", target = hooks) => {
    const message = { info: { role: "user", id: messageID, sessionID }, parts: [] };
    const output = { messages: [message] };
    await target["experimental.chat.messages.transform"]({}, output);
    assert.deepEqual(message.parts, []);
    return output.messages[0].parts.map(({ text }) => text);
  };

  await send("child");
  assert.deepEqual(await context("child"), []);
  await send("main");
  assert.deepEqual(await context("main", "older-prompt"), []);
  assert.deepEqual(await context("main"), ["SessionStart\n\nUserPromptSubmit"]);
  await tool("child");
  assert.deepEqual(await context("child"), []);
  await tool("main");
  assert.deepEqual(await context("main"), ["SessionStart\n\nPostToolUse"]);
  assert.deepEqual(await context("main"), ["SessionStart"]);
  // An already-open session can resume directly at model context creation.
  assert.deepEqual(await context("main", "prompt", await plugin({ client })), ["SessionStart"]);
  assert.deepEqual((await readFile(log, "utf8")).trim().split("\n").map(JSON.parse), [
    { hook_event_name: "SessionStart", session_id: "main" },
    { hook_event_name: "UserPromptSubmit", session_id: "main" },
    { hook_event_name: "PostToolUse", session_id: "main", tool_input: { command: "ls" } },
    { hook_event_name: "SessionStart", session_id: "main" },
  ]);
});
