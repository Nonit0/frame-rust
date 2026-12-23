<p align="center">
  <img src="crates/ui/assets/logo.png" alt="frame-rust logo" width="96" />
</p>

<h1 align="center">frame-rust for Linux</h1>

<p align="center">
  Live wallpapers for Linux on X11 and Wayland: Wallpaper Engine scenes, Live2D, video and web pages, with a library window and a tray icon.
</p>

<p align="center">
  <img src="docs/assets/linux/demo.webp" alt="Changing the hue of a video wallpaper of the Sun, then switching to a synthwave wallpaper by double-clicking it in the library" width="900" />
</p>

> [!IMPORTANT]
> This is a modified version of **[frame-rust](https://github.com/aliumutidiz/frame-rust)** by
> **[Ali Umut İdiz](https://github.com/aliumutidiz)** and its contributors, who wrote the engine, the
> renderer, the formats and the interface. This fork adds the Linux desktop support described below
> (changes made since December 2026). It is not an official release: report Linux problems
> [here](https://github.com/Nonit0/frame-rust/issues), not to the original project.
> **On Windows, use the [original](https://github.com/aliumutidiz/frame-rust/releases/latest).**

## Install

Get the file for your distribution from [Releases](https://github.com/Nonit0/frame-rust/releases/latest) (x86_64 only):

| Distribution | Command |
| --- | --- |
| Ubuntu 22.04+, Linux Mint 21+, Debian 12+ | `sudo apt install ./frame-rust_*_amd64.deb` |
| Fedora | `sudo dnf install ./frame-rust-*.x86_64.rpm` |
| openSUSE Tumbleweed | `sudo zypper install --allow-unsigned-rpm ./frame-rust-*.x86_64.rpm` |
| Arch, Manjaro, EndeavourOS | `sudo pacman -U ./frame-rust-*.pkg.tar.zst` |
| Others with glibc 2.35 or newer | unpack the `.tar.gz` and run `./install.sh` (no root) |

Then open **frame-rust** from the application menu.

- **GNOME on Wayland** also needs its extension, which the packages include. Log out and back in, then run
  `gnome-extensions enable frame-rust@zamiul-rashid.github.io`.
- **Video** needs `libmpv.so.2`. Ubuntu 22.04 and Mint 21 only have an older one, so video does not play there.
- **YouTube** needs [`yt-dlp`](https://github.com/yt-dlp/yt-dlp). `ffmpeg` is optional, for HD downloads.
- **Wallpaper Engine scenes** need the `assets` folder of your own Wallpaper Engine installation. A Steam library is
  detected automatically.

Building from source, dependencies and command line use: [docs/linux.md](docs/linux.md).

## Screenshots

| Library and properties | On the desktop, behind the icons |
| --- | --- |
| <img src="docs/assets/linux/library.jpg" alt="Library window with seven wallpapers and the properties of the selected one, over a video of the Sun" /> | <img src="docs/assets/linux/desktop.jpg" alt="Cinnamon desktop with folders and panel over an animated synthwave sunset" /> |

Taken on Cinnamon with wallpapers from the free catalog in Discover. Sun footage: NASA/SDO, also from Discover.

## Desktops

| Desktop | Session | Desktop icons | Pauses behind maximized and full-screen windows |
| --- | --- | --- | --- |
| Cinnamon | X11 | stay on top | yes |
| Xfce, MATE | X11 | covered | yes |
| i3, Openbox | X11 | none | yes |
| KDE Plasma 6 | Wayland | covered | yes |
| GNOME 46 and 51 | Wayland, with the extension | see [GNOME.md](docs/linux/GNOME.md) | yes |
| Sway, Hyprland | Wayland | none | full screen |
| labwc | Wayland | none | yes |

All of these were tested. Cinnamon was tested on a real computer; the others ran in containers with an Intel GPU or
software rendering, so real multi-monitor setups and NVIDIA on Wayland are untested. Other Wayland compositors with
`wlr-layer-shell` should work too. Where icons are covered, clicks still reach the desktop below.

Differences on Wayland:

- One wallpaper cannot span several monitors. Each monitor can have its own, or the same one.
- Apps cannot reserve global shortcuts. Bind `frame-rust --pause`, `--mute` and `--next` to keys in your desktop's settings.

frame-rust says when there is a new version, but you install it yourself. A switch in Settings turns the check off.
Windows applications cannot be wallpapers on Linux.

## Formats

| Format | Support |
| --- | --- |
| **Scenes** | Wallpaper Engine `.pkg` and `scene.json`: effects, particles, puppet warp, 3D models, SceneScript, audio reaction, your own images and videos, the cover and title of the current song, clickable shortcuts to programs and websites. Complex scenes can look different from Wallpaper Engine. |
| **Video and images** | MP4, MKV, WebM, MOV, AVI, GIF, PNG, JPG and WebP through `libmpv`, decoded by the GPU where the driver allows it |
| **Web** | HTML pages with the Wallpaper Engine API, including files and folders you choose, in WebKitGTK. Pages made for Chromium can look different. |
| **Live2D** | Cubism 3, 4 and 5 models (`.model3.json`, `.zip`, `.7z`) |
| **Music** | Cover, title and spectrum of the current player (MPRIS) |
| **YouTube** | Direct stream or download, through `yt-dlp` |

Rendering also pauses on battery and while the screen is locked. Each case has a switch in Settings. On laptops with two
GPUs the integrated one is used unless you choose otherwise.

## Credits

- **[Ali Umut İdiz](https://github.com/aliumutidiz)**, author of [frame-rust](https://github.com/aliumutidiz/frame-rust).
- **[Zamiul Rashid](https://github.com/Zamiul-rashid)**: the first Wayland host, the GNOME Shell extension and video on Linux.
- **[Seraph919](https://github.com/Seraph919)**: Linux core and command line support, and the layer-shell backend.
- Everyone else in the [list of contributors](https://github.com/aliumutidiz/frame-rust/graphs/contributors).

This fork adds the X11 host, the library window, tray, web wallpapers, audio capture and media control on Linux, pausing and
clicks on Wayland, KDE Plasma support, and the packages. The code was written with [Claude Code](https://claude.com/claude-code).

If you like frame-rust, give a star to the [original project](https://github.com/aliumutidiz/frame-rust).

## License

[GPL-3.0-only](LICENSE), like the original. Earlier notices and third-party licenses are in
[THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt). The GNOME Shell extension is under the
[MIT license](linux/gnome-shell-extension/frame-rust@zamiul-rashid.github.io/LICENSE).

No Wallpaper Engine assets or Live2D SDK binaries are included. frame-rust is not affiliated with Wallpaper Engine, Steam,
Valve Corporation or Live2D Inc.
