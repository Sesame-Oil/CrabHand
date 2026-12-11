# Freehand Rust

A native port of the Freehand agent harness. The Rust harness does not run through Python. It can run Bash tools with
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

`FREEHAND_RUST_PATH=./rust sh install.sh --rust` installs from a local checkout through Cargo. The manual Rust CI run
produces native binaries as artifacts. To build a container from the repository root:

```sh
docker build -f rust/Dockerfile -t freehand-rs .
docker run --rm -it -v "$PWD":/work -v freehand-rs-data:/data -e OPENAI_API_KEY freehand-rs
```

For Harbor, pass `--ak rust_binary=/absolute/path/to/freehand-rs` to the existing adapter. Use a binary built for the
task container's platform. The adapter uploads it, runs it in the task workspace, and collects Rust session usage.

```sh
freehand-rs
freehand-rs --trust-project
freehand-rs --tui
freehand-rs --trust-project -p 'Review this project and summarize the tests' --json
freehand-rs -c -p 'Continue from the previous task'
freehand-rs --resume-pending              # retry a stalled turn without appending a new user message
freehand-rs web --no-browser              # open the loopback URL printed on stderr
freehand-rs acp                           # configure your editor to launch this over stdio
freehand-rs --snapshots --tui
freehand-rs snapshots diff
freehand-rs snapshots undo
freehand-rs --trust-project skills
freehand-rs mcp list
freehand-rs worktree new feature/example --base main
```

The browser URL grants access to the agent. An interactive terminal opens an editable full-screen composer with
scrollback, command history, Tab completion and Ctrl+C cancellation. Press Ctrl+G to edit your draft in `$VISUAL`
(or `$EDITOR`) without sending it. Up and Down browse history and return to your unsent draft; Ctrl+R searches
it, Ctrl+F searches visible scrollback, and Alt+P picks a model. Ctrl+V attaches a clipboard image on macOS and
on Linux with `wl-paste` or `xclip`. `!` runs a command and shares its output with the next model request;
`!!` runs it locally without sharing. Both work during a model turn; Escape stops just the shell command.
Ctrl+O folds or expands commands' output, including output arriving live. `/login` opens the sign-in choices;
`/logout` removes saved credentials without changing environment variables.
Use `--line` for the line prompt and `/help` to list commands.

## What is implemented

