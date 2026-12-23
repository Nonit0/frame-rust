//! Clean-room `serde` data model for Wallpaper Engine `scene.json` with explicit
//! tracking of every unmodeled/unknown field (never silently dropped).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Parses a space-separated Wallpaper Engine vector string (e.g. `"960 540 0"` -> `[960.0, 540.0, 0.0]`).
#[must_use]
pub fn parse_vec3_str(s: &str) -> Option<[f32; 3]> {
    let mut parts = s.split_whitespace();
    let x = parts.next()?.parse::<f32>().ok()?;
    let y = parts.next()?.parse::<f32>().ok()?;
    let z = parts.next()?.parse::<f32>().ok()?;
    Some([x, y, z])
}

/// Parses a space-separated 2D vector string (e.g. `"1920 1080"` -> `[1920.0, 1080.0]`).
#[must_use]
pub fn parse_vec2_str(s: &str) -> Option<[f32; 2]> {
    let mut parts = s.split_whitespace();
    let x = parts.next()?.parse::<f32>().ok()?;
    let y = parts.next()?.parse::<f32>().ok()?;
    Some([x, y])
}

/// User property reference inside a [`BoundPropertyValue`]:
/// either a plain property name (`"rain"`) or a conditional binding
/// (`{ "name": "background", "condition": "2" }`).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum UserPropertyBinding {
    /// Direct binding to a user property by key.
    Name(String),
    /// Conditional binding that evaluates to `true` when `user_props[name] == condition`.
    Conditional {
        /// Property key in `project.json`.
        name: String,
        /// Expected property value for this condition to be active.
        #[serde(default)]
        condition: Option<Value>,
    },
}

impl UserPropertyBinding {
    /// Returns the referenced user property key.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Name(n) | Self::Conditional { name: n, .. } => n.as_str(),
        }
    }
}

/// A scene property value that may appear as either a literal JSON value (`1.0`, `true`, `"0 0 0"`)
/// or a structured binding object (`{ "value": ..., "user": "...", "script": "...", "animation": ... }`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum DynamicValue {
    /// Bound property object with optional user property, SceneScript, or timeline animation.
    Bound(Box<BoundPropertyValue>),
    /// Plain literal JSON value (number, bool, string, array, null).
    Literal(Value),
}

impl DynamicValue {
    /// Returns the underlying base value (ignoring user property overrides).
    #[must_use]
    pub fn base_value(&self) -> Option<&Value> {
        match self {
            Self::Bound(b) => b.value.as_ref(),
            Self::Literal(v) => Some(v),
        }
    }

    /// Resolves this dynamic property against `user_props` (from `project.json` defaults or user overrides).
    #[must_use]
    pub fn resolve_value(&self, user_props: &BTreeMap<String, Value>) -> Option<Value> {
        match self {
            Self::Literal(v) => Some(v.clone()),
            Self::Bound(b) => {
                if let Some(binding) = &b.user {
                    match binding {
                        UserPropertyBinding::Name(key) => {
                            if let Some(v) = user_props.get(key) {
                                return Some(v.clone());
                            }
                        }
                        UserPropertyBinding::Conditional { name, condition } => {
                            if let Some(prop_val) = user_props.get(name) {
                                if let Some(cond) = condition {
                                    return Some(Value::Bool(json_values_match(prop_val, cond)));
                                }
                                return Some(prop_val.clone());
                            }
                        }
                    }
                }
                b.value.clone()
            }
        }
    }

    /// Returns `true` if this property carries a SceneScript expression.
    #[must_use]
    pub fn has_script(&self) -> bool {
        matches!(self, Self::Bound(b) if b.script.is_some())
    }

    /// Returns `true` if this property carries a keyframe timeline animation block.
    #[must_use]
    pub fn has_animation(&self) -> bool {
        matches!(self, Self::Bound(b) if b.animation.is_some())
    }

    /// Returns the raw keyframe timeline `"animation"` JSON object, if present.
    #[must_use]
    pub fn animation_json(&self) -> Option<&Value> {
        match self {
            Self::Bound(b) => b.animation.as_ref(),
            Self::Literal(_) => None,
        }
    }

