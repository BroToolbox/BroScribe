//! Links BroScribe's app icon on Windows MSVC and validates + compiles the
//! UI locale catalogues (`locales/*.json`) into typed keys at build time.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::Path;

use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};

const MASTER_LOCALE: &str = "en-US";
const LOCALES: &[(&str, &str)] = &[
    ("en-US", "Locale::EnUs"),
    ("pt-BR", "Locale::PtBr"),
    ("fr-FR", "Locale::FrFr"),
];

fn main() {
    let target = |key: &str| std::env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") == "windows" && target("CARGO_CFG_TARGET_ENV") == "msvc" {
        let res = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("brand")
            .join("windows")
            .join("BroScribe.res");
        println!("cargo:rerun-if-changed={}", res.display());
        // MSVC's linker takes a compiled resource file as an input.
        println!("cargo:rustc-link-arg-bins={}", res.display());
        // The GPUI recording panel's first draw needs more than the default
        // MSVC main-thread stack in unoptimized Windows builds.
        println!("cargo:rustc-link-arg-bin=broscribe-app=/STACK:8388608");
    }

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=locales");
    for (tag, _) in LOCALES {
        println!("cargo:rerun-if-changed=locales/{tag}.json");
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let locales_dir = manifest_dir.join("locales");
    let catalogs: Vec<(&str, &str, BTreeMap<String, CatalogValue>)> = LOCALES
        .iter()
        .map(|(tag, variant)| {
            let path = locales_dir.join(format!("{tag}.json"));
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let mut deserializer = serde_json::Deserializer::from_str(&raw);
            let parsed = CatalogMap::deserialize(&mut deserializer)
                .unwrap_or_else(|e| panic!("invalid locale catalog {}: {e}", path.display()));
            deserializer
                .end()
                .unwrap_or_else(|e| panic!("trailing data in {}: {e}", path.display()));
            (*tag, *variant, parsed.0)
        })
        .collect();

    validate_catalogs(&catalogs);

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR missing");
    let out_path = Path::new(&out_dir).join("i18n_catalog.rs");
    let generated = generate_rust(&catalogs);
    std::fs::write(&out_path, generated)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", out_path.display()));
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CatalogValue {
    Plain(String),
    Plural { one: String, other: String },
    HostCased { mac: String, other: String },
}

struct CatalogMap(BTreeMap<String, CatalogValue>);

impl<'de> Deserialize<'de> for CatalogMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RootVisitor;
        impl<'de> Visitor<'de> for RootVisitor {
            type Value = CatalogMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object mapping locale keys to strings or structured entries")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, CatalogValue>()? {
                    if entries.insert(key.clone(), value).is_some() {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate catalog key {key:?}"
                        )));
                    }
                }
                Ok(CatalogMap(entries))
            }
        }

        deserializer.deserialize_map(RootVisitor)
    }
}

impl<'de> Deserialize<'de> for CatalogValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;
        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = CatalogValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "a non-empty string, a {\"one\",\"other\"} plural object, or a {\"mac\",\"other\"} host-cased object",
                )
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v.is_empty() {
                    return Err(E::custom("catalog entry string must not be empty"));
                }
                Ok(CatalogValue::Plain(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                if v.is_empty() {
                    return Err(E::custom("catalog entry string must not be empty"));
                }
                Ok(CatalogValue::Plain(v))
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = BTreeMap::new();
                while let Some((k, v)) = map.next_entry::<String, String>()? {
                    if v.is_empty() {
                        return Err(serde::de::Error::custom(format!(
                            "catalog field {k:?} must not be empty"
                        )));
                    }
                    if fields.insert(k.clone(), v).is_some() {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate object field {k:?}"
                        )));
                    }
                }
                let keys: Vec<&str> = fields.keys().map(String::as_str).collect();
                match keys.as_slice() {
                    ["one", "other"] => Ok(CatalogValue::Plural {
                        one: fields.remove("one").expect("checked key"),
                        other: fields.remove("other").expect("checked key"),
                    }),
                    ["mac", "other"] => Ok(CatalogValue::HostCased {
                        mac: fields.remove("mac").expect("checked key"),
                        other: fields.remove("other").expect("checked key"),
                    }),
                    _ => Err(serde::de::Error::custom(format!(
                        "structured entry must have keys [\"one\", \"other\"] or [\"mac\", \"other\"], found {keys:?}"
                    ))),
                }
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

