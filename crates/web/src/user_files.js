// Pages build addresses like `"file:///" + properties.image.value`, which a page served from another
// scheme cannot load. This sends them to the wallpaper's own server, which only hands out what the
// user chose. WebKitGTK also cannot play media from that server, so there it goes through a blob.
(function(ROOT, USER_ROOT, MEDIA_NEEDS_BLOB) {
  "use strict";
  const mapUrl = (value) =>
    typeof value === "string" && value.includes("file:///")
      ? value.split("file:///").join(USER_ROOT)
      : value;
  const setAttribute = Element.prototype.setAttribute;
  const media = HTMLMediaElement.prototype;
  const mediaSrc = Object.getOwnPropertyDescriptor(media, "src");
  const play = media.play;
  const load = media.load;
  const isMediaSource = (el) => el instanceof HTMLMediaElement || el instanceof HTMLSourceElement;

  // Address the page gave each element, the blob that replaces it, and what is still loading.
  const given = new WeakMap();
  const blobs = new WeakMap();
  const loading = new WeakMap();

  function setMediaSource(el, value) {
    const address = mapUrl(String(value));
    let url = address;
    try { url = new URL(address, document.baseURI).href; } catch (_) {}
    const owner = el instanceof HTMLMediaElement ? el : el.parentElement;
    const isPicture = owner instanceof HTMLPictureElement;
    given.set(el, url);
    if (blobs.has(el)) {
      URL.revokeObjectURL(blobs.get(el));
      blobs.delete(el);
    }
    if (!MEDIA_NEEDS_BLOB || isPicture || !url.startsWith(ROOT)) {
      setAttribute.call(el, "src", address);
      return;
    }
    el.removeAttribute("src");
    const done = fetch(url)
      .then((response) => {
        if (!response.ok) throw new Error(String(response.status));
        return response.blob();
      })
      .then((blob) => URL.createObjectURL(blob), () => address)
      .then((source) => {
        if (given.get(el) !== url) {
          if (source !== address) URL.revokeObjectURL(source);
          return;
        }
        if (source !== address) blobs.set(el, source);
        if (loading.get(owner) === done) loading.delete(owner);
        setAttribute.call(el, "src", source);
        // A new `src` starts loading by itself, but not a new `<source>`.
        const parent = el.parentElement;
        if (!(el instanceof HTMLMediaElement) && parent instanceof HTMLMediaElement) load.call(parent);
      });
    if (owner) loading.set(owner, done);
  }

  function patchSrc(prototype, set) {
    const src = Object.getOwnPropertyDescriptor(prototype, "src");
    if (!src || !src.set) return;
    Object.defineProperty(prototype, "src", {
      configurable: true,
      enumerable: src.enumerable,
      get() { return given.get(this) || src.get.call(this); },
      set(value) { set(this, value, src.set); },
    });
  }
  patchSrc(HTMLImageElement.prototype, (el, value, original) => original.call(el, mapUrl(value)));
  if (mediaSrc) patchSrc(media, setMediaSource);
  patchSrc(HTMLSourceElement.prototype, setMediaSource);

  Element.prototype.setAttribute = function(name, value) {
    const key = String(name).toLowerCase();
    if (key === "src" && isMediaSource(this)) return setMediaSource(this, value);
    if (key === "src" || key === "style" || key === "href" || key === "xlink:href") {
      return setAttribute.call(this, name, mapUrl(String(value)));
    }
    return setAttribute.call(this, name, value);
  };

  media.play = function() {
    const pending = loading.get(this);
    return pending ? pending.then(() => play.call(this)) : play.call(this);
  };
  media.load = function() {
    // Loading now, without the source that is on its way, would only end in an error.
    if (!loading.has(this)) load.call(this);
  };
  const NativeAudio = window.Audio;
  window.Audio = function Audio(src) {
    const audio = new NativeAudio();
    if (src !== undefined) audio.src = src;
    return audio;
  };
  window.Audio.prototype = NativeAudio.prototype;

  const nativeFetch = window.fetch;
  window.fetch = function(input, init) { return nativeFetch.call(window, mapUrl(input), init); };
  const open = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function(method, url, ...rest) {
    return open.call(this, method, mapUrl(url), ...rest);
  };

  // What comes in the page's own HTML or goes through `element.style`.
  function fix(el) {
    const style = el.getAttribute("style");
    if (style && style.includes("file:///")) setAttribute.call(el, "style", mapUrl(style));
    const src = el.getAttribute("src");
    if (!src) return;
    if (isMediaSource(el)) {
      if (!given.has(el)) setMediaSource(el, src);
    } else if (src.includes("file:///")) {
      setAttribute.call(el, "src", mapUrl(src));
    }
  }
  new MutationObserver((records) => {
    for (const record of records) {
      if (record.type === "attributes") {
        fix(record.target);
        continue;
      }
      for (const node of record.addedNodes) {
        if (!(node instanceof Element)) continue;
        fix(node);
        node.querySelectorAll("[src], [style]").forEach(fix);
      }
    }
  }).observe(document, {
    subtree: true,
    childList: true,
    attributes: true,
    attributeFilter: ["style"],
  });
})