    /// Returns the inline SceneScript source and optional `scriptproperties` overrides, if present.
    #[must_use]
    pub fn script_binding(&self) -> Option<(&str, Option<&Value>)> {
        match self {
            Self::Bound(b) => b
                .script
                .as_deref()
                .map(|src| (src, b.scriptproperties.as_ref())),
            Self::Literal(_) => None,
        }
    }

    /// Returns the bound user property name if present.
    #[must_use]
    pub fn user_binding(&self) -> Option<&str> {
        match self {
            Self::Bound(b) => b.user.as_ref().map(UserPropertyBinding::name),
            Self::Literal(_) => None,
        }
    }

    /// Collects any unknown keys inside a `Bound` object.
    pub fn collect_unknown_fields(&self, prefix: &str, out: &mut Vec<String>) {
        if let Self::Bound(b) = self {
            for key in b.unknown_fields.keys() {
                out.push(format!("{prefix}.{key}"));
            }
        }
    }
}

/// Compares a `project.json` property value with a `scene.json` `condition` value
/// (handling string/number/bool equivalence such as `"1"` vs `1`).
fn json_values_match(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let sa = value_to_comparable_string(a);
    let sb = value_to_comparable_string(b);
    sa.eq_ignore_ascii_case(&sb)
}

fn value_to_comparable_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Object form of a [`DynamicValue`] binding in `scene.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct BoundPropertyValue {
    /// Base/fallback value.
    #[serde(default)]
    pub value: Option<Value>,
    /// User property binding (`"prop_key"` or `{"name": "prop_key", "condition": "..."}`).
    #[serde(default)]
    pub user: Option<UserPropertyBinding>,
    /// Inline SceneScript JavaScript source.
    #[serde(default)]
    pub script: Option<String>,
    /// Script properties object (`scriptproperties`).
    #[serde(default)]
    pub scriptproperties: Option<Value>,
    /// Keyframe timeline animation payload.
    #[serde(default)]
    pub animation: Option<Value>,
    /// Any unmodeled binding metadata keys.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

/// Root `scene.json` document.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SceneDocument {
    /// Camera eye/center/up definition.
    #[serde(default)]
    pub camera: SceneCamera,
    /// Global scene rendering, projection, parallax, and bloom settings.
    #[serde(default)]
    pub general: SceneGeneral,
    /// Ordered scene object nodes (layers, particles, lights, text, sound).
    /// Deserialized element-by-element so a single malformed or future-schema node
    /// is skipped rather than failing the entire scene.
    #[serde(default, deserialize_with = "crate::flex::vec_lenient")]
    pub objects: Vec<SceneObject>,
    /// Optional scene format version integer.
    #[serde(default, deserialize_with = "crate::flex::opt_u32")]
    pub version: Option<u32>,
    /// Any unmodeled top-level fields in `scene.json`.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

impl SceneDocument {
    /// Parses a `scene.json` string (tolerating UTF-8 BOM, JSONC comments, and trailing commas).
    pub fn parse_str(json: &str) -> std::result::Result<Self, serde_json::Error> {
        let clean = crate::jsonc::sanitize_jsonc(json);
        serde_json::from_str(&clean)
    }

    /// Traverses the entire parsed scene and returns every unrecognized JSON field path.
    #[must_use]
    pub fn collect_all_unknown_fields(&self) -> Vec<String> {
        let mut out = Vec::new();
        for key in self.unknown_fields.keys() {
            out.push(key.clone());
        }
        self.camera.collect_unknown_fields("camera", &mut out);
        self.general.collect_unknown_fields("general", &mut out);
        for (idx, obj) in self.objects.iter().enumerate() {
            obj.collect_unknown_fields(&format!("objects[{idx}]"), &mut out);
        }
        out
    }
}

/// `camera` block in `scene.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SceneCamera {
    /// Look-at target `"x y z"`.
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub center: Option<String>,
    /// Camera eye position `"x y z"`.
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub eye: Option<String>,
    /// Up vector `"x y z"`.
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub up: Option<String>,
    /// Optional list of animated 3D camera path JSON files (e.g. `["scripts/camera_00.json"]`).
    #[serde(default, deserialize_with = "crate::flex::vec_string_or_single")]
    pub paths: Vec<String>,
    /// Any unmodeled camera fields.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

/// Animated 3D camera path file (`scripts/camera_00.json` / `scripts/camera_paths_*.json`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CameraPathsFile {
    /// Ordered camera animation segments.
    #[serde(default)]
    pub paths: Vec<CameraPathTrack>,
}