fn validate_key_format(key: &str) -> String {
    assert!(!key.is_empty(), "empty catalog key is not allowed");
    let mut variant = String::new();
    for dot_part in key.split('.') {
        assert!(
            !dot_part.is_empty()
                && dot_part.starts_with(|c: char| c.is_ascii_lowercase())
                && dot_part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "invalid catalog key segment {dot_part:?} in {key:?}"
        );
        for word in dot_part.split('_') {
            assert!(!word.is_empty(), "empty underscore segment in key {key:?}");
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                variant.push(first.to_ascii_uppercase());
                variant.extend(chars);
            }
        }
    }
    variant
}

fn parse_placeholders(text: &str) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    continue;
                }
                let mut name = String::new();
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '}' {
                        closed = true;
                        break;
                    }
                    if inner == '{' {
                        return Err(format!("nested '{{' inside placeholder in {text:?}"));
                    }
                    name.push(inner);
                }
                if !closed {
                    return Err(format!("unclosed '{{' placeholder in {text:?}"));
                }
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(format!("invalid placeholder {{{name}}} in {text:?}"));
                }
                out.insert(name);
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    continue;
                }
                return Err(format!("unmatched '}}' in {text:?}"));
            }
            _ => {}
        }
    }
    Ok(out)
}

fn validate_catalogs(catalogs: &[(&str, &str, BTreeMap<String, CatalogValue>)]) {
    let (_, _, master) = catalogs
        .iter()
        .find(|(tag, _, _)| *tag == MASTER_LOCALE)
        .expect("en-US master locale must exist");

    let mut seen_variants = BTreeMap::new();
    for key in master.keys() {
        let variant = validate_key_format(key);
        if let Some(prev) = seen_variants.insert(variant.clone(), key.as_str()) {
            panic!("catalog keys {prev:?} and {key:?} both map to enum variant {variant}");
        }
    }

    for (tag, _, entries) in catalogs {
        let missing: Vec<_> = master
            .keys()
            .filter(|k| !entries.contains_key(*k))
            .cloned()
            .collect();
        let extra: Vec<_> = entries
            .keys()
            .filter(|k| !master.contains_key(*k))
            .cloned()
            .collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "key parity mismatch for {tag}.json: missing={missing:?}, extra={extra:?}"
        );
    }

    for (key, master_value) in master {
        match master_value {
            CatalogValue::Plain(master_text) => {
                let expected_ph = parse_placeholders(master_text)
                    .unwrap_or_else(|e| panic!("{MASTER_LOCALE} key {key:?}: {e}"));
                for (tag, _, entries) in catalogs {
                    match &entries[key] {
                        CatalogValue::Plain(text) => {
                            let ph = parse_placeholders(text)
                                .unwrap_or_else(|e| panic!("{tag} key {key:?}: {e}"));
                            assert_eq!(
                                ph, expected_ph,
                                "placeholder mismatch on {tag} key {key:?}: got {ph:?}, expected {expected_ph:?}"
                            );
                        }
                        other => panic!(
                            "kind mismatch on {tag} key {key:?}: expected plain string, got {other:?}"
                        ),
                    }
                }
            }
            CatalogValue::HostCased { mac, other } => {
                assert_ne!(
                    mac, other,
                    "{MASTER_LOCALE} host-cased key {key:?} has identical mac and other forms ({mac:?}); use a plain string instead"
                );
                let mac_ph = parse_placeholders(mac)
                    .unwrap_or_else(|e| panic!("{MASTER_LOCALE} key {key:?}.mac: {e}"));
                let other_ph = parse_placeholders(other)
                    .unwrap_or_else(|e| panic!("{MASTER_LOCALE} key {key:?}.other: {e}"));
                assert_eq!(
                    mac_ph, other_ph,
                    "{MASTER_LOCALE} key {key:?}: mac and other placeholders differ"
                );
                for (tag, _, entries) in catalogs {
                    match &entries[key] {
                        CatalogValue::Plain(text) => {
                            let ph = parse_placeholders(text)
                                .unwrap_or_else(|e| panic!("{tag} key {key:?}: {e}"));
                            assert_eq!(
                                ph, mac_ph,
                                "placeholder mismatch on {tag} key {key:?}: got {ph:?}, expected {mac_ph:?}"
                            );
                        }
                        CatalogValue::HostCased {
                            mac: loc_mac,
                            other: loc_other,
                        } => {
                            assert_ne!(
                                loc_mac, loc_other,
                                "{tag} host-cased key {key:?} has identical mac and other forms ({loc_mac:?}); use a plain string instead"
                            );
                            for (form, text) in [("mac", loc_mac), ("other", loc_other)] {
                                let ph = parse_placeholders(text)
                                    .unwrap_or_else(|e| panic!("{tag} key {key:?}.{form}: {e}"));
                                assert_eq!(
                                    ph, mac_ph,
                                    "placeholder mismatch on {tag} key {key:?}.{form}"
                                );
                            }
                        }
                        CatalogValue::Plural { .. } => {
                            panic!(
                                "kind mismatch on {tag} key {key:?}: expected string or host-cased object, got plural"
                            );
                        }
                    }
                }
            }
            CatalogValue::Plural { one, other } => {
                let expected_other_ph = parse_placeholders(other)
                    .unwrap_or_else(|e| panic!("{MASTER_LOCALE} key {key:?}.other: {e}"));
                let one_ph = parse_placeholders(one)
                    .unwrap_or_else(|e| panic!("{MASTER_LOCALE} key {key:?}.one: {e}"));
                assert!(
                    one_ph.is_subset(&expected_other_ph),
                    "{MASTER_LOCALE} key {key:?}.one uses placeholders {one_ph:?} not in .other ({expected_other_ph:?})"
                );
                for (tag, _, entries) in catalogs {
                    match &entries[key] {
                        CatalogValue::Plural {
                            one: loc_one,
                            other: loc_other,
                        } => {
                            let loc_other_ph = parse_placeholders(loc_other)
                                .unwrap_or_else(|e| panic!("{tag} key {key:?}.other: {e}"));
                            assert_eq!(
                                loc_other_ph, expected_other_ph,
                                "placeholder mismatch on {tag} key {key:?}.other: got {loc_other_ph:?}, expected {expected_other_ph:?}"
                            );
                            let loc_one_ph = parse_placeholders(loc_one)
                                .unwrap_or_else(|e| panic!("{tag} key {key:?}.one: {e}"));
                            assert!(
                                loc_one_ph.is_subset(&loc_other_ph),
                                "{tag} key {key:?}.one uses placeholders {loc_one_ph:?} not in .other ({loc_other_ph:?})"
                            );
                            if *tag == "fr-FR" && expected_other_ph.contains("n") {
                                assert!(
                                    loc_one_ph.contains("n"),
                                    "fr-FR key {key:?}.one must retain {{n}} because PluralForm::One handles both 0 and 1"
                                );
                            }
                        }
                        other => panic!(
                            "kind mismatch on {tag} key {key:?}: expected plural object, got {other:?}"
                        ),
                    }
                }
            }
        }
    }
}

