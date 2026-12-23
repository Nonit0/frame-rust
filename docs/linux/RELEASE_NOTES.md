Linux packages of a modified version of [frame-rust](https://github.com/aliumutidiz/frame-rust) by
[Ali Umut İdiz](https://github.com/aliumutidiz) and contributors, based on their v2.5.3 and later fixes. On Windows, use the
[original release](https://github.com/aliumutidiz/frame-rust/releases/latest).

New in this version:

- Your own images, videos and folders in the wallpapers that ask for them.
- The cover and title of the current song in scenes that show them.
- Scripts in scenes can start and stop animations and sounds, and change the volume.
- Web wallpapers can play local videos.
- The color settings (saturation, hue, brightness, contrast, gamma) now work on video wallpapers.
- Properties appear only when they apply, with their names in your language.
- A wallpaper that crashes starts again by itself, up to three times.
- A notice when there is a new version.
- Everything in v2.5.3 of the original, including the Spanish interface.

| Distribution | Command |
| --- | --- |
| Ubuntu 22.04+, Linux Mint 21+, Debian 12+ | `sudo apt install ./frame-rust_*_amd64.deb` |
| Fedora | `sudo dnf install ./frame-rust-*.x86_64.rpm` |
| openSUSE Tumbleweed | `sudo zypper install --allow-unsigned-rpm ./frame-rust-*.x86_64.rpm` |
| Arch, Manjaro, EndeavourOS | `sudo pacman -U ./frame-rust-*.pkg.tar.zst` |
| Others with glibc 2.35 or newer | unpack the `.tar.gz` and run `./install.sh` |

On GNOME (Wayland), log out and back in after installing, then run
`gnome-extensions enable frame-rust@zamiul-rashid.github.io`.

What works on each desktop, and the known limits, are in the
[README](https://github.com/Nonit0/frame-rust#desktops). `SHA256SUMS.txt` has the checksums.
