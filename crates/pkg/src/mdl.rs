//! Clean-room `.mdl` (`MDLV*` / `MDLS*` / `MDLA*`) puppet and mesh binary parser
//! implemented strictly from `docs/formats/mdl.md`.

use std::fs;
use std::path::Path;

use crate::error::{PkgError, Result};
use crate::reader::BinReader;

const MAX_MAGIC_LEN: usize = 16;
const MAX_PATH_LEN: usize = 4096;
const MAX_JSON_LEN: usize = 64 * 1024;
const MAX_SUBMESHES: u32 = 256;
const MAX_BONES: u32 = 1024;
const MAX_ATTACHMENTS: u16 = 512;
const MAX_ANIMATIONS: u32 = 1024;
const MAX_VERTEX_BYTES: usize = 64 * 1024 * 1024;
const MAX_INDEX_BYTES: usize = 16 * 1024 * 1024;
const MAX_TRACK_BYTES: usize = 16 * 1024 * 1024;

/// `a_Position` (`vec3<f32>`, 12 bytes).
pub const MDL_VFLAG_POSITION: u32 = 0x0000_0001;
/// `a_Position` with 4th component (`vec4<f32>`, 16 bytes, used by `MDLV0023` morph-enabled puppets).
pub const MDL_VFLAG_POSITION4: u32 = 0x0001_0000;
/// `a_Normal` (`vec3<f32>`, 12 bytes).
pub const MDL_VFLAG_NORMAL: u32 = 0x0000_0002;
/// `a_Tangent4` (`vec4<f32>`, 16 bytes).
pub const MDL_VFLAG_TANGENT4: u32 = 0x0000_0004;
/// `a_TexCoord` (`vec2<f32>`, 8 bytes).
pub const MDL_VFLAG_TEXCOORD: u32 = 0x0000_0008;
/// `a_TexCoordVec4` (`vec4<f32>`, 16 bytes).
pub const MDL_VFLAG_TEXCOORD_VEC4: u32 = 0x0000_0020;
/// `a_BlendIndices` (`uvec4<u32>`, 16 bytes).
pub const MDL_VFLAG_BLEND_INDICES: u32 = 0x0080_0000;
/// `a_BlendWeights` (`vec4<f32>`, 16 bytes).
pub const MDL_VFLAG_BLEND_WEIGHTS: u32 = 0x0100_0000;

const KNOWN_VERTEX_FLAGS: u32 = MDL_VFLAG_POSITION
    | MDL_VFLAG_POSITION4
    | MDL_VFLAG_NORMAL
    | MDL_VFLAG_TANGENT4
    | MDL_VFLAG_TEXCOORD
    | MDL_VFLAG_TEXCOORD_VEC4
    | MDL_VFLAG_BLEND_INDICES
    | MDL_VFLAG_BLEND_WEIGHTS;

/// Unpacked vertex record from an `.mdl` submesh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MdlVertex {
    /// Local-space vertex position (`a_Position`).
    pub position: [f32; 3],
    /// Local-space vertex normal (`a_Normal`), defaults to `[0, 0, 1]`.
    pub normal: [f32; 3],
    /// Signed tangent vector (`a_Tangent4`), defaults to `[1, 0, 0, 1]`.
    pub tangent: [f32; 4],
    /// Primary texture coordinates (`a_TexCoord` or `.xy` of `a_TexCoordVec4`).
    pub tex_coord: [f32; 2],
    /// Secondary texture coordinates (`.zw` of `a_TexCoordVec4`), defaults to `[0, 0]`.
    pub tex_coord_extra: [f32; 2],
    /// Bone indices influencing this vertex (`a_BlendIndices`).
    pub blend_indices: [u32; 4],
    /// Normalized skinning weights (`a_BlendWeights`).
    pub blend_weights: [f32; 4],
}

/// One renderable or auxiliary submesh inside `MDLV####`.
#[derive(Debug, Clone)]
pub struct MdlSubmesh {
    /// Material JSON virtual path (e.g. `"materials/Cat 5.json"`).
    pub material_path: String,
    /// Submesh kind (`0` = primary mesh, `2` = channelmap/blend overlay).
    pub submesh_kind: u32,
    /// Axis-aligned bounding box minimum (often all zero on 2D puppets).
    pub aabb_min: [f32; 3],
    /// Axis-aligned bounding box maximum (often all zero on 2D puppets).
    pub aabb_max: [f32; 3],
    /// Raw vertex declaration bitmask.
    pub vertex_flags: u32,
    /// Unpacked vertices.
    pub vertices: Vec<MdlVertex>,
    /// Triangle list `u16` indices.
    pub indices: Vec<u16>,
    /// `(vertex index, slot in the morph targets)` of the vertices that morph targets move.
    pub morph_slots: Vec<(u32, u32)>,
}

impl MdlSubmesh {
    /// Returns `true` if this submesh carries skinning indices and weights.
    #[must_use]
    pub const fn is_skinned(&self) -> bool {
        (self.vertex_flags & MDL_VFLAG_BLEND_INDICES) != 0
            && (self.vertex_flags & MDL_VFLAG_BLEND_WEIGHTS) != 0
    }
}

/// One bone in an `MDLS####` skeleton hierarchy.
#[derive(Debug, Clone)]
pub struct MdlBone {
    /// Optional bone name (often empty `""`).
    pub name: String,
    /// Raw bone flags word.
    pub flags: u32,
    /// Parent bone index (`-1` for root bones).
    pub parent: i32,
    /// Column-major `4×4` local bind-pose transform (in unskinned/atlas mesh space).
    pub bind_local_matrix: [f32; 16],
    /// Raw constraints JSON metadata attached to the bone.
    pub constraints_json: String,
}

/// Parsed `MDLS####` skeleton section.
#[derive(Debug, Clone)]
pub struct MdlSkeleton {
    /// Numeric `MDLS` section version (e.g. `2` for `MDLS0002`).
    pub mdls_version: u32,
    /// Bind-pose bone hierarchy.
    pub bones: Vec<MdlBone>,
    /// Optional default assembled pose (`bone_count` column-major `4×4` local matrices).
    ///
    /// On multi-part puppet sprite atlases, these matrices move detached limbs/ears/eyes
    /// from their bind-pose atlas coordinates into the assembled character rest pose.
    pub default_local_poses: Option<Vec<[f32; 16]>>,
}

/// Playback wrap mode for a skeletal animation clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdlAnimationMode {
    /// Repeat seamlessly modulo `frame_count`.
    Loop,
    /// Ping-pong (`0 -> frame_count -> 0`).
    Mirror,
    /// Clamp at `[0, frame_count]`.
    Single,
}

impl MdlAnimationMode {
    fn from_str_lossy(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "mirror" => Self::Mirror,
            "single" => Self::Single,
            _ => Self::Loop,
        }
    }
}

/// Single sampled bone TRS keyframe (`36` bytes = `9 × f32`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MdlBoneKeyframe {
    /// Local translation `[tx, ty, tz]`.
    pub position: [f32; 3],
    /// Local Euler rotation `[rx, ry, rz]` in radians.
    pub rotation: [f32; 3],
    /// Local scale `[sx, sy, sz]`.
    pub scale: [f32; 3],
}

/// Parsed skeletal animation clip from `MDLA####`.
#[derive(Debug, Clone)]
pub struct MdlAnimation {
    /// Stable animation ID referenced by `scene.json` `animationlayers[].animation`.
    pub id: u32,
    /// Clip display name.
    pub name: String,
    /// Playback wrap mode.
    pub mode: MdlAnimationMode,
    /// Playback frame rate (frames per second).
    pub fps: f32,
    /// Clip length in frame intervals (`bone_tracks[i].len()` is typically `frame_count + 1`).
    pub frame_count: u32,
    /// Per-bone keyframe sequences indexed by bone index.
    pub bone_tracks: Vec<Vec<MdlBoneKeyframe>>,
    /// Auxiliary per-frame scalar tracks (e.g. texture channelmap blend weights).
    pub extra_tracks: Vec<Vec<f32>>,
    /// Optional per-bone alpha/visibility keyframe tracks (`MDLA0006` `has_alpha != 0`),
    /// indexed by bone index (`1.0` = fully opaque, `0.0` = hidden).
    pub bone_alpha_tracks: Vec<Vec<f32>>,
    /// Morph target weights over the clip (`MDLA0006` `has_morph != 0`).
    pub morph_tracks: Vec<MdlMorphTrack>,
}

/// Weight of one morph target at every frame of a clip.
#[derive(Debug, Clone, PartialEq)]
pub struct MdlMorphTrack {
    /// [`MdlMorphs::hash`] of the target set.
    pub hash: u32,
    /// Index into [`MdlMorphs::targets`].
    pub target: u16,
    /// One weight per frame (`frame_count + 1`).
    pub weights: Vec<f32>,
}

/// Shape a puppet mesh can blend into, such as closed eyelids.
#[derive(Debug, Clone, PartialEq)]
pub struct MdlMorphTarget {
    /// Display name.
    pub name: String,
    /// Offset in model units, indexed by the slot in [`MdlSubmesh::morph_slots`].
    pub offsets: Vec<[f32; 3]>,
}