/// Single animated camera path segment inside [`CameraPathsFile`].
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CameraPathTrack {
    /// Segment duration in seconds.
    #[serde(default)]
    pub duration: f32,
    /// Optional segment name.
    #[serde(default)]
    pub name: String,
    /// Ordered camera transform keyframes (`eye`, `center`, `up`, `timestamp`).
    #[serde(default)]
    pub transforms: Vec<CameraPathKeyframe>,
}

/// Single keyframe inside [`CameraPathTrack::transforms`].
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CameraPathKeyframe {
    /// Camera eye position `"x y z"`.
    #[serde(default)]
    pub eye: String,
    /// Camera look-at target `"x y z"`.
    #[serde(default)]
    pub center: String,
    /// Camera up vector `"x y z"`.
    #[serde(default)]
    pub up: String,
    /// Keyframe timestamp in seconds.
    #[serde(default)]
    pub timestamp: f32,
}

impl SceneCamera {
    fn collect_unknown_fields(&self, prefix: &str, out: &mut Vec<String>) {
        for key in self.unknown_fields.keys() {
            out.push(format!("{prefix}.{key}"));
        }
    }
}

/// `general.orthogonalprojection` dimensions.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OrthogonalProjection {
    /// Logical scene canvas width.
    #[serde(default, deserialize_with = "crate::flex::u32_or_default")]
    pub width: u32,
    /// Logical scene canvas height.
    #[serde(default, deserialize_with = "crate::flex::u32_or_default")]
    pub height: u32,
    /// Any unmodeled projection fields.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

/// `general` block in `scene.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SceneGeneral {
    /// Ambient light RGB string.
    #[serde(default)]
    pub ambientcolor: Option<DynamicValue>,
    /// Skylight RGB string.
    #[serde(default)]
    pub skylightcolor: Option<DynamicValue>,
    /// Background clear color RGB string.
    #[serde(default)]
    pub clearcolor: Option<DynamicValue>,
    /// Whether to clear the backbuffer before drawing.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub clearenabled: Option<bool>,
    /// Enable bloom post-processing.
    #[serde(default)]
    pub bloom: Option<DynamicValue>,
    /// Bloom strength.
    #[serde(default)]
    pub bloomstrength: Option<DynamicValue>,
    /// Bloom luminance threshold.
    #[serde(default)]
    pub bloomthreshold: Option<DynamicValue>,
    /// Bloom tint RGB.
    #[serde(default)]
    pub bloomtint: Option<DynamicValue>,
    /// HDR bloom feather.
    #[serde(default)]
    pub bloomhdrfeather: Option<DynamicValue>,
    /// HDR bloom iterations.
    #[serde(default)]
    pub bloomhdriterations: Option<DynamicValue>,
    /// HDR bloom scatter.
    #[serde(default)]
    pub bloomhdrscatter: Option<DynamicValue>,
    /// HDR bloom strength.
    #[serde(default)]
    pub bloomhdrstrength: Option<DynamicValue>,
    /// HDR bloom threshold.
    #[serde(default)]
    pub bloomhdrthreshold: Option<DynamicValue>,
    /// Enable camera fade-in.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub camerafade: Option<bool>,
    /// Enable mouse parallax.
    #[serde(default)]
    pub cameraparallax: Option<DynamicValue>,
    /// Parallax amount.
    #[serde(default)]
    pub cameraparallaxamount: Option<DynamicValue>,
    /// Parallax delay.
    #[serde(default)]
    pub cameraparallaxdelay: Option<DynamicValue>,
    /// Parallax mouse influence.
    #[serde(default)]
    pub cameraparallaxmouseinfluence: Option<DynamicValue>,
    /// Editor camera preview flag.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub camerapreview: Option<bool>,
    /// Camera shake enabled.
    #[serde(default)]
    pub camerashake: Option<DynamicValue>,
    /// Camera shake amplitude.
    #[serde(default)]
    pub camerashakeamplitude: Option<DynamicValue>,
    /// Camera shake roughness.
    #[serde(default)]
    pub camerashakeroughness: Option<DynamicValue>,
    /// Camera shake speed.
    #[serde(default)]
    pub camerashakespeed: Option<DynamicValue>,
    /// Perspective field of view.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub fov: Option<f32>,
    /// Perspective field of view override for perspective layers/particles in orthogonal scenes.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub perspectiveoverridefov: Option<f32>,
    /// Near clip plane.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub nearz: Option<f32>,
    /// Far clip plane.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub farz: Option<f32>,
    /// Orthographic canvas dimensions.
    #[serde(default)]
    pub orthogonalprojection: Option<OrthogonalProjection>,
    /// Global scene zoom factor.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub zoom: Option<f32>,
    /// HDR rendering toggle.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub hdr: Option<bool>,
    /// Enable distance fog in 3D scenes.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub fogdistance: Option<bool>,
    /// Distance fog RGB color string.
    #[serde(default)]
    pub fogdistancecolor: Option<DynamicValue>,
    /// Distance fog start distance from camera.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub fogdistancestart: Option<f32>,
    /// Distance fog end distance from camera.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub fogdistanceend: Option<f32>,
    /// Distance fog density at start distance (`0.0..1.0`).
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub fogdistancestartdensity: Option<f32>,
    /// Distance fog density at end distance (`0.0..1.0`).
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub fogdistanceenddensity: Option<f32>,
    /// Enable screen-space ambient occlusion (`SCENESSAO`).
    #[serde(default)]
    pub ssao: Option<DynamicValue>,
    /// SSAO occlusion strength (`default: 1.0`).
    #[serde(default)]
    pub ssaostrength: Option<DynamicValue>,
    /// SSAO sampling radius in view/world units.
    #[serde(default)]
    pub ssaoradius: Option<DynamicValue>,
    /// SSAO depth bias preventing self-occlusion.
    #[serde(default)]
    pub ssaobias: Option<DynamicValue>,
    /// Any unmodeled `general` fields.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

