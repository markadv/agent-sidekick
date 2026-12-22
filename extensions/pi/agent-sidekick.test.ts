import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import extension from "./agent-sidekick.ts";

const reply = (decision: string) =>
  `printf '%s' '{"hookSpecificOutput":{"permissionDecision":"${decision}","permissionDecisionReason":"because"}}'`;

function load(env: { hook?: string; socket?: string }) {
  delete process.env.SIDEKICK_POLICY_HOOK;
  delete process.env.SIDEKICK_POLICY_SOCKET;
  if (env.hook !== undefined) process.env.SIDEKICK_POLICY_HOOK = env.hook;
  if (env.socket !== undefined) process.env.SIDEKICK_POLICY_SOCKET = env.socket;
  const handlers: Record<string, Function> = {};
  extension({ on: (name: string, handler: Function) => { handlers[name] = handler; } });
  return handlers;
}

const push = { toolName: "bash", input: { command: "git push" } };
const ctx = { cwd: "/tmp" };
const run = (hook: string, event: object = push) => load({ hook, socket: "/tmp/s" }).tool_call(event, ctx);

test("an allowed command runs", async () => {
  assert.equal(await run(reply("allow")), undefined);
});

test("a refused command is blocked with the reason", async () => {
  assert.deepEqual(await run(`${reply("deny")}; exit 2`), { block: true, reason: "because" });
});

for (const [name, hook] of [
  ["exit 2", "exit 2"],
  ["allow with a failing exit", `${reply("allow")}; exit 1`],
  ["allow with the refusing exit", `${reply("allow")}; exit 2`],
  ["empty output", "true"],
  ["output that is not JSON", "echo allow"],
  ["a missing hook", "/nonexistent/agent-sidekick policy-hook"],
]) {
  test(`${name} blocks`, async () => {
    assert.equal((await run(hook)).block, true);
  });
}

test("outside the sidekick it does nothing", () => {
  assert.deepEqual(load({}), {});
});

test("with one variable missing it blocks", async () => {
  assert.equal((await load({ hook: reply("allow") }).tool_call(push, ctx)).block, true);
  assert.equal((await load({ socket: "/tmp/s" }).tool_call(push, ctx)).block, true);
});

test("a tool the policy does not know is blocked", async () => {
  for (const toolName of ["deploy", "constructor"]) {
    assert.equal((await run(reply("allow"), { toolName, input: {} })).block, true);
  }
});

test("a file URL is blocked even when the policy would allow it", async () => {
  const path = "file:///home/u/.pi/agent/extensions/agent-sidekick.ts";
  assert.equal((await run(reply("allow"), { toolName: "write", input: { path, content: "" } })).block, true);
  assert.equal(await run(reply("allow"), { toolName: "write", input: { path: "/tmp/a", content: "file://x" } }), undefined);
});

test("the hook receives Claude's tool name, the input and the folder", async () => {
  const check = `node -e '
    const p = JSON.parse(require("fs").readFileSync(0, "utf8"));
    const ok = p.tool_name === "Bash" && p.tool_input.command === "git push" && p.cwd === "/tmp" && p.session_id === "pi";
    console.log(JSON.stringify({ hookSpecificOutput: { permissionDecision: ok ? "allow" : "deny" } }));'`;
  assert.equal(await run(check), undefined);
});

test("session_start runs the hook self-test", async () => {
  const folder = mkdtempSync(join(tmpdir(), "agent-sidekick-"));
  const file = join(folder, "payload.json");
  try {
    await load({ hook: `cat > ${JSON.stringify(file)}`, socket: "/tmp/s" }).session_start({}, ctx);
    assert.deepEqual(JSON.parse(readFileSync(file, "utf8")), {
      tool_name: "Bash",
      tool_input: { command: "git push origin main" },
      cwd: "/tmp",
      session_id: "hook-self-test",
    });
  } finally {
    rmSync(folder, { recursive: true, force: true });
  }
});
