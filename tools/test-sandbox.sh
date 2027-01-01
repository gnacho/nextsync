#!/bin/sh
# Cargo runner (.cargo/config.toml): keeps tests away from the developer's own
# state, settings, trash and login keyring.
#
# `cargo run` starts the app binaries, which pass through untouched. Anything
# else is treated as a test binary and gets a temporary HOME and XDG folders and
# no session bus, so a new test cannot reach the real ones.
#
# NEXTSYNC_TEST_KEYRING=1 keeps the session bus, for the ignored keyring tests.

case "${1##*/}" in
    nextsync | native-engine-cli) exec "$@" ;;
esac

sandbox=$(mktemp -d "${TMPDIR:-/tmp}/nextsync-test.XXXXXX") || exit 1
trap 'rm -rf "$sandbox"' EXIT
mkdir -m 700 "$sandbox/run" || exit 1

# The display stays usable for the GTK tests: both of these default to places
# that are about to move.
case "${WAYLAND_DISPLAY-}" in
    "" | /*) ;;
    *) export WAYLAND_DISPLAY="${XDG_RUNTIME_DIR-}/$WAYLAND_DISPLAY" ;;
esac
export XAUTHORITY="${XAUTHORITY:-${HOME-}/.Xauthority}"

if [ "${NEXTSYNC_TEST_KEYRING-}" != 1 ]; then
    export DBUS_SESSION_BUS_ADDRESS=disabled:
    export XDG_RUNTIME_DIR="$sandbox/run"
    unset GNOME_KEYRING_CONTROL
fi

export HOME="$sandbox"
export XDG_CONFIG_HOME="$sandbox/.config"
export XDG_DATA_HOME="$sandbox/.local/share"
export XDG_STATE_HOME="$sandbox/.local/state"
export XDG_CACHE_HOME="$sandbox/.cache"
unset XDG_DESKTOP_DIR
export GIO_USE_VFS=local
export GSETTINGS_BACKEND=memory
export NEXTSYNC_TEST_SANDBOX="$sandbox"

"$@"