impl SceneGeneral {
    fn collect_unknown_fields(&self, prefix: &str, out: &mut Vec<String>) {
        for key in self.unknown_fields.keys() {
            out.push(format!("{prefix}.{key}"));
        }
        if let Some(proj) = &self.orthogonalprojection {
            for key in proj.unknown_fields.keys() {
                out.push(format!("{prefix}.orthogonalprojection.{key}"));
            }
        }
    }
}

/// High-level classification of a [`SceneObject`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SceneObjectKind {
    /// Image / model / solid / compose layer.
    ImageOrModel,
    /// Direct 3D `.mdl` mesh object (`objects[].model`).
    Model3D,
    /// Particle emitter layer.
    Particle,
    /// Sound layer.
    Sound,
    /// Text layer.
    Text,
    /// Dynamic light layer.
    Light,
    /// Active 3D camera node (`objects[].camera`).
    Camera,
    /// Empty / group / unrecognized node.
    Other,
}

/// Single node inside `scene.json` `objects[]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SceneObject {
    /// Unique numeric object ID.
    #[serde(default)]
    pub id: Option<u64>,
    /// Human-readable layer name.
    #[serde(default)]
    pub name: String,
    /// Optional parent object ID.
    #[serde(default)]
    pub parent: Option<u64>,
    /// Optional named bone attachment point on the parent puppet (`.mdl` `MDAT` section).
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub attachment: Option<String>,
    /// Model JSON path (`models/*.json`) for image/puppet layers.
    #[serde(default)]
    pub image: Option<String>,
    /// Direct 3D `.mdl` mesh path (`models/.../*.mdl`) for 3D scene objects.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional camera object tag (e.g. `"default"` for camera path controllers).
    #[serde(default)]
    pub camera: Option<String>,
    /// Camera vertical field-of-view in degrees (on `Camera` objects).
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub fov: Option<f32>,
    /// Camera zoom factor (on `Camera` objects).
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub zoom: Option<f32>,
    /// Optional camera path JSON file path (on `Camera` objects, e.g. `"scripts/camera_paths_34.json"`).
    #[serde(default)]
    pub path: Option<String>,
    /// Camera path queue playback mode (`"random"`, `"sequential"`, ...).
    #[serde(default)]
    pub queuemode: Option<String>,
    /// Whether this 3D mesh renders into planar floor reflections (`_rt_Reflection`).
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub reflected: Option<bool>,
    /// Particle JSON path (`particles/*.json`).
    #[serde(default)]
    pub particle: Option<String>,
    /// Sound asset paths.
    #[serde(default, deserialize_with = "crate::flex::vec_string_or_single")]
    pub sound: Vec<String>,
    /// Text payload for text layers.
    #[serde(default)]
    pub text: Option<DynamicValue>,
    /// Light type (`point`, `spot`, `directional`, ...).
    #[serde(default)]
    pub light: Option<String>,
    /// Position `"x y z"` (or bound property/script).
    #[serde(default)]
    pub origin: Option<DynamicValue>,
    /// Scale `"x y z"`.
    #[serde(default)]
    pub scale: Option<DynamicValue>,
    /// Euler angles `"x y z"`.
    #[serde(default)]
    pub angles: Option<DynamicValue>,
    /// Explicit size `"w h"`.
    #[serde(default)]
    pub size: Option<String>,
    /// Parallax depth `"x y"`.
    #[serde(default)]
    pub parallax_depth: Option<String>,
    /// Alternate camelCase key (`parallaxDepth`) used in `scene.json`.
    #[serde(rename = "parallaxDepth", default)]
    pub parallax_depth_camel: Option<String>,
    /// Layer alignment (`center`, `left`, `right`, ...).
    #[serde(default)]
    pub alignment: Option<String>,
    /// Layer visibility.
    #[serde(default)]
    pub visible: Option<DynamicValue>,
    /// Layer opacity (`0.0..1.0`).
    #[serde(default)]
    pub alpha: Option<DynamicValue>,
    /// Tint color `"r g b"`.
    #[serde(default)]
    pub color: Option<DynamicValue>,
    /// Brightness multiplier.
    #[serde(default)]
    pub brightness: Option<DynamicValue>,
    /// Color blend mode index.
    #[serde(
        rename = "colorBlendMode",
        default,
        deserialize_with = "crate::flex::opt_i32"
    )]
    pub color_blend_mode: Option<i32>,
    /// Solid color layer flag.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub solid: Option<bool>,
    /// Stops cursor events from reaching the layers below this one.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub disablepropagation: Option<bool>,
    /// Procedural shape layer kind (e.g. `"quad"` for standalone lightshaft/effect layers).
    #[serde(default, deserialize_with = "crate::flex::opt_string")]
    pub shape: Option<String>,
    /// Optional layer config block (e.g. `{"passthrough": true}` on composition layers).
    #[serde(default)]
    pub config: Option<Value>,
    /// Copy framebuffer background before effects.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub copybackground: Option<bool>,
    /// Fullscreen layer flag.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub fullscreen: Option<bool>,
    /// Perspective projection flag.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub perspective: Option<bool>,
    /// Depth/locking flags from editor.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub locktransforms: Option<bool>,
    /// Attached multi-pass shader effects.
    #[serde(default, deserialize_with = "crate::flex::vec_or_null")]
    pub effects: Vec<SceneEffect>,
    /// Optional particle instance overrides.
    #[serde(default)]
    pub instanceoverride: Option<Value>,
    /// Optional per-object material instance overrides (`textures`, `combos`, `constantshadervalues`, `usertextures`).
    #[serde(default)]
    pub instance: Option<Value>,
    /// Optional animation layers (puppet rigs).
    #[serde(default, deserialize_with = "crate::flex::vec_or_null")]
    pub animationlayers: Vec<Value>,
    /// Sound playback mode (`loop`, `random`, `single`, ...).
    #[serde(default)]
    pub playbackmode: Option<String>,
    /// Shortest pause in seconds between plays of a `random` sound layer.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub mintime: Option<f32>,
    /// Longest pause in seconds between plays of a `random` sound layer.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub maxtime: Option<f32>,
    /// Whether this sound layer stays silent at load until triggered via `layer.play()`.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub startsilent: Option<bool>,
    /// Sound volume.
    #[serde(default)]
    pub volume: Option<DynamicValue>,
    /// Light radius / intensity.
    #[serde(default)]
    pub radius: Option<DynamicValue>,
    /// Light intensity.
    #[serde(default)]
    pub intensity: Option<DynamicValue>,
    /// Whether this light or 3D model casts real-time shadows.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub castshadow: Option<bool>,
    /// Direct material JSON path for a billboard sprite object (e.g. `"materials/sprites/sunsprite.json"`).
    #[serde(default)]
    pub sprite: Option<String>,
    /// Whether this sprite/object's `origin` is offset relative to the active camera eye position.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub camerarelative: Option<bool>,
    /// Text font path (e.g. `"fonts/8bitOperatorPlus8-Regular.ttf"`).
    #[serde(default)]
    pub font: Option<String>,
    /// Text point size.
    #[serde(default)]
    pub pointsize: Option<DynamicValue>,
    /// Horizontal text alignment (`"left"`, `"center"`, `"right"`).
    #[serde(default)]
    pub horizontalalign: Option<String>,
    /// Vertical text alignment (`"top"`, `"center"`, `"bottom"`).
    #[serde(default)]
    pub verticalalign: Option<String>,
    /// Text canvas padding in pixels (may be a scalar `f32` or a 2-component `"x y"` string).
    #[serde(default)]
    pub padding: Option<Value>,
    /// Whether the text layer fills an opaque background rectangle.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub opaquebackground: Option<bool>,
    /// Text background RGB color.
    #[serde(default)]
    pub backgroundcolor: Option<DynamicValue>,
    /// Text background brightness multiplier.
    #[serde(default)]
    pub backgroundbrightness: Option<DynamicValue>,
    /// Text/layer anchor mode.
    #[serde(default)]
    pub anchor: Option<String>,
    /// Text word-wrap width limit toggle.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub limitwidth: Option<bool>,
    /// Text maximum width in pixels when `limitwidth` is enabled.
    #[serde(default, deserialize_with = "crate::flex::opt_f32")]
    pub maxwidth: Option<f32>,
    /// Text row count limit toggle.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub limitrows: Option<bool>,
    /// Maximum rendered rows when `limitrows` is enabled.
    #[serde(default, deserialize_with = "crate::flex::opt_u32")]
    pub maxrows: Option<u32>,
    /// Whether truncated rows append an ellipsis.
    #[serde(default, deserialize_with = "crate::flex::opt_bool")]
    pub limituseellipsis: Option<bool>,
    /// Any unmodeled object fields (never silently discarded!).
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

