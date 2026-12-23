# Linux (x86_64)

Packages and the list of tested desktops are in the [README](../README.md). This page covers building from source, how the
desktop support works and the command line.

## Build on Linux Mint, Ubuntu and Debian

```sh
sudo apt install build-essential pkg-config libasound2-dev libwayland-dev \
  libgtk-3-dev libwebkit2gtk-4.1-dev libmpv2 libgtk-layer-shell0
cargo build --release --locked -p frame-ui -p frame-tools
scripts/install-linux.sh
```

The script copies the program to `~/.local/opt/frame-rust` and adds it to the
application menu, without root. Run it again to update, or with `--uninstall`
to remove the program and keep the settings and library. It does not enable
"Start at login"; that switch is in Settings, Library & System.

YouTube wallpapers also need `yt-dlp` and, to join downloaded video and audio,
`ffmpeg`.

### How it works on X11

- One window per monitor, below every other window. It takes no focus or clicks
  and is on every workspace. It goes below desktop icons when their window is
  transparent, as in Cinnamon. Xfce and MATE paint their own background in that
  window, so there the wallpaper goes above it and covers the icons.
- Rendering pauses behind a full-screen or maximized window, while the screen
  is locked or off, and on battery. Settings has a switch for each case.
- The integrated GPU is preferred. `--high-perf` or Settings selects the other one.
- Audio-reactive wallpapers record the monitor of the default output through the
  PulseAudio protocol, which PipeWire also speaks. Now Playing and the media API
  of web wallpapers use MPRIS. Only cover art stored on disk is shown, because
  frame-rust does not download the covers that some players publish as web links.
- Web wallpapers run in WebKitGTK, not Chromium, so some may look different.
- Some scenes have user shortcuts: parts that open something when clicked. Choose
  what in the wallpaper's properties: a file or program, a folder, a website or a
  command. Wallpapers cannot fill them in, and what they open keeps running when
  frame-rust closes. `.desktop` files need `gio`; the rest opens with `xdg-open`.
- Some wallpapers let you use your own images, videos or folders. Choose them in the
  wallpaper's properties. A web wallpaper can read only the files and folders chosen
  there and its own.
- If a wallpaper crashes, it starts again up to three times. After that the
  window shows the error.
- Ctrl+Alt+P pauses, Ctrl+Alt+M mutes and Ctrl+Alt+N changes the wallpaper.

### How it works on Wayland

Two ways to place the wallpaper, chosen automatically:

- **`wlr-layer-shell`** (Sway, Hyprland, labwc, KDE Plasma and others): a surface on the
  background layer. On Plasma it goes one layer up, because Plasma's own desktop
  window would hide it; Plasma's icons and widgets are covered meanwhile, but
  clicks reach them.
- **GNOME**, which has no layer shell: the GNOME Shell extension puts the window
  behind the others. See [linux/GNOME.md](linux/GNOME.md).

Pausing needs the list of windows. It comes from `wlr-foreign-toplevel-management`,
from a temporary KWin script on Plasma, or from the GNOME extension. Tiled windows
that fill a workspace in Sway or Hyprland do not count as maximized.

Web wallpapers open their own window, which needs `gtk-layer-shell` everywhere but
on GNOME.

Wayland gives apps no global shortcuts. Bind these commands to keys in the settings
of your desktop; they act on the running instance:

```sh
frame-rust --pause   # pause or resume
frame-rust --mute    # mute or unmute
frame-rust --next    # next wallpaper
```

In Sway, for example: `bindsym Ctrl+Mod1+p exec frame-rust --pause`.

GNOME shows no tray icons without an extension such as AppIndicator. Open frame-rust
again from the application menu to bring its window back.

### Wallpaper Engine scenes

Scenes from the Workshop need the shared assets of a Wallpaper Engine
installation. A Steam library is detected automatically. Otherwise choose the
`wallpaper_engine/assets` folder in Settings, Library & System, or pass it with
`--we-assets <path>` or `FRAME_WE_ASSETS`:

```sh
frame-tools run-scene /path/to/workshop/content/431960/<id> \
  --we-assets /path/to/wallpaper_engine/assets --seconds 30
```

## Arch Linux dependencies

Install the build tools, ALSA headers, GTK, WebKitGTK, Vulkan loader and fallback fonts:

```sh
sudo pacman -S --needed base-devel alsa-lib wayland gtk3 webkit2gtk-4.1 gtk-layer-shell mpv vulkan-icd-loader ttf-dejavu
```

Use stable Rust with Cargo, rustfmt and Clippy. If you manage Rust through
rustup, install the toolchain with:

```sh
sudo pacman -S --needed rustup
rustup toolchain install stable --component rustfmt --component clippy
```

Install the Vulkan driver for your GPU (for example, `vulkan-intel` for Intel,
`vulkan-radeon` for AMD, or the appropriate NVIDIA driver). For CI or a
machine without a render device, install `vulkan-swrast` and use Mesa's
Lavapipe ICD. Neither X11 nor a Wayland compositor is required for headless rendering.

## Build and test

```sh
cargo build --locked -p frame-ui -p frame-tools
cargo xtask ci
```

On Linux `cargo xtask ci` runs workspace formatting, strict Clippy and tests.
It uses `--locked` for Clippy and tests. To lock the entry point too,
run `cargo run --locked --package xtask -- ci`, as the Linux CI job does.
To run only the synthetic CLI smoke test, use
`cargo test --locked -p frame-tools --test linux_headless`.

