// frame-rust GNOME Shell extension.
//
// Pins frame-rust wallpaper windows (ordinary xdg toplevels with app id
// `io.github.frame_rust.Wallpaper` and title `frame-rust-wallpaper@<connector>`) behind the
// desktop, hides them from Alt-Tab / overview / dash, and exposes the cursor, the monitor
// layout and the windows covering the desktop to the wallpaper worker over D-Bus (`io.github.frame_rust.Wallpaper1`).
//
// Only windows owned by a process that called `Register()` on the D-Bus interface are adopted, and
// the cursor and layout signals are sent (unicast) to registered workers only.
//
// Two adoption paths:
//  * `Meta.Window.set_type` exists (GNOME 50 verified): make the window a DESKTOP-type window.
//  * Otherwise (GNOME 46): reparent the window actor into the shell background group, fake
//    `skip_taskbar` and filter the window's app out of `Shell.AppSystem.get_running`.
//
// Written from the GNOME Shell / Mutter / Clutter API documentation. No subprocesses, no
// unsafe mode, no eval.

import Gio from 'gi://Gio';
import GObject from 'gi://GObject';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Mtk from 'gi://Mtk';
import Shell from 'gi://Shell';

import {Extension, InjectionManager} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const APP_ID = 'io.github.frame_rust.Wallpaper';
const TITLE_PREFIX = 'frame-rust-wallpaper@';
const BUS_NAME = 'io.github.frame_rust.Wallpaper';
const OBJECT_PATH = '/io/github/frame_rust/Wallpaper';
const PROTOCOL_VERSION = 2; // 2 added WindowsChanged
const CURSOR_MIN_INTERVAL_US = 33333; // <= 30 Hz
const INTERFACE_NAME = 'io.github.frame_rust.Wallpaper1';

const DBUS_XML = `<node>
  <interface name="io.github.frame_rust.Wallpaper1">
    <property name="Version" type="u" access="read"/>
    <method name="Register"/>
    <method name="GetMonitors">
      <arg type="a(siiiidb)" direction="out" name="monitors"/>
    </method>
    <signal name="CursorMoved">
      <arg type="i" name="x"/>
      <arg type="i" name="y"/>
      <arg type="i" name="monitor"/>
    </signal>
    <signal name="WindowsChanged">
      <arg type="s" name="windows"/>
    </signal>
    <signal name="MonitorsChanged"/>
  </interface>
</node>`;

const DISPLAY_CONFIG_STATE_TYPE = '(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})';

function isWallpaperWindow(w) {
    if (w.get_wm_class() !== APP_ID)
        return false;
    return (w.get_title() ?? '').startsWith(TITLE_PREFIX);
}

export default class FrameRustWallpaper extends Extension {
    enable() {
        try {
            this._enable();
        } catch (e) {
            // Leave nothing half-installed (D-Bus name, handlers, patches).
            this.disable();
            throw e;
        }
    }

    _enable() {
        this._useDesktopType = typeof Meta.Window.prototype.set_type === 'function';
        this._injections = new InjectionManager();
        this._watched = new Map();   // Meta.Window -> {ids: number[], adopted: object|null}
        this._workers = new Map();    // unique bus name -> {pid, watchId}
        this._cursorHandler = null;   // [tracker, id] while at least one worker is registered
        this._prevFocus = null;
        this._prevFocusId = 0;
        this._lowerSource = 0;
        this._focusSource = 0;
        this._cursorTimer = 0;
        this._cursorLast = 0;
        this._cursorPending = null;
        this._handlers = [];
        this._windowsSource = 0;
        this._windowsLast = null;

        if (!this._useDesktopType)
            this._installFallbackPatches();

        this._exportDBus();

        this._connect(global.display, 'window-created', (_d, w) => this._watch(w));
        this._connect(global.display, 'notify::focus-window', () => this._onFocusChanged());
        for (const signal of ['notify::focus-window', 'in-fullscreen-changed', 'restacked'])
            this._connect(global.display, signal, () => this._scheduleWindows());
        for (const signal of ['size-changed', 'minimize', 'unminimize', 'map', 'destroy'])
            this._connect(global.window_manager, signal, () => this._scheduleWindows());
        this._connect(global.workspace_manager, 'active-workspace-changed',
            () => this._scheduleWindows());
        this._connect(Main.layoutManager, 'monitors-changed', () => this._onMonitorsChanged());
        if (this._useDesktopType)
            this._connect(global.display, 'restacked', () => this._scheduleLower());
        else
            this._connect(global.display, 'restacked', () => this._raiseInBackgroundGroup());
        // Windows that exist already (extension enabled after the worker started, or re-enabled
        // after the lock screen).
        for (const actor of global.get_window_actors())
            this._watch(actor.meta_window);
    }

