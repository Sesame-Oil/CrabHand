#!/bin/sh
# Test each native archive through the installer, with only local fixture downloads.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' 0
asset=$(basename "$1")
cp "$1" "$work/$asset"
(cd "$work" && shasum -a 256 "$asset" > SHA256SUMS)
cat > "$work/curl" <<'MOCK'
#!/bin/sh
set -eu
while [ "$1" != '-o' ]; do shift; done
[ "$3" = "$MOCK_BASE/${3##*/}" ] || exit 1
cp "$MOCK_DIR/${3##*/}" "$2"
MOCK
chmod +x "$work/curl"
export MOCK_DIR=$work PATH="$work:$PATH" CRABHAND_INSTALL_DIR="$work/my bin"
export CRABHAND_VERSION=0.1.0 MOCK_BASE=https://github.com/Sesame-Oil/CrabHand/releases/download/crabhand-v0.1.0
sh "$root/install-crabhand.sh"
cp "$CRABHAND_INSTALL_DIR/crabhand" "$work/original"
unset CRABHAND_VERSION
export MOCK_BASE=https://github.com/Sesame-Oil/CrabHand/releases/latest/download
printf 'corrupted' >> "$work/$asset"
if sh "$root/install-crabhand.sh" 2> "$work/error"; then exit 1; fi
grep -q 'SHA256 verification failed' "$work/error"
cmp "$work/original" "$CRABHAND_INSTALL_DIR/crabhand"
cp "$1" "$work/$asset"
sh "$root/install-crabhand.sh"
"$CRABHAND_INSTALL_DIR/crabhand" --version
