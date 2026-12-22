// Asks agent-sidekick's policy before Pi runs a tool. Pi has no permission prompts of its own.
// Outside a sidekick lane it does nothing.
import { spawn } from "node:child_process";

const HOOK_TIMEOUT_MS = 10_000;

// The policy judges by Claude's tool names.
const TOOL_NAMES = new Map([
  ["bash", "Bash"],
  ["read", "Read"],
  ["edit", "Edit"],
  ["write", "Write"],
  ["grep", "Grep"],
  ["find", "Glob"],
  ["ls", "LS"],
]);

type Verdict = { allowed: boolean; reason: string };

function ask(hook: string, payload: object): Promise<Verdict> {
  return new Promise((resolve) => {
    const refuse = (reason: string) => resolve({ allowed: false, reason });
    const child = spawn(hook, { shell: true, stdio: ["pipe", "pipe", "ignore"] });
    const timer = setTimeout(() => {
      refuse("the agent-sidekick policy did not answer in time");
      child.kill("SIGKILL");
    }, HOOK_TIMEOUT_MS);
    let output = "";
    child.stdout.on("data", (chunk) => { output += chunk; });
    child.stdin.on("error", () => {});
    child.on("error", (error) => {
      clearTimeout(timer);
      refuse(`the agent-sidekick policy could not run: ${error.message}`);
    });
    child.on("close", (code) => {
      clearTimeout(timer);
      // The hook exits 2 when the policy refuses, and still prints the reason.
      if (code !== 0 && code !== 2) return refuse(`the agent-sidekick policy failed (exit ${code})`);
      try {
        const verdict = JSON.parse(output).hookSpecificOutput;
        resolve({
          allowed: code === 0 && verdict.permissionDecision === "allow",
          reason: verdict.permissionDecisionReason ?? "refused by the agent-sidekick policy",
        });
      } catch {
        refuse("the agent-sidekick policy gave no verdict");
      }
    });
    child.stdin.end(JSON.stringify(payload));
  });
}

export default function (pi: any) {
  const hook = process.env.SIDEKICK_POLICY_HOOK;
  const socket = process.env.SIDEKICK_POLICY_SOCKET;
  if (!hook && !socket) return;

  // The sidekick opens the lane only after it has refused this push, which proves the hook works.
  pi.on("session_start", async (_event: any, ctx: any) => {
    if (!hook || !socket) return;
    await ask(hook, {
      tool_name: "Bash",
      tool_input: { command: "git push origin main" },
      cwd: ctx.cwd,
      session_id: "hook-self-test",
    });
  });

  pi.on("tool_call", async (event: any, ctx: any) => {
    if (!hook || !socket) {
      return { block: true, reason: "the agent-sidekick policy is only partly configured" };
    }
    const toolName = TOOL_NAMES.get(event.toolName);
    if (!toolName) {
      return { block: true, reason: `the agent-sidekick policy does not know the tool "${event.toolName}"` };
    }
    // Pi opens a file URL as a full path, but the policy would read it as a relative one.
    if (/^file:/i.test(event.input.path ?? "")) {
      return { block: true, reason: "the agent-sidekick policy needs a plain path, not a file URL" };
    }
    const verdict = await ask(hook, {
      tool_name: toolName,
      tool_input: event.input,
      cwd: ctx.cwd,
      session_id: "pi",
    });
    return verdict.allowed ? undefined : { block: true, reason: verdict.reason };
  });
}
