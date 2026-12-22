# Experimental Linux support (x86_64)

On X11 frame-rust offers the library window, the tray icon and every wallpaper type except Windows applications. On
Wayland it only offers the command line wallpapers described below. The headless tools need no desktop at all. The
Windows application and release workflows retain their existing behavior.

## Linux Mint, Ubuntu and Debian (X11)

Developed and tested on Linux Mint 22 with Cinnamon.

```sh
sudo apt install build-essential pkg-config libasound2-dev libwayland-dev \
  libgtk-3-dev libwebkit2gtk-4.1-dev libmpv2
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

- One window per monitor, below every other window and below the icons of
  `nemo-desktop`. It takes no focus or clicks and is on every workspace.
- Rendering pauses behind a full-screen or maximized window, while the screen
  is locked or off, and on battery. Settings has a switch for each case.
- The integrated GPU is preferred. `--high-perf` or Settings selects the other one.
- Audio-reactive wallpapers record the monitor of the default output through the
  PulseAudio protocol, which PipeWire also speaks. Now Playing and the media API
  of web wallpapers use MPRIS. Only cover art stored on disk is shown, because
  frame-rust does not download the covers that some players publish as web links.
- Web wallpapers run in WebKitGTK, not Chromium, so some may look different.
- Ctrl+Alt+P pauses, Ctrl+Alt+M mutes and Ctrl+Alt+N changes the wallpaper.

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
sudo pacman -S --needed base-devel alsa-lib wayland gtk3 webkit2gtk-4.1 vulkan-icd-loader ttf-dejavu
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

## Desktop wallpapers on GNOME

On GNOME (Wayland), `frame-tools run-scene`, `run-color`, `run-live2d` and
`run-video` place wallpaper windows behind the desktop through a Wayland desktop
host and a small GNOME Shell extension. `run-video` plays videos, GIFs and still
images through the system `libmpv.so.2` (Ubuntu package `libmpv2`) on EGL. Install the extension and see the supported GNOME versions
in [docs/linux/GNOME.md](linux/GNOME.md). Other desktop commands remain unsupported.

## Desktop wallpapers on Hyprland (experimental)

The Wayland host selects the background-layer backend when the compositor
advertises `zwlr_layer_shell_v1`. Otherwise, it uses the GNOME Shell extension
on GNOME. Hyprland does not require the GNOME extension. Other layer-shell
compositors are not yet verified.

Install the Wayland dependencies above and your GPU's Vulkan driver. For video
wallpapers, install the system libmpv and EGL implementation:

```sh
sudo pacman -S --needed mpv libglvnd
cargo build --locked -p frame-tools
```

Run inside your Hyprland session. Use `hyprctl monitors` to find the output name.
Omit `--monitor` to run on all outputs; the examples use `eDP-1`, so replace it
with your connector name.

```sh
target/debug/frame-tools run-color --monitor eDP-1 --seconds 10
target/debug/frame-tools run-scene /path/to/scene --monitor eDP-1 --seconds 10
target/debug/frame-tools run-live2d /path/to/model3.json --monitor eDP-1 --seconds 10
target/debug/frame-tools run-video /path/to/video.mp4 --monitor eDP-1 --seconds 10 --mute
```

The scene example in the headless section also works as a minimal desktop smoke
fixture. Stop any other wallpaper daemon if its background obscures frame-rust.
Press Ctrl+C to stop the worker. No screen space is reserved, and the layer
surface does not accept keyboard or pointer input.

To check layer-shell configuration and repeated startup without mapping a
wallpaper, run inside a session:

```sh
cargo test --locked -p frame-desktop-host layer_shell_host_configures_target_and_restarts -- --ignored --nocapture
```

For actual rendering, run the four commands above and verify the wallpaper
appears on the selected output, application windows remain above it, input
works normally, and the wallpaper disappears on exit. Repeat without
`--monitor` and check monitor hotplug and scale changes on a multi-output setup.

If the host cannot connect, check `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`. If it
reports an unsupported compositor, check that it advertises layer-shell.
For Vulkan initialization failures check the installed GPU driver. For video
failures check that `libmpv.so.2` can be loaded and EGL is available.

### Native verification

Tested on Arch Linux x86_64 (Hyprland), with Intel Iris Xe graphics and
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

- Windows applications (`.exe`) cannot be used as wallpapers, and the updater for
  the Windows installer is hidden.
- On Wayland, web wallpapers, input forwarding and pause policies are
  unsupported. On layer-shell, global cursor tracking is also unavailable.
  Hyprland support is experimental; see the verification coverage above.
- Embedded MP4 scene textures are unsupported.
- Linux text rendering uses scene fonts or common system fallback fonts.
  Text metrics may differ from Windows fonts.
- X11 desktops other than Cinnamon have not been tested.
- There are no prebuilt Linux packages.

Multi-monitor spanning and compositor-specific pause on Wayland remain out of scope.
