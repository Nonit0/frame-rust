//! Clean-room Wallpaper Engine SceneScript JavaScript runtime powered by `rquickjs` (QuickJS-NG).
//!
//! Each scripted property compiles into an isolated closure factory so `scriptProperties` and
//! module-level state never collide across properties, while sharing one lightweight QuickJS
//! `Runtime` + `Context` per scene with strict memory (`32 MiB`), stack (`512 KiB`), and
//! per-call execution deadline (`50 ms`) guards.

mod preamble;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use frame_audio::{AudioSpectrumSnapshot, MediaMetadataSnapshot, SoundAction, SoundCommand};
use rquickjs::{Context, Function, Object, Runtime, Value as JsValue};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::preamble::{PREAMBLE_JS, wrap_scenescript_factory};

/// Maximum QuickJS heap per scene (`32 MiB`).
const SCRIPT_MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum QuickJS call stack (`512 KiB`).
const SCRIPT_STACK_LIMIT_BYTES: usize = 512 * 1024;
/// Maximum wall-clock execution time for any single script compilation or `update()` call.
const SCRIPT_CALL_TIMEOUT_MS: u64 = 50;

/// Errors returned while initializing the SceneScript runtime or compiling a script.
#[derive(Debug)]
pub enum ScriptError {
    /// QuickJS runtime/context initialization failed.
    RuntimeInit(String),
    /// Script source failed to parse, compile, or instantiate.
    Compile {
        /// Human-readable property label (e.g. `"Clock.text"`).
        label: String,
        /// Underlying JS error message.
        message: String,
    },
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RuntimeInit(msg) => write!(f, "SceneScript runtime init failed: {msg}"),
            Self::Compile { label, message } => {
                write!(f, "SceneScript compile failed for `{label}`: {message}")
            }
        }
    }
}

impl std::error::Error for ScriptError {}

/// Typed property value exchanged between Rust scene state and JavaScript SceneScript functions.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptValue {
    /// Scalar floating-point value (alpha, blend, brightness, pointsize, etc.).
    Float(f32),
    /// Boolean value (`visible`, etc.).
    Bool(bool),
    /// UTF-8 text string (`text`, etc.).
    String(String),
    /// 2D vector (`Vec2`).
    Vec2([f32; 2]),
    /// 3D vector or RGB color (`Vec3`).
    Vec3([f32; 3]),
}

/// Separates a layer's name from the number that tells it apart from others with the same name.
pub const LAYER_KEY_SEPARATOR: char = '\u{1}';

/// Layer metadata exposed to SceneScript via `thisLayer`.
#[derive(Debug, Clone)]
pub struct ScriptLayerInfo {
    /// Unique layer name. Scripts see the part before [`LAYER_KEY_SEPARATOR`] (`thisLayer.name`).
    pub name: String,
    /// Layer origin (`thisLayer.origin`).
    pub origin: [f32; 3],
    /// Layer scale (`thisLayer.scale`).
    pub scale: [f32; 3],
    /// Layer Euler angles (`thisLayer.angles`).
    pub angles: [f32; 3],
    /// Layer alpha (`thisLayer.alpha`).
    pub alpha: f32,
    /// Layer visibility (`thisLayer.visible`).
    pub visible: bool,
    /// Layer tint RGB (`thisLayer.color`).
    pub color: [f32; 3],
    /// Optional layer text (`thisLayer.text`).
    pub text: String,
    /// Optional explicit spritesheet frame set via `thisLayer.getTextureAnimation().setFrame(idx)`.
    pub tex_frame: Option<usize>,
    /// Point of the layer that sits on its origin (`thisLayer.alignment`, e.g. `"bottom"`).
    pub alignment: Option<String>,
}

impl Default for ScriptLayerInfo {
    fn default() -> Self {
        Self {
            name: String::new(),
            origin: [0.0; 3],
            scale: [1.0; 3],
            angles: [0.0; 3],
            alpha: 1.0,
            visible: true,
            color: [1.0; 3],
            text: String::new(),
            tex_frame: None,
            alignment: None,
        }
    }
}

/// Dynamic layer lifecycle operations emitted by SceneScript (`thisScene.createLayer` /
/// `destroyLayer` / `sortLayer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptLayerOp {
    /// Spawn a new dynamic layer from a pre-registered asset path (`models/*.json` or `particles/*.json`).
    Create {
        /// Unique synthetic layer name (e.g. `"__dyn_1"`).
        name: String,
        /// Relative asset path passed to `thisScene.createLayer(...)`.
        asset: String,
    },
    /// Destroy a previously spawned dynamic layer by name.
    Destroy {
        /// Synthetic layer name to remove.
        name: String,
    },
    /// Reposition a dynamic layer at a specific scene z-order index.
    Sort {
        /// Synthetic layer name to sort.
        name: String,
        /// Target scene layer index (from `thisScene.getLayerIndex`).
        index: usize,
    },
}

/// Queued runtime scene mutations (dynamic layer ops + one-shot sound `.play()` triggers).
#[derive(Debug, Clone, Default)]
pub struct SceneScriptOps {
    /// Ordered dynamic layer create/destroy/sort commands.
    pub layer_ops: Vec<ScriptLayerOp>,
    /// Sound layers that scripts started, stopped or made louder.
    pub sounds: Vec<SoundCommand>,
    /// Timeline animations that scripts started, stopped or moved.
    pub animations: Vec<ScriptAnimationState>,
    /// Keys of the user shortcuts scripts asked to open (`engine.openUserShortcut`).
    pub shortcuts: Vec<String>,
}

/// A timeline animation that scripts can control with `getAnimation()`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptAnimation {
    /// Label of the property it moves, the same one given to
    /// [`SceneScriptEngine::compile_property`].
    pub key: String,
    /// Name given to it in the editor.
    pub name: String,
    /// Frames per second.
    pub fps: f32,
    /// Length in frames.
    pub length: f32,
    /// `"loop"`, `"mirror"` or `"single"`.
    pub mode: &'static str,
    /// Whether it starts by itself.
    pub playing: bool,
}

/// State of a [`ScriptAnimation`] after a script changed it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ScriptAnimationState {
    /// See [`ScriptAnimation::key`].
    pub key: String,
    /// Current frame.
    pub frame: f32,
    /// Speed, `1.0` by default.
    pub rate: f32,
    /// Whether it advances.
    pub playing: bool,
}

/// Album art of the media that is playing, for `mediaThumbnailChanged`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaThumbnailInfo {
    /// Whether there is any art. Without it, colors are zero.
    pub has_thumbnail: bool,
    /// Main color (`0.0..=1.0` per channel, like the others).
    pub primary_color: [f32; 3],
    /// Second color.
    pub secondary_color: [f32; 3],
    /// Third color.
    pub tertiary_color: [f32; 3],
    /// Readable over the main color.
    pub text_color: [f32; 3],
    /// Black or white, whichever contrasts more with the main color.
    pub high_contrast_color: [f32; 3],
}

/// Which layers are under the cursor when an event is dispatched.
#[derive(Debug, Clone, Default)]
pub enum CursorHits {
    /// Not measured: every script gets the event.
    #[default]
    Unknown,
    /// The cursor is not over the wallpaper.
    Outside,
    /// Whether each named layer is under the cursor. Missing layers count as hit.
    Layers(HashMap<String, bool>),
}

impl CursorHits {
    fn to_js(&self) -> String {
        match self {
            Self::Unknown => "null".into(),
            Self::Outside => "false".into(),
            Self::Layers(hits) => serde_json::to_string(hits).unwrap_or_else(|_| "null".into()),
        }
    }
}

/// Opaque handle to a compiled SceneScript property instance inside [`SceneScriptEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScriptHandle(usize);

struct CompiledScriptMeta {
    label: String,
    faulted: bool,
}

/// Shared QuickJS-NG SceneScript host for one loaded Wallpaper Engine scene.
pub struct SceneScriptEngine {
    _runtime: Runtime,
    context: Context,
    epoch: Instant,
    deadline_ns: Arc<AtomicU64>,
    scripts: Vec<CompiledScriptMeta>,
    uses_audio: bool,
    uses_media: bool,
    has_cursor_handlers: bool,
    sent_silent_audio: bool,
}

