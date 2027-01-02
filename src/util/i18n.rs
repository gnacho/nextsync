//! Internationalization: English source strings with embedded catalogs.
//!
//! The UI is written in English and translated through [`t`], which looks up
//! the active catalog and falls back to the source string itself. Each catalog
//! is generated from its gettext `po/<lang>.po` by `tools/gen-translations.py`
//! (compile-time embedded, no runtime catalog files and no extra dependencies,
//! the same zero-dep style as the rest of the crate).
//!
//! Locale detection mirrors `util/i18n.py`: `LANGUAGE` (colon-separated
//! list), then `LC_ALL`, `LC_MESSAGES` and `LANG`. The first recognized tag
//! selects its catalog; `en` selects the source strings and an unknown tag
//! keeps looking. A process-wide override ([`set_locale`]) wins over the
//! environment, which keeps deterministic tests and leaves room for a future
//! in-app language setting.

use std::cell::Cell;
use std::env;

#[path = "translations/cs.rs"]
mod cs;
#[path = "translations/de.rs"]
mod de;
#[path = "translations/es.rs"]
mod es;
#[path = "translations/fr.rs"]
mod fr;
#[path = "translations/it.rs"]
mod it;
#[path = "translations/ja.rs"]
mod ja;
#[path = "translations/nl.rs"]
mod nl;
#[path = "translations/pl.rs"]
mod pl;
#[path = "translations/pt_BR.rs"]
mod pt_br;
#[path = "translations/ru.rs"]
mod ru;
#[path = "translations/sv.rs"]
mod sv;
#[path = "translations/zh_CN.rs"]
mod zh_cn;

/// The selectable catalogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    /// Source strings, no translation.
    English,
    /// The embedded Spanish catalog.
    Spanish,
    /// The embedded German catalog.
    German,
    /// The embedded French catalog.
    French,
    /// The embedded Italian catalog.
    Italian,
    /// The embedded Brazilian Portuguese catalog.
    PortugueseBrazil,
    /// The embedded Russian catalog.
    Russian,
    /// The embedded Simplified Chinese catalog.
    ChineseSimplified,
    /// The embedded Japanese catalog.
    Japanese,
    /// The embedded Dutch catalog.
    Dutch,
    /// The embedded Polish catalog.
    Polish,
    /// The embedded Czech catalog.
    Czech,
    /// The embedded Swedish catalog.
    Swedish,
}

thread_local! {
    static OVERRIDE: Cell<Option<Locale>> = const { Cell::new(None) };
}

/// Set the active locale explicitly (overrides the environment).
pub fn set_locale(locale: Locale) {
    OVERRIDE.with(|cell| cell.set(Some(locale)));
}

/// Clear an explicit override and go back to environment detection.
pub fn reset_locale() {
    OVERRIDE.with(|cell| cell.set(None));
}

/// The locale `t` currently translates into.
pub fn locale() -> Locale {
    if let Some(locale) = OVERRIDE.with(Cell::get) {
        return locale;
    }
    requested_languages()
        .iter()
        .find_map(|language| locale_for(language))
        .unwrap_or(Locale::English)
}

/// Translate `msgid` into the active catalog, falling back to `msgid`.
pub fn t(msgid: &str) -> &str {
    match catalog_for(locale()) {
        Some(catalog) => lookup(catalog, msgid).unwrap_or(msgid),
        None => msgid,
    }
}

/// The catalog for a locale, or `None` for the English source strings.
fn catalog_for(locale: Locale) -> Option<&'static [(&'static str, &'static str)]> {
    match locale {
        Locale::English => None,
        Locale::Spanish => Some(es::CATALOG),
        Locale::German => Some(de::CATALOG),
        Locale::French => Some(fr::CATALOG),
        Locale::Italian => Some(it::CATALOG),
        Locale::PortugueseBrazil => Some(pt_br::CATALOG),
        Locale::Russian => Some(ru::CATALOG),
        Locale::ChineseSimplified => Some(zh_cn::CATALOG),
        Locale::Japanese => Some(ja::CATALOG),
        Locale::Dutch => Some(nl::CATALOG),
        Locale::Polish => Some(pl::CATALOG),
        Locale::Czech => Some(cs::CATALOG),
        Locale::Swedish => Some(sv::CATALOG),
    }
}