/// Morph targets of a puppet mesh (`MDMP####`).
#[derive(Debug, Clone, PartialEq)]
pub struct MdlMorphs {
    /// Identifier the clips use to refer to this set.
    pub hash: u32,
    /// Shapes in the order [`MdlMorphTrack::target`] indexes.
    pub targets: Vec<MdlMorphTarget>,
}

/// Named bone attachment point from an `MDAT####` section.
///
/// Child objects in `scene.json` with `"parent": <id>` and `"attachment": "<name>"`
/// inherit `W_pose[bone_index](t) * local_matrix` on top of the parent object's world transform.
#[derive(Debug, Clone, PartialEq)]
pub struct MdlAttachment {
    /// Index into `MdlSkeleton::bones` driving this attachment.
    pub bone_index: u16,
    /// Attachment point name matched against `scene.json` `objects[].attachment`.
    pub name: String,
    /// Column-major `4×4` transform in bone-local space.
    pub local_matrix: [f32; 16],
}

/// Parsed Wallpaper Engine `.mdl` file (`MDLV` + optional `MDLS` + optional `MDAT` + optional `MDLA`).
#[derive(Debug, Clone)]
pub struct MdlFile {
    /// Numeric `MDLV` section version (e.g. `17`, `19`, `23`).
    pub mdlv_version: u32,
    /// Top-level model feature/attribute flags.
    pub model_flags: u32,
    /// Submeshes stored in `MDLV`.
    pub submeshes: Vec<MdlSubmesh>,
    /// Optional skeleton (`MDLS`).
    pub skeleton: Option<MdlSkeleton>,
    /// Optional named bone attachment points (`MDAT`).
    pub attachments: Vec<MdlAttachment>,
    /// Optional animation clips (`MDLA`).
    pub animations: Vec<MdlAnimation>,
    /// Optional morph targets (`MDMP`).
    pub morphs: Option<MdlMorphs>,
}

impl MdlFile {
    /// Reads and parses a `.mdl` file from disk.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|source| PkgError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_bytes(&bytes)
    }

    /// Parses a `.mdl` binary stream strictly following `docs/formats/mdl.md`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut r = BinReader::new(bytes);

        let mdlv_magic = r.read_nul_string(MAX_MAGIC_LEN, "MDLV magic")?;
        let mdlv_version = parse_mdl_magic_version(&mdlv_magic, "MDLV")?;
        let model_flags = r.read_u32("MDLV model_flags")?;
        let material_count = r.read_u32("MDLV material_count")?.max(1);
        if material_count > MAX_SUBMESHES {
            return Err(PkgError::OutOfBounds {
                context: format!(
                    "MDLV material_count {material_count} exceeds cap {MAX_SUBMESHES}"
                ),
            });
        }
        let submesh_count = r.read_u32("MDLV submesh_count")?;
        if submesh_count > MAX_SUBMESHES {
            return Err(PkgError::OutOfBounds {
                context: format!("MDLV submesh_count {submesh_count} exceeds cap {MAX_SUBMESHES}"),
            });
        }

        let mut submeshes = Vec::with_capacity(submesh_count as usize);
        for submesh_index in 0..submesh_count {
            let material_path = r.read_nul_string(MAX_PATH_LEN, "MDLV submesh material_path")?;
            for _ in 1..material_count {
                let _alt_material =
                    r.read_nul_string(MAX_PATH_LEN, "MDLV submesh alt_material_path")?;
            }
            let submesh_kind = r.read_u32("MDLV submesh_kind")?;
            if submesh_kind == 2 {
                // Channelmap/blend overlay submesh carries one extra u32 (blend channel count).
                let _blend_channel_count = r.read_u32("MDLV submesh blend_channel_count")?;
            }
            let (aabb_min, aabb_max, vertex_flags) = if mdlv_version >= 17 {
                let aabb_min = [
                    r.read_f32("MDLV aabb_min.x")?,
                    r.read_f32("MDLV aabb_min.y")?,
                    r.read_f32("MDLV aabb_min.z")?,
                ];
                let aabb_max = [
                    r.read_f32("MDLV aabb_max.x")?,
                    r.read_f32("MDLV aabb_max.y")?,
                    r.read_f32("MDLV aabb_max.z")?,
                ];
                let vertex_flags = r.read_u32("MDLV vertex_flags")?;
                (aabb_min, aabb_max, vertex_flags)
            } else {
                // MDLV0016 repeats the vertex flags here; MDLV0004 to MDLV0014 go straight to the
                // byte length, which is far smaller than any flags value.
                let repeats_flags = r
                    .peek_slice(4)
                    .is_some_and(|next| next == model_flags.to_le_bytes());
                if repeats_flags {
                    let _vertex_flags = r.read_u32("MDLV0016 vertex_flags")?;
                }
                ([0.0; 3], [0.0; 3], model_flags)
            };
            let unknown_bits = vertex_flags & !KNOWN_VERTEX_FLAGS;
            if unknown_bits != 0 {
                return Err(PkgError::UnsupportedMdlVertexFlags {
                    flags: vertex_flags,
                    unknown_bits,
                });
            }

            let stride = vertex_stride_for_flags(vertex_flags);
            if stride == 0 {
                return Err(PkgError::OutOfBounds {
                    context: format!(
                        "MDLV submesh `{material_path}` has zero-byte vertex stride (flags={vertex_flags:#010x})"
                    ),
                });
            }

            let vertex_bytes_len = r.read_u32("MDLV vertex_bytes_len")? as usize;
            if vertex_bytes_len > MAX_VERTEX_BYTES {
                return Err(PkgError::OutOfBounds {
                    context: format!(
                        "MDLV vertex_bytes_len {vertex_bytes_len} exceeds cap {MAX_VERTEX_BYTES}"
                    ),
                });
            }
            if !vertex_bytes_len.is_multiple_of(stride) {
                return Err(PkgError::OutOfBounds {
                    context: format!(
                        "MDLV vertex_bytes_len {vertex_bytes_len} is not a multiple of stride {stride} (flags={vertex_flags:#010x})"
                    ),
                });
            }
            let vbytes = r.read_exact(vertex_bytes_len, "MDLV vertex_data")?;
            let vertices = unpack_vertices(vbytes, vertex_flags, stride)?;
            let morph_slots = unpack_morph_slots(vbytes, vertex_flags, stride);

            let index_bytes_len = r.read_u32("MDLV index_bytes_len")? as usize;
            if index_bytes_len > MAX_INDEX_BYTES || !index_bytes_len.is_multiple_of(2) {
                return Err(PkgError::OutOfBounds {
                    context: format!("MDLV index_bytes_len {index_bytes_len} invalid"),
                });
            }
            let ibytes = r.read_exact(index_bytes_len, "MDLV index_data")?;
            let mut indices = Vec::with_capacity(index_bytes_len / 2);
            for chunk in ibytes.as_chunks::<2>().0 {
                indices.push(u16::from_le_bytes(*chunk));
            }

            // The sections that follow the last submesh are found by their tags.
            if submesh_index + 1 < submesh_count {
                skip_submesh_trailer(&mut r, mdlv_version)?;
            }

            submeshes.push(MdlSubmesh {
                material_path,
                submesh_kind,
                aabb_min,
                aabb_max,
                vertex_flags,
                vertices,
                indices,
                morph_slots,
            });
        }

        let mut skeleton = None;
        let mut attachments = Vec::new();
        let mut animations = Vec::new();
        let mut morphs = None;

        // Parse optional trailing tagged sections (`MDLS####`, `MDAT####`, `MDLA####`).
        // `MDLV0023` puppets with blend-shape / morph targets store a variable-length morph table
        // between the submesh index buffer and `MDLS####`; advance cleanly to the next section tag.
        while r.remaining() >= 9 {
            let Some(peek) = r.peek_slice(4) else {
                break;
            };
            if peek == b"MDLS" {
                skeleton = Some(parse_mdls_section(&mut r)?);
            } else if peek == b"MDAT" {
                attachments = parse_mdat_section(&mut r)?;
            } else if peek == b"MDLA" {
                // A clip that cannot be read must not cost the ones before it.
                let _ = parse_mdla_section(&mut r, &mut animations);
            } else if peek == b"MDMP" {
                morphs = parse_mdmp_section(&mut r).ok();
            } else if let Some(rel) = find_next_mdl_section(&bytes[r.position()..]) {
                let target = r.position() + rel;
                r.seek(target, "skip MDLV morph/trailer to next MDL section")?;
            } else {
                break;
            }
        }

        Ok(Self {
            mdlv_version,
            model_flags,
            submeshes,
            skeleton,
            attachments,
            animations,
            morphs,
        })
    }

    /// Returns the first standard (`submesh_kind == 0`) submesh, if any.
    #[must_use]
    pub fn primary_submesh(&self) -> Option<&MdlSubmesh> {
        self.submeshes
            .iter()
            .find(|s| s.submesh_kind == 0)
            .or_else(|| self.submeshes.first())
    }
}