impl SceneScriptEngine {
    /// Creates a sandboxed SceneScript engine configured with the scene's canvas size
    /// and resolved `project.json` user properties.
    pub fn new(
        canvas_size: (u32, u32),
        user_props: &BTreeMap<String, JsonValue>,
    ) -> Result<Self, ScriptError> {
        let runtime =
            Runtime::new().map_err(|e| ScriptError::RuntimeInit(format!("Runtime::new: {e}")))?;
        runtime.set_memory_limit(SCRIPT_MEMORY_LIMIT_BYTES);
        runtime.set_max_stack_size(SCRIPT_STACK_LIMIT_BYTES);
        runtime.set_gc_threshold(256 * 1024);

        let epoch = Instant::now();
        let deadline_ns = Arc::new(AtomicU64::new(0));
        let deadline_for_cb = Arc::clone(&deadline_ns);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let limit = deadline_for_cb.load(Ordering::Relaxed);
            if limit == 0 {
                return false;
            }
            let elapsed = epoch.elapsed().as_nanos() as u64;
            elapsed >= limit
        })));

        let context = Context::full(&runtime)
            .map_err(|e| ScriptError::RuntimeInit(format!("Context::full: {e}")))?;

        let user_props_json = serde_json::to_string(user_props).unwrap_or_else(|_| "{}".into());

        let engine = Self {
            _runtime: runtime,
            context,
            epoch,
            deadline_ns,
            scripts: Vec::new(),
            uses_audio: false,
            uses_media: false,
            has_cursor_handlers: false,
            sent_silent_audio: true,
        };

        // Evaluate our own static trusted `PREAMBLE_JS` without the 50 ms untrusted-script
        // interrupt deadline so engine startup never flakes on loaded CPUs or slow laptops.
        engine.context.with(|ctx| {
            ctx.eval::<(), _>(PREAMBLE_JS)
                .map_err(|e| ScriptError::RuntimeInit(format!("preamble eval: {e}")))?;
            let init_canvas = format!(
                "globalThis.engine.canvasSize = new Vec2({}, {});\
                 globalThis.engine.screenResolution = new Vec2({}, {});\
                 globalThis.engine.userProperties = {};",
                canvas_size.0, canvas_size.1, canvas_size.0, canvas_size.1, user_props_json
            );
            ctx.eval::<(), _>(init_canvas)
                .map_err(|e| ScriptError::RuntimeInit(format!("engine globals init: {e}")))?;
            Ok(())
        })?;

        Ok(engine)
    }

    /// Returns `true` if any compiled SceneScript registered an audio spectrum buffer
    /// via `engine.registerAudioBuffers(...)`.
    #[must_use]
    pub const fn uses_audio(&self) -> bool {
        self.uses_audio
    }

    /// Returns `true` if any compiled SceneScript exports `mediaPropertiesChanged`
    /// or `mediaPlaybackChanged`.
    #[must_use]
    pub const fn uses_media(&self) -> bool {
        self.uses_media
    }

    /// Triggers an immediate QuickJS garbage collection cycle to reclaim temporary
    /// heap allocations after scene load or when playback pauses.
    pub fn run_gc(&self) {
        self._runtime.run_gc();
    }

    /// Returns `true` if any compiled SceneScript exports cursor interaction callbacks
    /// (`cursorDown`, `cursorUp`, `cursorClick`, or `cursorMove`).
    #[must_use]
    pub const fn has_cursor_handlers(&self) -> bool {
        self.has_cursor_handlers
    }

    /// Registers or refreshes a scene layer's metadata in `thisScene.getLayer(name)`.
    pub fn register_layer_snapshot(&mut self, info: &ScriptLayerInfo) {
        let layer_json = layer_info_to_json(info);
        let _ = self.with_timeout(|ctx| {
            let reg: Function = ctx
                .globals()
                .get("__weRegisterLayer")
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            let data: JsValue = ctx
                .eval(format!("({layer_json})"))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            reg.call::<_, JsValue>((data,))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            Ok(())
        });
    }

    /// Lets scripts control a timeline animation of a registered layer.
    pub fn register_animation(&mut self, layer: &str, animation: &ScriptAnimation) {
        let info = serde_json::json!({
            "key": animation.key,
            "name": animation.name,
            "fps": animation.fps,
            "length": animation.length,
            "mode": animation.mode,
            "playing": animation.playing,
        });
        self.call_global("__weRegisterAnimation", &[JsonValue::from(layer), info]);
    }

    /// Lets scripts control a registered layer that is a sound.
    pub fn register_sound(&mut self, layer: &str, single: bool, start_silent: bool, volume: f32) {
        let info = serde_json::json!({
            "single": single,
            "startSilent": start_silent,
            "volume": volume,
            "playing": !single && !start_silent,
        });
        self.call_global("__weRegisterSound", &[JsonValue::from(layer), info]);
    }

    /// Tells scripts which sound layers are playing, for `isPlaying()`.
    pub fn set_playing_sounds(&mut self, layers: &[&str]) {
        self.call_global("__weSetPlayingSounds", &[JsonValue::from(layers.to_vec())]);
    }

    /// Calls one of the preamble's functions with JSON arguments.
    fn call_global(&mut self, name: &str, args: &[JsonValue]) {
        let args: Vec<String> = args.iter().map(JsonValue::to_string).collect();
        let _ = self.with_timeout(|ctx| {
            ctx.eval::<(), _>(format!("globalThis.{name}({});", args.join(",")))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
        });
    }

    /// Tells scripts the scene's draw order, which `thisScene.getLayerIndex` and `sortLayer` use.
    pub fn set_layer_order<'a>(&mut self, names: impl Iterator<Item = &'a str>) {
        let names = JsonValue::from_iter(names).to_string();
        let _ = self.with_timeout(|ctx| {
            ctx.eval::<(), _>(format!("globalThis.__weLayerOrder = {names};"))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
        });
    }

    /// Dispatches a primary mouse-button press (`cursorDown`) to the scripts of the layers under
    /// the cursor.
    pub fn dispatch_cursor_down(&mut self, world_pos: [f32; 3], hits: &CursorHits) {
        self.dispatch_cursor("__weDispatchCursorDown", world_pos, hits);
    }

    /// Dispatches a primary mouse-button release: `cursorUp`, and `cursorClick` for the layers
    /// where the press started too.
    pub fn dispatch_cursor_up(&mut self, world_pos: [f32; 3], hits: &CursorHits) {
        self.dispatch_cursor("__weDispatchCursorUp", world_pos, hits);
    }

    /// Dispatches a cursor movement (`cursorMove`, `cursorEnter`, `cursorLeave`).
    pub fn dispatch_cursor_move(&mut self, world_pos: [f32; 3], hits: &CursorHits) {
        if self.has_cursor_handlers {
            self.dispatch_cursor("__weDispatchCursorMove", world_pos, hits);
        }
    }

    fn dispatch_cursor(&mut self, function: &str, world_pos: [f32; 3], hits: &CursorHits) {
        let _ = self.with_timeout(|ctx| {
            let dispatch: Function = ctx
                .globals()
                .get(function)
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            let hits: JsValue = ctx
                .eval(format!("({})", hits.to_js()))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            dispatch
                .call::<_, ()>((
                    f64::from(world_pos[0]),
                    f64::from(world_pos[1]),
                    f64::from(world_pos[2]),
                    hits,
                ))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            Ok(())
        });
    }

    /// Drains any cross-layer property mutations written via `thisScene.getLayer(name)` during
    /// `init`, `cursorDown`, or `update` (zero allocations when no cross-layer writes occurred).
    pub fn take_layer_mutations(&mut self) -> HashMap<String, ScriptLayerInfo> {
        let json_opt = self
            .with_timeout(|ctx| {
                let take: Function = ctx
                    .globals()
                    .get("__weTakeLayerMutations")
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                let res: JsValue = take
                    .call::<_, JsValue>(())
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                Ok(res.as_string().and_then(|s| s.to_string().ok()))
            })
            .ok()
            .flatten();

        let Some(raw) = json_opt else {
            return HashMap::new();
        };
        let Ok(arr) = serde_json::from_str::<Vec<JsonValue>>(&raw) else {
            return HashMap::new();
        };
        let mut out = HashMap::with_capacity(arr.len());
        for item in arr {
            let Some(name) = item.get("name").and_then(JsonValue::as_str) else {
                continue;
            };
            let vec3 = |key: &str, def: [f32; 3]| -> [f32; 3] {
                item.get(key)
                    .and_then(JsonValue::as_array)
                    .filter(|a| a.len() >= 3)
                    .map_or(def, |a| {
                        [
                            a[0].as_f64().unwrap_or(f64::from(def[0])) as f32,
                            a[1].as_f64().unwrap_or(f64::from(def[1])) as f32,
                            a[2].as_f64().unwrap_or(f64::from(def[2])) as f32,
                        ]
                    })
            };
            out.insert(
                name.to_string(),
                ScriptLayerInfo {
                    name: name.to_string(),
                    origin: vec3("origin", [0.0, 0.0, 0.0]),
                    scale: vec3("scale", [1.0, 1.0, 1.0]),
                    angles: vec3("angles", [0.0, 0.0, 0.0]),
                    alpha: item.get("alpha").and_then(JsonValue::as_f64).unwrap_or(1.0) as f32,
                    visible: item
                        .get("visible")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(true),
                    color: vec3("color", [1.0, 1.0, 1.0]),
                    text: item
                        .get("text")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_string(),
                    tex_frame: item
                        .get("texFrame")
                        .and_then(JsonValue::as_u64)
                        .map(|n| n as usize),
                    alignment: item
                        .get("alignment")
                        .and_then(JsonValue::as_str)
                        .map(str::to_string),
                },
            );
        }
        out
    }

    /// Drains any dynamic layer ops (`createLayer`/`destroyLayer`/`sortLayer`) and sound
    /// `.play()` triggers queued during `init`, `cursorDown`, or `update` (zero allocations
    /// when no dynamic ops occurred).
    pub fn take_scene_ops(&mut self) -> SceneScriptOps {
        let json_opt = self
            .with_timeout(|ctx| {
                let take: Function = ctx
                    .globals()
                    .get("__weTakeSceneOps")
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                let res: JsValue = take
                    .call::<_, JsValue>(())
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                Ok(res.as_string().and_then(|s| s.to_string().ok()))
            })
            .ok()
            .flatten();

        let Some(raw) = json_opt else {
            return SceneScriptOps::default();
        };
        let Ok(val) = serde_json::from_str::<JsonValue>(&raw) else {
            return SceneScriptOps::default();
        };
        let mut ops = SceneScriptOps::default();
        if let Some(arr) = val.get("layerOps").and_then(JsonValue::as_array) {
            for item in arr {
                let kind = item.get("op").and_then(JsonValue::as_str).unwrap_or("");
                let name = item
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                match kind {
                    "create" => {
                        let asset = item
                            .get("asset")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("")
                            .to_string();
                        ops.layer_ops.push(ScriptLayerOp::Create { name, asset });
                    }
                    "destroy" => ops.layer_ops.push(ScriptLayerOp::Destroy { name }),
                    "sort" => {
                        let index =
                            item.get("index").and_then(JsonValue::as_u64).unwrap_or(0) as usize;
                        ops.layer_ops.push(ScriptLayerOp::Sort { name, index });
                    }
                    _ => {}
                }
            }
        }
        for item in val
            .get("soundCommands")
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
        {
            let action = match item.get("action").and_then(JsonValue::as_str) {
                Some("play") => SoundAction::Play,
                Some("pause") => SoundAction::Pause,
                Some("stop") => SoundAction::Stop,
                Some("volume") => SoundAction::Volume(
                    item.get("value").and_then(JsonValue::as_f64).unwrap_or(1.0) as f32,
                ),
                _ => continue,
            };
            if let Some(layer) = item.get("layer").and_then(JsonValue::as_str) {
                ops.sounds.push(SoundCommand {
                    layer: layer.to_string(),
                    action,
                });
            }
        }
        if let Some(arr) = val.get("animations").and_then(JsonValue::as_array) {
            ops.animations.extend(
                arr.iter()
                    .filter_map(|state| ScriptAnimationState::deserialize(state).ok()),
            );
        }
        if let Some(arr) = val.get("shortcuts").and_then(JsonValue::as_array) {
            ops.shortcuts
                .extend(arr.iter().filter_map(|s| s.as_str().map(str::to_string)));
        }
        ops
    }

    /// Dispatches live Windows SMTC media metadata and playback state to all scripts
    /// exporting `mediaPropertiesChanged` / `mediaPlaybackChanged`.
    ///
    /// `thumbnail` is only given when the album art changed.
    pub fn dispatch_media(
        &mut self,
        snap: &MediaMetadataSnapshot,
        thumbnail: Option<&MediaThumbnailInfo>,
    ) {
        if !self.uses_media {
            return;
        }
        let props_json = serde_json::json!({
            "title": snap.title,
            "artist": snap.artist,
            "subTitle": snap.sub_title,
            "albumTitle": snap.album_title,
            "albumArtist": snap.album_artist,
            "genres": "",
            "contentType": "music",
        })
        .to_string();
        let thumbnail_json = serde_json::to_string(&thumbnail).unwrap_or_else(|_| "null".into());
        let state_u32 = snap.state.as_we_u32();
        let pos_sec = snap.position_sec;
        let dur_sec = snap.duration_sec;
        let _ = self.with_timeout(|ctx| {
            let dispatch: Function = ctx
                .globals()
                .get("__weDispatchMedia")
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            let props_obj: JsValue = ctx
                .eval(format!("({props_json})"))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            let thumbnail_obj: JsValue = ctx
                .eval(format!("({thumbnail_json})"))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            dispatch
                .call::<_, ()>((props_obj, state_u32, pos_sec, dur_sec, thumbnail_obj))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            Ok(())
        });
    }

    /// Compiles one SceneScript property into an isolated scope, injects resolved
    /// `scriptproperties` overrides, executes `init(initial_value)` if exported, and returns
    /// `(handle, value_after_init)`.
    pub fn compile_property(
        &mut self,
        label: &str,
        source: &str,
        script_properties: Option<&JsonValue>,
        user_props: &BTreeMap<String, JsonValue>,
        initial_value: &ScriptValue,
        layer_info: &ScriptLayerInfo,
    ) -> Result<(ScriptHandle, ScriptValue), ScriptError> {
        let factory_js = wrap_scenescript_factory(source);
        let overrides_json = resolve_script_properties_json(script_properties, user_props);
        let layer_json = layer_info_to_json(layer_info);
        let id = self.scripts.len();

        let after_init = self.with_timeout(|ctx| {
            let factory: Function = ctx.eval(factory_js).map_err(|e| ScriptError::Compile {
                label: label.to_string(),
                message: format_js_error(&ctx, e),
            })?;

            let overrides_val: JsValue =
                ctx.eval(format!("({overrides_json})"))
                    .map_err(|e| ScriptError::Compile {
                        label: label.to_string(),
                        message: format!("overrides parse: {}", format_js_error(&ctx, e)),
                    })?;

            let this_layer: JsValue = ctx
                .eval(format!("globalThis.__weRegisterLayer({layer_json})"))
                .map_err(|e| ScriptError::Compile {
                    label: label.to_string(),
                    message: format!("thisLayer init: {}", format_js_error(&ctx, e)),
                })?;

            let this_scene: JsValue =
                ctx.globals()
                    .get("__weScene")
                    .map_err(|e| ScriptError::Compile {
                        label: label.to_string(),
                        message: format_js_error(&ctx, e),
                    })?;

            let this_object: JsValue = ctx
                .globals()
                .get::<_, Function>("__weThisObject")
                .and_then(|f| f.call((this_layer.clone(), label)))
                .map_err(|e| ScriptError::Compile {
                    label: label.to_string(),
                    message: format!("thisObject init: {}", format_js_error(&ctx, e)),
                })?;

            let record: JsValue = factory
                .call((this_layer, this_scene, this_object, overrides_val))
                .map_err(|e| ScriptError::Compile {
                    label: label.to_string(),
                    message: format!("instantiate: {}", format_js_error(&ctx, e)),
                })?;

            let scripts_arr: Object =
                ctx.globals()
                    .get("__weScripts")
                    .map_err(|e| ScriptError::Compile {
                        label: label.to_string(),
                        message: format_js_error(&ctx, e),
                    })?;
            scripts_arr
                .set(id as u32, record)
                .map_err(|e| ScriptError::Compile {
                    label: label.to_string(),
                    message: format_js_error(&ctx, e),
                })?;

            let eval_init: Function =
                ctx.globals()
                    .get("__weEvalInit")
                    .map_err(|e| ScriptError::Compile {
                        label: label.to_string(),
                        message: format_js_error(&ctx, e),
                    })?;

            let init_arg = script_value_to_js(&ctx, initial_value)?;
            let init_res: JsValue =
                eval_init
                    .call((id as u32, init_arg))
                    .map_err(|e| ScriptError::Compile {
                        label: label.to_string(),
                        message: format!("init(): {}", format_js_error(&ctx, e)),
                    })?;

            Ok(js_to_script_value(&init_res, initial_value))
        })?;

        self.scripts.push(CompiledScriptMeta {
            label: label.to_string(),
            faulted: false,
        });

        // Refresh audio & media listener flags after instantiating this script.
        if !self.uses_audio
            && let Ok(has_audio) = self.with_timeout(|ctx| {
                let f: Function = ctx
                    .globals()
                    .get("__weHasAudioBuffers")
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                f.call::<_, bool>(())
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
            })
        {
            self.uses_audio = has_audio;
        }
        if !self.uses_media
            && let Ok(has_media) = self.with_timeout(|ctx| {
                let f: Function = ctx
                    .globals()
                    .get("__weHasMediaListeners")
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                f.call::<_, bool>(())
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
            })
        {
            self.uses_media = has_media;
        }
        if !self.has_cursor_handlers
            && let Ok(has_cursor) = self.with_timeout(|ctx| {
                let f: Function = ctx
                    .globals()
                    .get("__weHasCursorHandlers")
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                f.call::<_, bool>(())
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
            })
        {
            self.has_cursor_handlers = has_cursor;
        }

        Ok((ScriptHandle(id), after_init))
    }

    /// Configures spritesheet frame count and loop duration for a registered layer so
    /// `thisLayer.getTextureAnimation()` exposes accurate `frameCount`, `duration`, `play()`,
    /// `pause()`, `stop()`, and `getFrame()`.
    pub fn set_layer_texture_animation(&mut self, name: &str, frame_count: usize, duration: f32) {
        let name = name.to_string();
        let _ = self.with_timeout(|ctx| {
            let f: Function = ctx
                .globals()
                .get("__weSetLayerTexAnim")
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            f.call::<_, ()>((name, frame_count as i32, f64::from(duration)))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
        });
    }

    /// Advances global `engine.frametime`, `engine.runtime`, scheduled timers (`setTimeout`/`setInterval`),
    /// cursor position, and registered audio buffers once per rendered frame.
    pub fn begin_frame(
        &mut self,
        frametime: f32,
        runtime: f32,
        audio: &AudioSpectrumSnapshot,
        cursor_world: [f32; 3],
    ) {
        let uses_audio = self.uses_audio;
        let is_silent = uses_audio && audio.is_silent();
        let push_audio = uses_audio && (!is_silent || !self.sent_silent_audio);
        if uses_audio {
            self.sent_silent_audio = is_silent;
        }
        let _ = self.with_timeout(|ctx| {
            let tick_fn: Function = ctx
                .globals()
                .get("__weTickFrame")
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            tick_fn
                .call::<_, ()>((
                    f64::from(frametime),
                    f64::from(runtime),
                    f64::from(cursor_world[0]),
                    f64::from(cursor_world[1]),
                    f64::from(cursor_world[2]),
                ))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;

            if push_audio {
                let update_audio: Function = ctx
                    .globals()
                    .get("__weUpdateAudioBuffers")
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
                let left_vec: Vec<f32> = audio.left_64.to_vec();
                let right_vec: Vec<f32> = audio.right_64.to_vec();
                update_audio
                    .call::<_, ()>((left_vec, right_vec))
                    .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            }
            Ok(())
        });
    }

    /// Runs `update(current)` for a float property, falling back to `current` if the script faults.
    pub fn update_f32(&mut self, handle: ScriptHandle, current: f32) -> f32 {
        match self.eval_update(handle, &ScriptValue::Float(current)) {
            ScriptValue::Float(v) if v.is_finite() => v,
            _ => current,
        }
    }

    /// Runs `update(current)` for a boolean property, falling back to `current` if the script faults.
    pub fn update_bool(&mut self, handle: ScriptHandle, current: bool) -> bool {
        match self.eval_update(handle, &ScriptValue::Bool(current)) {
            ScriptValue::Bool(v) => v,
            _ => current,
        }
    }

    /// Runs `update(current)` for a string property (e.g. `Text` layers), falling back to `current` on fault.
    pub fn update_string(&mut self, handle: ScriptHandle, current: &str) -> String {
        match self.eval_update(handle, &ScriptValue::String(current.to_string())) {
            ScriptValue::String(s) => s,
            _ => current.to_string(),
        }
    }

    /// Runs `update(current)` for a 3D vector / RGB color property, falling back to `current` on fault.
    pub fn update_vec3(&mut self, handle: ScriptHandle, current: [f32; 3]) -> [f32; 3] {
        match self.eval_update(handle, &ScriptValue::Vec3(current)) {
            ScriptValue::Vec3(v) if v.iter().all(|c| c.is_finite()) => v,
            _ => current,
        }
    }

    fn eval_update(&mut self, handle: ScriptHandle, fallback: &ScriptValue) -> ScriptValue {
        let Some(meta) = self.scripts.get(handle.0) else {
            return fallback.clone();
        };
        if meta.faulted {
            return fallback.clone();
        }
        let result = self.with_timeout(|ctx| {
            let eval_fn: Function = ctx.globals().get("__weEvalUpdate").map_err(|_| {
                ScriptError::RuntimeInit(format_js_error(&ctx, rquickjs::Error::Exception))
            })?;
            let arg = script_value_to_js(&ctx, fallback)?;
            let out: JsValue = eval_fn
                .call((handle.0 as u32, arg))
                .map_err(|e| ScriptError::RuntimeInit(format_js_error(&ctx, e)))?;
            Ok(js_to_script_value(&out, fallback))
        });

        match result {
            Ok(v) => v,
            Err(err) => {
                if let Some(m) = self.scripts.get_mut(handle.0) {
                    tracing::warn!("Disabling faulted SceneScript `{}`: {err}", m.label);
                    m.faulted = true;
                }
                fallback.clone()
            }
        }
    }

    fn with_timeout<T, F>(&self, f: F) -> Result<T, ScriptError>
    where
        F: FnOnce(rquickjs::Ctx<'_>) -> Result<T, ScriptError>,
    {
        let now_ns = self.epoch.elapsed().as_nanos() as u64;
        let limit =
            now_ns.saturating_add(Duration::from_millis(SCRIPT_CALL_TIMEOUT_MS).as_nanos() as u64);
        self.deadline_ns.store(limit, Ordering::Relaxed);
        let res = self.context.with(f);
        self.deadline_ns.store(0, Ordering::Relaxed);
        res
    }
}

