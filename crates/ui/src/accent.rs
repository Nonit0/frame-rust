//! Accent color palette derived from the system theme.

use serde::Serialize;

/// Windows system accent color palette adapted for dark-mode WinUI 3 readability.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsAccentPalette {
    /// Primary dark-mode accent hex (e.g. `#60cdff`).
    pub base: String,
    /// Hover / pressed accent hex.
    pub hover: String,
    /// Subtle translucent background tint (`rgba(...)`).
    pub subtle: String,
    /// High-contrast foreground text color on filled accent buttons (`#0b0b0b` or `#ffffff`).
    pub text_on_accent: String,
}

impl Default for WindowsAccentPalette {
    /// Windows 11's signature sky accent.
    fn default() -> Self {
        Self {
            base: "#60cdff".to_string(),
            hover: "#7ad6ff".to_string(),
            subtle: "rgba(96, 205, 255, 0.14)".to_string(),
            text_on_accent: "#081018".to_string(),
        }
    }
}

/// Builds a palette from a system color with components in `0.0..=255.0`, or `None` for muddy
/// near-gray or near-black colors that would leave the dark UI without contrast.
pub(crate) fn accent_from_rgb(r: f32, g: f32, b: f32) -> Option<WindowsAccentPalette> {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    (max_c - min_c >= 24.0 && max_c >= 48.0).then(|| build_dark_mode_accent(r, g, b))
}

fn build_dark_mode_accent(r: f32, g: f32, b: f32) -> WindowsAccentPalette {
    // Lift dark-mode accent luminance toward WinUI 3's `SystemAccentColorLight2` (~0.62–0.78).
    let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
    let lift = if luma < 0.58 {
        ((0.64 - luma) / (1.0 - luma).max(0.05)).clamp(0.0, 0.55)
    } else {
        0.0
    };
    let lr = (r + (255.0 - r) * lift).round().clamp(0.0, 255.0) as u8;
    let lg = (g + (255.0 - g) * lift).round().clamp(0.0, 255.0) as u8;
    let lb = (b + (255.0 - b) * lift).round().clamp(0.0, 255.0) as u8;

    let hr = (lr as f32 + (255.0 - lr as f32) * 0.14).round().min(255.0) as u8;
    let hg = (lg as f32 + (255.0 - lg as f32) * 0.14).round().min(255.0) as u8;
    let hb = (lb as f32 + (255.0 - lb as f32) * 0.14).round().min(255.0) as u8;

    let final_luma = (0.2126 * lr as f32 + 0.7152 * lg as f32 + 0.0722 * lb as f32) / 255.0;
    let text_on_accent = if final_luma > 0.52 {
        "#0b0d10".to_string()
    } else {
        "#ffffff".to_string()
    };

    WindowsAccentPalette {
        base: format!("#{lr:02x}{lg:02x}{lb:02x}"),
        hover: format!("#{hr:02x}{hg:02x}{hb:02x}"),
        subtle: format!("rgba({lr}, {lg}, {lb}, 0.15)"),
        text_on_accent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_readable_dark_mode_accent_palette() {
        let p = accent_from_rgb(0.0, 120.0, 212.0).expect("vivid color");
        assert!(p.base.starts_with('#') && p.base.len() == 7);
        assert!(p.hover.starts_with('#') && p.hover.len() == 7);
        assert!(p.subtle.starts_with("rgba("));
        assert!(accent_from_rgb(60.0, 60.0, 62.0).is_none());
    }
}
