(() => {
  "use strict";

  const musicState = {
    active: false,
    saveTimer: null,
    config: {
      sourceFilter: "all",
      visualizerEnabled: true,
      visualizerStyle: "bars",
      backdropStyle: "blur",
      showAlbumArt: true,
      showTrackInfo: true,
      showProgress: true,
      excludeBrowsers: false,
      showControls: true,
    },
  };

  function post(payload) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(payload));
    }
  }

  function el(id) {
    return document.getElementById(id);
  }

  function t(key, fallback) {
    if (typeof window.__frameT === "function") {
      return window.__frameT(key, fallback);
    }
    return fallback;
  }

  function isMusicActiveFromStatus(st) {
    if (!st || st.state !== "running") return false;
    if (typeof st.musicActive === "boolean") return st.musicActive;
    if (!st.activePath) return false;
    const norm = String(st.activePath).replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
    return norm.endsWith("/frame-rust/music") || norm.endsWith("/music.json");
  }

  function buildVisualizerBars() {
    const viz = el("music-prev-viz");
    if (!viz) return;
    const heights = [26, 48, 34, 68, 86, 54, 72, 96, 62, 44, 78, 58, 82, 46, 38, 64, 52, 32, 42, 24];
    if (musicState.config.visualizerStyle === "wave") {
      viz.innerHTML =
        '<svg viewBox="0 0 360 44" preserveAspectRatio="none" class="music-prev-wave-svg">' +
        '<path d="M0 22 C45 6, 90 38, 135 20 C180 4, 225 38, 270 18 C315 6, 338 28, 360 22" fill="none" stroke="rgba(220,145,98,0.9)" stroke-width="2.2" stroke-linecap="round"/>' +
        '<path d="M0 22 C45 36, 90 10, 135 26 C180 38, 225 10, 270 28 C315 36, 338 18, 360 22" fill="none" stroke="rgba(96,156,232,0.85)" stroke-width="2" stroke-linecap="round"/>' +
        "</svg>";
      return;
    }
    const frag = document.createDocumentFragment();
    for (const h of heights) {
      const bar = document.createElement("span");
      bar.className = "music-prev-vbar";
      bar.style.height = `${h}%`;
      frag.appendChild(bar);
    }
    viz.replaceChildren(frag);
  }

  function renderPivot(containerId, attrName, value) {
    const wrap = el(containerId);
    if (!wrap) return;
    wrap.querySelectorAll(`[${attrName}]`).forEach((btn) => {
      btn.classList.toggle("is-active", btn.getAttribute(attrName) === value);
    });
  }

  function renderMusicUi() {
    const c = musicState.config;
    renderPivot("music-source-pivot", "data-music-source", c.sourceFilter);
    renderPivot("music-viz-style-pivot", "data-music-viz-style", c.visualizerStyle);
    renderPivot("music-backdrop-pivot", "data-music-backdrop", c.backdropStyle);

    const vizChk = el("music-viz-enabled");
    const artChk = el("music-show-art");
    const infoChk = el("music-show-info");
    const progChk = el("music-show-progress");
    const exclChk = el("music-exclude-browsers");
    const ctrlChk = el("music-show-controls");
    if (vizChk) vizChk.checked = Boolean(c.visualizerEnabled);
    if (artChk) artChk.checked = Boolean(c.showAlbumArt);
    if (infoChk) infoChk.checked = Boolean(c.showTrackInfo);
    if (progChk) progChk.checked = Boolean(c.showProgress);
    if (exclChk) exclChk.checked = Boolean(c.excludeBrowsers);
    if (ctrlChk) ctrlChk.checked = Boolean(c.showControls);

    const exclRow = el("music-exclude-browsers-row");
    if (exclRow) exclRow.classList.toggle("is-disabled", c.sourceFilter !== "all");

    const styleRow = el("music-viz-style-row");
    if (styleRow) styleRow.classList.toggle("is-disabled", !c.visualizerEnabled);

    const card = el("music-preview-card");
    if (card) card.setAttribute("data-backdrop", c.backdropStyle);
    const prevArt = el("music-prev-art");
    if (prevArt) prevArt.hidden = !c.showAlbumArt;
    const prevInfo = el("music-prev-info");
    if (prevInfo) prevInfo.hidden = !c.showTrackInfo;
    const prevProg = el("music-prev-prog");
    if (prevProg) prevProg.hidden = !c.showProgress;
    const prevCtrl = el("music-prev-controls");
    if (prevCtrl) prevCtrl.hidden = !c.showControls;
    const prevRight = el("music-prev-right");
    if (prevRight) prevRight.hidden = !c.showTrackInfo && !c.showProgress && !c.showControls;
    const prevViz = el("music-prev-viz");
    if (prevViz) {
      prevViz.hidden = !c.visualizerEnabled;
      prevViz.setAttribute("data-viz", c.visualizerStyle);
      if (c.visualizerEnabled) buildVisualizerBars();
    }

    const badge = prevInfo ? prevInfo.querySelector(".music-prev-badge") : null;
    if (badge) {
      const srcLabel =
        c.sourceFilter === "spotify"
          ? "SPOTIFY"
          : c.sourceFilter === "apple_music"
            ? "APPLE MUSIC"
            : t("music.previewAnyApp", "ANY APP");
      badge.textContent = t("music.previewNowPlaying", "NOW PLAYING · {source}").replace("{source}", srcLabel);
    }

    const pill = el("music-active-pill");
    const stopBtn = el("music-btn-stop");
    const applyBtn = el("music-btn-apply");
    if (pill) {
      pill.textContent = musicState.active
        ? t("music.active", "Active on Desktop")
        : t("music.inactive", "Not Active");
      pill.classList.toggle("is-active", musicState.active);
    }
    if (stopBtn) stopBtn.hidden = !musicState.active;
    if (applyBtn) {
      applyBtn.textContent = musicState.active
        ? t("music.reapply", "Reload Wallpaper")
        : t("music.apply", "Apply to Desktop");
    }
  }

  function saveMusicSettings() {
    renderMusicUi();
    if (musicState.saveTimer) clearTimeout(musicState.saveTimer);
    musicState.saveTimer = setTimeout(() => {
      musicState.saveTimer = null;
      post({
        cmd: "saveMusicSettings",
        music: { ...musicState.config },
        applyIfActive: true,
      });
    }, 180);
  }

  function bindPivot(containerId, attrName, field) {
    const wrap = el(containerId);
    if (!wrap) return;
    wrap.addEventListener("click", (ev) => {
      const btn = ev.target.closest(`[${attrName}]`);
      if (!btn) return;
      const next = btn.getAttribute(attrName);
      if (!next || musicState.config[field] === next) return;
      musicState.config[field] = next;
      saveMusicSettings();
    });
  }

  function wireMusicEvents() {
    bindPivot("music-source-pivot", "data-music-source", "sourceFilter");
    bindPivot("music-viz-style-pivot", "data-music-viz-style", "visualizerStyle");
    bindPivot("music-backdrop-pivot", "data-music-backdrop", "backdropStyle");

    const toggles = [
      ["music-viz-enabled", "visualizerEnabled"],
      ["music-show-art", "showAlbumArt"],
      ["music-show-info", "showTrackInfo"],
      ["music-show-progress", "showProgress"],
      ["music-exclude-browsers", "excludeBrowsers"],
      ["music-show-controls", "showControls"],
    ];
    for (const [id, field] of toggles) {
      const chk = el(id);
      if (!chk) continue;
      chk.addEventListener("change", () => {
        musicState.config[field] = Boolean(chk.checked);
        saveMusicSettings();
      });
    }

    const applyBtn = el("music-btn-apply");
    if (applyBtn) {
      applyBtn.addEventListener("click", () => {
        if (musicState.saveTimer) {
          clearTimeout(musicState.saveTimer);
          musicState.saveTimer = null;
        }
        post({
          cmd: "applyMusicWallpaper",
          music: { ...musicState.config },
        });
      });
    }

    const stopBtn = el("music-btn-stop");
    if (stopBtn) {
      stopBtn.addEventListener("click", () => {
        if (musicState.saveTimer) {
          clearTimeout(musicState.saveTimer);
          musicState.saveTimer = null;
        }
        post({ cmd: "stopWallpaper" });
      });
    }

    renderMusicUi();
  }

  window.__frameMusicLanguageChanged = renderMusicUi;

  window.__frameMusicReceiveState = function (snapshot) {
    // Avoid overwriting pending unsaved local toggles during the debounce window.
    if (!musicState.saveTimer && snapshot && snapshot.settings && snapshot.settings.music) {
      musicState.config = { ...musicState.config, ...snapshot.settings.music };
    }
    musicState.active = isMusicActiveFromStatus(snapshot && snapshot.status);
    renderMusicUi();
  };

  window.__frameMusicReceiveStatus = function (status) {
    const nextActive = isMusicActiveFromStatus(status);
    if (nextActive !== musicState.active) {
      musicState.active = nextActive;
      renderMusicUi();
    }
  };

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", wireMusicEvents);
  } else {
    wireMusicEvents();
  }
})();