GPU tests require a working Vulkan ICD. On a headless machine without a hardware
adapter, install `vulkan-swrast` and select Lavapipe:

```sh
icd=$(find /usr/share/vulkan/icd.d -name 'lvp_icd*.json' -print -quit)
test -n "$icd" && VK_DRIVER_FILES="$icd" cargo xtask ci
```

If no audio device is available, use an ALSA null PCM for the existing sound
player lifecycle test (this does not test physical audio output):

```sh
alsa_config=$(mktemp)
printf 'pcm.!default { type null }\n' > "$alsa_config"
ALSA_CONFIG_PATH="$alsa_config" cargo xtask ci
rm "$alsa_config"
```

## Headless CLI

| Command | Purpose |
| --- | --- |
| `render-scene` | Render a scene directory or PKG at a given time to PNG |
| `render-live2d` | Render a local Live2D model to PNG |
| `pkg-extract` | Extract PKG archives |
| `tex-to-png` | Decode supported TEX images |
| `shader-audit` | Translate and audit local Wallpaper Engine shaders |
| `compare` | Compare two PNGs and optionally generate a difference image |
| `list-library` | Discover Steam Workshop and local wallpaper projects |
| `scene-dump`, `show-config` | Inspect scene and application settings |

Minimal off-screen example (no desktop session or Wallpaper Engine assets needed):

```sh
scene_dir=$(mktemp -d)
cat > "$scene_dir/scene.json" <<'JSON'
{"general":{"orthogonalprojection":{"width":64,"height":64},"clearcolor":"0.1 0.2 0.3"},"objects":[]}
JSON
cargo run --locked -p frame-tools -- render-scene "$scene_dir" \
  --out "$scene_dir/frame.png" --size 64x64
```

Open `$scene_dir/frame.png` to inspect the result. For a real scene, pass a local
scene folder or PKG. Use `--we-assets <path>` or `FRAME_WE_ASSETS` for the
Wallpaper Engine assets directory when needed.
Do not distribute proprietary Wallpaper Engine assets or Workshop content.

## Paths

| Purpose | XDG base directory | Default path |
| --- | --- | --- |
| Settings | `XDG_CONFIG_HOME` | `$HOME/.config/frame-rust/settings.json` |
| Catalog and downloads | `XDG_DATA_HOME` | `$HOME/.local/share/frame-rust/{catalog,downloads}` |
| Shader cache | `XDG_CACHE_HOME` | `$HOME/.cache/frame-rust/shader-cache` |

Linux uses the default when the corresponding XDG variable is unset, empty
or relative.

Steam discovery checks `STEAM_PATH`, the XDG data directory's `Steam` folder,
`~/.local/share/Steam`, `~/.steam/steam`, `~/.steam/root` and the standard
Flatpak Steam data location. It reads `steamapps/libraryfolders.vdf` and
`config/libraryfolders.vdf` for additional libraries, including a separate
Workshop library. Explicit asset and library directory overrides are retained.

## Wallpapers from the command line

`frame-tools` runs one wallpaper without the library window. These work on X11 and
on Wayland; Ctrl+C stops them.

```sh
frame-tools run-scene /path/to/scene
frame-tools run-live2d /path/to/model3.json
frame-tools run-video /path/to/video.mp4 --mute
frame-tools run-web /path/to/folder
frame-tools run-music
```

`--monitor <name>` uses one output, `--seconds <n>` stops after that time and
`--no-pause` keeps drawing behind other windows.

If the host cannot connect on Wayland, check `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`. If it
reports an unsupported compositor, check that it advertises layer-shell. For Vulkan
errors check the GPU driver. For video errors check that `libmpv.so.2` can be loaded
and EGL is available.

### Hyprland on real hardware

The author of the layer-shell backend tested on Arch Linux x86_64 (Hyprland), with Intel Iris Xe graphics and
one 1920×1080 output at 60 Hz and 125% scale:

- Layer-shell configuration and repeated startup.
- Animated color wallpaper and a static synthetic scene through Vulkan.
- A synthetic 640×360, 30 FPS video through libmpv/EGL with VA-API decoding.
  The video remains behind application windows without blocking input.
- Three consecutive color wallpaper runs, Ctrl+C shutdown, and a clear
  nonzero exit status for an unknown monitor.

Live2D, animated scene content, physical multi-monitor hotplug, mixed scales
and live scale changes have not been verified on Hyprland.

## Limitations

- Windows applications (`.exe`) cannot be used as wallpapers.
- New versions are announced, not installed: the button opens the download page.
- On Wayland one wallpaper cannot span several monitors.
- Embedded MP4 scene textures are decoded by libmpv on the CPU.
- Linux text rendering uses scene fonts or common system fallback fonts.
  Text metrics may differ from Windows fonts.
- KDE Plasma on X11, COSMIC and Cinnamon on Wayland have not been tested. The
  Wayland session of Cinnamon needs a version with layer shell.

## Packages

`scripts/package-linux.sh` builds `dist/` from a release build: a `tar.gz` and, with
[nfpm](https://nfpm.goreleaser.com) installed, `.deb`, `.rpm` and Arch packages. The
`Linux packages` workflow does it on Ubuntu 22.04, so that the result runs with
glibc 2.35 or newer, and publishes a release for tags like `linux-v2.5.3-1`.
