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

- **Two adapters out of the box.** Codex and Claude Code, each driven through its own command line with session resume. To use others, point `AGENT_SIDEKICK_ADAPTERS_FILE` at your own list; it replaces the built-in one, so keep `codex` and `claude` in it if you still want them. The shipped lists are in `config/`.
- **Roles with fallbacks.** `config/agent-roles.json` maps a role to an ordered list of adapters. When the first one reports a usage limit, the next one takes the job.
- **A command policy.** Every shell command the second agent wants to run passes through a hook that blocks destructive ones and reports each block back to you through `agent_status`.
- **One shared daemon.** Many MCP clients connect to a single background server, which exits by itself after 15 idle minutes.

## Install

You need the agent CLIs you want to use (`claude`, `codex`) on your `PATH`.

**Download a prebuilt binary.** Each command below fetches the [latest release](https://github.com/markadv/agent-sidekick/releases/latest), picks the file for your machine and puts `agent-sidekick` in `~/.local/bin`. Paste it into a terminal.

*macOS and Linux* (Apple Silicon or Intel, arm64 or x86_64):

```sh
(
  set -e
  repo=https://github.com/markadv/agent-sidekick
  tag=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$repo/releases/latest" | sed 's|.*/||')
  arch=$(uname -m | sed 's/arm64/aarch64/')
  case "$(uname -s)" in Darwin) os=apple-darwin ;; *) os=unknown-linux-gnu ;; esac
  name="agent-sidekick-$tag-$arch-$os"
  tmp=$(mktemp -d)
  curl -fsSL "$repo/releases/download/$tag/$name.tar.gz" | tar -xz -C "$tmp"
  mkdir -p ~/.local/bin
  install -m 755 "$tmp/$name/agent-sidekick" ~/.local/bin/agent-sidekick
  rm -rf "$tmp"
  echo "installed $tag"
)
```

If `agent-sidekick` is not found afterwards, `~/.local/bin` is not on your `PATH`. On macOS, run this, then open a new terminal:

```sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc
```

*Windows*: there is no native Windows build, because the server uses Unix sockets. Install [WSL](https://learn.microsoft.com/windows/wsl/install) (`wsl --install` in PowerShell), open the Linux terminal it gives you and paste the macOS and Linux command above. Install the agent CLIs and run the registration step below inside WSL too, because the Windows side cannot see them. The default Ubuntu in WSL is new enough; an older install needs the [Linux note](#linux-note).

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

## Herdr (optional)

With the Herdr terminal manager and its `hc` command installed, each run also opens a watcher pane through `hc run`. Without `hc` on your `PATH` the watcher is skipped and the run goes on.

## Linux note

The Linux binaries are built on Ubuntu 24.04 and need glibc 2.39 or newer. On an older system, build from source.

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