fn parse_mdl_magic_version(magic: &str, expected: &'static str) -> Result<u32> {
    let Some(rest) = magic.strip_prefix(expected) else {
        return Err(PkgError::UnsupportedMdlMagic {
            expected,
            found: magic.to_string(),
        });
    };
    if rest.len() != 4 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PkgError::UnsupportedMdlMagic {
            expected,
            found: magic.to_string(),
        });
    }
    rest.parse::<u32>()
        .map_err(|_| PkgError::UnsupportedMdlMagic {
            expected,
            found: magic.to_string(),
        })
}

/// Scans `tail` for the next NUL-terminated `MDLS####\0`, `MDAT####\0`, or `MDLA####\0` section header.
fn find_next_mdl_section(tail: &[u8]) -> Option<usize> {
    if tail.len() < 9 {
        return None;
    }
    for i in 0..=(tail.len() - 9) {
        let s = &tail[i..i + 9];
        if [b"MDLS", b"MDAT", b"MDLA", b"MDMP"]
            .iter()
            .any(|tag| s.starts_with(*tag))
            && s[4..8].iter().all(u8::is_ascii_digit)
            && s[8] == 0
        {
            return Some(i);
        }
    }
    None
}

const fn vertex_stride_for_flags(flags: u32) -> usize {
    let mut stride = 0usize;
    if (flags & MDL_VFLAG_POSITION) != 0 {
        stride += 12;
    }
    if (flags & MDL_VFLAG_POSITION4) != 0 {
        stride += 16;
    }
    if (flags & MDL_VFLAG_NORMAL) != 0 {
        stride += 12;
    }
    if (flags & MDL_VFLAG_TANGENT4) != 0 {
        stride += 16;
    }
    if (flags & MDL_VFLAG_BLEND_INDICES) != 0 {
        stride += 16;
    }
    if (flags & MDL_VFLAG_BLEND_WEIGHTS) != 0 {
        stride += 16;
    }
    if (flags & MDL_VFLAG_TEXCOORD) != 0 {
        stride += 8;
    }
    if (flags & MDL_VFLAG_TEXCOORD_VEC4) != 0 {
        stride += 16;
    }
    stride
}

/// Skips what `MDLV0021` and newer store between two submeshes: an optional second position per
/// vertex and an optional list of the parts the mesh is made of.
fn skip_submesh_trailer(r: &mut BinReader<'_>, mdlv_version: u32) -> Result<()> {
    if mdlv_version < 21 {
        return Ok(());
    }
    if r.read_u8("MDLV has_second_positions")? != 0 {
        let _unk = r.read_u32("MDLV second_positions unk")?;
        let byte_len = r.read_u32("MDLV second_positions byte_len")? as usize;
        let _positions = r.read_exact(byte_len, "MDLV second_positions")?;
    }
    if r.read_u8("MDLV has_parts")? != 0 {
        let byte_len = r.read_u32("MDLV parts byte_len")? as usize;
        let _parts = r.read_exact(byte_len, "MDLV parts")?;
    }
    if mdlv_version >= 23 {
        let _reserved = r.read_exact(4, "MDLV0023 submesh trailer")?;
    }
    Ok(())
}

/// Vertices whose 4th position component names an entry of the morph targets (counted from 1).
fn unpack_morph_slots(vbytes: &[u8], flags: u32, stride: usize) -> Vec<(u32, u32)> {
    if flags & MDL_VFLAG_POSITION4 == 0 {
        return Vec::new();
    }
    vbytes
        .chunks_exact(stride)
        .enumerate()
        .filter_map(|(i, v)| {
            let slot = f32::from_le_bytes([v[12], v[13], v[14], v[15]]);
            (slot >= 1.0 && slot.fract() == 0.0).then(|| (i as u32, slot as u32 - 1))
        })
        .collect()
}

fn unpack_vertices(vbytes: &[u8], flags: u32, stride: usize) -> Result<Vec<MdlVertex>> {
    let count = vbytes.len() / stride;
    let mut out = Vec::with_capacity(count);
    let mut vr = BinReader::new(vbytes);

    for _ in 0..count {
        let position = if (flags & MDL_VFLAG_POSITION) != 0 {
            [
                vr.read_f32("vertex pos.x")?,
                vr.read_f32("vertex pos.y")?,
                vr.read_f32("vertex pos.z")?,
            ]
        } else if (flags & MDL_VFLAG_POSITION4) != 0 {
            let x = vr.read_f32("vertex pos4.x")?;
            let y = vr.read_f32("vertex pos4.y")?;
            let z = vr.read_f32("vertex pos4.z")?;
            let _w = vr.read_f32("vertex pos4.w")?;
            [x, y, z]
        } else {
            [0.0; 3]
        };
        let normal = if (flags & MDL_VFLAG_NORMAL) != 0 {
            [
                vr.read_f32("vertex normal.x")?,
                vr.read_f32("vertex normal.y")?,
                vr.read_f32("vertex normal.z")?,
            ]
        } else {
            [0.0, 0.0, 1.0]
        };
        let tangent = if (flags & MDL_VFLAG_TANGENT4) != 0 {
            [
                vr.read_f32("vertex tangent.x")?,
                vr.read_f32("vertex tangent.y")?,
                vr.read_f32("vertex tangent.z")?,
                vr.read_f32("vertex tangent.w")?,
            ]
        } else {
            [1.0, 0.0, 0.0, 1.0]
        };
        let blend_indices = if (flags & MDL_VFLAG_BLEND_INDICES) != 0 {
            [
                vr.read_u32("vertex blend_idx.0")?,
                vr.read_u32("vertex blend_idx.1")?,
                vr.read_u32("vertex blend_idx.2")?,
                vr.read_u32("vertex blend_idx.3")?,
            ]
        } else {
            [0; 4]
        };
        let blend_weights = if (flags & MDL_VFLAG_BLEND_WEIGHTS) != 0 {
            [
                vr.read_f32("vertex blend_w.0")?,
                vr.read_f32("vertex blend_w.1")?,
                vr.read_f32("vertex blend_w.2")?,
                vr.read_f32("vertex blend_w.3")?,
            ]
        } else {
            [1.0, 0.0, 0.0, 0.0]
        };
        let mut tex_coord = [0.0; 2];
        let mut tex_coord_extra = [0.0; 2];
        if (flags & MDL_VFLAG_TEXCOORD) != 0 {
            tex_coord = [vr.read_f32("vertex uv.x")?, vr.read_f32("vertex uv.y")?];
        }
        if (flags & MDL_VFLAG_TEXCOORD_VEC4) != 0 {
            tex_coord = [vr.read_f32("vertex uv4.x")?, vr.read_f32("vertex uv4.y")?];
            tex_coord_extra = [vr.read_f32("vertex uv4.z")?, vr.read_f32("vertex uv4.w")?];
        }

        out.push(MdlVertex {
            position,
            normal,
            tangent,
            tex_coord,
            tex_coord_extra,
            blend_indices,
            blend_weights,
        });
    }
    Ok(out)
}

fn parse_mdls_section(r: &mut BinReader<'_>) -> Result<MdlSkeleton> {
    let magic = r.read_nul_string(MAX_MAGIC_LEN, "MDLS magic")?;
    let mdls_version = parse_mdl_magic_version(&magic, "MDLS")?;
    let section_end = r.read_u32("MDLS section_end_offset")? as usize;
    let bone_count = r.read_u32("MDLS bone_count")?;
    if bone_count > MAX_BONES {
        return Err(PkgError::OutOfBounds {
            context: format!("MDLS bone_count {bone_count} exceeds cap {MAX_BONES}"),
        });
    }

    let mut bones = Vec::with_capacity(bone_count as usize);
    for _ in 0..bone_count {
        let name = r.read_nul_string(MAX_PATH_LEN, "MDLS bone name")?;
        let flags = r.read_u32("MDLS bone flags")?;
        let parent = r.read_i32("MDLS bone parent")?;
        let matrix_bytes = r.read_u32("MDLS bone matrix_byte_size")?;
        if matrix_bytes != 64 {
            return Err(PkgError::OutOfBounds {
                context: format!("MDLS bone `{name}` matrix_byte_size {matrix_bytes} != 64"),
            });
        }
        let mut bind_local_matrix = [0.0f32; 16];
        for slot in &mut bind_local_matrix {
            *slot = r.read_f32("MDLS bone bind_local_matrix")?;
        }
        let constraints_json = r.read_nul_string(MAX_JSON_LEN, "MDLS bone constraints_json")?;
        bones.push(MdlBone {
            name,
            flags,
            parent,
            bind_local_matrix,
            constraints_json,
        });
    }

    // Optional default assembled pose matrices (`MDLS0002` tail): 2 flag bytes + `has_default_pose`.
    let mut default_local_poses = None;
    if section_end >= r.position() + 3 {
        let _flag0 = r.read_u8("MDLS tail flag0")?;
        let _flag1 = r.read_u8("MDLS tail flag1")?;
        let has_default_pose = r.read_u8("MDLS tail has_default_pose")?;
        let needed = (bone_count as usize).saturating_mul(64);
        if has_default_pose != 0 && section_end >= r.position() + needed {
            let mut poses = Vec::with_capacity(bone_count as usize);
            for _ in 0..bone_count {
                let mut m = [0.0f32; 16];
                for slot in &mut m {
                    *slot = r.read_f32("MDLS default_local_pose")?;
                }
                poses.push(m);
            }
            default_local_poses = Some(poses);
        }
    }

    // Deterministically advance to `section_end` so trailing IK/physics metadata is skipped safely.
    if section_end >= r.position() {
        r.seek(section_end, "MDLS section_end_offset")?;
    }

    Ok(MdlSkeleton {
        mdls_version,
        bones,
        default_local_poses,
    })
}

