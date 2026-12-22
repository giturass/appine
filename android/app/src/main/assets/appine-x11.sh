#!/bin/sh
set -eu

if [ "$#" -eq 0 ]; then
    echo 'Usage: appine-x11 COMMAND [ARG...]' >&2
    exit 2
fi

if [ ! -S /run/appine/wayland-0 ]; then
    echo 'appine-x11: Wayland graphical display is not enabled. Enable "Graphical display" in Appine Settings.' >&2
    exit 1
fi

if ! command -v Xwayland >/dev/null 2>&1; then
    echo 'appine-x11: Xwayland is missing. Install it with "apk add xwayland mesa-egl xkbcomp xkeyboard-config" on Alpine or "apt install xwayland" on Debian.' >&2
    exit 1
fi

# Ensure XDG_RUNTIME_DIR and WAYLAND_DISPLAY point to Appine's compositor socket even in non-login shells.
uid=$(id -u)
if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
    if [ -d "/run/user/$uid" ] && [ -w "/run/user/$uid" ]; then
        XDG_RUNTIME_DIR="/run/user/$uid"
    elif mkdir -p /run/user 2>/dev/null && mkdir -m 0700 -p "/run/user/$uid" 2>/dev/null; then
        XDG_RUNTIME_DIR="/run/user/$uid"
    else
        XDG_RUNTIME_DIR="/tmp/appine-runtime-$uid"
        mkdir -m 0700 -p "$XDG_RUNTIME_DIR"
    fi
    export XDG_RUNTIME_DIR
fi
if [ -z "${WAYLAND_DISPLAY:-}" ]; then
    WAYLAND_DISPLAY=wayland-0
    export WAYLAND_DISPLAY
fi
if [ ! -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]; then
    ln -sfn /run/appine/wayland-0 "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/appine-x11.XXXXXX")
xw_pid=""
cleanup() {
    if [ -n "$xw_pid" ]; then
        kill "$xw_pid" 2>/dev/null || true
        wait "$xw_pid" 2>/dev/null || true
    fi
    rm -rf "$tmp"
}
trap cleanup EXIT INT TERM HUP

mkfifo "$tmp/displayfd"
# Launch rootful Xwayland 24+ (native xdg-shell window with dynamic RandR resizing);
# -displayfd synchronizes readiness and lets Xwayland allocate an unused display number.
( exec Xwayland -noreset -displayfd 3 3>"$tmp/displayfd" ) &
xw_pid=$!

disp=""
if ! IFS= read -r disp <"$tmp/displayfd" || [ -z "$disp" ]; then
    echo 'appine-x11: Xwayland failed to start.' >&2
    exit 1
fi

# Keep child X11 toolkits inside the rootful Xwayland display instead of escaping to Wayland.
unset WAYLAND_DISPLAY
export DISPLAY=":$disp"
export XDG_SESSION_TYPE=x11
export GDK_BACKEND=x11
export QT_QPA_PLATFORM=xcb
export SDL_VIDEODRIVER=x11

set +e
"$@"
status=$?
set -e
exit "$status"