/// Pick the singular or plural form of a counted message (issue #247).
///
/// The catalog is a flat map with no plural rules, so every counted message
/// ships two English msgids and their two translations and the caller passes
/// both already resolved through [`t`].
pub fn plural(count: u64, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 {
        one
    } else {
        many
    }
}

/// Binary-search a sorted catalog.
fn lookup(catalog: &'static [(&'static str, &'static str)], msgid: &str) -> Option<&'static str> {
    catalog
        .binary_search_by(|(key, _)| (*key).cmp(msgid))
        .ok()
        .map(|index| catalog[index].1)
}

/// Map a language tag (`de_DE.UTF-8`, `pt-BR`, ...) to a catalog.
fn locale_for(language: &str) -> Option<Locale> {
    let tag = language
        .split('.')
        .next()
        .unwrap_or_default()
        .split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .replace('-', "_");
    let mut parts = tag.split('_');
    let primary = parts.next().unwrap_or_default();
    match primary {
        "en" => Some(Locale::English),
        "es" => Some(Locale::Spanish),
        "de" => Some(Locale::German),
        "fr" => Some(Locale::French),
        "it" => Some(Locale::Italian),
        "pt" => Some(Locale::PortugueseBrazil),
        "ru" => Some(Locale::Russian),
        "nl" => Some(Locale::Dutch),
        "pl" => Some(Locale::Polish),
        "cs" => Some(Locale::Czech),
        "sv" => Some(Locale::Swedish),
        "ja" => Some(Locale::Japanese),
        "zh" => {
            let traditional = parts.any(|part| matches!(part, "tw" | "hk" | "mo" | "hant"));
            if traditional {
                None
            } else {
                Some(Locale::ChineseSimplified)
            }
        }
        _ => None,
    }
}

/// The requested language list, mirroring `_requested_languages` in the
/// Python: `LANGUAGE` (colon-separated) first, then the first of
/// `LC_ALL`/`LC_MESSAGES`/`LANG`.
fn requested_languages() -> Vec<String> {
    if let Some(value) = non_empty_env("LANGUAGE") {
        return value.split(':').map(str::to_string).collect();
    }
    for variable in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(value) = non_empty_env(variable) {
            return vec![value];
        }
    }
    Vec::new()
}