fn parse_mdat_section(r: &mut BinReader<'_>) -> Result<Vec<MdlAttachment>> {
    let magic = r.read_nul_string(MAX_MAGIC_LEN, "MDAT magic")?;
    let _mdat_version = parse_mdl_magic_version(&magic, "MDAT")?;
    let section_end = r.read_u32("MDAT section_end_offset")? as usize;
    let attachment_count = r.read_u16("MDAT attachment_count")?;
    if attachment_count > MAX_ATTACHMENTS {
        return Err(PkgError::OutOfBounds {
            context: format!(
                "MDAT attachment_count {attachment_count} exceeds cap {MAX_ATTACHMENTS}"
            ),
        });
    }

    let mut attachments = Vec::with_capacity(attachment_count as usize);
    for _ in 0..attachment_count {
        let bone_index = r.read_u16("MDAT attachment bone_index")?;
        let name = r.read_nul_string(MAX_PATH_LEN, "MDAT attachment name")?;
        let mut local_matrix = [0.0f32; 16];
        for slot in &mut local_matrix {
            *slot = r.read_f32("MDAT attachment local_matrix")?;
        }
        attachments.push(MdlAttachment {
            bone_index,
            name,
            local_matrix,
        });
    }

    if section_end >= r.position() {
        r.seek(section_end, "MDAT section_end_offset")?;
    }

    Ok(attachments)
}

fn parse_mdla_section(r: &mut BinReader<'_>, animations: &mut Vec<MdlAnimation>) -> Result<()> {
    let magic = r.read_nul_string(MAX_MAGIC_LEN, "MDLA magic")?;
    let mdla_version = parse_mdl_magic_version(&magic, "MDLA")?;
    let section_end = r.read_u32("MDLA section_end_offset")? as usize;
    let anim_count = r.read_u32("MDLA animation_count")?;
    if anim_count > MAX_ANIMATIONS {
        return Err(PkgError::OutOfBounds {
            context: format!("MDLA animation_count {anim_count} exceeds cap {MAX_ANIMATIONS}"),
        });
    }

    animations.reserve(anim_count as usize);
    for _ in 0..anim_count {
        let id = r.read_u32("MDLA anim id")?;
        let _unk0 = r.read_u32("MDLA anim unk0")?;
        let name = r.read_nul_string(MAX_PATH_LEN, "MDLA anim name")?;
        let mode_str = r.read_nul_string(MAX_MAGIC_LEN, "MDLA anim mode")?;
        let mode = MdlAnimationMode::from_str_lossy(&mode_str);
        let fps = r.read_f32("MDLA anim fps")?;
        let frame_count = r.read_u32("MDLA anim frame_count")?;
        let _unk1 = r.read_u32("MDLA anim unk1")?;
        let bone_track_count = r.read_u32("MDLA anim bone_track_count")?;
        if bone_track_count > MAX_BONES {
            return Err(PkgError::OutOfBounds {
                context: format!(
                    "MDLA anim `{name}` bone_track_count {bone_track_count} exceeds cap {MAX_BONES}"
                ),
            });
        }

        let mut bone_tracks = Vec::with_capacity(bone_track_count as usize);
        for _ in 0..bone_track_count {
            let _track_unk = r.read_u32("MDLA bone_track unk")?;
            let byte_len = r.read_u32("MDLA bone_track byte_len")? as usize;
            if byte_len > MAX_TRACK_BYTES || !byte_len.is_multiple_of(36) {
                return Err(PkgError::OutOfBounds {
                    context: format!(
                        "MDLA anim `{name}` bone_track byte_len {byte_len} invalid (not multiple of 36)"
                    ),
                });
            }
            let raw = r.read_exact(byte_len, "MDLA bone_track frames")?;
            let mut tr = BinReader::new(raw);
            let kf_count = byte_len / 36;
            let mut frames = Vec::with_capacity(kf_count);
            for _ in 0..kf_count {
                frames.push(MdlBoneKeyframe {
                    position: [
                        tr.read_f32("kf pos.x")?,
                        tr.read_f32("kf pos.y")?,
                        tr.read_f32("kf pos.z")?,
                    ],
                    rotation: [
                        tr.read_f32("kf rot.x")?,
                        tr.read_f32("kf rot.y")?,
                        tr.read_f32("kf rot.z")?,
                    ],
                    scale: [
                        tr.read_f32("kf scale.x")?,
                        tr.read_f32("kf scale.y")?,
                        tr.read_f32("kf scale.z")?,
                    ],
                });
            }
            bone_tracks.push(frames);
        }

        let extra_track_count = r.read_u32("MDLA anim extra_track_count")?;
        if extra_track_count > MAX_BONES {
            return Err(PkgError::OutOfBounds {
                context: format!(
                    "MDLA anim `{name}` extra_track_count {extra_track_count} exceeds cap"
                ),
            });
        }
        let mut extra_tracks = Vec::with_capacity(extra_track_count as usize);
        for _ in 0..extra_track_count {
            let _eunk = r.read_u32("MDLA extra_track unk")?;
            let byte_len = r.read_u32("MDLA extra_track byte_len")? as usize;
            if byte_len > MAX_TRACK_BYTES || !byte_len.is_multiple_of(4) {
                return Err(PkgError::OutOfBounds {
                    context: format!("MDLA anim `{name}` extra_track byte_len {byte_len} invalid"),
                });
            }
            let raw = r.read_exact(byte_len, "MDLA extra_track values")?;
            let mut vals = Vec::with_capacity(byte_len / 4);
            for chunk in raw.as_chunks::<4>().0 {
                vals.push(f32::from_le_bytes(*chunk));
            }
            extra_tracks.push(vals);
        }

        let mut bone_alpha_tracks = Vec::new();
        let mut morph_tracks = Vec::new();
        if mdla_version >= 6 {
            // `MDLA0006` clip tail:
            // 1. `has_alpha: u8` -> if non-zero, `bone_track_count` scalar f32 tracks `(unk, len, bytes)`
            // 2. `has_morph: u8` -> if non-zero, `morph_count: u32` + `(hash, target_count: u16)` with
            //    `target_count` tracks `(target: u16, len, bytes)`
            // 3. 24-byte reserved header + `has_extra_bone_block: u8` -> optional `bone_track_count` scalar tracks
            // 4. 4 trailing bytes.
            if section_end > r.position() {
                let has_alpha = r.read_u8("MDLA0006 has_alpha")?;
                if has_alpha != 0 {
                    bone_alpha_tracks.reserve(bone_track_count as usize);
                    for _ in 0..bone_track_count {
                        let _aunk = r.read_u32("MDLA0006 bone_alpha unk")?;
                        let byte_len = r.read_u32("MDLA0006 bone_alpha byte_len")? as usize;
                        if byte_len > MAX_TRACK_BYTES || !byte_len.is_multiple_of(4) {
                            return Err(PkgError::OutOfBounds {
                                context: format!(
                                    "MDLA0006 anim `{name}` bone_alpha byte_len {byte_len} invalid"
                                ),
                            });
                        }
                        let raw = r.read_exact(byte_len, "MDLA0006 bone_alpha values")?;
                        let mut vals = Vec::with_capacity(byte_len / 4);
                        for chunk in raw.as_chunks::<4>().0 {
                            vals.push(f32::from_le_bytes(*chunk));
                        }
                        bone_alpha_tracks.push(vals);
                    }
                }
            }
            if section_end > r.position() {
                let has_morph = r.read_u8("MDLA0006 has_morph")?;
                if has_morph != 0 {
                    let morph_count = r.read_u32("MDLA0006 morph_count")?;
                    if morph_count > MAX_BONES {
                        return Err(PkgError::OutOfBounds {
                            context: format!(
                                "MDLA0006 anim `{name}` morph_count {morph_count} exceeds cap"
                            ),
                        });
                    }
                    for _ in 0..morph_count {
                        let hash = r.read_u32("MDLA0006 morph hash")?;
                        // One weight track per morph target the clip moves.
                        let target_count = r.read_u16("MDLA0006 morph target_count")?;
                        for _ in 0..target_count {
                            let target = r.read_u16("MDLA0006 morph target")?;
                            let byte_len = r.read_u32("MDLA0006 morph byte_len")? as usize;
                            if byte_len > MAX_TRACK_BYTES {
                                return Err(PkgError::OutOfBounds {
                                    context: format!(
                                        "MDLA0006 anim `{name}` morph byte_len {byte_len} exceeds cap"
                                    ),
                                });
                            }
                            let raw = r.read_exact(byte_len, "MDLA0006 morph values")?;
                            morph_tracks.push(MdlMorphTrack {
                                hash,
                                target,
                                weights: raw
                                    .as_chunks::<4>()
                                    .0
                                    .iter()
                                    .map(|v| f32::from_le_bytes(*v))
                                    .collect(),
                            });
                        }
                    }
                }
            }
            if section_end >= r.position() + 25 {
                let _reserved = r.read_exact(24, "MDLA0006 clip reserved")?;
                let has_extra_bone_block = r.read_u8("MDLA0006 has_extra_bone_block")?;
                if has_extra_bone_block != 0 {
                    for _ in 0..bone_track_count {
                        let _xunk = r.read_u32("MDLA0006 extra_bone unk")?;
                        let byte_len = r.read_u32("MDLA0006 extra_bone byte_len")? as usize;
                        if byte_len > MAX_TRACK_BYTES {
                            return Err(PkgError::OutOfBounds {
                                context: format!(
                                    "MDLA0006 anim `{name}` extra_bone byte_len {byte_len} exceeds cap"
                                ),
                            });
                        }
                        let _raw = r.read_exact(byte_len, "MDLA0006 extra_bone values")?;
                    }
                }
            }
            if section_end >= r.position() + 4 {
                let _tail = r.read_u32("MDLA0006 clip tail")?;
            }
        } else {
            // Older versions end every animation clip with a trailer of fixed size.
            let trailer = match mdla_version {
                3 => 5,
                4 => 6,
                5 => 30,
                _ => 0,
            };
            if section_end >= r.position() + trailer {
                let _clip_trailer = r.read_exact(trailer, "MDLA clip trailer")?;
            }
        }

        animations.push(MdlAnimation {
            id,
            name,
            mode,
            fps,
            frame_count,
            bone_tracks,
            extra_tracks,
            bone_alpha_tracks,
            morph_tracks,
        });
    }

    if section_end >= r.position() {
        r.seek(section_end, "MDLA section_end_offset")?;
    }

    Ok(())
}

