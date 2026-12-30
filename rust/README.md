# CrabHand Rust guide

CrabHand is an independent Rust reimplementation of the [Microsoft Freehand](https://github.com/microsoft/FreeHand)
agent harness. The `crabhand` executable runs natively, with separate Python SDK adapters for some optional
providers. Bash commands run with the current user's permissions. Use a container for untrusted work and enable
`--trust-project` only in a directory whose instructions you intend to share with the model.

## Prebuilt binaries

Use the [quick start](../README.md#quick-start) or download a `crabhand-vX.Y.Z` release from
[GitHub Releases](https://github.com/Sesame-Oil/CrabHand/releases). These are CLI builds, not desktop installers.
Use the source build below if there is no matching release. Shell tools need Bash (Git Bash on Windows).

| System | Archive |
|---|---|
| Linux x86-64 | `crabhand-linux-x86_64.tar.gz` |
| Linux ARM64 | `crabhand-linux-aarch64.tar.gz` |
| macOS Intel | `crabhand-macos-x86_64.tar.gz` |
| macOS Apple Silicon | `crabhand-macos-aarch64.tar.gz` |
| Windows x64 | `crabhand-windows-x86_64.zip` |

For manual installation, compare the archive's SHA-256 with its entry in `SHA256SUMS` from the same release.
Use `sha256sum FILE` on Linux, `shasum -a 256 FILE` on macOS or `Get-FileHash FILE -Algorithm SHA256` on Windows.
Extract `crabhand` or `crabhand.exe` to a directory on your `PATH`. Checksums detect corrupt downloads; they are
not independent signatures. These builds are not notarized or signed with a publisher certificate. Linux builds
use glibc on Ubuntu 24.04, not musl. Older distributions may need the source build.

The scripts install to `$HOME/.local/bin` or `%LOCALAPPDATA%\Programs\CrabHand` without admin privileges.
Add the directory to your shell profile or Windows user `Path` for future terminals. Run `crabhand --version`
to check the installation. Close CrabHand and rerun the installer to update. To choose another directory or
install a specific release instead of GitHub's latest, set these variables before invoking the installer:

```sh
export CRABHAND_INSTALL_DIR="$HOME/bin" CRABHAND_VERSION=0.1.0
```

```powershell
$env:CRABHAND_INSTALL_DIR = "$HOME\bin"
$env:CRABHAND_VERSION = '0.1.0'
```

## Build and run

Rust 1.85 or newer, a C compiler for the TLS dependency, and Bash for model tool calls. From the repository root
on Linux or macOS, build and install for your user (no `sudo` needed):

```sh
cargo build --release --locked --manifest-path rust/Cargo.toml
mkdir -p "$HOME/.local/bin"
install -m 755 rust/target/release/crabhand "$HOME/.local/bin/crabhand"
```

If `cargo` is not on your `PATH` after installing it with rustup, run `export PATH="$HOME/.cargo/bin:$PATH"` first.
If `crabhand` is not found after installation, add `export PATH="$HOME/.local/bin:$PATH"` to your shell's startup
file (such as `~/.bashrc` for interactive Bash) and open a new terminal.

From any working directory, run `crabhand`. To update it, rebuild and run the `install` command again. The
`freehand` command still runs the Python version.

`FREEHAND_RUST_PATH=./rust sh install.sh --rust` installs from a local checkout through Cargo. The manual Rust CI run
produces native binaries as artifacts. To build a container from the repository root:

```sh
docker build -f rust/Dockerfile -t crabhand .
docker run --rm -it -v "$PWD":/work -v crabhand-data:/data -e OPENAI_API_KEY crabhand
```

For Harbor, pass `--ak rust_binary=/absolute/path/to/crabhand` to the existing adapter. Use a binary built for the
task container's platform. The adapter uploads it, runs it in the task workspace, and collects Rust session usage.

```sh
crabhand
crabhand --trust-project
crabhand --tui
crabhand --trust-project -p 'Review this project and summarize the tests' --json
crabhand -c -p 'Continue from the previous task'
crabhand --resume SESSION_ID -p 'Follow up'
printf '%s\n' 'Explain this output' | crabhand -p -
crabhand sessions export SESSION_ID -o transcript.html
crabhand --resume-pending              # retry a stalled turn without appending a new user message
crabhand web --no-open                 # open the loopback URL printed on stderr
crabhand acp                           # configure your editor to launch this over stdio
crabhand --snapshots --tui
crabhand snapshots diff
crabhand snapshots undo
crabhand --trust-project skills
crabhand mcp list
crabhand worktree new feature/example --base main
```

As in Python Freehand, `-c` (or `--resume` without an ID) selects the latest session in the current directory
when used with `-p`. If there is no earlier session to continue, it starts a new one unless `--fork` is set.
An empty task or an unknown explicit session ID exits with code 2. `sessions export` defaults to Markdown;
use `--html` or an `.html`/`.htm` output path for HTML (case-insensitive). Both `web --no-open` and
`web --no-browser` are accepted.

The browser URL grants access to the agent. The full-screen terminal follows the Python Freehand layout: your
messages are shaded, replies render Markdown, activity appears above the composer, and the footer shows the model,
effort, estimated context use and cost. Type `?` for shortcuts or `/` for the command menu. Enter sends the draft
(or queues it during a turn), Alt+Enter and Ctrl+J start a new line, and Up on an empty input withdraws a pending
message if it hasn't been passed to the provider. Ctrl+G opens `$VISUAL` or `$EDITOR`; Ctrl+R searches history,
Ctrl+F searches the conversation, Alt+P picks a model, and Alt+Up/Down jump between your messages. Ctrl+V attaches
a clipboard image on macOS and on Linux with `wl-paste` or `xclip`. `!` runs a shell command and shares its output;
`!!` runs locally. Escape stops a running command or turn, and Ctrl+O expands command output. `/login` shows the
sign-in options; `/logout` removes saved credentials without changing environment variables.

A paste event without text also checks for a clipboard image. Click an HTTP or HTTPS URL in a reply to open it,
or right-click to copy it. Wheel scrolling is enabled by default. Drag to copy text, or double-click to copy a word
or path. PgUp/PgDn
move by a page; End returns to the newest line. New output does not pull you away from older lines. Use
`/mouse off` for the terminal's own text selection, `/mouse on` to restore capture, or `/mouse` to toggle.
`/vim on`, `/vim off`, `/thinking titles|full|off` and `/theme auto|dark|light` work during turns too.
In `/resume`, Ctrl+A toggles all folders, Ctrl+R renames and Ctrl+D asks before moving a session to Trash.
`/copy code 2` copies code from the second-to-last reply.

These preferences share `config.json` with Python. `context_bar` accepts `wide` (default), `line` or `block`.
`notify` accepts `bell` (default), `off` or `system`. Turns lasting 30 seconds or more ring the terminal bell
unless disabled; `system` requests native notifications on macOS and in the web UI with browser permission.
The web settings panel also exposes `show_thinking`, `web_theme`, `progress_updates` and `next_question`.

Under Settings → Connections → Advanced, `model_options` maps model IDs to overrides for `context_window`,
`max_output_tokens`, `reasoning_effort`, `request_extra` and `service_tier`. Switching to a model without an
entry restores the connection defaults. For example, to override only the context limit for one model:

```json
{"model_options": {"example-model": {"context_window": 64000}}}
```

Use `/export notes.md` (or `.markdown`) for a Markdown transcript, or `/export` to save the current
conversation as an HTML file named after the session. Use `--line` for the line prompt and `/help` to list commands.

## What is implemented

- Rust CLI, terminal interaction, headless execution and JSONL events. The local browser and Electron workbench
  provide multiple projects, standalone workspaces, per-session drafts, image attachments, search, session actions,
  concurrent sessions, an inbox, Git controls, file previews, local file actions, integrated Unix terminals,
  connection profiles, MCP settings and skill editing. The usage panel can show Codex account limits on request.
  The Electron shell can [bundle the Rust backend](../desktop/README.md#use-the-rust-backend). Settings include
  per-connection model favorites and recents, keyboard shortcuts, context budgets, project scripts, and standalone
  workspace storage and owners. A confirmed move promotes an unshared standalone workspace to an unused folder;
  the original conversation keeps its working directory. Unstarted follow-ups return to the
  draft after a stopped or failed web turn while the service is running.
- OpenAI Responses, OpenAI-compatible Chat Completions and Anthropic Messages over HTTP, including SSE parsing,
  live response deltas, provider-specific reasoning settings, image attachments, and tool call results.
- GitHub Copilot via the optional official SDK adapter. Install the [Copilot extra](../docs/copilot.md), point
  `FREEHAND_COPILOT_PYTHON` at that environment's Python, then run
  `crabhand login copilot --allow-plaintext --default`. All other agent providers run without this adapter.
- Vertex AI Gemini and Claude via Google Application Default Credentials. Run `gcloud auth application-default login`,
  then `crabhand login vertex --project PROJECT` or `crabhand login vertex-claude --project PROJECT`. Set a
  different model with `--model`. Rust supports user and service-account credential files and Google Cloud instance
  credentials. Federated credential files use the same optional Google SDK as Python: install the `vertex` extra
  and point `FREEHAND_GOOGLE_PYTHON` at that environment's Python. No `gcloud` process is needed to refresh
  configured credentials. Access tokens stay in memory.
- Switch models during a turn with `Alt+P`, `/model`, `/model NAME` or the web model picker. The current turn
  finishes on its original model. The last valid selection applies before the next turn, including queued messages.
  Once applied, an explicit model choice on the active connection also becomes the default for new sessions.
  A startup `--model` override or a choice on a different connection does not change this default.
  While a switch is pending, Enter queues a follow-up instead of steering the current response.
  Search by model ID and connection name in the web picker or the terminal. The web picker searches other saved
  lists without querying their providers. In the idle terminal model picker, `Ctrl+B` opens the connection list.
  Choosing a connection changes the session immediately, then opens its models. Use `/connection` to switch directly.
- Insert `/skill-name` while composing a terminal prompt. Tab or Enter completes an inline skill without sending.
  A skill is expanded once per prompt. Examples inside backticks and fenced code are ignored.
- In trusted projects, `AGENTS.md` takes priority in each directory. Set `instruction_fallbacks` in `config.json`
  to an ordered list of plain filenames such as `["CLAUDE.md", "CRABHAND.md"]`, or `[]` to disable fallback.
  The default is `["CLAUDE.md"]`.
- Anthropic prompt-cache refresh is **off by default**. Set `"cache_keepalive_s": 240` to allow additional billable
  zero-output requests while a command runs. `cache_keepalive_max` caps refreshes per model response (0 disables).
  Refreshes stop on a miss or failure and are skipped without known savings or with a positive `max_cost_usd`.
  A positive cost limit also stops further model calls when prior spending is unknown.
- In the browser, Search groups sessions by project and includes matching conversation text. Use Inbox to mark
  finished sessions read or unread. Push confirms the destination remote and branch before sending one branch.
- OpenAI Responses WebSocket steering in `--steer --tui` and `--steer web`. Text entered during a turn is sent to
  the current response when supported; a message not accepted by the service is sent in a follow-up call.
  The client falls back to HTTP if WebSocket transport is unavailable.
- Bash execution with configurable environment filtering, user lifecycle hooks, live output, timeout and Unix
  process-group cancellation. Externally edited transcripts can recover from a provider rejection.
- ChatGPT sign-in with browser OAuth/PKCE and token refresh, hosted API-key presets, gateways and model catalog sync.
- Rust session list, continue, retry, rename, fork, Markdown/HTML export and trash recovery. CLI utilities include
  `trace --request/--verify`, `stats --days/--by-model`, `doctor`, `check`, `gc`, and `update`.
  `gc --dry-run` previews expired Trash, old tool output files and unused snapshot refs and stores.
  You can change providers in a Rust session while keeping its messages and tool results.
- ACP v1 over stdio: create and load sessions, replay archived messages and tool results, send text, images and embedded
  resources, and cancel a running prompt. On Unix, editor-provided stdio and streamable HTTP MCP servers are
  reachable via `crabhand mcp` from Bash during the active turn. The editor session reuses connections in memory.
  Sign in from the CLI before using an editor that needs credentials.
- MCP servers from the user's `config.json`: `mcp add`, `list`, `remove`, `tools` and `call`, using stdio or streamable
  HTTP. `mcp add NAME --persistent -- COMMAND [ARGS...]` keeps a Unix stdio server alive across invocations (five
  minutes idle). The server runs in its configured `cwd`, otherwise the Git root or current directory. Each
  resolved directory has its own server. In `--env` and `--header` values, `${NAME}` expands from the environment.
  For remote OAuth servers use `crabhand mcp login NAME` (`--no-browser` prints the link without opening it).
  `crabhand mcp logout NAME` forgets the local grant; it does not revoke the account at the provider.
  A Bearer challenge with `resource_metadata` during initialization can start sign-in automatically.
  Set `FREEHAND_MCP_AUTOLOGIN=0` for unattended jobs. An explicit Authorization header takes precedence.
  Public clients use PKCE with a loopback callback, dynamic registration or an `oauth` object with `client_id`
  and optional `scope` in the server entry. Use HTTPS except for loopback tests. Resource metadata must share
  the MCP origin; authorization and token endpoints must share the issuer origin. Redirects are not followed.
  Local grants in `$FREEHAND_HOME/mcp-oauth/` are bound to the configured URL and refreshed when supported.
  A failed renewal requires a fresh login. A `tools/call` is never retried for authentication.
- Interactive questions are enabled in the browser and full-screen terminal for OpenAI Responses, Chat and
  Anthropic. Choose **Settings → Proactive questions** or set `"request_user_input": false` in `config.json`
  to disable the tool on future turns. Press F2 in the terminal or use the browser card to answer or skip.
  Waiting questions open automatically. Click an option or use ↑/↓ and Enter. Esc hides the card; F2 reopens it.
  No option is preselected. A group holds one to three questions. The model can continue other work or wait
  explicitly. Ordinary messages do not release a waiting question. Unanswered requests expire with the turn;
  partially filled browser answers can be moved to the draft. Headless runs do not expose the tool.
- **Settings → Language** sets `web_language` to `auto`, `ko` or `en`. Auto uses the browser language.
  Korean labels cover the main browser controls, settings and question cards. Conversation content, diagnostics,
  user filenames and terminal output remain unchanged.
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
  Git repositories, partial downloads, files over 10 MiB, and the Freehand data directory.
  Each turn has a 100 MiB budget for new or dirty files (the initial scan can count the entire folder).
  Keep up to 100 checkpoints per session. `gc` expires idle checkpoint indexes after 30 days unless needed
  for recovery, and compacts shared stores while preserving recent objects for at least a day.
  Captured project contents are kept under `$FREEHAND_HOME/rust-snapshots`.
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

### Image attachments

The CLI, terminal, browser and ACP accept up to eight PNG, JPEG, GIF or WebP attachments, up to 20 MB per original.
ACP also limits the entire message, including base64, to 32 MiB. Images within the byte budget are sent unchanged.
For larger images, CrabHand makes a local copy up to 4096 pixels on the longer side, rejecting inputs over 40 MP
when resizing. JPEG stays JPEG; other resized formats become PNG, so animated images lose their animation.
Original files are not modified. The browser shows the before/after sizes. Click an attachment to preview it,
copy it as PNG or save the displayed copy. Clipboard access requires a browser that permits image writes.

The default output budget is 4,000,000 bytes per image. Set `image_max_bytes` in the connection's advanced settings
or override it for a model (1,024–4,000,000 bytes). For example:

```json
{
  "image_max_bytes": 3000000,
  "model_options": { "vendor/model": { "image_max_bytes": 1500000 } }
}
```

Sent images are stored once per session under `image-blobs/`, keyed by SHA-256. The transcript and request
traces keep short `freehand-image:` references; keep the folder with the session. `trace --request` expands the
references and `trace --verify` checks the reconstructed request. A branch copies the images in its retained history.
Deleting or changing the original does not change earlier turns. Reattach the file to send a newer version.

In an edited transcript, only explicit user image blocks (including nested tool results) import local paths or
`file:` URLs. Use a regular PNG, JPEG, GIF or WebP in the workspace, session `images/` or temporary directory.
These files are limited to 20 MB or the smaller configured `image_max_bytes`. Unavailable images are replaced
individually with text notes. Plain text and tool arguments do not attach files.

### Next prompt

`/next` asks the current model for an optional follow-up after a completed turn. `/next on` enables automatic
suggestions (off by default, shared with web); `/next off` disables them and `/next status` shows the setting.
The full-screen terminal displays a suggestion only in an empty composer. Press Tab or → to edit it, Esc to
dismiss it, or just type a different prompt. Only Enter sends your draft. Line mode prints `Next:` instead.
A suggestion uses a separate, potentially billable model call without tools and is not added to the transcript.

### Earned Codex reset credits

In the terminal, `/auto-reset on` opts in for the current Codex account and workspace. `/auto-reset` shows
status and `/auto-reset off` revokes consent without needing a working Codex login. From a shell, use
`crabhand auto-reset on`, `crabhand auto-reset status` or `crabhand auto-reset off`. These use the same
account setting as the web workbench and do not start a separate background service.

With auto-reset on, `crabhand auto-reset watch-once` runs in the foreground. Every 10 seconds it checks
this account’s current five-hour window. At 5% remaining or below it submits at most one reset using the
earliest-expiring credit selected at startup. It stops on a window or account change, a prior reset or
withdrawal of consent. Stop this watcher with Ctrl+C; the separate expiry setting remains unchanged.

In the browser workbench, **Usage → Codex account limits** shows limits and earned reset credits for the account
signed in to Codex, which can differ from the CrabHand login. The terminal context bar does not query Codex.
CrabHand uses the standalone CLI or the Codex bundled with the registered OpenAI VS Code extension.
Automatic redemption is off by default. Turn it on and confirm to let CrabHand use an eligible credit
in the last five minutes before the **credit** expires. This is independent of the usage window's usual reset.
CrabHand rechecks the selected ChatGPT account, workspace and credit through the
[Codex CLI app server](https://developers.openai.com/codex/app-server#8-earned-rate-limit-resets-chatgpt).
It does not read Codex credentials directly and inherits the CLI's `CODEX_HOME`, if set. Use a recent Codex CLI
that reports credit details and supports redemption. Credits without a known expiry are not used automatically.

The check only runs while a CrabHand interactive terminal or web backend is running. It does not wake a closed
app or a stopped daemon. If you switch Codex accounts or workspaces, turn the option off and on again to approve
the new account. Turning it off prevents further requests, but cannot cancel a redemption already submitted.

## Publishing a CLI release

1. Match the Rust package version in `rust/Cargo.toml` and `rust/Cargo.lock`. Use a new `X.Y.Z` version for each
   release. Python and Electron have their own release cycle.
2. From **Actions → CrabHand release → Run workflow**, test the intended ref without publishing. The workflow
   runs Rust CI, builds and tests the five native archives, and uploads the `crabhand-release` artifact with
   `SHA256SUMS`. The repository needs access to all five GitHub-hosted runner types, including Linux ARM64.
3. To publish, push an annotated tag named `crabhand-vX.Y.Z` on the tested commit. For example, for version
   `0.1.0` at the current commit:

   ```sh
   git tag -a crabhand-v0.1.0 -m 'CrabHand 0.1.0'
   git push origin crabhand-v0.1.0
   ```

   This rebuilds from the tag and publishes a public GitHub Release marked **Latest** after all checks pass.
   Do not use `vX.Y.Z`: that prefix triggers the Python publisher. A manual run never creates a release.

## Compatibility boundaries

| Area | Remaining differences |
| --- | --- |
| CLI | `status` and `stats` print JSON in Rust, and `update` rebuilds from a Rust checkout. |
| Terminal | Rust has simpler Markdown styling, paste handling, mouse selection and sign-in prompts. |
| Workbench | Rust has its own browser layout with fewer review controls. |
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
node --test rust/tests/web_drafts.mjs  # optional browser state checks; no npm install needed
cargo clippy --all-targets --locked --manifest-path rust/Cargo.toml -- -D warnings
```

## License

CrabHand is distributed under the [MIT License](../LICENSE) with the original Microsoft Corporation copyright
notice. See [Third-Party Notices](../THIRD_PARTY_NOTICES.md) for bundled third-party code and assets.