fn non_empty_env(variable: &str) -> Option<String> {
    let value = env::var(variable).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "C" || trimmed == "POSIX" {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRANSLATED_LOCALES: [Locale; 12] = [
        Locale::Spanish,
        Locale::German,
        Locale::French,
        Locale::Italian,
        Locale::PortugueseBrazil,
        Locale::Russian,
        Locale::ChineseSimplified,
        Locale::Japanese,
        Locale::Dutch,
        Locale::Polish,
        Locale::Czech,
        Locale::Swedish,
    ];

    /// `t` with an override set is deterministic regardless of the ambient
    /// environment, so these tests need no environment lock.
    #[test]
    fn english_is_the_identity() {
        set_locale(Locale::English);
        assert_eq!(t("Synchronizing…"), "Synchronizing…");
        assert_eq!(t("untranslated string"), "untranslated string");
        reset_locale();
    }

    #[test]
    fn spanish_translates_known_strings() {
        set_locale(Locale::Spanish);
        assert_eq!(t("Synchronizing…"), "Sincronizando…");
        assert_eq!(
            t("Start NextSync when I sign in"),
            "Iniciar NextSync al iniciar sesión"
        );
        reset_locale();
    }

    #[test]
    fn spanish_falls_back_to_the_source_for_unknown_strings() {
        set_locale(Locale::Spanish);
        assert_eq!(t("not in the catalog"), "not in the catalog");
        reset_locale();
    }

    #[test]
    fn locale_codes_select_each_catalog() {
        let cases = [
            ("es", Locale::Spanish),
            ("es_ES.UTF-8", Locale::Spanish),
            ("es-AR", Locale::Spanish),
            ("de", Locale::German),
            ("de_DE.UTF-8", Locale::German),
            ("fr_FR.UTF-8", Locale::French),
            ("it_IT", Locale::Italian),
            ("pt_BR.UTF-8", Locale::PortugueseBrazil),
            ("pt-PT", Locale::PortugueseBrazil),
            ("ru_RU.UTF-8", Locale::Russian),
            ("zh_CN.UTF-8", Locale::ChineseSimplified),
            ("zh-Hans", Locale::ChineseSimplified),
            ("ja_JP.UTF-8", Locale::Japanese),
            ("nl_NL.UTF-8", Locale::Dutch),
            ("pl_PL.UTF-8", Locale::Polish),
            ("cs_CZ.UTF-8", Locale::Czech),
            ("sv_SE.UTF-8", Locale::Swedish),
            ("en_US.UTF-8", Locale::English),
        ];
        for (language, expected) in cases {
            assert_eq!(locale_for(language), Some(expected), "{language}");
        }
        for language in ["C", "POSIX", "gl", "", "zh_TW.UTF-8", "zh-Hant"] {
            assert_eq!(locale_for(language), None, "{language}");
        }
    }

    #[test]
    fn every_catalog_entry_round_trips_through_lookup() {
        for locale in TRANSLATED_LOCALES {
            let catalog = catalog_for(locale).expect("translated locale has a catalog");
            assert!(!catalog.is_empty(), "{locale:?} catalog must not be empty");
            set_locale(locale);
            for (key, value) in catalog {
                assert_eq!(t(key), *value, "{locale:?}: {key}");
            }
            reset_locale();
        }
    }

    /// Issue #57: every `t("...")` literal in the crate must have a
    /// non-empty translation in every embedded catalog, so no user silently
    /// falls back to English.
    #[test]
    fn every_translatable_literal_has_a_translation_in_every_catalog() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        // The two deliberate fallback fixtures in this module's tests.
        let allowed = ["untranslated string", "not in the catalog"];
        let mut scanned = 0usize;
        let mut missing: Vec<String> = Vec::new();

        let mut files = Vec::new();
        let mut stack = vec![manifest.join("src")];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    files.push(path);
                }
            }
        }
        files.sort();
        assert!(!files.is_empty(), "the source tree must be found");

        for path in &files {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            // Doc and line comments may quote `t(...)` call shapes; drop
            // whole-line comments so they are not scanned as call sites.
            let text: String = text
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            for message in extract_translatable_literals(&text) {
                if message.is_empty() || allowed.contains(&message.as_str()) {
                    continue;
                }
                scanned += 1;
                for locale in TRANSLATED_LOCALES {
                    let catalog = catalog_for(locale).expect("translated locale has a catalog");
                    let translated = catalog
                        .iter()
                        .any(|(key, value)| *key == message && !value.is_empty());
                    if !translated {
                        missing.push(format!("{locale:?}: {}: {message:?}", path.display()));
                    }
                }
            }
        }
        assert!(
            scanned > 300,
            "the scan must cover the whole crate (only {scanned} literals found)"
        );
        assert!(
            missing.is_empty(),
            "missing translations:\n{}",
            missing.join("\n")
        );
    }

    /// Extract the string literals passed to `t(...)` calls: one or more
    /// adjacent Rust string literals (implicit concatenation) between the
    /// opening parenthesis and the following `,` or `)`.
    fn extract_translatable_literals(text: &str) -> Vec<String> {
        fn is_ident(byte: u8) -> bool {
            byte.is_ascii_alphanumeric() || byte == b'_'
        }
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'('
                && i > 0
                && bytes[i - 1] == b't'
                && (i == 1 || !is_ident(bytes[i - 2]))
            {
                let mut cursor = i + 1;
                let mut message = String::new();
                let mut matched = false;
                loop {
                    // Skip whitespace between/around the literals.
                    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                        cursor += 1;
                    }
                    if cursor < bytes.len() && bytes[cursor] == b'"' {
                        cursor += 1;
                        let mut literal = String::new();
                        let mut closed = false;
                        while cursor < bytes.len() {
                            match bytes[cursor] {
                                b'\\' if cursor + 1 < bytes.len() => {
                                    let escaped = bytes[cursor + 1];
                                    if escaped == b'\n' {
                                        // Rust line continuation: swallow the
                                        // newline and the following whitespace.
                                        cursor += 2;
                                        while cursor < bytes.len()
                                            && bytes[cursor].is_ascii_whitespace()
                                        {
                                            cursor += 1;
                                        }
                                    } else {
                                        literal.push(match escaped {
                                            b'n' => '\n',
                                            b't' => '\t',
                                            b'r' => '\r',
                                            other => other as char,
                                        });
                                        cursor += 2;
                                    }
                                }
                                b'"' => {
                                    cursor += 1;
                                    closed = true;
                                    break;
                                }
                                _ => {
                                    // Advance over one full UTF-8 scalar.
                                    let start = cursor;
                                    cursor += 1;
                                    while cursor < bytes.len() && bytes[cursor] & 0xC0 == 0x80 {
                                        cursor += 1;
                                    }
                                    literal.push_str(&text[start..cursor]);
                                }
                            }
                        }
                        if !closed {
                            break;
                        }
                        message.push_str(&literal);
                        matched = true;
                    } else {
                        break;
                    }
                }
                if matched
                    && cursor < bytes.len()
                    && (bytes[cursor] == b',' || bytes[cursor] == b')')
                {
                    out.push(message);
                }
                i = cursor.max(i + 1);
            } else {
                i += 1;
            }
        }
        out
    }

    #[test]
    fn environment_detection_selects_spanish() {
        let _env = crate::util::test_env::lock();
        let language = env::var_os("LANGUAGE");
        let lang = env::var_os("LANG");
        env::set_var("LANGUAGE", "es_ES.UTF-8:en");
        reset_locale();
        assert_eq!(locale(), Locale::Spanish);
        env::set_var("LANGUAGE", "en:de");
        assert_eq!(locale(), Locale::English);
        env::set_var("LANGUAGE", "fr_FR.UTF-8:es");
        assert_eq!(locale(), Locale::French);
        env::remove_var("LANGUAGE");
        env::set_var("LANG", "en_US.UTF-8");
        assert_eq!(locale(), Locale::English);
        match language {
            Some(value) => env::set_var("LANGUAGE", value),
            None => env::remove_var("LANGUAGE"),
        }
        match lang {
            Some(value) => env::set_var("LANG", value),
            None => env::remove_var("LANG"),
        }
    }

    /// Issue #406: messages that are translated where they are shown, not
    /// where they are written, need their entries too.
    #[test]
    fn errors_translated_later_have_entries_in_every_catalog() {
        let sources = [
            include_str!("../storage/config.rs"),
            include_str!("../core/delete_guard.rs"),
            include_str!("../ui/settings.rs"),
        ];
        let mut messages = Vec::new();
        for source in sources {
            let source = source.split("#[cfg(test)]\nmod ").next().unwrap();
            for (opening, end) in [
                ("ConfigError::new(", "\""),
                ("file_error(", "\""),
                ("const MESSAGE_", "\";"),
            ] {
                for part in source.split(opening).skip(1) {
                    let part = part.trim_start();
                    let part = match opening {
                        "const MESSAGE_" => part.split_once('"').map_or("", |(_, rest)| rest),
                        _ => match part.strip_prefix('"') {
                            Some(rest) => rest,
                            None => continue,
                        },
                    };
                    messages.push(part.split(end).next().unwrap().to_string());
                }
            }
        }
        assert!(messages.len() > 25, "{messages:?}");
        for locale in TRANSLATED_LOCALES {
            let catalog = catalog_for(locale).unwrap();
            for message in &messages {
                assert!(
                    catalog.iter().any(|(key, _)| key == message),
                    "{locale:?}: {message:?}"
                );
            }
        }
    }
}
