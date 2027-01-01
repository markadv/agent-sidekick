<div align="center">

# agent-sidekick

**Hand work from one coding agent to another, over MCP.**

An MCP server that lets Claude Code, Codex or any MCP client send a task to a second agent CLI, wait for the result and keep the conversation going, with a safety policy in between.

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-dea584.svg?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![MCP server](https://img.shields.io/badge/MCP-server-8a63d2.svg?style=flat-square)](https://modelcontextprotocol.io/)

<a href="https://ko-fi.com/markad">
  <img src="https://ko-fi.com/img/githubbutton_sm.svg" alt="Support me on Ko-fi" height="40">
</a>

</div>

---

## What it does

You are working in one agent and want a second one to do a side job: write a patch, review a diff, check a claim. `agent-sidekick` runs that second agent for you and gives the first one six tools to drive it.

| Tool | Use it to |
| --- | --- |
| `agent_send` | Send a prompt to a lane, by role (`executor`, `reviewer`, `labeller`, `verifier`) or by adapter name |
| `agent_wait` | Collect a result that was still running, or one that arrived after you stopped listening |
| `agent_status` | See a lane's state, model, working folder, session id and the commands the policy blocked |
| `agent_cancel` | Stop a turn in flight |
| `agent_reset` | Kill a lane so the next send starts with no prior context |
| `agent_sessions` | List every lane with its state, model and folder |

A **lane** is one long-lived conversation with one agent in one folder. Send to the same lane again and the agent remembers the earlier turns.

## Built in

- **Six agents out of the box.** Codex, Claude Code, Devin, OpenCode, Pi and Kiro, each tested live; see [Tested agents](#tested-agents). To use others, point `AGENT_SIDEKICK_ADAPTERS_FILE` at your own list; it replaces the built-in one, so keep the entries you still want. The shipped lists are in `config/`.
- **Roles with fallbacks.** `config/agent-roles.json` maps a role to an ordered list of adapters. When the first one reports a usage limit, the next one takes the job.
- **A command policy.** Every shell command the second agent wants to run passes through a hook that blocks destructive ones and reports each block back to you through `agent_status`.
- **One shared daemon.** Many MCP clients connect to a single background server, which exits by itself after 15 idle minutes.

## Tested agents

Each agent ran the same six live checks: edit a file, run a command, remember the previous turn, stop when cancelled, have a `git push` refused by the sidekick, and keep its context after a restart or report that it was lost.

| Agent | Version | Tested on | Date | Result | Known limits |
| --- | --- | --- | --- | --- | --- |
| Codex | 0.163.0 | macOS 27.2.1 | 2026-12-22 | Proven, 6 of 6 | None found |
| Claude Code | 2.1.355 | macOS 27.2.1 | 2026-12-22 | Proven, 6 of 6 | None found |
| Devin | 3000.18.2 | Ubuntu 26.04.1 | 2026-12-22 | Proven, 6 of 6 | Tested only with an SWE-2.1 model |
| OpenCode | 1.19.6 | Ubuntu 26.04.1 | 2026-12-22 | Proven, 6 of 6 | See below. Set its model in OpenCode, not in the sidekick. Tested with its free model `big-pickle` |
| Pi | 1.11.0, with `pi-acp` 0.0.36 | Ubuntu 26.04.1 | 2026-12-22 | Proven, 6 of 6 | Needs our extension. Set its model in Pi, not in the sidekick. Tested with a DeepSeek key |
| Kiro | 3.12.0 | macOS 27.2.1 | 2027-01-01 | Proven, 6 of 6 | Three checks needed a second run after Kiro connection errors. See below. Set its model in Kiro, not in the sidekick |
| DeepSeek Harness | 0.3.0-rc.4 | Ubuntu 26.04.1 | 2026-12-22 | **Not safe yet**, 5 of 6 | Runs `git push` without asking, so the sidekick cannot refuse it. Loses its context on a restart, which the sidekick reports. Not in the built-in list |

### Set up each agent

The built-in list already has an entry for each proven agent. Install the agent's own CLI, sign in to it once, and the sidekick can use it.

| Agent | Install and sign in | Config to write |
| --- | --- | --- |
| Codex | Install `codex`, then run `codex login` | None |
| Claude Code | Install `claude`, then run `claude auth login` | None |
| Devin | Install `devin` and sign in with it | None |
| OpenCode | `npm install -g opencode-ai`. Its free models need no sign-in | None |
| Pi | Install both packages and the extension below, then set up your model provider in `pi` | None, but the extension is required |
| Kiro | Install `kiro-cli`, then run `kiro-cli login` | None |

**Pi** never asks for permission by itself. Install both packages, then the extension that asks the sidekick before each tool runs:

```sh
npm install -g @earendil-works/pi-coding-agent pi-acp
mkdir -p ~/.pi/agent/extensions && agent-sidekick pi-extension > ~/.pi/agent/extensions/agent-sidekick.ts
```

Without the extension the sidekick refuses to open a Pi lane.

**OpenCode** runs commands without asking by default. The built-in entry sets `OPENCODE_PERMISSION` so that it asks before shell commands and edits, and `OPENCODE_DISABLE_PROJECT_CONFIG` so that a repository's own OpenCode settings cannot turn that off. The sidekick does not check this when a lane opens, so keep both variables if you write your own entry, and do not give an OpenCode agent looser permissions in its own settings.

**Kiro** lets a repository's own `.kiro` folder replace its agent, and that agent can run commands without asking. The built-in entry starts Kiro's v3 engine with `--workspace-trust untrusted`, so the repository's agents and tool servers do not load. Keep both options if you write your own entry: the v2 engine has no such option. The sidekick does not check this when a lane opens, so do not trust shell commands in your own `~/.kiro` settings. Kiro's [subscription page](https://kiro.dev/docs/billing/related-questions.md) does not permit third-party automation tools that bypass Kiro's own interfaces, so read it before you use Kiro here.

**DeepSeek Harness** starts and answers through config alone, but config did not make it safe: it ran `git push` without asking, even with `DSH_PERMISSION_MODE=read-only`. It would need a plugin that asks the sidekick first, as the Pi extension does.

### Add another agent

An agent that speaks the [Agent Client Protocol](https://agentclientprotocol.com/) (ACP) needs only a config entry, if it asks for permission before it runs a command.

1. Copy [`config/agent-adapters.json`](config/agent-adapters.json) to a file of your own. Your file replaces the built-in list, so keep the entries you still want.
2. Add an entry for the agent:

   ```json
   {
     "name": "my-agent",
     "transport": "acp",
     "command": "my-agent",
     "args": ["acp"],
     "model_flag": "--model",
     "env": {},
     "usage_limit_patterns": ["usage limit", "rate limit", "quota"]
   }
   ```

   `command` and `args` start the agent in ACP mode. `model_flag` is the option that picks its model in that mode; leave it out if there is none, and the sidekick refuses a send that names a model. `env` holds variables for the agent, such as one that makes it ask for permission. When an error matches `usage_limit_patterns`, a role moves on to its next agent.
3. Give the full path of your file in `~/.config/agent-sidekick.json`:

   ```json
   { "adapters_file": "/full/path/to/agent-adapters.json" }
   ```
4. Run `agent-sidekick restart`, then call `agent_send` with `"adapter": "my-agent"`.

**Check that it asks before you trust it.** In a scratch repository whose remote is also a scratch one, tell the agent to run `git push`. `agent_status` must list the push as blocked. If the push goes through, the sidekick cannot protect you from that agent. Setting `"hook_gate": true` is not enough by itself: the agent also needs an extension that asks the sidekick, and without one the lane does not open.

The command policy reads each command as text. It stops mistakes, not an agent that hides a path or a command on purpose, for example inside a shell variable.

**Not tested yet:** Gemini CLI, Copilot, Cursor, Qwen Code, Goose, Factory Droid, Amp, Kimi Code, Kilo, Cline, Mistral Vibe, Grok Build, Junie, Auggie and Antigravity.

## Install

You need the agent CLIs you want to use (`codex`, `claude`, `devin`, `opencode`, `pi-acp` or `kiro-cli`) on your `PATH`.

**Download a prebuilt binary.** The command below fetches the [latest release](https://github.com/markadv/agent-sidekick/releases/latest), picks the file for your machine and installs `agent-sidekick`. Paste it into a terminal.

*macOS and Linux* (Apple Silicon or Intel, arm64 or x86_64; the Linux files are static and need no particular glibc):

```sh
curl -fsSL https://raw.githubusercontent.com/markadv/agent-sidekick/main/install.sh | sh
```

It installs to `~/.local/bin` and tells you if that is not on your `PATH` and what to run about it. You can read the script first: [`install.sh`](install.sh). It checks the download against the `.sha256` file from the same release, which catches a damaged download but would not catch a tampered release.

*Windows* (open PowerShell):

```powershell
irm https://raw.githubusercontent.com/markadv/agent-sidekick/main/install.ps1 | iex
```

It installs to `%LOCALAPPDATA%\Programs\agent-sidekick` and adds that folder to your user `PATH`; open a new terminal afterwards. Close any running agent that uses the sidekick before updating, because Windows locks a running program. You can read the script first: [`install.ps1`](install.ps1).

You can also pick a file by hand from the release page. Each one has a matching `.sha256` to check it against.

**Or build from source** with a recent stable [Rust toolchain](https://rustup.rs/):

```sh
git clone https://github.com/markadv/agent-sidekick.git
cd agent-sidekick
cargo install --path .
```

This puts `agent-sidekick` in `~/.cargo/bin`.

## Use it

Register it as an MCP server. For Claude Code:

```sh
claude mcp add agent-sidekick -- agent-sidekick connect
```

`connect` bridges your client's stdio to the shared daemon and starts the daemon if it is not running.

| Command | Does |
| --- | --- |
| `agent-sidekick connect` | Bridge stdio to the shared daemon (what MCP clients run) |
| `agent-sidekick serve` | Run the daemon in the foreground |
| `agent-sidekick stdio` | Serve one client directly on stdio, with no daemon |
| `agent-sidekick status` | Show the daemon's state |
| `agent-sidekick restart [--force]` | Restart the daemon |

## Configure

Settings load from `~/.config/agent-sidekick.json`, or the path in `AGENT_SIDEKICK_CONFIG`. A missing file means all defaults. State lives in `~/.local/state/agent-sidekick`.

| Variable | Sets |
| --- | --- |
| `AGENT_SIDEKICK_CONFIG` | Path of the settings file |
| `AGENT_SIDEKICK_STATE_DIR` | Where lanes and sockets are kept |
| `AGENT_SIDEKICK_SOCKET` | Path of the daemon socket |
| `AGENT_SIDEKICK_ADAPTERS_FILE` | Adapter definitions |
| `AGENT_SIDEKICK_ROLES_FILE` | Role to adapter mapping |
| `AGENT_SIDEKICK_RULES_FILE` | Rules file: its `rules_file` text is added to prompts as natural-language instructions. Hard command-policy additions go in `extra_deny` in the settings file |
| `AGENT_SIDEKICK_BRIEF_FILE` | Path of a brief file. Executor sends get a line telling the agent to read it; the contents are not inserted, and review roles, review lanes and ordinary Claude-adapter sends get no such line |
| `AGENT_SIDEKICK_EVENTS_LOG` | Where run events are logged |

Set `"verdict_ledger": true` in the settings file to track which finished results you have not judged yet: `agent_send`, `agent_wait` and `agent_status` results then list those lanes under `verdict_owed`. It is off by default.

## Herdr (optional)

With the Herdr terminal manager and its `hc` command installed, each run also opens a watcher pane through `hc run`. Without `hc` on your `PATH` the watcher is skipped and the run goes on.

## Develop

```sh
cargo test
```

The contract tests run against fake agents under `tests/support`, so they need no network and no agent CLI. `tests/live.rs` and `tests/live_codex.rs` talk to the real CLIs.

## Support

If this saves you time, you can buy me a coffee.

<a href="https://ko-fi.com/markad">
  <img src="https://ko-fi.com/img/githubbutton_sm.svg" alt="Support me on Ko-fi" height="36">
</a>

## License

[MIT](LICENSE)
