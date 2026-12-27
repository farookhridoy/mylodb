#!/usr/bin/env bash
# Runs apps/desktop/scripts/linux-smoke.mjs against a built MyLoDB on a virtual screen: once with a password store and the systemd
# timer, once without any password store.   scripts/linux-check.sh <program> <folder for screenshots>
set -euo pipefail
program=$(realpath "$1"); shots=$2; here=$(cd "$(dirname "$0")/.." && pwd)
smoke="$here/apps/desktop/scripts/linux-smoke.mjs"
# the user's own systemd, as in a desktop session
sudo loginctl enable-linger "$(id -un)"
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
for _ in $(seq 1 50); do [ -S "$XDG_RUNTIME_DIR/systemd/private" ] && break; sleep 0.2; done
echo "== with a password store"
SMOKE_KEYRING=1 SMOKE_SYSTEMD=1 xvfb-run -a -s "-screen 0 1400x900x24" dbus-run-session -- bash -c \
  'printf "\n" | gnome-keyring-daemon --unlock --components=secrets >/dev/null; exec node "$1" "$2" "$3"' _ "$smoke" "$program" "$shots/keyring" || failed=1
echo "== without one"
DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent" xvfb-run -a -s "-screen 0 1400x900x24" node "$smoke" "$program" "$shots/plain" || failed=1
exit "${failed:-0}"
