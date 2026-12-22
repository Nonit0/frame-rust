# frame-rust on GNOME (Wayland)

frame-rust renders live wallpapers behind all windows on every monitor of a GNOME Shell session
on Wayland. GNOME's compositor (Mutter) has no `wlr-layer-shell`, so frame-rust uses two parts:

- the **worker** (`frame-tools`, which the library window also starts), which opens one ordinary
  Wayland window per monitor and draws into it;
- a small **GNOME Shell extension** (`linux/gnome-shell-extension/frame-rust@zamiul-rashid.github.io`)
  that moves those windows behind everything, hides them from Alt-Tab, the overview and the dash,
  and tells the worker where the cursor and the monitors are.

Without the extension the worker refuses to start (it would otherwise show up as a normal window).

## Prerequisites

- Ubuntu 26.04 (GNOME Shell 50) on Wayland is the primary target. GNOME 46 (Ubuntu 24.04) is the
  floor and works with documented limits. GNOME 47–49 are declared in the extension metadata but
  untested. This fork was tested on GNOME 46 and 51. X11 sessions do not use the extension.
- A Vulkan-capable GPU and driver (`vulkaninfo --summary` lists a device).
- The `gnome-extensions` tool (package `gnome-shell`, normally preinstalled).
- To build from source: see [Build prerequisites](MANUAL_TESTS.md#build-prerequisites) (`libwayland-dev` is needed for the Wayland client).

## Install the extension

The packages already install it: log out and back in, then run the `enable` command below. To install
it from the repository instead:

From its root:

```bash
gnome-extensions pack --extra-source=LICENSE linux/gnome-shell-extension/frame-rust@zamiul-rashid.github.io
gnome-extensions install --force frame-rust@zamiul-rashid.github.io.shell-extension.zip
```

Then **log out and log back in**. On Wayland the shell cannot load a newly installed extension
into a running session. After logging in:

```bash
gnome-extensions enable frame-rust@zamiul-rashid.github.io
gnome-extensions info frame-rust@zamiul-rashid.github.io   # State: ACTIVE
```

The extension is enabled in the `user` and `unlock-dialog` session modes (see "Owner questions").

## Run a wallpaper

```bash
cargo run -p frame-tools --release -- run-color --seconds 30
cargo run -p frame-tools --release -- run-scene <scene folder or .pkg>
```

`run-live2d` works the same way. The worker starts one window per monitor and stops cleanly on
Ctrl-C. Press Ctrl-C (or close the terminal) to remove the wallpaper.

### What the worker and the extension do (and why they register)

1. The worker checks that the extension owns `io.github.frame_rust.Wallpaper` on the session bus
   and speaks protocol version 1 or 2. If not, it exits with `GnomeExtensionMissing` **before** creating
   any window.
2. It calls `Register()` on `io.github.frame_rust.Wallpaper1`. The extension then adopts only
   windows that belong to a registered worker process (it binds the window's process ID to the
   caller). **Why:** any other program can set the same app id and title, and without this check it
   could make the extension pin, resize or hide an arbitrary window.
3. The extension sends `CursorMoved` (at most 30 per second) and `MonitorsChanged` **only** to
   registered workers, not to every program on the session bus. Protocol 2 adds `WindowsChanged`, with the
   visible windows, so that the worker can pause behind maximized and full-screen ones. Neither signal is sent while the
   screen is locked (`MonitorsChanged` is withheld too; the worker re-reads the layout with
   `GetMonitors` when it needs it).
4. The worker keeps the same D-Bus connection for its whole life, since the registration belongs
   to that connection. When the worker exits, the registration goes away.
5. **Extension restarts are handled.** The registration lives only as long as the extension
   instance. If you disable and enable the extension (or the shell restarts), the extension
   releases the wallpaper windows and forgets the worker; the worker watches the owner of
   `io.github.frame_rust.Wallpaper`, and when the extension returns it checks `Version` and calls
   `Register()` again. The extension re-scans existing windows on enable, so the same windows are
   adopted again without restarting the worker. While the extension is gone the wallpaper window is
   an ordinary window (the worker logs this once).

Web wallpapers and scenes receive clicks.

## Video and image wallpapers

```bash
sudo apt install libmpv2      # runtime requirement, loaded at run time (libmpv.so.2)
cargo run -p frame-tools --release -- run-video path/to/loop.mp4
cargo run -p frame-tools --release -- run-video path/to/anim.gif
cargo run -p frame-tools --release -- run-video path/to/picture.png --seconds 30
```

- Videos play through libmpv's render API into the wallpaper window (OpenGL on EGL). GIFs and still images go through the same player and loop or stay on screen.
- `--monitor <connector>` plays on one monitor, `--scale fill|fit|stretch|center` picks the scaling, `--unmute` and `--volume` control audio (muted by default).
- **Hardware decoding:** mpv is started with `hwdec=auto-safe`, so NVDEC or VA-API is used where the driver allows, otherwise it decodes in software and still plays. Check the `hwdec=...` value in the line printed after start (`nvdec-copy`, `vaapi-copy`, or `no`). `--backend software` forces software decoding. The other `--backend` values are Windows-only and ignored.
- If `libmpv.so.2` cannot be loaded, `run-video` exits with status 1 and lists the places it searched. `FRAME_MPV_DLL=<path>` or `--mpv-dll <path>` points at a specific library.
- Known limits: the 32 px GNOME 46 strip and the overview limits above apply; Intel VA-API was not tested on the development machine.

## Uninstall

```bash
gnome-extensions disable frame-rust@zamiul-rashid.github.io
gnome-extensions uninstall frame-rust@zamiul-rashid.github.io
```

Log out and in to unload it from a running session.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `frame-rust GNOME Shell extension is not installed or not enabled` (`GnomeExtensionMissing`) | The extension is not installed, not enabled, was installed after the session started (log out and in), runs a different protocol version, or the worker could not call `Register()`. Check `gnome-extensions info frame-rust@zamiul-rashid.github.io` and `journalctl --user -b /usr/bin/gnome-shell`. |
| A normal window titled `frame-rust-wallpaper@<monitor>` is visible, in Alt-Tab or on the dash | The extension is off, was restarted and the worker has not re-registered yet, or it did not adopt the window (for example, it is not registered). Check `gnome-extensions info`, stop the worker, enable the extension, and run it again. |
| `Wayland error: ...` on start | No reachable Wayland display. frame-rust needs `WAYLAND_DISPLAY` from the Wayland session. |
| `this Wayland compositor is not supported on Linux yet` | The compositor has no layer shell and `XDG_CURRENT_DESKTOP` does not contain `GNOME`. |
| `span mode is not supported on Linux yet` | `span_all_monitors` is not available yet; run one wallpaper per monitor. |

## Known limits

- The wallpaper is **hidden in the Activities overview**, which shows the default GNOME background.
- The GNOME **desktop right-click menu is lost**, because the wallpaper window sits where the
  background normally receives clicks.
- **GNOME 46:** `Meta.Window.set_type` does not exist, so the extension moves the window actor
  into the shell's background group, fakes `skip_taskbar` and filters the app list. The wallpaper
  is still hidden from Alt-Tab, the overview and the dash (verified in the headless 46 shell), but
  the window is constrained to the work area: it is 1920x1048 on a 1080p monitor and a 32 px strip
  of the default background stays visible at the bottom. It depends on shell internals
  (`Main.layoutManager._backgroundGroup`) that may change.
- **Monitor hotplug can stall the wallpaper for up to 5 s.** When a monitor is added, the worker
  creates its window and waits for the first configure before drawing anything again; the wait is
  capped at 5 seconds, and the wallpaper on the other monitors does not update during it.
- **`lower()` and other desktop extensions.** On GNOME 50 the extension keeps its windows at the
  bottom of the DESKTOP layer by calling `lower()` whenever the stacking order changes and a
  *foreign* desktop-type window (for example a desktop-icons extension) is below it. If another
  extension does the opposite (keeps its own window at the very bottom), the two could fight over
  the order. This is untested against the real Ubuntu desktop-icons extension.
- **`Register()` is spoofing protection, not a security boundary.** Any process of the same user
  can register itself and then have a window with the right app id and title adopted. The check
  stops an *unrelated* program from reusing the app id and title, nothing more. **Flatpak and other
  sandboxed workers are not supported** (the process ID the bus reports differs from the one the
  shell sees).
- **Desktop icons and the dock:** the ordering against Ubuntu's desktop icons (DING) and the
  Ubuntu Dock is verified only with a stand-in window, not with the real extensions. Report any
  icons that end up behind the wallpaper.
- GNOME 47–49 are untested. NVIDIA and real KMS (non-virtual) outputs are untested.
- While idle the worker wakes about 125 times per second (it waits for Wayland events in 8 ms slices so it never competes with the Vulkan presenter for the socket); a longer-slice wait is a known follow-up for power use.
- Pausing behind other windows needs version 2 of the extension protocol, which this fork includes.

## Owner questions

- **Licence of the extension directory:** MIT is in `LICENSE` next to `extension.js`, pending the
  owner's sign-off.
- **extensions.gnome.org (EGO) submission:** the extension is written to be submittable (no
  subprocesses, no unsafe mode, no eval), but nobody has submitted it. EGO requires a GPL-compatible
  licence and a review that may question the `unlock-dialog` mode and the D-Bus name.
- **`unlock-dialog` justification:** the extension declares `session-modes: ["user", "unlock-dialog"]`
  so the wallpaper keeps running (and the windows stay pinned) while the lock screen is shown,
  instead of the extension being disabled and the windows jumping into the normal window layer.
  It sends no cursor reports while locked. If the owner prefers a stricter review profile,
  drop `unlock-dialog` and accept the wallpaper disappearing on lock.
