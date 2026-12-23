//! Clean-room parser for Wallpaper Engine `.pkg` containers (`PKGV0001`/`PKGV0002`)
//! and `.tex` texture files (`TEXV*`, `TEXI0001`, `TEXB0001`–`TEXB0004`, `TEXS*`).

pub mod dxt;
pub mod error;
pub mod mdl;
pub mod pkg;
mod reader;
pub mod tex;

pub use error::{PkgError, Result};
pub use mdl::{
    MDL_VFLAG_BLEND_INDICES, MDL_VFLAG_BLEND_WEIGHTS, MDL_VFLAG_NORMAL, MDL_VFLAG_POSITION,
    MDL_VFLAG_TANGENT4, MDL_VFLAG_TEXCOORD, MDL_VFLAG_TEXCOORD_VEC4, MdlAnimation,
    MdlAnimationMode, MdlAttachment, MdlBone, MdlBoneKeyframe, MdlFile, MdlMorphTarget,
    MdlMorphTrack, MdlMorphs, MdlSkeleton, MdlSubmesh, MdlVertex, SyntheticMdlAnimation,
    build_synthetic_puppet_mdl,
};
pub use pkg::{PkgArchive, PkgEntry, PkgVersion, build_synthetic_pkg, normalize_virtual_path};
pub use tex::{
    DecodedRgbaImage, TEX_FLAG_CLAMP_UVS, TEX_FLAG_IS_3D, TEX_FLAG_IS_GIF,
    TEX_FLAG_IS_VIDEO_TEXTURE, TEX_FLAG_NO_INTERPOLATION, TEX_FLAG_PLACEHOLDER, TEX_FLAG_SRGB,
    TexContainerVersion, TexFile, TexFormat, TexHeader, TexImage, TexMipmap, TexSpriteFrame,
    TexSpritesheet, build_synthetic_tex_v3,
};

/// Returns the crate identifier for smoke testing the workspace layout.
#[must_use]
pub const fn crate_name() -> &'static str {
    "frame-pkg"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_smoke_test() {
        assert_eq!(crate_name(), "frame-pkg");
    }
}
