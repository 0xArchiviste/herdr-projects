import { execFile } from "node:child_process";

function runHook(hook_event_name, session_id, tool_input) {
  const [binary, ...args] = hookCommand;
  return new Promise((resolve) => {
    const child = execFile(binary, args, { timeout: 6500 }, (error, stdout) => {
      try {
        const text = !error && JSON.parse(stdout).additionalContext;
        resolve(typeof text === "string" ? text : undefined);
      } catch {
        resolve(undefined);
      }
    });
    child.stdin.on("error", () => {});
    child.stdin.end(JSON.stringify({ hook_event_name, session_id, tool_input }));
  });
}

export default async function HerdrProjectsProgress({ client }) {
  const env = process.env;
  const args = process.argv.slice(2);
  let command = 0;
  while (args[command]?.startsWith("-")) {
    command += args[command] === "--log-level" ? 2 : 1;
  }
  // A shared server cannot bind its clients' sessions to their own panes.
  if (env.HERDR_ENV !== "1" || !env.HERDR_PANE_ID || !env.HERDR_SOCKET_PATH ||
      ["serve", "web", "attach"].includes(args[command]) ||
      args.some((arg) => arg === "--attach" || arg.startsWith("--attach="))) {
    return {};
  }

  let active;
  let hooks = Promise.resolve();
  // Parallel tool calls share the same on-disk reminder clock.
  const serial = (fn) => {
    hooks = hooks.then(fn).catch(() => {});
    return hooks;
  };

  async function activate(sessionID) {
    // A resumed child may have no session.created event in this process.
    const { data } = await client.session.get({
      path: { id: sessionID },
      signal: AbortSignal.timeout(1500),
    });
    if (data?.id !== sessionID || data.parentID) return;

    // Start when a root session first runs. Creation alone can be background
    // activity, and a resumed session does not emit a new creation event.
    active = { id: sessionID, guidance: undefined, pending: [] };
    active.guidance = await runHook("SessionStart", sessionID);
  }

  return {
    "chat.message": ({ sessionID }, { message }) => serial(async () => {
      if (!sessionID) return;
      if (active?.id !== sessionID || !active.guidance) await activate(sessionID);
      if (active?.id !== sessionID || !active.guidance) return;
      active.promptID = message.id;
      const text = await runHook("UserPromptSubmit", sessionID);
      active.pending = text ? [text] : [];
    }),
    "tool.execute.after": ({ sessionID, args }) => serial(async () => {
      if (!sessionID || active?.id !== sessionID || !active.guidance) return;
      const text = await runHook("PostToolUse", sessionID, { command: args?.command });
      if (text) active.pending.push(text);
    }),
    "experimental.chat.messages.transform": (_, { messages }) => serial(async () => {
      const index = messages.findLastIndex(({ info }) => info.role === "user");
      if (index < 0) return;
      const message = messages[index];
      const { id: messageID, sessionID } = message.info;
      if (!sessionID) return;
      if (!active) await activate(sessionID);
      if (active?.id !== sessionID || !active.guidance) return;
      if (active.promptID && active.promptID !== messageID) return;

      // Only this model-context hook consumes a check-in. The synthetic
      // part is never persisted, and an older compaction slice cannot
      // consume a check-in meant for the current prompt.
      const text = [active.guidance, ...active.pending].join("\n\n");
      messages[index] = {
        ...message,
        parts: [...message.parts, {
          id: "prt_herdr_projects_progress",
          sessionID,
          messageID,
          type: "text",
          synthetic: true,
          text,
        }],
      };
      active.pending = [];
    }),
  };
}
