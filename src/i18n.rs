//! UI language: Chinese or English (`UU_LANG=zh|en`, saved choice, or locale).
use std::sync::OnceLock;

static ENGLISH: OnceLock<bool> = OnceLock::new();

fn parse(value: &str) -> Option<bool> {
    let value = value.trim().to_ascii_lowercase();
    if value.starts_with("zh") {
        Some(false)
    } else if value.starts_with("en") {
        Some(true)
    } else {
        None
    }
}

fn saved_path() -> std::path::PathBuf {
    crate::config::path()
        .parent()
        .map_or_else(|| "language".into(), |dir| dir.join("language"))
}

fn detect() -> bool {
    if let Some(english) = std::env::var("UU_LANG").ok().as_deref().and_then(parse) {
        return english;
    }
    if let Some(english) = std::fs::read_to_string(saved_path()).ok().as_deref().and_then(parse) {
        return english;
    }
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
    !locale.is_some_and(|v| v.to_ascii_lowercase().starts_with("zh"))
}

pub fn english() -> bool {
    *ENGLISH.get_or_init(detect)
}

pub fn s(zh: &'static str, en: &'static str) -> &'static str {
    if english() { en } else { zh }
}

#[macro_export]
macro_rules! tr {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::i18n::english() { format!($en $(, $arg)*) } else { format!($zh $(, $arg)*) }
    };
}
