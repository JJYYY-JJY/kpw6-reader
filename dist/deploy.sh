#!/bin/sh
# Copy the binary, wrapper, probes and test pages to the Kindle (/mnt/us/kpw6) over SSH.
# Uses plain `ssh cat` because the Kindle's dropbear has no scp/sftp in its PATH.
set -eu
cd "$(dirname "$0")/.."
HOST=${KINDLE_HOST:-kindle}
DEST=/mnt/us/kpw6
# The remote commands are built here on purpose: $DEST and the paths are ours, not the Kindle's.
# shellcheck disable=SC2029
put() { ssh "$HOST" "cat > '$2' && chmod +x '$2' 2>/dev/null; true" < "$1"; echo "  $1 -> $2"; }

# shellcheck disable=SC2029
ssh "$HOST" "mkdir -p $DEST/pages"
BIN=target/armv7-unknown-linux-musleabihf/release/kpw6
[ -f "$BIN" ] && put "$BIN" "$DEST/kpw6" || echo "  (no binary yet: $BIN)"
for f in dist/*.sh; do [ "$f" = dist/deploy.sh ] && continue; put "$f" "$DEST/$(basename "$f")"; done
if [ -d testdata/generated ]; then
    for f in testdata/generated/*; do put "$f" "$DEST/pages/$(basename "$f")"; done
fi
