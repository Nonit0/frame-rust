#!/usr/bin/env bash
# Collects the pkg-config files and linker symlinks of the development packages frame-rust needs
# on Debian, Ubuntu and Linux Mint, without root and without installing anything.
#
# The runtime libraries must already be installed; only their -dev metadata is unpacked into a
# private folder. Usage:
#
#   scripts/linux-dev-sysroot.sh          # prepare the folder
#   source ~/.cache/frame-rust-dev/env.sh # then build with cargo as usual
#
# On a machine where you can install packages, skip this and run instead:
#   sudo apt install libasound2-dev libwebkit2gtk-4.1-dev
set -euo pipefail

packages=(libasound2-dev libwebkit2gtk-4.1-dev)
root="${FRAME_RUST_DEV_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/frame-rust-dev}"
libdir="/usr/lib/$(dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null || echo x86_64-linux-gnu)"
sysroot="$root/sysroot"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

mapfile -t wanted < <(
    apt-cache depends --recurse --no-recommends --no-suggests --no-conflicts --no-breaks \
        --no-replaces --no-enhances "${packages[@]}" |
        grep -E '^[a-z0-9]' | grep -E -- '(-dev|^uuid-dev)$|^x11proto' | sort -u
)
echo "Downloading ${#wanted[@]} development packages..."
cd "$work"
for package in "${wanted[@]}"; do
    # Pure virtual names have nothing to download.
    apt-get download "$package" >/dev/null 2>&1 || echo "  skipped $package"
done

mkdir -p "$sysroot/lib" "$sysroot/pkgconfig"
for deb in ./*.deb; do
    mkdir unpacked
    dpkg-deb --extract "$deb" unpacked
    find unpacked -name '*.pc' -exec cp -f {} "$sysroot/pkgconfig/" \;
    while IFS= read -r link; do
        target="$libdir/$(basename "$(readlink "$link")")"
        [[ -e "$target" || -e "/lib/${libdir#/usr/lib/}/$(basename "$target")" ]] &&
            ln -sfn "$target" "$sysroot/lib/$(basename "$link")"
    done < <(find unpacked -name '*.so' -type l)
    rm -rf unpacked
done

cat >"$root/env.sh" <<ENV
export PKG_CONFIG_PATH="$sysroot/pkgconfig\${PKG_CONFIG_PATH:+:\$PKG_CONFIG_PATH}"
export LIBRARY_PATH="$sysroot/lib\${LIBRARY_PATH:+:\$LIBRARY_PATH}"
ENV
echo "Ready. Run: source $root/env.sh"
