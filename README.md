# CrabHand

**CrabHand is an independent Rust reimplementation of [Microsoft Freehand][upstream], an agent harness for working
from the terminal or a local browser.** It runs as the native `crabhand` executable and follows Freehand's design
of giving the model a shell tool and control over its context.

**English** · [한국어](README.ko.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) ·
[Français](README.fr.md) · [Español](README.es.md)

## What CrabHand adds to Freehand

Compared with [Python Freehand 0.1.5][upstream], CrabHand adds these workflows:

- **Run natively on Windows.** The Rust CLI uses Git Bash for shell commands without requiring WSL.
  The browser's integrated terminal still requires Unix.
- **Retry an unfinished turn.** Run `crabhand --resume-pending` to retry without adding another user message.
  To move a conversation to a different provider, explicitly use `--switch-connection` with your resume and
  connection options. The new provider will receive the conversation history.
- **Choose the next model while a reply is streaming.** Press Alt+P or use `/model NAME` and `/effort LEVEL`.
  The current turn finishes unchanged. Your selection applies before the next queued message. In the picker,
  Ctrl+R refreshes the list. Manually entered models stay with that connection for this terminal session.
- **Use earned Codex reset credits automatically.** This is off by default. With Codex CLI signed in, use
  `/auto-reset on` to allow redemption in the last five minutes before a credit expires. Separately, run
  `crabhand auto-reset watch-once` in a shell to use one credit if the current five-hour allowance falls to
  5% or less. Keep the watcher running. Check consent with `/auto-reset status` or revoke it with `/auto-reset off`.
  [How the two triggers work](rust/README.md#earned-codex-reset-credits)

CrabHand also brings more Freehand workflows to the terminal:

- **[Next prompt](rust/README.md#next-prompt):** Type `/next` for one suggestion or `/next on` for automatic
  suggestions. In the full-screen terminal, press Tab or → to edit before sending, or Esc to dismiss.
  Suggestions are never sent automatically. Use `/next off` to stop automatic suggestions, which can incur charges.
- **Session recovery:** Use `crabhand sessions trash` to list deleted sessions and `crabhand sessions restore ID`
  to recover one. `crabhand context trim --keep-turns 5` archives older turns instead of deleting them.
- **File and Git tools:** Inspect changes with `crabhand snapshots diff`, undo one file with
  `crabhand snapshots undo --path FILE`, or create a worktree with `crabhand worktree new feature/example`.
- **Scripting:** Request JSON with `crabhand sessions export ID --json` or `crabhand mcp call --json NAME TOOL`.

### Sessions and drafts

- Search user messages and replies across registered projects in the browser. Results show the surrounding text,
  not tool output. Changes to project trust refresh command completion and the skills list without a restart.
- If switching projects or sessions fails to save or load a draft, the browser keeps the original draft in place.
  For images during an active turn, use **Queue** instead of sending a text-only steering message.
- In the terminal, switching sessions detaches unsent images. Reattach them only if you want to share them
  with the new session. The full-screen interface also clears the previous session's draft history cursor.

## Measured performance

CrabHand reads metadata only for matching session IDs, buffers trace writes, and verifies requests one at a time.
The terminal renders just the visible rows of a draft, and model selection reads the catalog once per choice.

| Local operation | Before | After | Reduction |
|---|---:|---:|---:|
| Look up an exact ID among 512 sessions | 4.925 ms | 0.118 ms | 97.6% |
| Write one 1.2 MB request to the trace | 177.118 ms | 3.878 ms | 97.8% |
| Run `stats --all` on a 25.5 MB trace | 36.272 ms | 27.978 ms | 22.9% |
| Peak memory for `trace --verify` on 64 requests | 81.12 MB | 8.06 MB | 90.1% |
| Save a session with 2,048 messages | 11.016 ms | 11.042 ms | Essentially unchanged |

These are medians from local release builds on macOS arm64 with synthetic data, not model response times or
API cost savings. [Measurement details (Korean)](rust/PORT-RESULTS.ko.md#세션-성능과-입력-보존) ·
[Benchmark code](rust/tests/session.rs)

## Quick start

**Prebuilt CLI (no Rust required).** Once a `crabhand-vX.Y.Z` release is published, download the
[archive for your platform](https://github.com/Sesame-Oil/CrabHand/releases) or use the installers below.
Shell tools need Bash, provided by [Git for Windows](https://gitforwindows.org/) on Windows.

Linux and macOS (x86-64 or ARM64):

```sh
curl -fsSL https://raw.githubusercontent.com/Sesame-Oil/CrabHand/main/install-crabhand.sh | sh
export PATH="$HOME/.local/bin:$PATH"
```

Windows x64 (PowerShell):

```powershell
irm https://raw.githubusercontent.com/Sesame-Oil/CrabHand/main/install-crabhand.ps1 | iex
$env:Path = "$env:LOCALAPPDATA\Programs\CrabHand;$env:Path"
```

These commands execute scripts from `main`. Review the [shell](install-crabhand.sh) or
[PowerShell](install-crabhand.ps1) script first. They check SHA-256 before extraction. The `PATH` commands only
apply to the current shell. See the [installation guide](rust/README.md#prebuilt-binaries) for updates and pinning.

**Build from source** if no release is available. On Linux or macOS, install Rust 1.85+, a C compiler and Bash:

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

For source installs, add Cargo's bin directory (normally `$HOME/.cargo/bin`) to `PATH`.
From a project directory:

```sh
crabhand login
crabhand
crabhand -p 'Summarize this project and its test commands'
crabhand web
```

The agent runs shell commands with your account's permissions. Use a container or VM for untrusted projects.
Only enable `--trust-project` in a directory whose instructions you intend to share with the model.

## Features and development

- [Rust guide](rust/README.md) covers providers, the terminal UI, the local web workbench, MCP, ACP, Git worktrees,
  snapshots, settings compatibility, Docker, and offline tests.
- The Electron app requires Node 22.12 or later when built from source. See
  [desktop setup](desktop/README.md#use-the-rust-backend) to build it with the Rust backend.
- The Python implementation and its tests provide a compatibility baseline. Some optional providers use separate
  Python SDK adapters. The Rust and Python implementations share compatible settings and credentials and store
  sessions separately.

Run the Rust test suite from the repository root:

```sh
cargo test --locked --manifest-path rust/Cargo.toml
```

## Upstream and license

CrabHand is maintained under [Sesame-Oil](https://github.com/Sesame-Oil). See [Microsoft Freehand][upstream] for the
original source and benchmark results, and [the Freehand paper](https://arxiv.org/abs/2612.02442) for the research.

CrabHand is distributed under the [MIT License](LICENSE). The license includes the original
`Copyright (c) Microsoft Corporation.` notice. See [Third-Party Notices](THIRD_PARTY_NOTICES.md) for bundled
third-party code and assets.

[upstream]: https://github.com/microsoft/FreeHand