fn rust_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || c == '\u{00a0}' => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn generate_rust(catalogs: &[(&str, &str, BTreeMap<String, CatalogValue>)]) -> String {
    let (_, _, master) = catalogs
        .iter()
        .find(|(tag, _, _)| *tag == MASTER_LOCALE)
        .expect("en-US master locale must exist");

    let mut plain_keys = Vec::new();
    let mut plural_keys = Vec::new();
    let mut menu_keys = Vec::new();

    for (key, value) in master {
        let variant = validate_key_format(key);
        match value {
            CatalogValue::Plain(_) => plain_keys.push((key.as_str(), variant)),
            CatalogValue::Plural { .. } => plural_keys.push((key.as_str(), variant)),
            CatalogValue::HostCased { .. } => menu_keys.push((key.as_str(), variant)),
        }
    }

    let mut code = String::new();
    code.push_str("// @generated by crates/broscribe-app/build.rs from locales/*.json.\n\n");

    write_key_enum(&mut code, "Key", &plain_keys);
    write_key_enum(&mut code, "PluralKey", &plural_keys);
    write_key_enum(&mut code, "MenuKey", &menu_keys);

    // t_in
    code.push_str("/// Looks up a plain translated string in the specified locale.\n");
    code.push_str("pub fn t_in(locale: Locale, key: Key) -> &'static str {\n");
    code.push_str("    match (locale, key) {\n");
    for (_, locale_expr, entries) in catalogs {
        for (key, variant) in &plain_keys {
            if let CatalogValue::Plain(text) = &entries[*key] {
                let _ = writeln!(
                    code,
                    "        ({locale_expr}, Key::{variant}) => {},",
                    rust_str(text)
                );
            }
        }
    }
    code.push_str("    }\n}\n\n");

    // t_menu_in
    code.push_str("/// Looks up a host-cased menu label (`mac_title_case` on macOS, sentence case elsewhere in `en-US`).\n");
    code.push_str(
        "pub fn t_menu_in(locale: Locale, key: MenuKey, mac_title_case: bool) -> &'static str {\n",
    );
    code.push_str("    match (locale, key, mac_title_case) {\n");
    for (_, locale_expr, entries) in catalogs {
        for (key, variant) in &menu_keys {
            match &entries[*key] {
                CatalogValue::HostCased { mac, other } => {
                    let _ = writeln!(
                        code,
                        "        ({locale_expr}, MenuKey::{variant}, true) => {},",
                        rust_str(mac)
                    );
                    let _ = writeln!(
                        code,
                        "        ({locale_expr}, MenuKey::{variant}, false) => {},",
                        rust_str(other)
                    );
                }
                CatalogValue::Plain(text) => {
                    let _ = writeln!(
                        code,
                        "        ({locale_expr}, MenuKey::{variant}, _) => {},",
                        rust_str(text)
                    );
                }
                CatalogValue::Plural { .. } => unreachable!("validated non-plural"),
            }
        }
    }
    code.push_str("    }\n}\n\n");

    // plural_template_in
    code.push_str("/// Looks up the plural template for the given locale and plural category.\n");
    code.push_str("pub fn plural_template_in(locale: Locale, key: PluralKey, form: PluralForm) -> &'static str {\n");
    code.push_str("    match (locale, key, form) {\n");
    for (_, locale_expr, entries) in catalogs {
        for (key, variant) in &plural_keys {
            if let CatalogValue::Plural { one, other } = &entries[*key] {
                let _ = writeln!(
                    code,
                    "        ({locale_expr}, PluralKey::{variant}, PluralForm::One) => {},",
                    rust_str(one)
                );
                let _ = writeln!(
                    code,
                    "        ({locale_expr}, PluralKey::{variant}, PluralForm::Other) => {},",
                    rust_str(other)
                );
            }
        }
    }
    code.push_str("    }\n}\n\n");

    // ALL_ENTRIES for copy gate verification across every locale and variant
    code.push_str("/// A single catalog string entry exposed for automated copy gates.\n");
    code.push_str("#[cfg(test)]\n");
    code.push_str("#[derive(Clone, Copy, Debug)]\n");
    code.push_str("pub struct CatalogEntry {\n");
    code.push_str("    pub locale: Locale,\n");
    code.push_str("    pub key: &'static str,\n");
    code.push_str("    pub variant: &'static str,\n");
    code.push_str("    pub text: &'static str,\n");
    code.push_str("}\n\n");
    code.push_str("/// Every catalog string across all locales and forms.\n");
    code.push_str("#[cfg(test)]\n");
    code.push_str("pub const ALL_ENTRIES: &[CatalogEntry] = &[\n");
    for (_, locale_expr, entries) in catalogs {
        for (key, value) in entries {
            let k = rust_str(key);
            match value {
                CatalogValue::Plain(text) => {
                    let _ = writeln!(
                        code,
                        "    CatalogEntry {{ locale: {locale_expr}, key: {k}, variant: \"plain\", text: {} }},",
                        rust_str(text)
                    );
                }
                CatalogValue::Plural { one, other } => {
                    let _ = writeln!(
                        code,
                        "    CatalogEntry {{ locale: {locale_expr}, key: {k}, variant: \"one\", text: {} }},",
                        rust_str(one)
                    );
                    let _ = writeln!(
                        code,
                        "    CatalogEntry {{ locale: {locale_expr}, key: {k}, variant: \"other\", text: {} }},",
                        rust_str(other)
                    );
                }
                CatalogValue::HostCased { mac, other } => {
                    let _ = writeln!(
                        code,
                        "    CatalogEntry {{ locale: {locale_expr}, key: {k}, variant: \"mac\", text: {} }},",
                        rust_str(mac)
                    );
                    let _ = writeln!(
                        code,
                        "    CatalogEntry {{ locale: {locale_expr}, key: {k}, variant: \"other\", text: {} }},",
                        rust_str(other)
                    );
                }
            }
        }
    }
    code.push_str("];\n");

    code
}

fn write_key_enum(code: &mut String, name: &str, items: &[(&str, String)]) {
    code.push_str("#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]\n");
    code.push_str("#[allow(clippy::enum_variant_names)]\n");
    let _ = writeln!(code, "pub enum {name} {{");
    for (_, variant) in items {
        let _ = writeln!(code, "    {variant},");
    }
    code.push_str("}\n\n");
    let _ = writeln!(code, "impl {name} {{");
    let _ = writeln!(code, "    pub const ALL: &[{name}] = &[");
    for (_, variant) in items {
        let _ = writeln!(code, "        {name}::{variant},");
    }
    code.push_str("    ];\n\n");
    code.push_str("    pub const fn id(self) -> &'static str {\n        match self {\n");
    for (key, variant) in items {
        let _ = writeln!(code, "            Self::{variant} => {},", rust_str(key));
    }
    code.push_str("        }\n    }\n\n");
    code.push_str("    pub const fn variant_name(self) -> &'static str {\n        match self {\n");
    for (_, variant) in items {
        let _ = writeln!(
            code,
            "            Self::{variant} => {},",
            rust_str(variant)
        );
    }
    code.push_str("        }\n    }\n}\n\n");
}
