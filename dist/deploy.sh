#!/bin/sh
# Copy the binary, wrapper, probes and test pages to the Kindle (/mnt/us/kpw6) over SSH.
# Uses plain `ssh cat` because the Kindle's dropbear has no scp/sftp in its PATH.
# Each file is written next to the old one as NAME.part and then renamed over it: a failed copy
# leaves the old file whole, and a script that is running (kpw6-run.sh, for the whole reading
# session) keeps reading its old text instead of a file rewritten under it. Stops at the first
# file that fails, with a non-zero exit.
#   KINDLE_HOST (default kindle), KINDLE_DEST (default /mnt/us/kpw6; testing)
set -eu
cd "$(dirname "$0")/.."
HOST=${KINDLE_HOST:-kindle}
DEST=${KINDLE_DEST:-/mnt/us/kpw6}
# The remote commands are built here on purpose: $DEST and the paths are ours, not the Kindle's.
# chmod may fail on the vfat /mnt/us (no modes there); that is fine.
# shellcheck disable=SC2029
put() {
    if ssh "$HOST" "cat > '$2.part' && { chmod +x '$2.part' 2>/dev/null || true; } && mv -f '$2.part' '$2' \
        || { rm -f '$2.part'; exit 1; }" <"$1"; then
        echo "  $1 -> $2"
    else
        echo "deploy: copying $1 to $2 failed (the old one is left as it was)" >&2
        exit 1
    fi
}

# shellcheck disable=SC2029
ssh "$HOST" "mkdir -p '$DEST/pages'"
BIN=target/armv7-unknown-linux-musleabihf/release/kpw6
if [ -f "$BIN" ]; then put "$BIN" "$DEST/kpw6"; else echo "  (no binary yet: $BIN)"; fi
for f in dist/*.sh; do [ "$f" = dist/deploy.sh ] && continue; put "$f" "$DEST/$(basename "$f")"; done
if [ -d testdata/generated ]; then
    for f in testdata/generated/*; do put "$f" "$DEST/pages/$(basename "$f")"; done
fi
