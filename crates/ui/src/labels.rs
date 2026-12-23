//! Names of wallpaper properties in the language of the interface.
//!
//! A `project.json` may give a key instead of a name. The words are in the wallpaper's own
//! `general.localization` or, for `ui_*` keys, in the `locale` folder of Wallpaper Engine.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;

use crate::ipc::strip_html_tags;

/// Texts of one language, by key.
pub type Texts = HashMap<String, Value>;

/// Finds the names of the properties of any wallpaper, for one language.
#[derive(Debug, Default)]
pub struct Labels {
    locale: String,
    /// Wallpaper Engine's own texts: first the language, then English.
    engine: Vec<Texts>,
}

impl Labels {
    /// Reads Wallpaper Engine's texts for `language` when its `assets` folder is in a full install.
    #[must_use]
    pub fn load(language: &str, we_assets: Option<&Path>) -> Self {
        let locale = we_locale(language);
        let mut engine = Vec::new();
        if let Some(dir) = we_assets.and_then(Path::parent).map(|d| d.join("locale")) {
            engine.extend(read_texts(&dir, &locale));
            if locale != "en-us" {
                engine.extend(read_texts(&dir, "en-us"));
            }
        }
        Self { locale, engine }
    }

    /// The name for `text`, which is a key or already a name. `own` holds the wallpaper's texts by
    /// locale.
    #[must_use]
    pub fn name(&self, text: &str, own: &HashMap<String, Texts>) -> String {
        let key = text.trim();
        let find = |texts: &Texts| {
            let name = strip_html_tags(texts.get(key)?.as_str()?);
            (!name.is_empty()).then_some(name)
        };
        let is_key = key.starts_with("ui_");
        own.get(&self.locale)
            .and_then(find)
            .or_else(|| own.get("en-us").and_then(find))
            .or_else(|| is_key.then(|| self.engine.iter().find_map(find)).flatten())
            .unwrap_or_else(|| {
                if is_key {
                    readable(key)
                } else {
                    strip_html_tags(text)
                }
            })
    }
}

/// Wallpaper Engine's name for a language of the interface.
fn we_locale(language: &str) -> String {
    match language {
        "es" => "es-es",
        "ar" => "ar-sa",
        "tr" => "tr-tr",
        "zh-CN" => "zh-chs",
        _ => "en-us",
    }
    .to_string()
}

fn read_texts(dir: &Path, locale: &str) -> Option<Texts> {
    let raw = std::fs::read_to_string(dir.join(format!("ui_{locale}.json"))).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

/// `ui_browse_properties_scheme_color` → `Scheme color`.
fn readable(key: &str) -> String {
    let words = ["ui_browse_properties_", "ui_editor_properties_", "ui_"]
        .iter()
        .find_map(|prefix| key.strip_prefix(prefix))
        .unwrap_or(key)
        .split('_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => key.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(pairs: &[(&str, &str)]) -> Texts {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), Value::from(*v)))
            .collect()
    }

    #[test]
    fn names_come_from_the_wallpaper_then_the_engine_then_the_key() {
        let labels = Labels {
            locale: we_locale("es"),
            engine: vec![texts(&[(
                "ui_browse_properties_scheme_color",
                "Color del tema",
            )])],
        };
        let own = HashMap::from([
            (
                "en-us".to_string(),
                texts(&[("ui_a", "<hr>Effects : Off<hr>"), ("ui_b", "English")]),
            ),
            ("es-es".to_string(), texts(&[("ui_b", "Español")])),
        ]);
        assert_eq!(labels.name("ui_a", &own), "Effects : Off");
        assert_eq!(labels.name("ui_b", &own), "Español");
        assert_eq!(
            labels.name("ui_browse_properties_scheme_color", &own),
            "Color del tema"
        );
        assert_eq!(
            labels.name("ui_browse_properties_car_body_color", &own),
            "Car body color"
        );
        assert_eq!(labels.name("<b>Rain</b> speed", &own), "Rain speed");
        assert_eq!(labels.name("ui_", &own), "ui_");
    }
}
