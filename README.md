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

- **Five agents out of the box.** Codex, Claude Code, Devin, OpenCode and Pi, each tested live; see [Tested agents](#tested-agents). To use others, point `AGENT_SIDEKICK_ADAPTERS_FILE` at your own list; it replaces the built-in one, so keep the entries you still want. The shipped lists are in `config/`.
- **Roles with fallbacks.** `config/agent-roles.json` maps a role to an ordered list of adapters. When the first one reports a usage limit, the next one takes the job.
- **A command policy.** Every shell command the second agent wants to run passes through a hook that blocks destructive ones and reports each block back to you through `agent_status`.
- **One shared daemon.** Many MCP clients connect to a single background server, which exits by itself after 15 idle minutes.

## Tested agents

Each agent ran the same six live checks: edit a file, run a command, remember the previous turn, stop when cancelled, have a `git push` refused by the sidekick, and keep its context after a restart.

| Agent | Version | Tested on | Date | Result | Known limits |
| --- | --- | --- | --- | --- | --- |
| Codex | 0.163.0 | macOS 27.2.1 | 2026-12-22 | Proven, 6 of 6 | None found |
| Claude Code | 2.1.355 | macOS 27.2.1 | 2026-12-22 | Proven, 6 of 6 | None found |
| Devin | 3000.18.2 | Ubuntu 26.04.1 | 2026-12-22 | Proven, 6 of 6 | Tested only with an SWE-2.1 model |
| OpenCode | 1.19.6 | Ubuntu 26.04.1 | 2026-12-22 | Proven, 6 of 6 | See below. Tested with its free model `big-pickle` |
| Pi | 1.11.0, with `pi-acp` 0.0.36 | Ubuntu 26.04.1 | 2026-12-22 | Proven, 6 of 6 | Needs our extension. Tested with a DeepSeek key |
| DeepSeek Harness | 0.3.0-rc.4 | Ubuntu 26.04.1 | 2026-12-22 | **Not safe yet**, 5 of 6 | Runs `git push` without asking, so the sidekick cannot refuse it. Not in the built-in list |

**Pi** never asks for permission by itself. Install both packages, then the extension that asks the sidekick before each tool runs:

```sh
npm install -g @earendil-works/pi-coding-agent pi-acp
mkdir -p ~/.pi/agent/extensions && agent-sidekick pi-extension > ~/.pi/agent/extensions/agent-sidekick.ts
```

Without the extension the sidekick refuses to open a Pi lane.

**OpenCode** runs commands without asking by default. The built-in entry sets `OPENCODE_PERMISSION` so that it asks before shell commands and edits. The sidekick does not check this when a lane opens, so keep that variable if you write your own entry, and do not give an OpenCode agent looser permissions in its own settings.

The command policy reads each command as text. It stops mistakes, not an agent that hides a path or a command on purpose, for example inside a shell variable.

**Not tested yet:** Kiro, Gemini CLI, Copilot, Cursor, Qwen Code, Goose, Factory Droid, Amp, Kimi Code, Kilo, Cline, Mistral Vibe, Grok Build, Junie, Auggie and Antigravity.

## Install

You need the agent CLIs you want to use (`codex`, `claude`, `devin`, `opencode` or `pi-acp`) on your `PATH`.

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
