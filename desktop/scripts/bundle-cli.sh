#!/bin/sh
# Build on each target OS/architecture. Never copy a developer's home, settings or credentials into the bundle.
set -eu
cd "$(dirname "$0")/../.."
if [ "${FREEHAND_DESKTOP_BACKEND:-python}" = rust ]; then
  cargo build --release --locked --manifest-path rust/Cargo.toml --target-dir rust/target
  rm -rf desktop/runtime/freehand
  mkdir -p desktop/runtime/freehand
  install -m 755 rust/target/release/freehand-rs desktop/runtime/freehand/freehand
else
  uv run --with pyinstaller pyinstaller --noconfirm --clean --onedir --name freehand \
  --distpath desktop/runtime --workpath desktop/.pyinstaller --specpath desktop/.pyinstaller \
  --collect-all freehand --collect-all anthropic --collect-all prompt_toolkit --collect-all rich \
  --hidden-import freehand.terminal_child --hidden-import freehand.__main__ desktop/bundle_entry.py
fi
FREEHAND_HOME="$(mktemp -d)" desktop/runtime/freehand/freehand --version
