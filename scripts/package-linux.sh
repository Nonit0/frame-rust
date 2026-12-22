#!/bin/sh
# Builds dist/ with a tar.gz and, when nfpm is installed, deb, rpm and Arch packages.
#
#   cargo build --release --locked -p frame-ui -p frame-tools
#   scripts/package-linux.sh [package release number]
set -eu

cd "$(dirname "$0")/.."
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
RELEASE=${1:-1}
export VERSION RELEASE
extension=frame-rust@zamiul-rashid.github.io
name=frame-rust-$VERSION-$RELEASE-linux-x86_64

rm -rf "dist/$name"
mkdir -p "dist/$name"
install -m 755 target/release/frame-ui target/release/frame-tools "dist/$name/"
install -m 755 scripts/install-linux.sh "dist/$name/install.sh"
install -m 644 crates/ui/assets/logo.png "dist/$name/frame-rust.png"
install -m 644 linux/packaging/frame-rust.desktop LICENSE THIRD_PARTY_NOTICES.txt "dist/$name/"
cp -r "linux/gnome-shell-extension/$extension" "dist/$name/"
tar -C dist --owner=0 --group=0 -czf "dist/$name.tar.gz" "$name"
rm -r "dist/$name"

if command -v nfpm >/dev/null; then
    for packager in deb rpm archlinux; do
        nfpm package -f linux/packaging/nfpm.yaml -p "$packager" -t dist/
    done
else
    echo "nfpm is not installed: only the tar.gz was built." >&2
fi
(cd dist && sha256sum -- frame-rust* > SHA256SUMS.txt && cat SHA256SUMS.txt)