/// Parses an `MDMP####` section: `end: u32`, `target_count: u16`, `hash: u32` and `scale: u32`,
/// then per target `id: u32`, an unknown `u32`, the name, and two length-prefixed `i16` arrays:
/// `xyz` offsets as fractions of `scale` model units, and one opacity per vertex.
fn parse_mdmp_section(r: &mut BinReader<'_>) -> Result<MdlMorphs> {
    let _tag = r.read_exact(9, "MDMP tag")?;
    let _section_end = r.read_u32("MDMP section_end")?;
    let target_count = r.read_u16("MDMP target_count")?;
    let hash = r.read_u32("MDMP hash")?;
    let scale = r.read_u32("MDMP scale")? as f32 / f32::from(i16::MAX);

    let mut targets = Vec::new();
    for _ in 0..target_count {
        let _id = r.read_u32("MDMP target id")?;
        let _unk = r.read_u32("MDMP target unk")?;
        let name = r.read_nul_string(1024, "MDMP target name")?;
        let byte_len = r.read_u32("MDMP offsets byte_len")? as usize;
        if byte_len > MAX_TRACK_BYTES || !byte_len.is_multiple_of(6) {
            return Err(PkgError::OutOfBounds {
                context: format!("MDMP target `{name}` offsets byte_len {byte_len} invalid"),
            });
        }
        let offsets = r
            .read_exact(byte_len, "MDMP offsets")?
            .as_chunks::<6>()
            .0
            .iter()
            .map(|v| [0, 2, 4].map(|at| f32::from(i16::from_le_bytes([v[at], v[at + 1]])) * scale))
            .collect();
        let opacity_len = r.read_u32("MDMP opacity byte_len")? as usize;
        let _opacity = r.read_exact(opacity_len, "MDMP opacity")?;
        targets.push(MdlMorphTarget { name, offsets });
    }
    Ok(MdlMorphs { hash, targets })
}

/// Input descriptor for [`build_synthetic_puppet_mdl`] animation clips.
#[derive(Debug, Clone)]
pub struct SyntheticMdlAnimation<'a> {
    /// Animation ID referenced by `scene.json` `animationlayers[].animation`.
    pub id: u32,
    /// Clip name.
    pub name: &'a str,
    /// Wrap mode (`"loop"`, `"mirror"`, `"single"`).
    pub mode: &'a str,
    /// Frames per second.
    pub fps: f32,
    /// Frame interval count.
    pub frame_count: u32,
    /// Per-bone keyframe tracks.
    pub bone_tracks: Vec<Vec<MdlBoneKeyframe>>,
}

