#!/bin/sh
# Build on each target OS/architecture. Never copy a developer's home, settings or credentials into the bundle.
set -eu
cd "$(dirname "$0")/../.."
bundle_python() {
  uv run --with pyinstaller pyinstaller --noconfirm --clean --onedir --name freehand \
  --distpath desktop/runtime --workpath desktop/.pyinstaller --specpath desktop/.pyinstaller \
  --collect-all freehand --collect-all anthropic --collect-all prompt_toolkit --collect-all rich \
  --hidden-import freehand.terminal_child --hidden-import freehand.__main__ desktop/bundle_entry.py
}

build_rust() {
  cargo build --release --locked --manifest-path rust/Cargo.toml --target-dir rust/target
}

case "${FREEHAND_DESKTOP_BACKEND:-python}" in
  python) bundle_python ;;
  rust)
    build_rust
    rm -rf desktop/runtime/freehand
    mkdir -p desktop/runtime/freehand
    install -m 755 rust/target/release/freehand-rs desktop/runtime/freehand/freehand
    echo rust > desktop/runtime/freehand/backend ;;
  both)
    build_rust
    bundle_python
    install -m 755 rust/target/release/freehand-rs desktop/runtime/freehand/freehand-rs ;;
  *) echo 'FREEHAND_DESKTOP_BACKEND must be python, rust or both' >&2; exit 2 ;;
esac

bundle_home=$(mktemp -d)
trap 'rm -rf "$bundle_home"' EXIT
FREEHAND_HOME="$bundle_home" desktop/runtime/freehand/freehand --version
if [ "${FREEHAND_DESKTOP_BACKEND:-python}" = both ]; then
  FREEHAND_HOME="$bundle_home" desktop/runtime/freehand/freehand-rs --version
fi
