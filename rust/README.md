# Freehand Rust

A native port of the Freehand agent harness. The Rust executable does not launch Python. It can run Bash tools with
all the permissions of the current user; use a container for untrusted work. Only enable `--trust-project` for a folder
whose instructions you intend to send to the model.

## Build and run

Rust 1.85 or newer, a C compiler for the TLS dependency, and Bash for model tool calls. From the repository root
on Linux or macOS, build and install for your user (no `sudo` needed):

```sh
cargo build --release --locked --manifest-path rust/Cargo.toml
mkdir -p "$HOME/.local/bin"
install -m 755 rust/target/release/freehand-rs "$HOME/.local/bin/freehand-rs"
```

If `cargo` is not on your `PATH` after installing it with rustup, run `export PATH="$HOME/.cargo/bin:$PATH"` first.
If `freehand-rs` is not found after installation, add `export PATH="$HOME/.local/bin:$PATH"` to your shell's startup
file (such as `~/.bashrc` for interactive Bash) and open a new terminal.

From any working directory, run `freehand-rs`. To update it, rebuild and run the `install` command again. The
`freehand` command still runs the Python version.

```sh
freehand-rs
freehand-rs --trust-project
freehand-rs --trust-project -p 'Review this project and summarize the tests' --json
freehand-rs -c -p 'Continue from the previous task'
freehand-rs --resume-pending              # retry a stalled turn without appending a new user message
freehand-rs web --no-browser              # open the loopback URL printed on stderr
freehand-rs acp                           # configure your editor to launch this over stdio
freehand-rs --trust-project skills
freehand-rs mcp list
freehand-rs worktree new feature/example --base main
```

The browser URL grants access to the agent. Do not share it. The web interface is a minimal local UI, not the original
web dashboard. The terminal uses a line-based prompt: `/help` lists commands, `/exit` or EOF quits, and `/retry`
retries an unfinished turn.

## What is implemented

- Rust CLI, terminal interaction, headless execution and JSONL events; a loopback-only browser server with run/stop.
- OpenAI Responses, OpenAI-compatible Chat Completions and Anthropic Messages over HTTP, including SSE parsing,
  image attachments through `--image FILE`, and tool call results.
- Bash execution with timeout and Unix process-group cancellation; editable transcripts and model request traces.
- ChatGPT sign-in with browser OAuth/PKCE and token refresh; OpenAI/Anthropic API key storage and model listing.
- Rust session list, continue, retry, export and trash; trace inspection, usage counts and an offline `doctor` command.
- ACP v1 over stdio: create, load and replay session messages, send text and images or embedded resources, and
  cancel a running prompt. Sign in from the CLI before using an editor that needs credentials.
- MCP servers from the user's `config.json`: `mcp add`, `list`, `remove`, `tools` and `call`, using stdio or streamable
  HTTP. `mcp add NAME --persistent -- COMMAND [ARGS...]` keeps a Unix stdio server alive across invocations (five
  minutes idle). In `--env` and `--header` values, `${NAME}` expands from the environment at runtime.
- Personal skills and slash commands under `$FREEHAND_HOME/{skills,commands}`, plus trusted project skills and
  commands. Use `skills` to list them, or enter `/NAME arguments` to expand one. CLI, web and ACP expand slash
  commands as user messages; project files are used only for sessions created with `--trust-project`.
- Git worktrees: `worktree new BRANCH [--base REF]` prints the created path; run `worktree merge-back` from a linked
  worktree to merge its branch into the branch checked out in the main worktree. It refuses dirty tracked files
  or an ongoing Git operation and does not push. Run `freehand-rs` from the new path to start a separate session.
- ChatGPT plan reset: after a recognized plan-limit error, wait for the reported reset or poll every 60 seconds if no
  reset was reported. Wait at most 5 hours 5 minutes (or `retry_budget_s`, if lower). Only the blocked request is
  retried. Ctrl-C or Stop cancels it; the process must remain running for auto-resume. API key quota errors are not
  polled. Disable with `--no-auto-resume` or `"auto_resume_usage_limit": false` in the settings.

## Compatibility boundaries

The Rust edition is not a drop-in replacement for the Python edition:

| Area | Still missing or different |
| --- | --- |
| Terminal, web and desktop | Full-screen terminal, the original web dashboard and workbench, and desktop packaging |
| ACP | Editor-supplied MCP servers and full history replay (e.g. earlier tool calls) |
| MCP and skills | CLI and explicit skill commands only; no automatic announcements in model context |
| Git | Worktree creation and merge are CLI-only; snapshots, undo and Git dashboard actions are not ported |
| Agent and providers | Copilot, Vertex, WebSocket steering, and advanced context management |

Offline tests exercise providers, OAuth/PKCE, token rotation and MCP via loopback servers, without validating live
sign-ins or endpoints. Rust CI runs the tests on Linux and macOS and checks compilation on Windows without running
the agent there.

It reads compatible settings from `$FREEHAND_HOME/config.json` (default `~/.freehand`) and reuses `auth.json` with the
same lock so rotated tokens stay synchronized. Rust sessions are separate in `$FREEHAND_HOME/rust-sessions`;
Python sessions are not mutated or automatically migrated. Model traces record prompts, tool results and responses
locally, but not API credentials. Protect the Freehand home and do not share traces containing private project data.

```sh
cargo test --locked --manifest-path rust/Cargo.toml
cargo clippy --all-targets --locked --manifest-path rust/Cargo.toml -- -D warnings
```
