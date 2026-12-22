#!/bin/sh
# Installs a release build of frame-rust for the current user. No root needed.
#
#   cargo build --release --locked -p frame-ui -p frame-tools
#   scripts/install-linux.sh              install or update
#   scripts/install-linux.sh --uninstall  remove the program, keep settings and library
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
data=${XDG_DATA_HOME:-$HOME/.local/share}
config=${XDG_CONFIG_HOME:-$HOME/.config}
prefix=$HOME/.local/opt/frame-rust
launcher=$HOME/.local/bin/frame-rust
desktop=$data/applications/frame-rust.desktop
icon=$data/icons/hicolor/256x256/apps/frame-rust.png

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
    if [ ! -x "$repo/target/release/$binary" ]; then
        echo "target/release/$binary is missing. Run first:" >&2
        echo "  cargo build --release --locked -p frame-ui -p frame-tools" >&2
        exit 1
    fi
done

mkdir -p "$prefix" "$(dirname "$launcher")" "$(dirname "$desktop")" "$(dirname "$icon")"
install -m 755 "$repo/target/release/frame-ui" "$repo/target/release/frame-tools" "$prefix/"
install -m 644 "$repo/crates/ui/assets/logo.png" "$icon"
ln -sf "$prefix/frame-ui" "$launcher"
cat > "$desktop" <<EOF
[Desktop Entry]
Type=Application
Name=frame-rust
Comment=Live wallpapers
Comment[es]=Fondos de escritorio animados
Exec="$prefix/frame-ui"
Icon=frame-rust
Terminal=false
Categories=Utility;
StartupWMClass=frame-rust
EOF
echo "Installed in $prefix. Open frame-rust from the application menu or run: $launcher"