/// Builds a synthetic `MDLV0019` + `MDLS0002` + `MDLA0005` skinned puppet binary for unit tests.
#[must_use]
pub fn build_synthetic_puppet_mdl(
    material_path: &str,
    vertices: &[MdlVertex],
    indices: &[u16],
    bones: &[(i32, [f32; 16], [f32; 16])],
    animations: &[SyntheticMdlAnimation<'_>],
) -> Vec<u8> {
    let mut out = Vec::new();
    let vflags = MDL_VFLAG_POSITION
        | MDL_VFLAG_NORMAL
        | MDL_VFLAG_TANGENT4
        | MDL_VFLAG_BLEND_INDICES
        | MDL_VFLAG_BLEND_WEIGHTS
        | MDL_VFLAG_TEXCOORD;

    // MDLV0019
    out.extend_from_slice(b"MDLV0019\0");
    out.extend_from_slice(&vflags.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // submesh_count = 1
    out.extend_from_slice(material_path.as_bytes());
    out.push(0);
    out.extend_from_slice(&0u32.to_le_bytes()); // submesh_kind = 0
    for _ in 0..6 {
        out.extend_from_slice(&0.0f32.to_le_bytes()); // aabb
    }
    out.extend_from_slice(&vflags.to_le_bytes());
    let vbytes_len = (vertices.len() * 80) as u32;
    out.extend_from_slice(&vbytes_len.to_le_bytes());
    for v in vertices {
        for f in v.position {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in v.normal {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in v.tangent {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for u in v.blend_indices {
            out.extend_from_slice(&u.to_le_bytes());
        }
        for f in v.blend_weights {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in v.tex_coord {
            out.extend_from_slice(&f.to_le_bytes());
        }
    }
    let ibytes_len = (indices.len() * 2) as u32;
    out.extend_from_slice(&ibytes_len.to_le_bytes());
    for idx in indices {
        out.extend_from_slice(&idx.to_le_bytes());
    }

    // MDLS0002
    out.extend_from_slice(b"MDLS0002\0");
    let mdls_end_patch = out.len();
    out.extend_from_slice(&0u32.to_le_bytes()); // section_end_offset placeholder
    out.extend_from_slice(&(bones.len() as u32).to_le_bytes());
    for (parent, bind_mat, _default_pose) in bones {
        out.push(0); // empty bone name
        out.extend_from_slice(&1u32.to_le_bytes()); // flags
        out.extend_from_slice(&parent.to_le_bytes());
        out.extend_from_slice(&64u32.to_le_bytes());
        for f in bind_mat {
            out.extend_from_slice(&f.to_le_bytes());
        }
        out.extend_from_slice(b"{}\0");
    }
    out.extend_from_slice(&[0u8, 0u8, 1u8]); // has_default_pose = 1
    for (_parent, _bind_mat, default_pose) in bones {
        for f in default_pose {
            out.extend_from_slice(&f.to_le_bytes());
        }
    }
    let mdls_end = out.len() as u32;
    out[mdls_end_patch..mdls_end_patch + 4].copy_from_slice(&mdls_end.to_le_bytes());

    // MDLA0005
    if !animations.is_empty() {
        out.extend_from_slice(b"MDLA0005\0");
        let mdla_end_patch = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(animations.len() as u32).to_le_bytes());
        for anim in animations {
            out.extend_from_slice(&anim.id.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(anim.name.as_bytes());
            out.push(0);
            out.extend_from_slice(anim.mode.as_bytes());
            out.push(0);
            out.extend_from_slice(&anim.fps.to_le_bytes());
            out.extend_from_slice(&anim.frame_count.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(anim.bone_tracks.len() as u32).to_le_bytes());
            for track in &anim.bone_tracks {
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(&((track.len() * 36) as u32).to_le_bytes());
                for kf in track {
                    for f in kf.position {
                        out.extend_from_slice(&f.to_le_bytes());
                    }
                    for f in kf.rotation {
                        out.extend_from_slice(&f.to_le_bytes());
                    }
                    for f in kf.scale {
                        out.extend_from_slice(&f.to_le_bytes());
                    }
                }
            }
            out.extend_from_slice(&0u32.to_le_bytes()); // extra_track_count = 0
            out.extend_from_slice(&[0u8; 30]); // MDLA0005 trailer
        }
        let mdla_end = out.len() as u32;
        out[mdla_end_patch..mdla_end_patch + 4].copy_from_slice(&mdla_end.to_le_bytes());
    }

    out.push(0); // EOF terminator
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translation_mat4(tx: f32, ty: f32, tz: f32) -> [f32; 16] {
        [
            1.0, 0.0, 0.0, 0.0, // col 0
            0.0, 1.0, 0.0, 0.0, // col 1
            0.0, 0.0, 1.0, 0.0, // col 2
            tx, ty, tz, 1.0, // col 3
        ]
    }

    #[test]
    fn round_trips_synthetic_skinned_puppet_with_skeleton_and_animation() {
        let verts = vec![
            MdlVertex {
                position: [-10.0, 10.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                tex_coord: [0.0, 0.0],
                tex_coord_extra: [0.0, 0.0],
                blend_indices: [0, 1, 0, 0],
                blend_weights: [0.75, 0.25, 0.0, 0.0],
            },
            MdlVertex {
                position: [10.0, 10.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                tex_coord: [1.0, 0.0],
                tex_coord_extra: [0.0, 0.0],
                blend_indices: [1, 0, 0, 0],
                blend_weights: [1.0, 0.0, 0.0, 0.0],
            },
            MdlVertex {
                position: [0.0, -10.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                tex_coord: [0.5, 1.0],
                tex_coord_extra: [0.0, 0.0],
                blend_indices: [0, 0, 0, 0],
                blend_weights: [1.0, 0.0, 0.0, 0.0],
            },
        ];
        let bones = vec![
            (
                -1,
                translation_mat4(-50.0, 0.0, 0.0),
                translation_mat4(10.0, 0.0, 0.0),
            ),
            (
                0,
                translation_mat4(-20.0, 5.0, 0.0),
                translation_mat4(15.0, 5.0, 0.0),
            ),
        ];
        let kf0 = MdlBoneKeyframe {
            position: [10.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0],
            scale: [1.0, 1.0, 1.0],
        };
        let kf1 = MdlBoneKeyframe {
            position: [15.0, 5.0, 0.0],
            rotation: [0.0, 0.0, 0.1],
            scale: [1.0, 1.0, 1.0],
        };
        let bytes = build_synthetic_puppet_mdl(
            "materials/puppet.json",
            &verts,
            &[0, 1, 2],
            &bones,
            &[SyntheticMdlAnimation {
                id: 42,
                name: "Idle",
                mode: "mirror",
                fps: 30.0,
                frame_count: 1,
                bone_tracks: vec![vec![kf0, kf0], vec![kf1, kf1]],
            }],
        );

        let parsed = MdlFile::from_bytes(&bytes).expect("parse synthetic puppet MDL");
        assert_eq!(parsed.mdlv_version, 19);
        assert_eq!(parsed.submeshes.len(), 1);
        let sub = parsed.primary_submesh().unwrap();
        assert!(sub.is_skinned());
        assert_eq!(sub.material_path, "materials/puppet.json");
        assert_eq!(sub.vertices.len(), 3);
        assert_eq!(sub.indices, vec![0, 1, 2]);
        assert_eq!(sub.vertices[0].blend_indices, [0, 1, 0, 0]);
        assert!((sub.vertices[0].blend_weights[0] - 0.75).abs() < 1e-6);

        let skel = parsed.skeleton.expect("skeleton present");
        assert_eq!(skel.mdls_version, 2);
        assert_eq!(skel.bones.len(), 2);
        assert_eq!(skel.bones[0].parent, -1);
        assert_eq!(skel.bones[1].parent, 0);
        assert!((skel.bones[0].bind_local_matrix[12] - (-50.0)).abs() < 1e-6);
        let poses = skel.default_local_poses.expect("default poses present");
        assert!((poses[0][12] - 10.0).abs() < 1e-6);
        assert!((poses[1][12] - 15.0).abs() < 1e-6);

        assert_eq!(parsed.animations.len(), 1);
        let anim = &parsed.animations[0];
        assert_eq!(anim.id, 42);
        assert_eq!(anim.name, "Idle");
        assert_eq!(anim.mode, MdlAnimationMode::Mirror);
        assert_eq!(anim.bone_tracks.len(), 2);
        assert_eq!(anim.bone_tracks[1].len(), 2);
        assert!((anim.bone_tracks[1][0].rotation[2] - 0.1).abs() < 1e-6);
    }

    #[test]
    fn rejects_unknown_vertex_flags_and_bad_magic() {
        assert!(matches!(
            MdlFile::from_bytes(b"BADMAGIC\0"),
            Err(PkgError::UnsupportedMdlMagic { .. })
        ));

        let mut bad_flags = Vec::new();
        bad_flags.extend_from_slice(b"MDLV0019\0");
        bad_flags.extend_from_slice(&1u32.to_le_bytes());
        bad_flags.extend_from_slice(&1u32.to_le_bytes());
        bad_flags.extend_from_slice(&1u32.to_le_bytes());
        bad_flags.extend_from_slice(b"mat.json\0");
        bad_flags.extend_from_slice(&0u32.to_le_bytes());
        bad_flags.extend_from_slice(&[0u8; 24]); // aabb
        bad_flags.extend_from_slice(&0x0000_1001u32.to_le_bytes()); // unknown bit 0x1000
        assert!(matches!(
            MdlFile::from_bytes(&bad_flags),
            Err(PkgError::UnsupportedMdlVertexFlags {
                unknown_bits: 0x0000_1000,
                ..
            })
        ));
    }

    #[test]
    fn parses_legacy_mdlv0014_and_multi_submesh_mdlv0023_3d_models() {
        // 1. Legacy MDLV0014 with material_count=2 and vflags=0x0F (pos + normal + tangent + uv = 48 B)
        let mut v14 = Vec::new();
        let flags_3d =
            MDL_VFLAG_POSITION | MDL_VFLAG_NORMAL | MDL_VFLAG_TANGENT4 | MDL_VFLAG_TEXCOORD;
        v14.extend_from_slice(b"MDLV0014\0");
        v14.extend_from_slice(&flags_3d.to_le_bytes());
        v14.extend_from_slice(&2u32.to_le_bytes()); // material_count = 2
        v14.extend_from_slice(&1u32.to_le_bytes()); // submesh_count = 1
        v14.extend_from_slice(b"materials/primary.json\0");
        v14.extend_from_slice(b"materials/alt_skin.json\0");
        v14.extend_from_slice(&0u32.to_le_bytes()); // submesh_kind = 0
        v14.extend_from_slice(&(3u32 * 48).to_le_bytes());
        for i in 0..3 {
            let x = i as f32;
            for f in [x, 1.0, -2.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.25] {
                v14.extend_from_slice(&f.to_le_bytes());
            }
        }
        v14.extend_from_slice(&6u32.to_le_bytes());
        for idx in [0u16, 1, 2] {
            v14.extend_from_slice(&idx.to_le_bytes());
        }
        v14.push(0);

        let parsed14 = MdlFile::from_bytes(&v14).expect("parse MDLV0014");
        assert_eq!(parsed14.mdlv_version, 14);
        assert_eq!(parsed14.submeshes.len(), 1);
        assert_eq!(
            parsed14.submeshes[0].material_path,
            "materials/primary.json"
        );
        assert_eq!(parsed14.submeshes[0].vertices.len(), 3);
        assert_eq!(parsed14.submeshes[0].vertices[2].position, [2.0, 1.0, -2.0]);
        assert_eq!(parsed14.submeshes[0].vertices[2].normal, [0.0, 1.0, 0.0]);
        assert_eq!(parsed14.submeshes[0].indices, vec![0, 1, 2]);

        // 2. Modern MDLV0023 with 2 submeshes + 6-byte inter-submesh trailers
        let mut v23 = Vec::new();
        v23.extend_from_slice(b"MDLV0023\0");
        v23.extend_from_slice(&flags_3d.to_le_bytes());
        v23.extend_from_slice(&1u32.to_le_bytes());
        v23.extend_from_slice(&2u32.to_le_bytes());
        for mat in ["materials/head.json", "materials/headphones.json"] {
            v23.extend_from_slice(mat.as_bytes());
            v23.push(0);
            v23.extend_from_slice(&0u32.to_le_bytes());
            for f in [-1.0f32, -1.0, -1.0, 1.0, 1.0, 1.0] {
                v23.extend_from_slice(&f.to_le_bytes());
            }
            v23.extend_from_slice(&flags_3d.to_le_bytes());
            v23.extend_from_slice(&(3u32 * 48).to_le_bytes());
            for _ in 0..3 {
                for f in [
                    0.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0,
                ] {
                    v23.extend_from_slice(&f.to_le_bytes());
                }
            }
            v23.extend_from_slice(&6u32.to_le_bytes());
            for idx in [0u16, 1, 2] {
                v23.extend_from_slice(&idx.to_le_bytes());
            }
            v23.extend_from_slice(&[0u8; 6]); // MDLV0023 submesh trailer
        }
        v23.push(0);

        let parsed23 = MdlFile::from_bytes(&v23).expect("parse multi-submesh MDLV0023");
        assert_eq!(parsed23.mdlv_version, 23);
        assert_eq!(parsed23.submeshes.len(), 2);
        assert_eq!(parsed23.submeshes[0].material_path, "materials/head.json");
        assert_eq!(
            parsed23.submeshes[1].material_path,
            "materials/headphones.json"
        );
    }

    #[test]
    fn parses_mdlv0023_position4_morph_puppet_with_skeleton() {
        let vflags = MDL_VFLAG_POSITION4
            | MDL_VFLAG_NORMAL
            | MDL_VFLAG_TANGENT4
            | MDL_VFLAG_BLEND_INDICES
            | MDL_VFLAG_BLEND_WEIGHTS
            | MDL_VFLAG_TEXCOORD;
        assert_eq!(vflags, 0x0181_000E);

        let mut out = Vec::new();
        out.extend_from_slice(b"MDLV0023\0");
        out.extend_from_slice(&vflags.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // material_count
        out.extend_from_slice(&1u32.to_le_bytes()); // submesh_count
        out.extend_from_slice(b"materials/sl_puppet.json\0");
        out.extend_from_slice(&0u32.to_le_bytes()); // submesh_kind
        for _ in 0..6 {
            out.extend_from_slice(&0.0f32.to_le_bytes()); // aabb
        }
        out.extend_from_slice(&vflags.to_le_bytes());
        // 3 vertices * 84 bytes (vec4 pos + vec3 norm + vec4 tan + u32x4 idx + f32x4 w + vec2 uv)
        out.extend_from_slice(&(3u32 * 84).to_le_bytes());
        for i in 0..3 {
            let x = i as f32 * 10.0;
            for f in [x, 5.0, -1.0, 1.0] {
                out.extend_from_slice(&f.to_le_bytes()); // vec4 position
            }
            for f in [0.0f32, 0.0, 1.0] {
                out.extend_from_slice(&f.to_le_bytes()); // normal
            }
            for f in [1.0f32, 0.0, 0.0, 1.0] {
                out.extend_from_slice(&f.to_le_bytes()); // tangent4
            }
            for u in [0u32, 0, 0, 0] {
                out.extend_from_slice(&u.to_le_bytes()); // blend indices
            }
            for f in [1.0f32, 0.0, 0.0, 0.0] {
                out.extend_from_slice(&f.to_le_bytes()); // blend weights
            }
            for f in [0.25f32, 0.75] {
                out.extend_from_slice(&f.to_le_bytes()); // texcoord
            }
        }
        out.extend_from_slice(&6u32.to_le_bytes());
        for idx in [0u16, 1, 2] {
            out.extend_from_slice(&idx.to_le_bytes());
        }

        // Variable-length MDLV0023 morph-target payload before MDLS section.
        out.extend_from_slice(&[0xABu8; 37]);

        // MDLS0002 skeleton section after morph bytes.
        out.extend_from_slice(b"MDLS0002\0");
        let mdls_end_patch = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // 1 bone
        out.extend_from_slice(b"root\0");
        out.extend_from_slice(&1u32.to_le_bytes()); // flags
        out.extend_from_slice(&(-1i32).to_le_bytes()); // parent
        out.extend_from_slice(&64u32.to_le_bytes());
        for f in translation_mat4(12.0, -4.0, 0.0) {
            out.extend_from_slice(&f.to_le_bytes());
        }
        out.extend_from_slice(b"{}\0");
        out.extend_from_slice(&[0u8, 0u8, 0u8]); // no default pose
        let mdls_end = out.len() as u32;
        out[mdls_end_patch..mdls_end_patch + 4].copy_from_slice(&mdls_end.to_le_bytes());
        out.push(0);

        let parsed = MdlFile::from_bytes(&out).expect("parse MDLV0023 POSITION4 morph puppet");
        assert_eq!(parsed.mdlv_version, 23);
        let sub = parsed.primary_submesh().expect("primary submesh");
        assert!(sub.is_skinned());
        assert_eq!(sub.vertices.len(), 3);
        assert_eq!(sub.vertices[2].position, [20.0, 5.0, -1.0]);
        assert_eq!(sub.vertices[2].tex_coord, [0.25, 0.75]);
        let skel = parsed
            .skeleton
            .expect("skeleton found past MDLV0023 morph bytes");
        assert_eq!(skel.bones.len(), 1);
        assert_eq!(skel.bones[0].name, "root");
        assert!((skel.bones[0].bind_local_matrix[12] - 12.0).abs() < 1e-6);
    }

    #[test]
    fn parses_mdla0006_with_bone_alpha_morph_and_extra_tracks() {
        let mut out = build_synthetic_puppet_mdl(
            "materials/test.json",
            &[MdlVertex {
                position: [0.0, 0.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                tex_coord: [0.0, 0.0],
                tex_coord_extra: [0.0, 0.0],
                blend_indices: [0; 4],
                blend_weights: [1.0, 0.0, 0.0, 0.0],
            }],
            &[0, 0, 0],
            &[(
                -1,
                translation_mat4(0.0, 0.0, 0.0),
                translation_mat4(0.0, 0.0, 0.0),
            )],
            &[],
        );
        // Remove trailing NUL from `build_synthetic_puppet_mdl` (no MDLA) and append an MDLA0006 section.
        out.pop();
        out.extend_from_slice(b"MDLA0006\0");
        let end_patch = out.len();
        out.extend_from_slice(&0u32.to_le_bytes()); // section_end_offset placeholder
        out.extend_from_slice(&2u32.to_le_bytes()); // 2 clips

        for (clip_id, name, has_morph, has_extra, alpha_v1) in [
            (1678u32, "h", 1u8, 1u8, 0.7f32),
            (2078u32, "act", 0u8, 0u8, 0.25f32),
        ] {
            out.extend_from_slice(&clip_id.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // unk0
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            out.extend_from_slice(b"loop\0");
            out.extend_from_slice(&30.0f32.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes()); // frame_count = 1 (2 samples)
            out.extend_from_slice(&0u32.to_le_bytes()); // unk1
            out.extend_from_slice(&1u32.to_le_bytes()); // bone_track_count = 1
            // bone track 0: 2 keyframes * 36 bytes = 72 bytes
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&72u32.to_le_bytes());
            for kf in [
                [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
                [5.0, 0.0, 0.0, 0.0, 0.0, 0.2, 1.0, 1.0, 1.0],
            ] {
                for f in kf {
                    out.extend_from_slice(&f.to_le_bytes());
                }
            }
            out.extend_from_slice(&0u32.to_le_bytes()); // extra_track_count = 0
            // has_alpha = 1
            out.push(1);
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&8u32.to_le_bytes());
            out.extend_from_slice(&1.0f32.to_le_bytes());
            out.extend_from_slice(&alpha_v1.to_le_bytes());
            // has_morph
            out.push(has_morph);
            if has_morph != 0 {
                out.extend_from_slice(&1u32.to_le_bytes()); // morph_count = 1
                out.extend_from_slice(&0x1234_5678u32.to_le_bytes()); // hash
                out.extend_from_slice(&1u16.to_le_bytes()); // target_count = 1
                out.extend_from_slice(&0u16.to_le_bytes()); // target
                out.extend_from_slice(&8u32.to_le_bytes()); // len
                out.extend_from_slice(&[0u8; 8]);
            }
            // 24 reserved bytes + has_extra_bone_block
            out.extend_from_slice(&[0u8; 24]);
            out.push(has_extra);
            if has_extra != 0 {
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(&8u32.to_le_bytes());
                out.extend_from_slice(&[0u8; 8]);
            }
            // 4 trailing bytes
            out.extend_from_slice(&0u32.to_le_bytes());
        }

        let sec_end = out.len() as u32;
        out[end_patch..end_patch + 4].copy_from_slice(&sec_end.to_le_bytes());
        out.push(0);

        let parsed = MdlFile::from_bytes(&out).expect("parse MDLA0006 clips");
        assert_eq!(parsed.animations.len(), 2);
        assert_eq!(parsed.animations[0].id, 1678);
        assert_eq!(parsed.animations[0].bone_alpha_tracks.len(), 1);
        assert!((parsed.animations[0].bone_alpha_tracks[0][1] - 0.7).abs() < 1e-6);
        assert_eq!(parsed.animations[1].id, 2078);
        assert!((parsed.animations[1].bone_alpha_tracks[0][1] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn parses_mdat0001_attachments_before_mdla() {
        let mut out = build_synthetic_puppet_mdl(
            "materials/test.json",
            &[MdlVertex {
                position: [0.0, 0.0, 0.0],
                normal: [0.0, 0.0, 1.0],
                tangent: [1.0, 0.0, 0.0, 1.0],
                tex_coord: [0.0, 0.0],
                tex_coord_extra: [0.0, 0.0],
                blend_indices: [0; 4],
                blend_weights: [1.0, 0.0, 0.0, 0.0],
            }],
            &[0, 0, 0],
            &[
                (
                    -1,
                    translation_mat4(0.0, 0.0, 0.0),
                    translation_mat4(0.0, 0.0, 0.0),
                ),
                (
                    0,
                    translation_mat4(10.0, 200.0, 0.0),
                    translation_mat4(10.0, 200.0, 0.0),
                ),
            ],
            &[],
        );
        // Strip trailing NUL and append MDAT0001 with 2 attachments.
        out.pop();
        out.extend_from_slice(b"MDAT0001\0");
        let end_patch = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());

        for (bone_idx, name, tx, ty) in [
            (0u16, "Attachment", -0.15f32, -0.10f32),
            (1, "head", -32.5, 116.4),
        ] {
            out.extend_from_slice(&bone_idx.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            for f in translation_mat4(tx, ty, 0.0) {
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
        let sec_end = out.len() as u32;
        out[end_patch..end_patch + 4].copy_from_slice(&sec_end.to_le_bytes());
        out.push(0);

        let parsed = MdlFile::from_bytes(&out).expect("parse MDAT0001");
        assert_eq!(parsed.attachments.len(), 2);
        assert_eq!(parsed.attachments[0].bone_index, 0);
        assert_eq!(parsed.attachments[0].name, "Attachment");
        assert!((parsed.attachments[0].local_matrix[12] - (-0.15)).abs() < 1e-5);
        assert_eq!(parsed.attachments[1].bone_index, 1);
        assert_eq!(parsed.attachments[1].name, "head");
        assert!((parsed.attachments[1].local_matrix[12] - (-32.5)).abs() < 1e-5);
        assert!((parsed.attachments[1].local_matrix[13] - 116.4).abs() < 1e-5);
    }

    /// Rewrites the synthetic MDLV0019 puppet as an older version.
    fn as_older_version(bytes: &[u8], repeats_flags: bool, mdla: u8, trailer: usize) -> Vec<u8> {
        let mesh = bytes.iter().skip(21).position(|b| *b == 0).expect("path") + 21 + 1 + 4;
        let mut out = bytes[..mesh].to_vec();
        out[4..8].copy_from_slice(if repeats_flags { b"0016" } else { b"0014" });
        // The bounding box and, before MDLV0016, the vertex flags are missing.
        out.extend_from_slice(&bytes[if repeats_flags { mesh + 24 } else { mesh + 28 }..]);
        let shift = bytes.len() - out.len();
        for tag in [b"MDLS", b"MDLA"] {
            let at = out.windows(4).position(|w| w == tag).expect("section");
            let end = u32::from_le_bytes(out[at + 9..at + 13].try_into().expect("end"));
            out[at + 9..at + 13].copy_from_slice(&(end - shift as u32).to_le_bytes());
        }
        let at = out
            .windows(4)
            .position(|w| w == b"MDLA")
            .expect("animations");
        out[at + 7] = b'0' + mdla;
        // Only used with two equal clips: replace each 30-byte trailer.
        let end = u32::from_le_bytes(out[at + 9..at + 13].try_into().expect("end")) as usize;
        let clip = (end - at - 17) / 2;
        for start in [at + 17 + clip, at + 17] {
            out.drain(start + clip - 30 + trailer..start + clip);
        }
        let new_end = (end - 2 * (30 - trailer)) as u32;
        out[at + 9..at + 13].copy_from_slice(&new_end.to_le_bytes());
        out
    }

    #[test]
    fn reads_older_puppets_with_all_their_animations() {
        let vertex = MdlVertex {
            position: [1.0, 2.0, 0.0],
            normal: [0.0, 0.0, 1.0],
            tangent: [1.0, 0.0, 0.0, 1.0],
            tex_coord: [0.25, 0.75],
            tex_coord_extra: [0.0, 0.0],
            blend_indices: [0; 4],
            blend_weights: [1.0, 0.0, 0.0, 0.0],
        };
        let identity = translation_mat4(0.0, 0.0, 0.0);
        let clip = |id| SyntheticMdlAnimation {
            id,
            name: "a",
            mode: "loop",
            fps: 30.0,
            frame_count: 1,
            bone_tracks: vec![vec![
                MdlBoneKeyframe {
                    position: [id as f32, 0.0, 0.0],
                    rotation: [0.0; 3],
                    scale: [1.0; 3],
                };
                2
            ]],
        };
        let bytes = build_synthetic_puppet_mdl(
            "materials/a.json",
            &[vertex; 3],
            &[0, 1, 2],
            &[(-1, identity, identity)],
            &[clip(7), clip(9)],
        );
        for (repeats_flags, mdla, trailer) in [(true, 3, 5), (true, 4, 6), (false, 2, 0)] {
            let old = as_older_version(&bytes, repeats_flags, mdla, trailer);
            let mdl = MdlFile::from_bytes(&old).expect("older puppet");
            assert_eq!(mdl.submeshes[0].vertices.len(), 3);
            assert_eq!(mdl.submeshes[0].vertices[0].tex_coord, [0.25, 0.75]);
            let ids: Vec<u32> = mdl.animations.iter().map(|a| a.id).collect();
            assert_eq!(ids, [7, 9], "MDLA000{mdla}");
        }
    }

    /// `MDLA0006` section with clips that carry these morph targets.
    fn mdla6_section(clips: &[(u32, &[u16])], truncate: usize) -> Vec<u8> {
        let mut out = b"MDLA0006\0".to_vec();
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(clips.len() as u32).to_le_bytes());
        for (id, targets) in clips {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(b"clip\0loop\0");
            out.extend_from_slice(&30.0f32.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&[0; 12]); // unknown, no bone tracks, no extra tracks
            out.extend_from_slice(&[0, 1]); // no alpha, morphs
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&0x4323_062au32.to_le_bytes());
            out.extend_from_slice(&(targets.len() as u16).to_le_bytes());
            for target in *targets {
                out.extend_from_slice(&target.to_le_bytes());
                out.extend_from_slice(&8u32.to_le_bytes());
                out.extend_from_slice(&[0; 8]);
            }
            out.extend_from_slice(&[0; 29]);
        }
        let end = out.len() as u32;
        out[9..13].copy_from_slice(&end.to_le_bytes());
        out.truncate(out.len() - truncate);
        out
    }

    #[test]
    fn clips_with_several_morph_targets_keep_the_rest_in_step() {
        let clips: [(u32, &[u16]); 3] = [(5, &[0]), (6, &[1, 2]), (7, &[0])];
        let ids = |bytes: &[u8]| {
            let mut animations = Vec::new();
            let result = parse_mdla_section(&mut BinReader::new(bytes), &mut animations);
            let ids: Vec<u32> = animations.iter().map(|a| a.id).collect();
            (result.is_ok(), ids)
        };
        assert_eq!(ids(&mdla6_section(&clips, 0)), (true, vec![5, 6, 7]));
        // A damaged last clip leaves the others usable.
        assert_eq!(ids(&mdla6_section(&clips, 60)), (false, vec![5, 6]));
    }

    #[test]
    fn reads_morph_targets_and_the_vertices_that_use_them() {
        let mut out = b"MDMP0001\0".to_vec();
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0x4323_062au32.to_le_bytes());
        out.extend_from_slice(&127u32.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(b"Blink\0");
        out.extend_from_slice(&12u32.to_le_bytes());
        for v in [0i16, 0, 0, i16::MAX, -i16::MAX, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0xff, 0x7f, 0xff, 0x7f]);
        let mut reader = BinReader::new(&out);
        let morphs = parse_mdmp_section(&mut reader).expect("parse MDMP");
        assert_eq!(reader.remaining(), 0);
        assert_eq!(morphs.hash, 0x4323_062a);
        assert_eq!(morphs.targets[0].name, "Blink");
        assert_eq!(morphs.targets[0].offsets, [[0.0; 3], [127.0, -127.0, 0.0]]);

        // Entries are counted from 1; 0 marks a vertex that no target moves.
        let vertices: Vec<u8> = [[5.0, 6.0, 0.0, 0.0], [7.0, 8.0, 0.0, 2.0f32]]
            .iter()
            .flatten()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            unpack_morph_slots(&vertices, MDL_VFLAG_POSITION4, 16),
            [(1, 1)]
        );
    }

    #[test]
    fn finds_the_submesh_after_second_positions_and_parts() {
        let submesh = |out: &mut Vec<u8>, material: &str| {
            out.extend_from_slice(material.as_bytes());
            out.extend_from_slice(&[0; 1 + 4 + 24]); // end of the name, kind, bounds
            out.extend_from_slice(&MDL_VFLAG_POSITION.to_le_bytes());
            out.extend_from_slice(&12u32.to_le_bytes());
            out.extend_from_slice(&[0; 12]);
            out.extend_from_slice(&2u32.to_le_bytes());
            out.extend_from_slice(&[0; 2]);
        };
        let mut positions = vec![1u8, 1, 0, 0, 0, 12, 0, 0, 0];
        positions.extend_from_slice(&[7; 12]);
        let mut parts = vec![1u8, 16, 0, 0, 0];
        parts.extend_from_slice(&[7; 16]);
        for (version, trailer) in [
            (19, Vec::new()),
            (21, [positions.clone(), parts.clone()].concat()),
            (21, [vec![0], parts.clone()].concat()),
            (23, [positions, parts, vec![0; 4]].concat()),
            (23, vec![0; 6]),
        ] {
            let mut out = format!("MDLV{version:04}\0").into_bytes();
            out.extend_from_slice(&MDL_VFLAG_POSITION.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&2u32.to_le_bytes());
            submesh(&mut out, "materials/base.json");
            out.extend_from_slice(&trailer);
            submesh(&mut out, "materials/channels.json");
            let mdl = MdlFile::from_bytes(&out).expect("two submeshes");
            assert_eq!(mdl.submeshes[1].material_path, "materials/channels.json");
        }
    }
}