    disable() {
        for (const [w, entry] of [...this._watched]) {
            for (const id of entry.ids)
                this._safeDisconnect(w, id);
            if (entry.adopted)
                this._release(entry.adopted);
        }
        this._watched.clear();

        for (const [obj, id] of this._handlers)
            this._safeDisconnect(obj, id);
        this._handlers = [];

        this._clearPrevFocus();
        this._disconnectCursor();
        for (const [, worker] of this._workers)
            Gio.bus_unwatch_name(worker.watchId);
        this._workers.clear();
        for (const key of ['_lowerSource', '_focusSource', '_cursorTimer', '_windowsSource']) {
            if (this[key])
                GLib.source_remove(this[key]);
            this[key] = 0;
        }
        this._cursorPending = null;

        this._injections?.clear();
        this._injections = null;

        this._dbus?.unexport();
        this._dbus = null;
        if (this._busId) {
            Gio.bus_unown_name(this._busId);
            this._busId = 0;
        }
    }

    // ---------------------------------------------------------------- D-Bus

    _exportDBus() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(DBUS_XML, this);
        this._dbus.export(Gio.DBus.session, OBJECT_PATH);
        this._busId = Gio.bus_own_name_on_connection(Gio.DBus.session, BUS_NAME,
            Gio.BusNameOwnerFlags.NONE, null, null);
    }

    // Asks the shell's registry of workers to adopt windows of the caller's process. Resolving
    // the caller's PID is asynchronous, so the reply is sent once the registration is complete.
    RegisterAsync(_params, invocation) {
        const sender = invocation.get_sender();
        if (!sender) {
            invocation.return_dbus_error('org.freedesktop.DBus.Error.Failed', 'no sender');
            return;
        }
        Gio.DBus.session.call('org.freedesktop.DBus', '/org/freedesktop/DBus',
            'org.freedesktop.DBus', 'GetConnectionUnixProcessID',
            new GLib.Variant('(s)', [sender]), new GLib.VariantType('(u)'),
            Gio.DBusCallFlags.NONE, -1, null, (conn, res) => {
                try {
                    const [pid] = conn.call_finish(res).deepUnpack();
                    if (!this._dbus)
                        throw new Error('extension disabled');
                    this._addWorker(sender, pid);
                    invocation.return_value(new GLib.Variant('()', []));
                } catch (e) {
                    invocation.return_dbus_error('org.freedesktop.DBus.Error.Failed',
                        `registration failed: ${e.message}`);
                }
            });
    }

    _addWorker(name, pid) {
        if (this._workers.has(name))
            return;
        const watchId = Gio.bus_watch_name_on_connection(Gio.DBus.session, name,
            Gio.BusNameWatcherFlags.NONE, null, () => this._removeWorker(name));
        this._workers.set(name, {pid, watchId});
        this._syncCursor();
        // The worker registers before it maps its windows, but a window may already be waiting.
        for (const w of this._watched.keys())
            this._check(w);
        // Tell the new worker what covers the desktop now.
        this._windowsLast = null;
        this._scheduleWindows();
    }

    _removeWorker(name) {
        const worker = this._workers.get(name);
        if (!worker)
            return;
        this._workers.delete(name);
        Gio.bus_unwatch_name(worker.watchId);
        this._syncCursor();
    }

    _isRegisteredPid(pid) {
        if (!pid)
            return false;
        for (const worker of this._workers.values()) {
            if (worker.pid === pid)
                return true;
        }
        return false;
    }

    get Version() {
        return PROTOCOL_VERSION;
    }

    // Connector names are resolved fresh so a reply never carries an unknown connector.
    GetMonitorsAsync(_params, invocation) {
        this._fetchConnectors().then(connectors => {
            const rows = [];
            for (const m of Main.layoutManager.monitors) {
                const connector = connectors.get(m.index);
                if (!connector)
                    throw new Error(`no connector for monitor ${m.index}`);
                rows.push([connector, m.x, m.y, m.width, m.height,
                    global.display.get_monitor_scale(m.index),
                    m.index === Main.layoutManager.primaryIndex]);
            }
            invocation.return_value(new GLib.Variant('(a(siiiidb))', [rows]));
        }).catch(e => {
            invocation.return_dbus_error('org.freedesktop.DBus.Error.Failed', `${e.message}`);
        });
    }

    // Maps monitor index -> connector using org.gnome.Mutter.DisplayConfig. Keyed by the index the
    // shell itself reports for a connector, so mirrored monitors cannot collide.
    _fetchConnectors() {
        return new Promise((resolve, reject) => {
            Gio.DBus.session.call('org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig',
                'org.gnome.Mutter.DisplayConfig', 'GetCurrentState', null,
                new GLib.VariantType(DISPLAY_CONFIG_STATE_TYPE), Gio.DBusCallFlags.NONE, -1, null,
                (conn, res) => {
                    try {
                        const [, , logical] = conn.call_finish(res).recursiveUnpack();
                        const monitorManager = global.backend.get_monitor_manager();
                        const map = new Map();
                        // logical monitor: [x, y, scale, transform, primary, [[connector, ...], ...], props]
                        for (const l of logical) {
                            for (const m of l[5]) {
                                const index = monitorManager.get_monitor_for_connector(m[0]);
                                if (index >= 0 && !map.has(index))
                                    map.set(index, m[0]);
                            }
                        }
                        resolve(map);
                    } catch (e) {
                        reject(e);
                    }
                });
        });
    }

    _isLocked() {
        return Boolean(Main.sessionMode.isLocked || Main.screenShield?.locked);
    }

    // Signals go to registered workers only (unicast), and never while the session is locked.
    _emit(name, signature, args) {
        if (this._workers.size === 0 || this._isLocked())
            return;
        const params = signature ? new GLib.Variant(signature, args) : null;
        for (const worker of [...this._workers.keys()]) {
            try {
                Gio.DBus.session.emit_signal(worker, OBJECT_PATH, INTERFACE_NAME, name, params);
            } catch (e) {
                console.warn(`frame-rust: emitting ${name} failed: ${e.message}`);
            }
        }
    }

    // ---------------------------------------------------------------- cursor

    // Event-driven, no polling. `Meta.CursorTracker::position-invalidated` fires for every pointer
    // move and, unlike `global.stage` `captured-event`, kept firing after the pointer had clicked
    // a Wayland client window (stage events went silent in the GNOME 50 headless tests).
    _connectCursor() {
        if (this._cursorHandler)
            return;
        // `Backend.get_cursor_tracker` appeared after GNOME 46, where the display accessor is used.
        const tracker = global.backend.get_cursor_tracker?.() ??
            Meta.CursorTracker.get_for_display(global.display);
        const id = tracker.connect('position-invalidated', () => {
            const [x, y] = global.get_pointer();
            this._onMotion(x, y);
        });
        this._cursorHandler = [tracker, id];
    }

    _disconnectCursor() {
        if (this._cursorHandler) {
            this._safeDisconnect(...this._cursorHandler);
            this._cursorHandler = null;
        }
        if (this._cursorTimer) {
            GLib.source_remove(this._cursorTimer);
            this._cursorTimer = 0;
        }
        this._cursorPending = null;
    }

    // Cursor tracking only runs while at least one worker is registered.
    _syncCursor() {
        if (this._workers.size > 0)
            this._connectCursor();
        else
            this._disconnectCursor();
    }

    _onMotion(x, y) {
        if (this._isLocked())
            return;
        const now = GLib.get_monotonic_time();
        if (now - this._cursorLast >= CURSOR_MIN_INTERVAL_US && !this._cursorTimer) {
            this._emitCursor(x, y, now);
            return;
        }
        // Throttled: remember the newest position and flush it when the interval has elapsed,
        // so the final resting position is never lost.
        this._cursorPending = [x, y];
        if (!this._cursorTimer) {
            const waitMs = Math.max(1, Math.ceil((CURSOR_MIN_INTERVAL_US - (now - this._cursorLast)) / 1000));
            this._cursorTimer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, waitMs, () => {
                this._cursorTimer = 0;
                const p = this._cursorPending;
                this._cursorPending = null;
                if (p)
                    this._emitCursor(p[0], p[1], GLib.get_monotonic_time());
                return GLib.SOURCE_REMOVE;
            });
        }
    }

    _emitCursor(x, y, now) {
        this._cursorLast = now;
        const ix = Math.round(x);
        const iy = Math.round(y);
        const monitor = global.display.get_monitor_index_for_rect(
            new Mtk.Rectangle({x: ix, y: iy, width: 1, height: 1}));
        this._emit('CursorMoved', '(iii)', [ix, iy, monitor]);
    }

    // ---------------------------------------------------------------- covering windows

    // Reports the windows that are active or cover a monitor, so the wallpaper can pause. One
    // `<flags>\t<x>\t<y>\t<pid>\t<class>` line per window: `a` active, `m` maximized, `f` full
    // screen, and the middle of the window. Coalesced, and sent only when something changed.
    _scheduleWindows() {
        if (this._windowsSource || this._workers.size === 0)
            return;
        this._windowsSource = GLib.timeout_add(GLib.PRIORITY_DEFAULT_IDLE, 100, () => {
            this._windowsSource = 0;
            const text = this._describeWindows();
            if (text !== this._windowsLast && !this._isLocked()) {
                this._windowsLast = text;
                this._emit('WindowsChanged', '(s)', [text]);
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    _describeWindows() {
        const workspace = global.workspace_manager.get_active_workspace();
        const lines = [];
        for (const actor of global.get_window_actors()) {
            const w = actor.meta_window;
            if (!w || w.minimized || isWallpaperWindow(w) || !w.located_on_workspace(workspace) ||
                w.get_window_type() === Meta.WindowType.DESKTOP ||
                w.get_window_type() === Meta.WindowType.DOCK)
                continue;
            const flags = (w.has_focus() ? 'a' : '') +
                (w.is_fullscreen() ? 'f'
                    : w.maximized_horizontally && w.maximized_vertically ? 'm' : '');
            if (!flags)
                continue;
            const r = w.get_frame_rect();
            lines.push([flags, Math.round(r.x + r.width / 2), Math.round(r.y + r.height / 2),
                w.get_pid(), w.get_wm_class() ?? ''].join('\t'));
        }
        return lines.join('\n');
    }

    // ---------------------------------------------------------------- window watching

    _connect(obj, signal, fn) {
        this._handlers.push([obj, obj.connect(signal, fn)]);
    }

    _safeDisconnect(obj, id) {
        try {
            obj.disconnect(id);
        } catch (_e) {
            // object already finalized
        }
    }

    // wm_class and title are not known yet at `window-created`, so every new window is watched
    // until it either matches or goes away.
    _watch(w) {
        if (this._watched.has(w))
            return;
        const entry = {ids: [], adopted: null};
        this._watched.set(w, entry);
        const check = () => this._check(w);
        entry.ids.push(w.connect('notify::title', check));
        entry.ids.push(w.connect('notify::wm-class', check));
        entry.ids.push(w.connect('shown', check));
        entry.ids.push(w.connect('unmanaged', () => this._forget(w)));
        check();
    }

    _forget(w) {
        const entry = this._watched.get(w);
        if (!entry)
            return;
        this._watched.delete(w);
        // The adopted state dies with the window; nothing to restore.
        if (entry.adopted)
            this._dropAdoptedSignals(entry.adopted);
        if (this._prevFocus === w)
            this._clearPrevFocus();
    }

    _check(w) {
        const entry = this._watched.get(w);
        if (!entry || entry.adopted)
            return;
        if (!isWallpaperWindow(w) || !w.get_compositor_private())
            return;
        // Only windows of a registered worker process are ours; anyone else can set the same
        // app id and title.
        if (!this._isRegisteredPid(w.get_pid()))
            return;
        entry.adopted = this._adopt(w);
    }

    // ---------------------------------------------------------------- adoption

    _monitorRect(w) {
        const name = (w.get_title() ?? '').slice(TITLE_PREFIX.length);
        let index = -1;
        try {
            index = global.backend.get_monitor_manager().get_monitor_for_connector(name);
        } catch (_e) {
            // unknown connector
        }
        if (index < 0 || index >= Main.layoutManager.monitors.length)
            index = Main.layoutManager.primaryIndex;
        return Main.layoutManager.monitors[index];
    }

    _adopt(w) {
        const actor = w.get_compositor_private();
        const st = {w, actor, origParent: actor.get_parent(), ids: [], desktopType: this._useDesktopType};

        if (st.desktopType) {
            w.set_type(Meta.WindowType.DESKTOP);
        } else {
            // GNOME 46 path. Own getter so JS consumers (Alt-Tab, overview) skip the window.
            Object.defineProperty(w, 'skip_taskbar', {get: () => true, configurable: true});
        }
        w.stick();
        this._place(st);
        if (!st.desktopType) {
            const group = Main.layoutManager._backgroundGroup;
            if (group && st.origParent) {
                st.origParent.remove_child(actor);
                group.add_child(actor);
            } else {
                console.warn('frame-rust: background group unavailable, window stays a normal window');
            }
        } else {
            this._lowerIfNeeded(st);
        }
        st.ids.push(w.connect('size-changed', () => this._place(st)));
        st.ids.push(w.connect('position-changed', () => this._place(st)));

        // A DESKTOP-type window takes focus on map; give it back right away.
        if (w.has_focus())
            this._scheduleFocusRestore();
        return st;
    }

    _place(st) {
        const m = this._monitorRect(st.w);
        if (!m)
            return;
        const r = st.w.get_frame_rect();
        if (r.x === m.x && r.y === m.y && r.width === m.width && r.height === m.height)
            return;
        st.w.move_resize_frame(true, m.x, m.y, m.width, m.height);
    }

    _dropAdoptedSignals(st) {
        for (const id of st.ids)
            this._safeDisconnect(st.w, id);
        st.ids = [];
    }

    // Undo everything for a window that is still alive.
    _release(st) {
        this._dropAdoptedSignals(st);
        const {w, actor} = st;
        try {
            if (st.desktopType) {
                w.unstick();
                w.set_type(Meta.WindowType.NORMAL);
            } else {
                delete w.skip_taskbar;
                w.unstick();
                const parent = actor.get_parent();
                if (st.origParent && parent && parent !== st.origParent) {
                    parent.remove_child(actor);
                    st.origParent.add_child(actor);
                }
            }
        } catch (e) {
            console.warn(`frame-rust: releasing window failed: ${e.message}`);
        }
    }

    _adoptedStates() {
        const out = [];
        for (const entry of this._watched.values()) {
            if (entry.adopted)
                out.push(entry.adopted);
        }
        return out;
    }

    _isAdopted(w) {
        return this._watched.get(w)?.adopted != null;
    }

    // ---------------------------------------------------------------- stacking (DESKTOP path only)

    _scheduleLower() {
        if (this._lowerSource)
            return;
        this._lowerSource = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
            this._lowerSource = 0;
            for (const st of this._adoptedDesktopStates())
                this._lowerIfNeeded(st);
            return GLib.SOURCE_REMOVE;
        });
    }

    _adoptedDesktopStates() {
        return this._adoptedStates().filter(st => st.desktopType);
    }

    // GNOME 46 path. Whenever windows are restacked, Mutter moves the actor of every window to the
    // bottom of its parent, which puts ours below the default background: move them back up.
    _raiseInBackgroundGroup() {
        const group = Main.layoutManager._backgroundGroup;
        for (const st of this._adoptedStates()) {
            const actor = st.w.get_compositor_private();
            if (group && actor?.get_parent() === group)
                group.set_child_above_sibling(actor, null);
        }
    }

    // Keep our window below other (foreign) desktop-type windows, e.g. a desktop icons extension.
    // Only foreign windows are compared: our own wallpaper windows share the layer, and counting
    // them would make every `lower()` retrigger `restacked` for the others forever.
    _lowerIfNeeded(st) {
        const foreign = global.get_window_actors()
            .map(a => a.meta_window)
            .filter(x => x.get_window_type() === Meta.WindowType.DESKTOP && !isWallpaperWindow(x));
        if (foreign.length === 0)
            return;
        const sorted = global.display.sort_windows_by_stacking([st.w, ...foreign]);
        if (sorted[0] !== st.w)
            st.w.lower();
    }

    // ---------------------------------------------------------------- focus

    _onFocusChanged() {
        const f = global.display.focus_window;
        if (!f)
            return;
        if (this._isAdopted(f))
            this._scheduleFocusRestore();
        else
            this._setPrevFocus(f);
    }

    _setPrevFocus(w) {
        if (this._prevFocus === w)
            return;
        this._clearPrevFocus();
        this._prevFocus = w;
        const signal = hasSignal(w, 'unmanaging') ? 'unmanaging' : 'unmanaged';
        this._prevFocusId = w.connect(signal, () => this._clearPrevFocus());
    }

    _clearPrevFocus() {
        if (this._prevFocus && this._prevFocusId)
            this._safeDisconnect(this._prevFocus, this._prevFocusId);
        this._prevFocus = null;
        this._prevFocusId = 0;
    }

    _scheduleFocusRestore() {
        if (this._focusSource)
            return;
        this._focusSource = GLib.idle_add(GLib.PRIORITY_DEFAULT, () => {
            this._focusSource = 0;
            const current = global.display.focus_window;
            if (!current || !this._isAdopted(current))
                return GLib.SOURCE_REMOVE;
            const time = global.display.get_current_time_roundtrip();
            const prev = this._prevFocus;
            try {
                // `focus()` only moves the keyboard focus: unlike `activate()` it never raises,
                // unminimizes or switches workspaces. Give the focus back only to a window that is
                // showing on the active workspace; otherwise (the last window was minimized or we
                // changed to an empty workspace) leave nothing focused.
                if (prev && prev.get_compositor_private() && this._canRestoreFocusTo(prev))
                    prev.focus(time);
                else
                    global.display.unset_input_focus(time);
            } catch (e) {
                console.warn(`frame-rust: restoring focus failed: ${e.message}`);
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    _canRestoreFocusTo(w) {
        return !w.minimized &&
            w.located_on_workspace(global.workspace_manager.get_active_workspace());
    }

    // ---------------------------------------------------------------- monitors

    _onMonitorsChanged() {
        for (const st of this._adoptedStates())
            this._place(st);
        this._emit('MonitorsChanged', null, null);
    }

    // ---------------------------------------------------------------- GNOME 46 fallback patches

    _installFallbackPatches() {
        const isWallpaperApp = app => {
            const windows = app.get_windows();
            return windows.length > 0 &&
                windows.every(w => w.get_wm_class() === APP_ID && this._isAdopted(w));
        };
        this._injections.overrideMethod(Shell.AppSystem.prototype, 'get_running',
            original => function (...args) {
                return original.apply(this, args).filter(app => !isWallpaperApp(app));
            });
    }
}

// `unmanaging` (emitted before the window is torn down) exists on newer Mutter only.
function hasSignal(obj, name) {
    return GObject.signal_lookup(name, obj.constructor.$gtype) !== 0;
}