fn script_value_to_js<'js>(
    ctx: &rquickjs::Ctx<'js>,
    val: &ScriptValue,
) -> Result<JsValue<'js>, ScriptError> {
    match val {
        ScriptValue::Float(v) => Ok(JsValue::new_float(ctx.clone(), f64::from(*v))),
        ScriptValue::Bool(b) => Ok(JsValue::new_bool(ctx.clone(), *b)),
        ScriptValue::String(s) => rquickjs::String::from_str(ctx.clone(), s)
            .map(rquickjs::String::into_value)
            .map_err(|e| ScriptError::RuntimeInit(e.to_string())),
        ScriptValue::Vec2(v) => {
            let make: Function = ctx
                .globals()
                .get("__weMakeVec2")
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            make.call((f64::from(v[0]), f64::from(v[1])))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
        }
        ScriptValue::Vec3(v) => {
            let make: Function = ctx
                .globals()
                .get("__weMakeVec3")
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))?;
            make.call((f64::from(v[0]), f64::from(v[1]), f64::from(v[2])))
                .map_err(|e| ScriptError::RuntimeInit(e.to_string()))
        }
    }
}

fn js_to_script_value(val: &JsValue<'_>, template: &ScriptValue) -> ScriptValue {
    if val.is_undefined() || val.is_null() {
        return template.clone();
    }
    match template {
        ScriptValue::Float(def) => {
            let n = val
                .as_number()
                .map(|v| v as f32)
                .or_else(|| val.as_bool().map(|b| if b { 1.0 } else { 0.0 }))
                .unwrap_or(*def);
            ScriptValue::Float(if n.is_finite() { n } else { *def })
        }
        ScriptValue::Bool(def) => {
            let b = val
                .as_bool()
                .or_else(|| val.as_number().map(|n| n != 0.0))
                .unwrap_or(*def);
            ScriptValue::Bool(b)
        }
        ScriptValue::String(def) => {
            if let Some(s) = val.as_string().and_then(|js| js.to_string().ok()) {
                ScriptValue::String(s)
            } else if let Some(n) = val.as_number() {
                ScriptValue::String(format!("{n}"))
            } else if let Some(b) = val.as_bool() {
                ScriptValue::String(b.to_string())
            } else {
                ScriptValue::String(def.clone())
            }
        }
        ScriptValue::Vec2(def) => {
            if let Some(obj) = val.as_object() {
                let x = obj.get::<_, f64>("x").map(|v| v as f32).unwrap_or(def[0]);
                let y = obj.get::<_, f64>("y").map(|v| v as f32).unwrap_or(def[1]);
                ScriptValue::Vec2([x, y])
            } else {
                ScriptValue::Vec2(*def)
            }
        }
        ScriptValue::Vec3(def) => {
            if let Some(obj) = val.as_object() {
                let x = obj.get::<_, f64>("x").map(|v| v as f32).unwrap_or(def[0]);
                let y = obj.get::<_, f64>("y").map(|v| v as f32).unwrap_or(def[1]);
                let z = obj.get::<_, f64>("z").map(|v| v as f32).unwrap_or(def[2]);
                ScriptValue::Vec3([x, y, z])
            } else if let Some(n) = val.as_number() {
                let f = n as f32;
                ScriptValue::Vec3([f, f, f])
            } else {
                ScriptValue::Vec3(*def)
            }
        }
    }
}