- Rust CLI, terminal interaction, headless execution and JSONL events. The local browser and Electron workbench
  provide multiple projects, standalone workspaces, per-session drafts, image attachments, search, session actions,
  concurrent sessions, an inbox, Git controls, file previews, local file actions, integrated Unix terminals,
  connection profiles, MCP settings and skill editing. The usage panel can read ChatGPT plan limits from Codex CLI.
  The Electron shell can [bundle the Rust backend](../desktop/README.md#use-the-rust-backend). Settings include
  per-connection model favorites and recents, keyboard shortcuts, context budgets, project scripts, and standalone
  workspace storage and owners. A confirmed move promotes an unshared standalone workspace to an unused folder;
  the original conversation keeps its working directory. Unstarted follow-ups return to the
  draft after a stopped or failed web turn while the service is running.
- OpenAI Responses, OpenAI-compatible Chat Completions and Anthropic Messages over HTTP, including SSE parsing,
  live response deltas, provider-specific reasoning settings, image attachments, and tool call results.
- GitHub Copilot via the optional official SDK adapter. Install the [Copilot extra](../docs/copilot.md), point
  `FREEHAND_COPILOT_PYTHON` at that environment's Python, then run
  `freehand-rs login copilot --allow-plaintext --default`. All other agent providers run without this adapter.
- Vertex AI Gemini and Claude via Google Application Default Credentials. Run `gcloud auth application-default login`,
  then `freehand-rs login vertex --project PROJECT` or `freehand-rs login vertex-claude --project PROJECT`. Set a
  different model with `--model`. Rust supports user and service-account credential files and Google Cloud instance
  credentials. Federated credential files use the same optional Google SDK as Python: install the `vertex` extra
  and point `FREEHAND_GOOGLE_PYTHON` at that environment's Python. No `gcloud` process is needed to refresh
  configured credentials. Access tokens stay in memory.
- OpenAI Responses WebSocket steering in `--steer --tui` and `--steer web`. Text entered during a turn is sent to
  the current response when supported; a message not accepted by the service is sent in a follow-up call.
  The client falls back to HTTP if WebSocket transport is unavailable.
- Bash execution with configurable environment filtering, user lifecycle hooks, live output, timeout and Unix
  process-group cancellation. Externally edited transcripts can recover from a provider rejection.
- ChatGPT sign-in with browser OAuth/PKCE and token refresh, hosted API-key presets, gateways and model catalog sync.
- Rust session list, continue, retry, rename, fork, Markdown/HTML export and trash recovery. CLI utilities include
  `trace --request/--verify`, `stats --days/--by-model`, `doctor`, `check`, `gc`, and `update`.
  `gc --dry-run` previews expired Trash, old tool output files and snapshot stores no session still owns.
  You can change providers in a Rust session while keeping its messages and tool results.
- ACP v1 over stdio: create and load sessions, replay archived messages and tool results, send text, images and embedded
  resources, and cancel a running prompt. On Unix, editor-provided stdio and streamable HTTP MCP servers are
  reachable via `freehand-rs mcp` from Bash during the active turn. The editor session reuses connections in memory.
  Sign in from the CLI before using an editor that needs credentials.
- MCP servers from the user's `config.json`: `mcp add`, `list`, `remove`, `tools` and `call`, using stdio or streamable
  HTTP. `mcp add NAME --persistent -- COMMAND [ARGS...]` keeps a Unix stdio server alive across invocations (five
  minutes idle). In `--env` and `--header` values, `${NAME}` expands from the environment at runtime.
- Personal skills and slash commands under `$FREEHAND_HOME/{skills,commands}`, plus trusted project skills and
  commands. Use `skills` to list them, or enter `/NAME arguments` to expand one. CLI, web and ACP expand slash
  commands as user messages. New sessions announce available skills and MCP names. Project files and skills require
  `--trust-project` or a saved trusted-project setting.
- Git worktrees: `worktree new BRANCH [--base REF]` prints the created path; run `worktree merge-back` from a linked
  worktree to merge its branch into the branch checked out in the main worktree. It refuses dirty tracked files
  or an ongoing Git operation. `worktree remove PATH --yes` removes a clean linked worktree with no saved sessions.
  In the web Git panel, review staged, unstaged or untracked files individually, stage or unstage selections and
  discard tracked working-tree changes without changing the index. Review feedback goes into the unsent draft.
  **Create pull request** uses the current GitHub branch and a signed-in GitHub CLI (`gh`). After confirmation it
  can commit all changes if you enter a commit message, push the tracked branch if needed without force, and
  create a PR using your title and body (or commit details). The remote branch can have a different name.
  Without `gh` it returns a compare link instead. **Prepare pull request** only builds a compare link for an
  already pushed branch.
- File snapshots are enabled in interactive terminal, browser, and ACP sessions. The first model request runs while
  the baseline is captured; Bash waits for it. Ambiguous file changes from overlapping turns in the same folder
  are not recorded. Use `--no-snapshots` or `"snapshots": false` to opt out, or `--snapshots` for headless jobs.
  Compare current files with `/diff [all] [PATH]`; `/undo` lists affected files and asks before restoring them.
  In the full-screen terminal, `/rewind` or Escape twice on an empty draft selects a turn, including archived ones.
  You can restore files, the conversation, or both; restoring the conversation puts its text and images back in
  the draft. For a recorded turn use `snapshots diff` and `snapshots undo`, or the local web UI. Undo does not
  rewind the conversation or change the project's Git index. It refuses to apply if the reverse patch overlaps
  current edits. `snapshots rewind ID` takes back multiple turns; use `--path FILE` to restrict a restore, or
  `--force` to replace selected files while keeping a recovery snapshot. Snapshots exclude ignored files, nested
  Git repositories, files over 1 MiB, and the Freehand data directory. Captured project contents are kept under
  `$FREEHAND_HOME/rust-snapshots`.
  The web rewind panel can take back selected files or conversation turns, including archived turns. Rewinding
  into an archive removes later turns and their summaries from the model context, and returns the selected message
  and its images to the draft. Overlapping edits are marked before restore; force applies only to the selected
  conflicting paths, with a recovery copy. **Put conversation back** restores the prior archive chain if there
  have been no new messages. **Fork after this turn** creates a new conversation with its earlier checkpoints.
- Manual context management: `context info` estimates the input size, `context trim --keep-turns N` archives older
  messages at safe turn boundaries, and `context restore ARCHIVE` restores that archive if no new messages were added.
  Set `"compaction": {"enabled": true, "threshold_tokens": N}` to request summaries at a fixed threshold. The runtime
  can also summarize near the model's context limit or after an overflow. Summaries preserve recent tool round trips
  and the original messages remain available in the browser and Markdown/HTML exports.
- ChatGPT plan reset: after a recognized plan-limit error, wait for the reported reset or poll every 60 seconds if no
  reset was reported. Wait at most 5 hours 5 minutes (or `retry_budget_s`, if lower). Only the blocked request is
  retried. Ctrl-C or Stop cancels it; the process must remain running for auto-resume. API key quota errors are not
  polled. Disable with `--no-auto-resume` or `"auto_resume_usage_limit": false` in the settings.

## Compatibility boundaries

| Area | Remaining differences |
| --- | --- |
| Terminal and workbench | Rust has its own terminal and browser layouts, with fewer editor shortcuts and review controls |
| Editor and terminal integration | Persistent editor-supplied MCP subprocesses and the integrated PTY require Unix |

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

### Shared Python/Rust regression tests

With no extra flags, pytest runs the Python cases as usual. Pass `--rust-bin` to run the same product contracts
against both executables; subprocesses use isolated home directories and scripted loopback model servers.
From the repository root:

```sh
uv sync --locked --extra dev
cargo build --locked --manifest-path rust/Cargo.toml
uv run --no-sync pytest -q --rust-bin rust/target/debug/freehand-rs tests/test_acp.py tests/test_empty_replies.py
```

The shared cases currently cover ACP and headless empty-response handling. Python-only tests still run in these
files; passing this command is not a claim that the rest of the Python suite has a Rust equivalent, or that the
executables can read one another's session files.