impl SceneObject {
    /// Classifies this scene object by its primary payload field.
    #[must_use]
    pub fn kind(&self) -> SceneObjectKind {
        if self.particle.is_some() {
            SceneObjectKind::Particle
        } else if !self.sound.is_empty() {
            SceneObjectKind::Sound
        } else if self.text.is_some() {
            SceneObjectKind::Text
        } else if self.light.is_some() {
            SceneObjectKind::Light
        } else if self.camera.is_some() {
            SceneObjectKind::Camera
        } else if self.model.is_some() {
            SceneObjectKind::Model3D
        } else if self.image.is_some()
            || self.sprite.is_some()
            || self.solid == Some(true)
            || self
                .shape
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("quad"))
        {
            SceneObjectKind::ImageOrModel
        } else {
            SceneObjectKind::Other
        }
    }

    /// Resolves scalar or `"x y"` `padding` into a single pixel padding value (`max(x, y)`).
    #[must_use]
    pub fn padding_px(&self) -> f32 {
        match self.padding.as_ref() {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) as f32,
            Some(Value::String(s)) => {
                if let Some(v) = parse_vec2_str(s) {
                    v[0].max(v[1])
                } else {
                    s.trim().parse::<f32>().unwrap_or(0.0)
                }
            }
            _ => 0.0,
        }
    }

    /// Counts how many properties on this object carry SceneScript snippets.
    #[must_use]
    pub fn script_binding_count(&self) -> usize {
        let props = [
            &self.origin,
            &self.scale,
            &self.angles,
            &self.visible,
            &self.alpha,
            &self.color,
            &self.brightness,
            &self.text,
            &self.volume,
            &self.radius,
            &self.intensity,
            &self.pointsize,
        ];
        let mut count = props
            .iter()
            .filter(|p| p.as_ref().is_some_and(DynamicValue::has_script))
            .count();
        for eff in &self.effects {
            if eff.visible.as_ref().is_some_and(DynamicValue::has_script) {
                count += 1;
            }
        }
        count
    }

    fn collect_unknown_fields(&self, prefix: &str, out: &mut Vec<String>) {
        for key in self.unknown_fields.keys() {
            out.push(format!("{prefix}.{key}"));
        }
        for (name, field) in [
            ("origin", &self.origin),
            ("scale", &self.scale),
            ("angles", &self.angles),
            ("visible", &self.visible),
            ("alpha", &self.alpha),
            ("color", &self.color),
        ] {
            if let Some(dv) = field {
                dv.collect_unknown_fields(&format!("{prefix}.{name}"), out);
            }
        }
        for (idx, eff) in self.effects.iter().enumerate() {
            eff.collect_unknown_fields(&format!("{prefix}.effects[{idx}]"), out);
        }
    }
}