fn format_js_error(ctx: &rquickjs::Ctx<'_>, err: rquickjs::Error) -> String {
    if matches!(err, rquickjs::Error::Exception) {
        let exc = ctx.catch();
        if let Some(obj) = exc.as_object()
            && let Ok(msg) = obj.get::<_, String>("message")
        {
            return msg;
        }
        if let Some(s) = exc.as_string().and_then(|s| s.to_string().ok()) {
            return s;
        }
    }
    err.to_string()
}

/// Resolves `scriptproperties` from `scene.json`, including nested `{ "user": "...", "value": ... }`
/// user-property bindings, into a clean JSON object literal string.
fn resolve_script_properties_json(
    script_props: Option<&JsonValue>,
    user_props: &BTreeMap<String, JsonValue>,
) -> String {
    let Some(JsonValue::Object(map)) = script_props else {
        return "{}".to_string();
    };
    let mut resolved = serde_json::Map::with_capacity(map.len());
    for (key, val) in map {
        let eff = if let Some(obj) = val.as_object() {
            if let Some(user_val) = obj.get("user") {
                if let Some(user_key) = user_val.as_str() {
                    user_props
                        .get(user_key)
                        .cloned()
                        .or_else(|| obj.get("value").cloned())
                        .unwrap_or(JsonValue::Null)
                } else if let Some(cond_obj) = user_val.as_object() {
                    let name = cond_obj
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("");
                    let expected = cond_obj.get("condition");
                    match (user_props.get(name), expected) {
                        (Some(actual), Some(exp)) => {
                            JsonValue::Bool(json_loosely_equal(actual, exp))
                        }
                        (Some(actual), None) => actual.clone(),
                        _ => obj.get("value").cloned().unwrap_or(JsonValue::Null),
                    }
                } else {
                    obj.get("value").cloned().unwrap_or_else(|| val.clone())
                }
            } else if let Some(inner) = obj.get("value") {
                inner.clone()
            } else {
                val.clone()
            }
        } else {
            val.clone()
        };
        resolved.insert(key.clone(), eff);
    }
    serde_json::to_string(&JsonValue::Object(resolved)).unwrap_or_else(|_| "{}".to_string())
}

