// Tells frame-rust which windows are active, maximized or full screen, so the wallpaper can pause.
// KWin loads it while a wallpaper runs and frame-rust unloads it afterwards. Works on Plasma 5 and 6.
const SERVICE = "@SERVICE@";
const OWN_PID = @PID@;
const six = typeof workspace.windowList === "function";
let last = null;

function onCurrentDesktop(w) {
    if (w.onAllDesktops)
        return true;
    if (!six)
        return w.desktop === workspace.currentDesktop;
    const current = workspace.currentDesktop.id;
    return w.desktops.some(d => d.id === current);
}

function isMaximized(w) {
    const area = workspace.clientArea(KWin.MaximizeArea, w);
    const g = w.frameGeometry;
    return Math.abs(g.x - area.x) <= 1 && Math.abs(g.y - area.y) <= 1 &&
        Math.abs(g.width - area.width) <= 1 && Math.abs(g.height - area.height) <= 1;
}

function report() {
    const active = six ? workspace.activeWindow : workspace.activeClient;
    const lines = [];
    for (const w of (six ? workspace.windowList() : workspace.clientList())) {
        if (!w || w.pid === OWN_PID || w.minimized || w.desktopWindow || w.dock ||
            !(w.normalWindow || w.dialog) || !onCurrentDesktop(w))
            continue;
        const flags = (w === active ? "a" : "") + (w.fullScreen ? "f" : isMaximized(w) ? "m" : "");
        if (!flags)
            continue;
        const g = w.frameGeometry;
        lines.push([flags, Math.round(g.x + g.width / 2), Math.round(g.y + g.height / 2), w.pid,
            String(w.resourceClass)].join("\t"));
    }
    const text = lines.join("\n");
    if (text === last)
        return;
    last = text;
    callDBus(SERVICE, "/io/github/frame_rust/Windows", "io.github.frame_rust.Windows1", "Report", text);
}

function watch(w) {
    for (const signal of ["frameGeometryChanged", "fullScreenChanged", "minimizedChanged",
        "clientMinimized", "clientUnminimized", "desktopsChanged", "desktopChanged"]) {
        if (w[signal] && typeof w[signal].connect === "function")
            w[signal].connect(report);
    }
}

for (const w of (six ? workspace.windowList() : workspace.clientList()))
    watch(w);
(six ? workspace.windowAdded : workspace.clientAdded).connect(w => { watch(w); report(); });
(six ? workspace.windowRemoved : workspace.clientRemoved).connect(report);
(six ? workspace.windowActivated : workspace.clientActivated).connect(report);
workspace.currentDesktopChanged.connect(report);
report();