/// Effect attached to a [`SceneObject`].
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SceneEffect {
    /// Relative path to effect definition JSON (e.g. `"effects/waterwaves/effect.json"`).
    #[serde(default)]
    pub file: String,
    /// Optional effect ID.
    #[serde(default)]
    pub id: Option<u64>,
    /// Display name.
    #[serde(default)]
    pub name: Option<String>,
    /// Effect visibility (literal bool or bound property/script).
    #[serde(default)]
    pub visible: Option<DynamicValue>,
    /// Per-pass uniform, combo, and texture overrides.
    #[serde(default)]
    pub passes: Vec<EffectPassOverride>,
    /// Any unmodeled effect fields.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

impl SceneEffect {
    fn collect_unknown_fields(&self, prefix: &str, out: &mut Vec<String>) {
        for key in self.unknown_fields.keys() {
            out.push(format!("{prefix}.{key}"));
        }
        for (idx, p) in self.passes.iter().enumerate() {
            p.collect_unknown_fields(&format!("{prefix}.passes[{idx}]"), out);
        }
    }
}

/// Per-pass override block inside `objects[i].effects[j].passes[k]`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct EffectPassOverride {
    /// Pass ID.
    #[serde(default)]
    pub id: Option<u64>,
    /// Shader combo overrides.
    #[serde(default)]
    pub combos: BTreeMap<String, Value>,
    /// Constant shader uniform overrides.
    #[serde(default)]
    pub constantshadervalues: BTreeMap<String, Value>,
    /// Texture slot overrides (`.tex` paths or `null` for pass-through).
    #[serde(default)]
    pub textures: Vec<Option<String>>,
    /// Any unmodeled pass override fields.
    #[serde(flatten)]
    pub unknown_fields: BTreeMap<String, Value>,
}