fn json_loosely_equal(a: &JsonValue, b: &JsonValue) -> bool {
    if a == b {
        return true;
    }
    let sa = match a {
        JsonValue::String(s) => s.trim().to_string(),
        other => other.to_string(),
    };
    let sb = match b {
        JsonValue::String(s) => s.trim().to_string(),
        other => other.to_string(),
    };
    sa.eq_ignore_ascii_case(&sb)
}

fn layer_info_to_json(info: &ScriptLayerInfo) -> String {
    serde_json::json!({
        "name": info.name,
        "origin": info.origin,
        "scale": info.scale,
        "angles": info.angles,
        "alpha": info.alpha,
        "visible": info.visible,
        "color": info.color,
        "text": info.text,
        "alignment": info.alignment,
    })
    .to_string()
}

/// Returns the crate identifier for smoke testing the workspace layout.
#[must_use]
pub const fn crate_name() -> &'static str {
    "frame-script"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_with_layer(name: &str) -> (SceneScriptEngine, ScriptLayerInfo) {
        let mut engine = SceneScriptEngine::new((1920, 1080), &BTreeMap::new()).expect("engine");
        let info = ScriptLayerInfo {
            name: name.into(),
            ..ScriptLayerInfo::default()
        };
        engine.register_layer_snapshot(&info);
        (engine, info)
    }

    #[test]
    fn scripts_start_the_animation_of_their_property_when_the_cover_changes() {
        let (mut engine, info) = engine_with_layer("Cover");
        for (key, name) in [("Cover.origin", "Move"), ("Cover.alpha", "Fade")] {
            engine.register_animation(
                "Cover",
                &ScriptAnimation {
                    key: key.into(),
                    name: name.into(),
                    fps: 10.0,
                    length: 20.0,
                    mode: "single",
                    playing: false,
                },
            );
        }
        engine
            .compile_property(
                "Cover.alpha",
                r"
                export function mediaThumbnailChanged(event) {
                    if (event.hasThumbnail) {
                        thisObject.getAnimation().play();
                        thisLayer.getAnimation('Move').setFrame(event.primaryColor.x * 10);
                    }
                }",
                None,
                &BTreeMap::new(),
                &ScriptValue::Float(1.0),
                &info,
            )
            .expect("compile");
        assert!(engine.take_scene_ops().animations.is_empty());

        let media = MediaMetadataSnapshot::default();
        engine.dispatch_media(&media, None);
        assert!(engine.take_scene_ops().animations.is_empty());
        let cover = MediaThumbnailInfo {
            has_thumbnail: true,
            primary_color: [0.5, 0.0, 0.0],
            ..MediaThumbnailInfo::default()
        };
        engine.dispatch_media(&media, Some(&cover));
        let state = |key: &str, frame, playing| ScriptAnimationState {
            key: key.into(),
            frame,
            rate: 1.0,
            playing,
        };
        assert_eq!(
            engine.take_scene_ops().animations,
            [
                state("Cover.origin", 5.0, false),
                state("Cover.alpha", 0.0, true)
            ]
        );

        // While it plays, another cover does not restart it. Once it ends, it starts over.
        let silence = AudioSpectrumSnapshot::default();
        engine.begin_frame(1.0, 1.0, &silence, [0.0; 3]);
        engine.dispatch_media(&media, Some(&cover));
        assert_eq!(engine.take_scene_ops().animations.len(), 1);
        engine.begin_frame(1.5, 2.5, &silence, [0.0; 3]);
        engine.dispatch_media(&media, Some(&cover));
        assert_eq!(
            engine.take_scene_ops().animations[1],
            state("Cover.alpha", 0.0, true)
        );
    }

    #[test]
    fn scripts_control_sound_layers() {
        let (mut engine, info) = engine_with_layer("Radio");
        for (name, single) in [("Song", false), ("Click", true)] {
            engine.register_layer_snapshot(&ScriptLayerInfo {
                name: name.into(),
                ..ScriptLayerInfo::default()
            });
            engine.register_sound(name, single, single, 0.5);
        }
        engine
            .compile_property(
                "Radio.visible",
                r"
                const song = thisScene.getLayer('Song');
                const click = thisScene.getLayer('Click');
                export function cursorClick() {
                    click.play();
                    if (song.isPlaying()) song.stop(); else song.play();
                    song.volume *= 0.5;
                    if (click.isPlaying()) click.visible = false;
                }",
                None,
                &BTreeMap::new(),
                &ScriptValue::Bool(true),
                &info,
            )
            .expect("compile");
        let click = |engine: &mut SceneScriptEngine| {
            engine.dispatch_cursor_down([0.0; 3], &CursorHits::Unknown);
            engine.dispatch_cursor_up([0.0; 3], &CursorHits::Unknown);
            engine.take_scene_ops().sounds
        };
        let command = |layer: &str, action| SoundCommand {
            layer: layer.into(),
            action,
        };
        assert_eq!(
            click(&mut engine),
            [
                command("Click", SoundAction::Play),
                command("Song", SoundAction::Stop),
                command("Song", SoundAction::Volume(0.25)),
            ]
        );
        engine.set_playing_sounds(&["Click"]);
        assert_eq!(
            click(&mut engine),
            [
                command("Click", SoundAction::Play),
                command("Song", SoundAction::Play),
                command("Song", SoundAction::Volume(0.125)),
                command("Click", SoundAction::Stop),
            ]
        );
    }

    #[test]
    fn clock_scenescript_formats_local_time_and_respects_user_property_override() {
        let script = r#"
'use strict';

export var scriptProperties = createScriptProperties()
    .addCheckbox({ name: 'use24hFormat', label: '24h', value: true })
    .addCheckbox({ name: 'showSeconds', label: 'sec', value: false })
    .addText({ name: 'delimiter', label: 'delim', value: ':' })
    .finish();

export function update(value) {
    let time = new Date();
    var hours = time.getHours();
    if (!scriptProperties.use24hFormat) {
        hours %= 12;
        if (hours == 0) hours = 12;
    }
    hours = ("00" + hours).slice(-2);
    let minutes = ("00" + time.getMinutes()).slice(-2);
    value = hours + scriptProperties.delimiter + minutes;
    if (scriptProperties.showSeconds) {
        let seconds = ("00" + time.getSeconds()).slice(-2);
        value += scriptProperties.delimiter + seconds;
    }
    return value;
}
"#;

        let mut user_props = BTreeMap::new();
        user_props.insert("_24hrsformat".to_string(), JsonValue::Bool(true));

        let script_props = serde_json::json!({
            "delimiter": ":",
            "showSeconds": true,
            "use24hFormat": { "user": "_24hrsformat", "value": true }
        });

        let mut engine = SceneScriptEngine::new((1920, 1080), &user_props).expect("engine init");
        let (handle, _) = engine
            .compile_property(
                "Clock.text",
                script,
                Some(&script_props),
                &user_props,
                &ScriptValue::String("12:34".into()),
                &ScriptLayerInfo::default(),
            )
            .expect("compile clock script");

        assert!(!engine.uses_audio());
        engine.begin_frame(1.0 / 60.0, 0.016, &AudioSpectrumSnapshot::SILENT, [0.0; 3]);
        let formatted = engine.update_string(handle, "12:34");
        // Expect `HH:MM:SS` (8 ASCII chars with two colons).
        assert_eq!(formatted.len(), 8, "unexpected clock format: {formatted}");
        assert_eq!(&formatted[2..3], ":");
        assert_eq!(&formatted[5..6], ":");
        assert!(formatted[0..2].parse::<u32>().unwrap() < 24);
        assert!(formatted[3..5].parse::<u32>().unwrap() < 60);
        assert!(formatted[6..8].parse::<u32>().unwrap() < 60);
    }

    #[test]
    fn flicker_scenescript_and_isolated_scopes_run_cleanly() {
        let flicker_script = r#"
'use strict';
export var scriptProperties = createScriptProperties()
    .addSlider({ name: 'speed', value: 1, min: 0, max: 2 })
    .addSlider({ name: 'min', value: 0, min: 0, max: 1 })
    .addSlider({ name: 'max', value: 1, min: 0, max: 1 })
    .addSlider({ name: 'smooth', value: 0.5, min: 0, max: 1 })
    .finish();

var initialValue;
var flickerBase = 0;
var flickerUpdateTimer = 0.0;
var lastFlickerValue = 0.0;
var nextFlickerValue = 0.0;
const referenceDelay = 0.1;

export function update() {
    flickerUpdateTimer -= engine.frametime * scriptProperties.speed;
    if (flickerUpdateTimer <= 0.0) {
        ++flickerBase;
        lastFlickerValue = nextFlickerValue;
        var dotProduct = flickerBase * 12.9898 + flickerBase * 78.233;
        nextFlickerValue = (Math.sin(dotProduct) * 43758.5453123) % 1.0;
        flickerUpdateTimer = referenceDelay;
    }
    var flickerTime = Math.pow(flickerUpdateTimer / referenceDelay, scriptProperties.smooth);
    var flickerValue = (nextFlickerValue + (lastFlickerValue - nextFlickerValue) * flickerTime);
    return initialValue + (scriptProperties.min + flickerValue * (scriptProperties.max - scriptProperties.min));
}

export function init(value) {
    initialValue = value;
}
"#;
        // Second script also defines `export var scriptProperties` — must NOT overwrite first!
        let other_script = r#"
'use strict';
export var scriptProperties = createScriptProperties()
    .addText({ name: 'speed', value: 'NOT_A_NUMBER' })
    .finish();
export function update(v) { return scriptProperties.speed; }
"#;

        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine init");
        let sp = serde_json::json!({ "speed": 0.5, "min": 0.0, "max": 0.5, "smooth": 1.0 });

        let (h_flicker, _) = engine
            .compile_property(
                "Head sway.blend",
                flicker_script,
                Some(&sp),
                &props,
                &ScriptValue::Float(1.0),
                &ScriptLayerInfo::default(),
            )
            .expect("compile flicker");
        let (h_other, _) = engine
            .compile_property(
                "Other.text",
                other_script,
                None,
                &props,
                &ScriptValue::String(String::new()),
                &ScriptLayerInfo::default(),
            )
            .expect("compile other");

        let mut min_v = f32::INFINITY;
        let mut max_v = f32::NEG_INFINITY;
        for i in 0..120 {
            engine.begin_frame(
                1.0 / 60.0,
                i as f32 / 60.0,
                &AudioSpectrumSnapshot::SILENT,
                [0.0; 3],
            );
            let v = engine.update_f32(h_flicker, 1.0);
            assert!(v.is_finite(), "frame {i}: got non-finite {v}");
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
        assert!(
            max_v > min_v + 0.01,
            "flicker should vary over time: min={min_v}, max={max_v}"
        );
        assert_eq!(engine.update_string(h_other, ""), "NOT_A_NUMBER");
    }

    #[test]
    fn audio_wemath_and_settimeout_script_reacts_to_live_audio() {
        let script = r#"
'use strict';
import * as WEMath from 'WEMath';

export var scriptProperties = createScriptProperties()
    .addCheckbox({ name: 'media', value: false })
    .addCheckbox({ name: 'invert', value: false })
    .addSlider({ name: 'min', value: 0 })
    .addSlider({ name: 'max', value: 1 })
    .addSlider({ name: 'timerIn', value: 0.05 })
    .addSlider({ name: 'timerOut', value: 0.05 })
    .addSlider({ name: 'fadeInDur', value: 0.1 })
    .addSlider({ name: 'fadeOutDur', value: 0.1 })
    .finish();

const vecToggles = new Vec3(1, 1, 1);
const audioBuffer = engine.registerAudioBuffers(16);
let state, oldState, target, dur = 0, isVector, stopTimeout;

export function update(value) {
    if (oldState == undefined) {
        oldState = state;
        target = state ? scriptProperties.max : scriptProperties.min;
        return target = isVector ? lerp(value, new Vec3(target), vecToggles) : target;
    }
    if (!scriptProperties.media) state = !!(audioBuffer.average.reduce((a, b) => a + b)) ^ scriptProperties.invert;
    if (oldState != state) {
        oldState = state;
        if (stopTimeout) stopTimeout();
        if (state) stopTimeout = engine.setTimeout(() => { setTarget(scriptProperties.max, scriptProperties.fadeInDur); }, scriptProperties.timerIn * 1000);
        else stopTimeout = engine.setTimeout(() => { setTarget(scriptProperties.min, scriptProperties.fadeOutDur); }, scriptProperties.timerOut * 1000);
    }
    return lerp(value, target, dur);
}
function setTarget(targ, fadeDur) {
    target = isVector ? new Vec3(targ) : targ;
    dur = engine.frametime / Math.max(0.0001, fadeDur);
    dur = isVector ? vecToggles.multiply(dur) : dur;
}
function lerp(a, b, value) {
    return Math.max(scriptProperties.min, Math.min(WEMath.mix(a, b, value), scriptProperties.max));
}
export function init(value) {
    isVector = value.hasOwnProperty("x");
    dur = isVector ? new Vec3(dur) : dur;
    if (!scriptProperties.media) {
        state = !!(audioBuffer.average.reduce((a, b) => a + b)) ^ scriptProperties.invert;
        target = state ? scriptProperties.max : scriptProperties.min;
        return target;
    }
}
"#;
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine init");
        let (handle, init_val) = engine
            .compile_property(
                "AudioFade.alpha",
                script,
                None,
                &props,
                &ScriptValue::Float(1.0),
                &ScriptLayerInfo::default(),
            )
            .expect("compile audio script");

        assert!(engine.uses_audio());
        let mut cur = match init_val {
            ScriptValue::Float(v) => v,
            _ => panic!("expected float"),
        };
        assert!(cur < 0.01, "silent init should be 0.0, got {cur}");

        // Feed live loud audio for 0.5 seconds so timerIn (50 ms) fires and fades alpha up.
        let loud = AudioSpectrumSnapshot {
            left_64: [0.6; 64],
            right_64: [0.6; 64],
            peak: 0.6,
        };
        for i in 1..=30 {
            engine.begin_frame(1.0 / 60.0, i as f32 / 60.0, &loud, [0.0; 3]);
            cur = engine.update_f32(handle, cur);
        }
        assert!(
            cur > 0.5,
            "alpha should fade toward 1.0 under live audio, got {cur}"
        );
    }

    #[test]
    fn runaway_infinite_loop_is_aborted_cleanly_by_interrupt_guard() {
        let evil = r#"
export function update(value) {
    while (true) {}
    return 999.0;
}
"#;
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine init");
        let (handle, _) = engine
            .compile_property(
                "Evil.alpha",
                evil,
                None,
                &props,
                &ScriptValue::Float(0.75),
                &ScriptLayerInfo::default(),
            )
            .expect("compile evil");

        let t0 = Instant::now();
        let v1 = engine.update_f32(handle, 0.75);
        let elapsed = t0.elapsed();
        assert!((v1 - 0.75).abs() < 1e-6);
        assert!(
            elapsed < Duration::from_millis(500),
            "interrupt guard took too long: {elapsed:?}"
        );

        // Subsequent calls skip the faulted script in microseconds!
        let t1 = Instant::now();
        let v2 = engine.update_f32(handle, 0.75);
        assert!((v2 - 0.75).abs() < 1e-6);
        assert!(t1.elapsed() < Duration::from_millis(5));
    }

    #[test]
    fn media_listeners_and_get_layer_cross_references_work_live() {
        use frame_audio::MediaPlaybackState;

        let artist_script = r#"
'use strict';
export let __workshopId = '2877039332';
var mediaData = "";
export function update(value) { return mediaData; }
export function mediaPropertiesChanged(event) { mediaData = event.artist; }
"#;
        let sibling_script = r#"
'use strict';
export function update(v) {
    const other = thisScene.getLayer('Artist Name');
    return other ? other.alpha : -1;
}
"#;
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine init");
        let artist_info = ScriptLayerInfo {
            name: "Artist Name".into(),
            alpha: 0.42,
            ..Default::default()
        };
        let (h_artist, _) = engine
            .compile_property(
                "Artist Name.text",
                artist_script,
                None,
                &props,
                &ScriptValue::String("Artist Name".into()),
                &artist_info,
            )
            .expect("compile artist");
        let (h_sib, _) = engine
            .compile_property(
                "Sibling.alpha",
                sibling_script,
                None,
                &props,
                &ScriptValue::Float(1.0),
                &ScriptLayerInfo {
                    name: "Sibling".into(),
                    ..Default::default()
                },
            )
            .expect("compile sibling");

        assert!(engine.uses_media());
        assert_eq!(engine.update_string(h_artist, "Artist Name"), "");

        engine.dispatch_media(
            &MediaMetadataSnapshot {
                title: "Suburbs".into(),
                artist: "ChillLofi".into(),
                state: MediaPlaybackState::Playing,
                position_sec: 12.5,
                duration_sec: 180.0,
                ..Default::default()
            },
            None,
        );
        assert_eq!(engine.update_string(h_artist, ""), "ChillLofi");
        assert!((engine.update_f32(h_sib, 1.0) - 0.42).abs() < 1e-4);
    }

    #[test]
    fn media_timeline_and_status_listeners_receive_dispatched_events() {
        use frame_audio::MediaPlaybackState;

        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("init engine");
        let script = r#"
'use strict';
let lastSummary = 'waiting';
export function mediaStatusChanged(ev) {
    if (ev && ev.enabled) lastSummary = 'enabled';
}
export function mediaTimelineChanged(ev) {
    lastSummary = Math.round(ev.position) + '/' + Math.round(ev.duration);
}
export function update() {
    return lastSummary;
}
"#;
        let (h, _) = engine
            .compile_property(
                "lyrics_pos",
                script,
                None,
                &props,
                &ScriptValue::String("waiting".into()),
                &ScriptLayerInfo {
                    name: "Lyrics".into(),
                    ..Default::default()
                },
            )
            .expect("compile timeline listener");
        assert!(engine.uses_media());
        engine.dispatch_media(
            &MediaMetadataSnapshot {
                title: "Song".into(),
                artist: "Band".into(),
                state: MediaPlaybackState::Playing,
                position_sec: 42.0,
                duration_sec: 210.0,
                ..Default::default()
            },
            None,
        );
        assert_eq!(engine.update_string(h, ""), "42/210");
    }

    #[test]
    fn a_layer_finds_its_own_place_among_layers_of_the_same_name() {
        let mut engine = SceneScriptEngine::new((100, 100), &BTreeMap::new()).expect("engine");
        let second = format!("Spiral{LAYER_KEY_SEPARATOR}2");
        engine.set_layer_order(["Spiral", "Bars", second.as_str()].into_iter());
        let info = ScriptLayerInfo {
            name: second.clone(),
            ..Default::default()
        };
        let source = "
            export function init() {
                thisLayer.text = thisScene.getLayerIndex(thisLayer) + ' '
                    + thisScene.getLayerIndex('Spiral');
            }
            export function update(value) { return value; }";
        engine
            .compile_property(
                "Spiral.visible",
                source,
                None,
                &BTreeMap::new(),
                &ScriptValue::Bool(true),
                &info,
            )
            .expect("script compiles");
        assert_eq!(engine.take_layer_mutations()[&second].text, "2 0");
    }

    #[test]
    fn a_script_changes_its_own_layer_when_another_has_the_same_name() {
        let mut engine = SceneScriptEngine::new((100, 100), &BTreeMap::new()).expect("engine");
        let hidden = ScriptLayerInfo {
            name: "Spiral".to_string(),
            visible: false,
            ..Default::default()
        };
        let shown = ScriptLayerInfo {
            name: format!("Spiral{LAYER_KEY_SEPARATOR}10"),
            ..Default::default()
        };
        engine.register_layer_snapshot(&hidden);
        engine.register_layer_snapshot(&shown);
        let source = "
            export function init() {
                thisLayer.text = thisLayer.name + thisScene.getLayerIndex('Spiral');
            }
            export function update(value) { return value; }";
        engine
            .compile_property(
                "Spiral.angles",
                source,
                None,
                &BTreeMap::new(),
                &ScriptValue::Bool(true),
                &shown,
            )
            .expect("script compiles");
        let changes = engine.take_layer_mutations();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[&shown.name].text, "Spiral0");
        assert!(changes[&shown.name].visible);
    }

    #[test]
    fn interactive_cursor_down_and_cross_layer_mutations_work() {
        let controller_script = r#"
'use strict';
let jumpVelocity = 0.0;
let initialPosition;
let pos;
let walkLayer;
let jumpLayer;
export function init() {
    initialPosition = thisLayer.origin;
    pos = thisLayer.origin;
    walkLayer = thisLayer;
    jumpLayer = thisScene.getLayer('vita_jump');
    localStorage.set('highscore', 7, localStorage.LOCATION_GLOBAL);
}
export function cursorDown(event) {
    if (walkLayer.visible) {
        jumpVelocity = 700;
        walkLayer.visible = false;
        jumpLayer.visible = true;
    }
}
export function update() {
    const dt = engine.frametime;
    if (jumpVelocity > 50.0) {
        pos.y += jumpVelocity * dt;
        jumpVelocity -= jumpVelocity * dt;
    }
    jumpLayer.origin = pos;
    walkLayer.origin = pos;
}
"#;
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((343, 193), &props).expect("engine init");
        let walk_info = ScriptLayerInfo {
            name: "mario_walk_1".into(),
            origin: [107.0, 22.8, 0.0],
            visible: true,
            ..Default::default()
        };
        let jump_info = ScriptLayerInfo {
            name: "vita_jump".into(),
            origin: [68.0, 63.0, 0.0],
            visible: false,
            ..Default::default()
        };
        engine.register_layer_snapshot(&walk_info);
        engine.register_layer_snapshot(&jump_info);

        let (handle, _) = engine
            .compile_property(
                "mario_walk_1.visible",
                controller_script,
                None,
                &props,
                &ScriptValue::Bool(true),
                &walk_info,
            )
            .expect("compile controller");

        // Trigger jump via desktop click.
        engine.dispatch_cursor_down([150.0, 100.0, 0.0], &CursorHits::Unknown);
        let after_click = engine.take_layer_mutations();
        assert!(!after_click["mario_walk_1"].visible);
        assert!(after_click["vita_jump"].visible);

        // Advance one frame and verify jump sprite rises upward.
        engine.begin_frame(
            1.0 / 30.0,
            1.0 / 30.0,
            &AudioSpectrumSnapshot::SILENT,
            [150.0, 100.0, 0.0],
        );
        let _ = engine.update_bool(handle, false);
        let after_tick = engine.take_layer_mutations();
        assert!(
            after_tick["vita_jump"].origin[1] > 40.0,
            "expected jump sprite to rise upward, got {:?}",
            after_tick["vita_jump"].origin
        );
        assert!(engine.has_cursor_handlers());
    }

    /// Two buttons that open a shortcut on click, and `log` with every event of the first.
    fn shortcut_engine() -> SceneScriptEngine {
        let props = BTreeMap::from([
            ("one".to_string(), serde_json::json!({ "isbound": true })),
            ("two".to_string(), serde_json::json!({ "isbound": true })),
            ("free".to_string(), serde_json::json!({ "isbound": false })),
        ]);
        let mut engine = SceneScriptEngine::new((100, 100), &props).expect("engine init");
        for name in ["one", "two"] {
            let info = ScriptLayerInfo {
                name: name.into(),
                ..Default::default()
            };
            let script = format!(
                "export function cursorClick() {{
                    if (engine.openUserShortcut('free')) thisLayer.alpha = 0;
                    engine.openUserShortcut('{name}');
                    engine.openUserShortcut('{name}');
                }}
                export function cursorEnter() {{ thisLayer.text = 'enter'; }}
                export function cursorLeave() {{ thisLayer.text = 'leave'; }}
                export function cursorUp() {{ thisLayer.scale = new Vec3(2, 2, 2); }}
                export function update(v) {{ engine.openUserShortcut('{name}'); return v; }}"
            );
            engine
                .compile_property(name, &script, None, &props, &ScriptValue::Bool(true), &info)
                .expect("compile");
        }
        engine
    }

    fn over(name: &str) -> CursorHits {
        CursorHits::Layers(
            ["one", "two"]
                .into_iter()
                .map(|layer| (layer.to_string(), layer == name))
                .collect(),
        )
    }

    #[test]
    fn a_click_opens_only_the_shortcut_of_the_clicked_layer_once() {
        let mut engine = shortcut_engine();
        engine.dispatch_cursor_down([0.0; 3], &over("two"));
        assert!(engine.take_scene_ops().shortcuts.is_empty());
        engine.dispatch_cursor_up([0.0; 3], &over("two"));
        assert_eq!(engine.take_scene_ops().shortcuts, ["two"]);
        let changed = engine.take_layer_mutations();
        assert!(!changed.contains_key("one"));
        assert!((changed["two"].alpha - 1.0).abs() < 1e-6, "unset shortcut");
    }

    #[test]
    fn a_press_released_elsewhere_is_not_a_click() {
        let mut engine = shortcut_engine();
        for released in [over("two"), CursorHits::Outside] {
            engine.dispatch_cursor_down([0.0; 3], &over("one"));
            engine.dispatch_cursor_up([0.0; 3], &released);
            assert!(engine.take_scene_ops().shortcuts.is_empty());
            // The layer where the press started still hears about the release.
            assert!(engine.take_layer_mutations().contains_key("one"));
        }
        engine.dispatch_cursor_up([0.0; 3], &over("one"));
        assert!(engine.take_scene_ops().shortcuts.is_empty());
    }

    #[test]
    fn a_single_control_is_pressed_from_anywhere_but_opens_no_shortcut() {
        let props = BTreeMap::from([("one".to_string(), serde_json::json!({ "isbound": true }))]);
        let mut engine = SceneScriptEngine::new((100, 100), &props).expect("engine init");
        let info = ScriptLayerInfo {
            name: "one".into(),
            ..Default::default()
        };
        let script = "export function cursorDown() {
                thisLayer.text = 'jump';
                engine.openUserShortcut('one');
            }
            export function cursorClick() { engine.openUserShortcut('one'); }";
        engine
            .compile_property("one", script, None, &props, &ScriptValue::Bool(true), &info)
            .expect("compile");
        engine.dispatch_cursor_down([0.0; 3], &over("two"));
        engine.dispatch_cursor_up([0.0; 3], &over("one"));
        assert_eq!(engine.take_layer_mutations()["one"].text, "jump");
        assert!(engine.take_scene_ops().shortcuts.is_empty());

        engine.dispatch_cursor_down([0.0; 3], &over("one"));
        assert_eq!(engine.take_scene_ops().shortcuts, ["one"]);
    }

    #[test]
    fn shortcuts_cannot_be_opened_without_a_click() {
        let mut engine = shortcut_engine();
        let _ = engine.update_bool(ScriptHandle(0), true);
        assert!(engine.take_scene_ops().shortcuts.is_empty());
    }

    #[test]
    fn hover_follows_the_measured_layers() {
        let mut engine = shortcut_engine();
        engine.dispatch_cursor_move([0.0; 3], &over("one"));
        let entered = engine.take_layer_mutations();
        assert_eq!(entered["one"].text, "enter");
        assert!(!entered.contains_key("two"));
        engine.dispatch_cursor_move([0.0; 3], &CursorHits::Outside);
        assert_eq!(engine.take_layer_mutations()["one"].text, "leave");
    }

    #[test]
    fn scripts_place_the_layers_they_create_next_to_their_own() {
        let mut engine = SceneScriptEngine::new((100, 100), &BTreeMap::new()).expect("engine");
        // Two layers share a name, and one has none.
        engine.set_layer_order(["Spiral", "", "Spiral", "Bars"].into_iter());
        let info = ScriptLayerInfo {
            name: "Bars".to_string(),
            ..Default::default()
        };
        let source = "
            export function init() {
                const bar = thisScene.createLayer('models/bar.json');
                bar.alignment = 'bottom';
                thisScene.sortLayer(bar, thisScene.getLayerIndex(thisLayer));
            }
            export function update(value) { return value; }";
        engine
            .compile_property(
                "Bars.visible",
                source,
                None,
                &BTreeMap::new(),
                &ScriptValue::Bool(true),
                &info,
            )
            .expect("script compiles");
        let ops = engine.take_scene_ops().layer_ops;
        assert!(
            matches!(&ops[..], [ScriptLayerOp::Create { asset, .. }, ScriptLayerOp::Sort { index: 3, .. }] if asset == "models/bar.json"),
            "{ops:?}"
        );
        let changes = engine.take_layer_mutations();
        let bar = changes.values().next().expect("the new layer changed");
        assert_eq!(bar.alignment.as_deref(), Some("bottom"));
    }

    #[test]
    fn texture_animation_set_frame_reports_tex_frame_mutation() {
        let script = r#"
'use strict';
export function update(value) {
    thisLayer.getTextureAnimation().setFrame(1);
    return value;
}
"#;
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine init");
        let info = ScriptLayerInfo {
            name: "number.am.pm".into(),
            visible: true,
            ..Default::default()
        };
        engine.register_layer_snapshot(&info);
        let (handle, _) = engine
            .compile_property(
                "number.am.pm.visible",
                script,
                None,
                &props,
                &ScriptValue::Bool(true),
                &info,
            )
            .expect("compile setFrame script");
        assert!(!engine.has_cursor_handlers());
        let _ = engine.update_bool(handle, true);
        let muts = engine.take_layer_mutations();
        assert_eq!(muts["number.am.pm"].tex_frame, Some(1));
    }

    #[test]
    fn extended_we_scenescript_apis_work_without_throwing() {
        let script = r#"
'use strict';
import * as WEMath from 'WEMath';
import * as WEVector from 'WEVector';
export function init(value) {
    shared.greeting = 'ok';
    const tod = engine.timeOfDay;
    const fx = thisLayer.getEffect('blur');
    const anim = thisLayer.getAnimationLayer(0);
    const initLayer = thisScene.getInitialLayer('BG');
    const angle = WEVector.angleVector3(new Vec3(0, 90, 0));
    if (shared.greeting === 'ok'
        && tod >= 0.0 && tod < 1.0
        && fx && fx.visible === true
        && anim && anim.isPlaying()
        && initLayer && initLayer.name === 'BG'
        && engine.isDesktopDevice()
        && engine.isLandscape()
        && WEMath.fract(1.75) > 0.7
        && angle.z > 0.9) {
        return 42.0;
    }
    return -1.0;
}
"#;
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine init");
        let bg = ScriptLayerInfo {
            name: "BG".into(),
            ..Default::default()
        };
        engine.register_layer_snapshot(&bg);
        let (_h, init_val) = engine
            .compile_property(
                "BG.alpha",
                script,
                None,
                &props,
                &ScriptValue::Float(1.0),
                &bg,
            )
            .expect("compile extended API script");
        assert_eq!(init_val, ScriptValue::Float(42.0));
    }

    #[test]
    fn texture_animation_stop_and_play_control_spritesheet_frames() {
        let script = r#"
'use strict';
let started = false;
export function update(value) {
    const ani = thisLayer.getTextureAnimation();
    if (!started) {
        started = true;
        ani.stop();
        if (ani.frameCount !== 10 || Math.abs(ani.duration - 2.0) > 0.01) return false;
        engine.setTimeout(() => { ani.play(); }, 500);
    }
    return value;
}
"#;
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine init");
        let info = ScriptLayerInfo {
            name: "firework".into(),
            ..Default::default()
        };
        engine.register_layer_snapshot(&info);
        engine.set_layer_texture_animation("firework", 10, 2.0);
        let (handle, _) = engine
            .compile_property(
                "firework.visible",
                script,
                None,
                &props,
                &ScriptValue::Bool(true),
                &info,
            )
            .expect("compile firework script");

        let audio = AudioSpectrumSnapshot::default();
        engine.begin_frame(0.1, 0.1, &audio, [0.0; 3]);
        assert!(engine.update_bool(handle, true));
        // Stopped on frame 0 while waiting for 500ms timeout.
        let muts = engine.take_layer_mutations();
        assert_eq!(muts["firework"].tex_frame, Some(0));

        // Still stopped at t = 0.3s.
        engine.begin_frame(0.2, 0.3, &audio, [0.0; 3]);
        assert!(engine.update_bool(handle, true));
        assert!(engine.take_layer_mutations().is_empty());

        // Timer fires at t = 0.6s -> plays; advancing by 0.6s reaches frame 3 (0.6/2.0 * 10 = 3).
        engine.begin_frame(0.3, 0.6, &audio, [0.0; 3]);
        let _ = engine.update_bool(handle, true);
        let _ = engine.take_layer_mutations();
        engine.begin_frame(0.6, 1.2, &audio, [0.0; 3]);
        let muts2 = engine.take_layer_mutations();
        assert_eq!(muts2["firework"].tex_frame, Some(3));
    }

    #[test]
    fn locale_date_time_formatting_and_intl_datetimeformat_work_in_scenescript() {
        let props = BTreeMap::new();
        let mut engine = SceneScriptEngine::new((1920, 1080), &props).expect("engine");
        let script = r#"
export function update() {
    const d = new Date(2026, 11, 22, 14, 5, 9);
    const enDate = d.toLocaleDateString('en-US', { weekday: 'long', month: 'long', day: 'numeric', year: 'numeric' });
    const zhDate = d.toLocaleDateString('zh-CN', { year: 'numeric', month: 'long', day: 'numeric', weekday: 'long' });
    const time24 = d.toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit', hour12: false });
    const time12 = d.toLocaleTimeString('en-US', { hour: 'numeric', minute: '2-digit', hour12: true });
    const intlJa = new Intl.DateTimeFormat('ja-JP', { year: 'numeric', month: '2-digit', day: '2-digit', weekday: 'short' }).format(d);
    return [enDate, zhDate, time24, time12, intlJa].join(' | ');
}
"#;
        let info = ScriptLayerInfo::default();
        let (handle, _) = engine
            .compile_property(
                "DateClock.text",
                script,
                None,
                &props,
                &ScriptValue::String(String::new()),
                &info,
            )
            .expect("compile locale date script");
        let out = engine.update_string(handle, "");
        assert_eq!(
            out,
            "Tuesday, December 22, 2026 | 2026年十二月22日 星期二 | 14:05 | 2:05 PM | 2026/12/22 火"
        );
    }
}
