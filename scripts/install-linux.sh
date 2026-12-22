#!/bin/sh
# Installs frame-rust for the current user. No root needed.
#
# In a release archive:  ./install.sh
# In the repository:     cargo build --release --locked -p frame-ui -p frame-tools
#                        scripts/install-linux.sh
#
# Run it again to update, or with --uninstall to remove the program and keep settings and library.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
extension=frame-rust@zamiul-rashid.github.io
if [ -f "$here/frame-ui" ]; then
    binaries=$here
    logo=$here/frame-rust.png
    entry=$here/frame-rust.desktop
    extension_source=$here/$extension
else
    repo=$(dirname "$here")
    binaries=$repo/target/release
    logo=$repo/crates/ui/assets/logo.png
    entry=$repo/linux/packaging/frame-rust.desktop
    extension_source=$repo/linux/gnome-shell-extension/$extension
fi
data=${XDG_DATA_HOME:-$HOME/.local/share}
config=${XDG_CONFIG_HOME:-$HOME/.config}
prefix=$HOME/.local/opt/frame-rust
launcher=$HOME/.local/bin/frame-rust
desktop=$data/applications/frame-rust.desktop
icon=$data/icons/hicolor/256x256/apps/frame-rust.png
extension_target=$data/gnome-shell/extensions/$extension

running() {
    for exe in /proc/[0-9]*/exe; do
        case $(readlink "$exe" 2>/dev/null || true) in
            "$prefix"/*) return 0 ;;
        esac
    done
    return 1
}

if running; then
    echo "frame-rust is running. Choose Exit in its tray menu and try again." >&2
    exit 1
fi

case ${1:-} in
--uninstall)
    rm -f "$prefix/frame-ui" "$prefix/frame-tools" "$launcher" "$desktop" "$icon" \
        "$config/autostart/frame-rust.desktop"
    rm -rf "$extension_target"
    rmdir "$prefix" 2>/dev/null || true
    echo "Removed. Settings and library remain in:"
    echo "  $config/frame-rust"
    echo "  $data/frame-rust"
    exit 0
    ;;
"") ;;
*)
    echo "Usage: $0 [--uninstall]" >&2
    exit 2
    ;;
esac

for binary in frame-ui frame-tools; do
    if [ ! -x "$binaries/$binary" ]; then
        echo "$binaries/$binary is missing. Run first:" >&2
        echo "  cargo build --release --locked -p frame-ui -p frame-tools" >&2
        exit 1
    fi
done
missing=$(ldd "$binaries/frame-ui" "$binaries/frame-tools" 2>&1 | grep -E 'not found' | sort -u || true)
if [ -n "$missing" ]; then
    echo "Libraries are missing on this system (docs/linux.md lists the packages):" >&2
    echo "$missing" >&2
    exit 1
fi

mkdir -p "$prefix" "$(dirname "$launcher")" "$(dirname "$desktop")" "$(dirname "$icon")"
install -m 755 "$binaries/frame-ui" "$binaries/frame-tools" "$prefix/"
install -m 644 "$logo" "$icon"
ln -sf "$prefix/frame-ui" "$launcher"
sed "s|^Exec=.*|Exec=\"$prefix/frame-ui\"|" "$entry" > "$desktop"
echo "Installed in $prefix. Open frame-rust from the application menu or run: $launcher"

case ${XDG_CURRENT_DESKTOP:-} in
*GNOME*)
    rm -rf "$extension_target"
    mkdir -p "$(dirname "$extension_target")"
    cp -r "$extension_source" "$extension_target"
    echo "GNOME on Wayland needs its extension. Log out and back in, then run:"
    echo "  gnome-extensions enable $extension"
    ;;
esac
