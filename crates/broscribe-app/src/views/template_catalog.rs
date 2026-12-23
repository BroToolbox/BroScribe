//! Shared template definition reads for Meeting and Settings.

use crate::generation::TemplateName;
use crate::i18n::{self, Key, Locale};
use crate::jobs::{core_user_text_in, failure_text};
use broscribe_core::templates::{self, Template};

/// Only untouched, shipped definitions have localized display text. A user
/// may have deliberately chosen the same name or description for a custom
/// definition. Editor values and the baseline sent to the CLI stay literal.
fn builtin_keys(template: &Template) -> Option<(Key, Key)> {
    if !template.builtin || template.overridden {
        return None;
    }
    shipped_keys(&template.id)
}

fn shipped_keys(id: &str) -> Option<(Key, Key)> {
    Some(match id {
        "meeting-notes" => (
            Key::TemplatesBuiltinNotes,
            Key::TemplatesBuiltinNotesDescription,
        ),
        "meeting-outline" => (
            Key::TemplatesBuiltinOutline,
            Key::TemplatesBuiltinOutlineDescription,
        ),
        "follow-up-email" => (
            Key::TemplatesBuiltinEmail,
            Key::TemplatesBuiltinEmailDescription,
        ),
        "bant" => (
            Key::TemplatesBuiltinBant,
            Key::TemplatesBuiltinBantDescription,
        ),
        "meddic" => (
            Key::TemplatesBuiltinMeddic,
            Key::TemplatesBuiltinMeddicDescription,
        ),
        _ => return None,
    })
}

impl From<&Template> for TemplateName {
    fn from(template: &Template) -> Self {
        let source = template.name.clone();
        match builtin_name_key(template) {
            Some(key) => Self::Builtin { key, source },
            None => Self::Literal(source),
        }
    }
}

fn builtin_name_key(template: &Template) -> Option<Key> {
    builtin_keys(template).map(|(name, _)| name)
}

pub(crate) fn display_name_in(locale: Locale, template: &Template) -> &str {
    builtin_name_key(template).map_or(&template.name, |key| i18n::t_in(locale, key))
}

/// The name of a saved result, localized while it is the shipped one.
pub(crate) fn result_name_in<'a>(locale: Locale, id: &str, name: &'a str) -> &'a str {
    match shipped_keys(id) {
        Some((key, _)) if templates::builtin_name(id) == Some(name) => i18n::t_in(locale, key),
        _ => name,
    }
}

pub(crate) fn display_description_in(locale: Locale, template: &Template) -> &str {
    builtin_keys(template).map_or(&template.description, |(_, key)| i18n::t_in(locale, key))
}

pub(super) fn list_templates(data_dir: &std::path::Path) -> broscribe_core::Result<Vec<Template>> {
    templates::list(data_dir)
        .inspect_err(|e| tracing::warn!(code = e.code(), "reading the templates"))
}

pub(super) fn list_failure_in(locale: Locale, error: &broscribe_core::Error) -> String {
    failure_text(
        i18n::t_in(locale, Key::TemplatesLoadFailed),
        &core_user_text_in(locale, error),
        "",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_result_has_a_translated_name_while_it_keeps_the_shipped_one() {
        for (id, name, shown) in [
            ("meeting-notes", "Meeting notes", "Notas da reunião"),
            ("meeting-notes", "Our notes", "Our notes"),
            ("our-notes", "Meeting notes", "Meeting notes"),
        ] {
            assert_eq!(result_name_in(Locale::PtBr, id, name), shown);
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    /// In-process fake `broscribe`: argv to `args.log`, stdin of `--stdin`
    /// commands to `stdin.log` and of `--spec-stdin` to `spec.json`;
    /// `providers list` lists one usable provider; `templates edit` answers
    /// `template_changed` (writing nothing, like the CLI's baseline check)
    /// while `template-changed` exists, else `edit-reply.json` when present.
    pub(crate) fn fake_cli(dir: &Path) -> impl crate::test_support::FakeCliFn {
        let dir = dir.to_path_buf();
        move |req, _| {
            let full = req.full_joined();
            crate::test_support::append_log_line(&dir.join("args.log"), &full);
            if full.contains("--stdin") || full.contains("--instructions-stdin") {
                crate::test_support::append_log_bytes(
                    &dir.join("stdin.log"),
                    req.stdin.unwrap_or_default(),
                );
            } else if full.contains("--spec-stdin") {
                std::fs::write(dir.join("spec.json"), req.stdin.unwrap_or_default())
                    .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
            }
            let words = req.words();
            let first = words.first().map(|w| w.as_ref()).unwrap_or("");
            let second = words.get(1).map(|w| w.as_ref()).unwrap_or("");
            match (first, second) {
                ("providers", "list") => {
                    let path = dir.join("providers.json");
                    if path.exists() {
                        let bytes = std::fs::read(path).unwrap_or_default();
                        crate::test_support::cli_result_raw(0, &bytes)
                    } else {
                        Ok(serde_json::json!({
                            "providers": [{
                                "id": "agent-a",
                                "name": "Synthetic Agent",
                                "purpose": "llm",
                                "runtime": "agent-cli",
                                "enabled": true,
                                "consented": true,
                                "provider_confirmation": "synthetic-agent-grant"
                            }]
                        }))
                    }
                }
                ("providers", "models") => Ok(serde_json::json!({
                    "provider": "agent-a",
                    "source": "none",
                    "models": []
                })),
                ("export", _) => {
                    if dir.join("export-failure").exists() {
                        Err(crate::jobs::CliError::answered(
                            "library_busy",
                            "library busy",
                        ))
                    } else {
                        Ok(serde_json::json!({}))
                    }
                }
                ("templates", "edit") => {
                    if dir.join("template-changed").exists() {
                        return Err(crate::jobs::CliError::answered(
                            "template_changed",
                            "changed",
                        ));
                    }
                    let path = dir.join("edit-reply.json");
                    if path.exists() {
                        let bytes = std::fs::read(path).unwrap_or_default();
                        crate::test_support::cli_result_raw(0, &bytes)
                    } else {
                        Ok(serde_json::json!({}))
                    }
                }
                _ => Ok(serde_json::json!({})),
            }
        }
    }

    pub(crate) fn log(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }
}