impl EffectPassOverride {
    fn collect_unknown_fields(&self, prefix: &str, out: &mut Vec<String>) {
        for key in self.unknown_fields.keys() {
            out.push(format!("{prefix}.{key}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scene_json_with_dynamic_bindings_and_surfaces_unknown_fields() {
        let json = r#"{
            "camera": { "center": "960 540 0", "eye": "960 540 100", "up": "0 1 0" },
            "general": {
                "clearcolor": "0 0 0",
                "bloom": true,
                "orthogonalprojection": { "width": 1920, "height": 1080 },
                "future_experimental_flag": 42
            },
            "objects": [
                {
                    "id": 1,
                    "name": "Background",
                    "image": "models/bg.json",
                    "origin": "960 540 0",
                    "alpha": { "user": "bg_opacity", "value": 0.9 },
                    "visible": { "script": "export function update(v) { return v; }", "value": true },
                    "effects": [
                        {
                            "file": "effects/waterwaves/effect.json",
                            "name": "Water Waves",
                            "visible": true,
                            "passes": [
                                {
                                    "combos": { "MASK": 1 },
                                    "constantshadervalues": { "speed": 2.5 },
                                    "textures": [null, "masks/water_mask.tex"]
                                }
                            ]
                        }
                    ],
                    "unmodeled_layer_key": "hello"
                }
            ]
        }"#;

        let doc = SceneDocument::parse_str(json).expect("valid scene.json");
        assert_eq!(doc.objects.len(), 1);
        assert_eq!(doc.objects[0].kind(), SceneObjectKind::ImageOrModel);
        assert_eq!(
            doc.objects[0].alpha.as_ref().unwrap().user_binding(),
            Some("bg_opacity")
        );
        assert_eq!(doc.objects[0].script_binding_count(), 1);
        assert_eq!(
            parse_vec3_str(doc.camera.center.as_deref().unwrap()),
            Some([960.0, 540.0, 0.0])
        );

        let unknowns = doc.collect_all_unknown_fields();
        assert!(unknowns.contains(&"general.future_experimental_flag".to_string()));
        assert!(unknowns.contains(&"objects[0].unmodeled_layer_key".to_string()));
    }

    #[test]
    fn resolves_conditional_user_property_bindings_accurately() {
        let json = r#"{
            "objects": [
                {
                    "id": 1,
                    "name": "Original",
                    "image": "models/orig.json",
                    "visible": { "user": { "name": "background", "condition": "1" }, "value": true }
                },
                {
                    "id": 2,
                    "name": "Improved",
                    "image": "models/imp.json",
                    "visible": { "user": { "name": "background", "condition": "2" }, "value": false }
                }
            ]
        }"#;
        let doc = SceneDocument::parse_str(json).expect("parse conditional bindings");
        let mut props = BTreeMap::new();
        props.insert("background".to_string(), Value::String("1".to_string()));

        assert_eq!(
            doc.objects[0]
                .visible
                .as_ref()
                .unwrap()
                .resolve_value(&props),
            Some(Value::Bool(true))
        );
        assert_eq!(
            doc.objects[1]
                .visible
                .as_ref()
                .unwrap()
                .resolve_value(&props),
            Some(Value::Bool(false))
        );
        // Switching user property to "2" flips visibility cleanly.
        props.insert("background".to_string(), Value::String("2".to_string()));
        assert_eq!(
            doc.objects[0]
                .visible
                .as_ref()
                .unwrap()
                .resolve_value(&props),
            Some(Value::Bool(false))
        );
        assert_eq!(
            doc.objects[1]
                .visible
                .as_ref()
                .unwrap()
                .resolve_value(&props),
            Some(Value::Bool(true))
        );
    }

    #[test]
    fn classifies_camera_relative_sprite_object() {
        let json = r#"{
            "objects": [
                {
                    "id": 9,
                    "name": "sun",
                    "camerarelative": true,
                    "origin": "-1 0 1",
                    "scale": "1 1 1",
                    "sprite": "materials/sprites/sunsprite.json"
                }
            ]
        }"#;
        let doc = SceneDocument::parse_str(json).expect("parse sprite object");
        assert_eq!(doc.objects[0].kind(), SceneObjectKind::ImageOrModel);
        assert_eq!(
            doc.objects[0].sprite.as_deref(),
            Some("materials/sprites/sunsprite.json")
        );
        assert_eq!(doc.objects[0].camerarelative, Some(true));
    }

