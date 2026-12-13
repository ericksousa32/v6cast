#!/bin/sh
# Installs v6cast for the current user: the program in ~/.local/bin, its
# icons, and its entry in the application menu. The desktop takes the
# window's icon and name from that entry (on Wayland there is no other way).
#
#   ./install.sh               install, or update an earlier install
#   ./install.sh --uninstall   remove what it installed
#
# Run it from the unpacked v6cast-linux tarball, or from a clone after
# `cargo build --release -p v6cast-ui --features vaapi,pipewire` (it then
# takes target/release/v6cast).
# PREFIX=/usr/local (with sudo) installs for every user instead.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
if [ -f "$here/v6cast" ]; then
    # The tarball: everything next to this script.
    program=$here/v6cast
    icons=$here/icons
else
    # A clone: packaging/linux in the repository.
    root=$(cd "$here/../.." && pwd)
    program=$root/target/release/v6cast
    icons=$root/v6cast-ui/assets/icon
fi
entry=$here/v6cast.desktop

if [ -n "${PREFIX:-}" ]; then
    bindir=$PREFIX/bin
    datadir=$PREFIX/share
else
    bindir=$HOME/.local/bin
    datadir=${XDG_DATA_HOME:-$HOME/.local/share}
fi
sizes="16 22 24 32 48 64 128 256 512"

# Lets the menu and the icon theme see the change; none of it is required.
# Caches are only brought up to date where they exist: a cache this script
# made would hide icons that other programs install later without one.
refresh() {
    if [ -f "$datadir/applications/mimeinfo.cache" ] &&
        command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database -q "$datadir/applications" 2>/dev/null || true
    fi
    if [ -f "$datadir/icons/hicolor/icon-theme.cache" ] &&
        command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -q -t "$datadir/icons/hicolor" 2>/dev/null || true
    fi
    for tool in kbuildsycoca6 kbuildsycoca5; do
        if command -v "$tool" >/dev/null 2>&1; then
            "$tool" >/dev/null 2>&1 || true
            break
        fi
    done
}

uninstall() {
    rm -f "$bindir/v6cast" "$datadir/applications/v6cast.desktop" \
        "$datadir/icons/hicolor/scalable/apps/v6cast.svg"
    for size in $sizes; do
        rm -f "$datadir/icons/hicolor/${size}x${size}/apps/v6cast.png"
    done
    refresh
    echo "v6cast removed (your settings in ~/.config/v6cast are kept)."
}

install_all() {
    if [ ! -f "$program" ]; then
        echo "install.sh: $program not found." >&2
        echo "Build it first: cargo build --release -p v6cast-ui --features vaapi,pipewire" >&2
        exit 1
    fi
    install -Dm755 "$program" "$bindir/v6cast"
    for size in $sizes; do
        install -Dm644 "$icons/png/v6cast-$size.png" \
            "$datadir/icons/hicolor/${size}x${size}/apps/v6cast.png"
    done
    install -Dm644 "$icons/v6cast.svg" "$datadir/icons/hicolor/scalable/apps/v6cast.svg"
    # The menu entry starts the installed program by its full path, so it
    # works whether or not that folder is on the PATH.
    mkdir -p "$datadir/applications"
    sed -e "s|^Exec=.*|Exec=\"$bindir/v6cast\"|" \
        -e "s|^TryExec=.*|TryExec=$bindir/v6cast|" \
        "$entry" >"$datadir/applications/v6cast.desktop"
    chmod 644 "$datadir/applications/v6cast.desktop"
    refresh
    echo "v6cast installed: $bindir/v6cast"
    echo "It is in the application menu; a window opened before this keeps its old icon."
    case ":$PATH:" in
        *":$bindir:"*) ;;
        *) echo "Note: $bindir is not on your PATH; the menu entry works all the same." ;;
    esac
}

case "${1:-}" in
    "") install_all ;;
    --uninstall) uninstall ;;
    -h | --help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0" ;;
    *)
        echo "install.sh: unknown option $1 (see --help)" >&2
        exit 2
        ;;
esac
