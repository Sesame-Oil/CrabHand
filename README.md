# CrabHand

**CrabHand is an independent Rust reimplementation of [Microsoft Freehand][upstream], an agent harness for working
from the terminal or a local browser.** It runs as the native `crabhand` executable and follows Freehand's design
of giving the model a shell tool and control over its context.

**English** · [한국어](README.ko.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) ·
[Français](README.fr.md) · [Español](README.es.md)

## Quick start

On Linux or macOS, install Rust 1.85 or later, a C compiler, and Bash. Then build from this repository:

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

Ensure Cargo's bin directory (normally `$HOME/.cargo/bin`) is on your `PATH`. From a project directory:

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