    #[test]
    fn parses_text_padding_as_scalar_or_vec2_string() {
        let json = r#"{
            "objects": [
                {
                    "id": 1,
                    "name": "clock_vec2_padding",
                    "text": "12:00",
                    "padding": "32.00000 16.00000"
                },
                {
                    "id": 2,
                    "name": "clock_num_padding",
                    "text": "12:00",
                    "padding": 24
                }
            ]
        }"#;
        let doc = SceneDocument::parse_str(json).expect("parse vec2 and numeric padding");
        assert_eq!(doc.objects[0].padding_px(), 32.0);
        assert_eq!(doc.objects[1].padding_px(), 24.0);
    }

    #[test]
    fn parses_parent_and_puppet_attachment_fields() {
        let json = r#"{
            "objects": [
                {
                    "id": 22,
                    "name": "body",
                    "image": "models/body.json"
                },
                {
                    "id": 114,
                    "parent": 22,
                    "attachment": "head",
                    "name": "hair",
                    "image": "models/hair.json"
                }
            ]
        }"#;
        let doc = SceneDocument::parse_str(json).expect("parse attachment object");
        assert_eq!(doc.objects[0].parent, None);
        assert_eq!(doc.objects[0].attachment, None);
        assert_eq!(doc.objects[1].parent, Some(22));
        assert_eq!(doc.objects[1].attachment.as_deref(), Some("head"));
    }
}
