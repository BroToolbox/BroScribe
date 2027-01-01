//! Import exact local spellings only. No configuration or provider access.
use super::{DictationStore, FileContents, MAX_FILE, MAX_PAIRS, Spelling, open_regular};
use crate::{Error, Result, confirmation, dictation::SpellingSelection};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::Path;

#[derive(Serialize)]
pub struct GlossaryPreview {
    pub revision: String,
    pub available: usize,
    pub rows: Vec<GlossaryRow>,
}

#[derive(Serialize)]
pub struct GlossaryRow {
    pub line: usize,
    pub status: GlossaryStatus,
    /// Omit malformed input, which could contain arbitrary private text.
    pub pair: Option<Spelling>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GlossaryStatus {
    New,
    Duplicate,
    Invalid,
    Conflict,
}

fn invalid_file() -> Error {
    Error::InvalidInput(
        "Use a UTF-8 TSV with a preferred and variant header, up to 256 rows and 256 KiB.".into(),
    )
}

fn read(path: &Path) -> Result<String> {
    let file = open_regular(path, OpenOptions::new().read(true))?.ok_or_else(invalid_file)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io_at(path, e))?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(invalid_file());
    }
    String::from_utf8(bytes).map_err(|_| invalid_file())
}

fn parse_pair(line: &str) -> Option<Spelling> {
    let (preferred, variant) = line.split_once('\t')?;
    if variant.contains('\t') {
        return None;
    }
    let pair = Spelling {
        heard: variant.trim().into(),
        written: preferred.trim().into(),
    };
    // Check numeric groups before either approval path. Comparing just
    // the digits would silently accept "Sync1.2" becoming "Sync12".
    fn numbers(s: &str) -> impl Iterator<Item = &str> {
        s.split(|c: char| !c.is_numeric() && c != '.' && c != '-')
            .map(|w| w.trim_matches(['.', '-']))
            .filter(|w| !w.is_empty())
    }
    // Explicit imports can also format a product version ("Cloud9" to "Cloud 9").
    fn version(s: &str) -> Option<(&str, &str)> {
        let (name, digits) = s.split_at(s.find(|c: char| c.is_ascii_digit())?);
        let name = name.strip_suffix([' ', '-']).unwrap_or(name);
        (name
            .split(' ')
            .all(|w| !w.is_empty() && w.chars().all(char::is_alphabetic))
            && digits.bytes().all(|c| c.is_ascii_digit()))
        .then_some((name, digits))
    }
    if !pair.valid() || numbers(&pair.heard).ne(numbers(&pair.written)) {
        return None;
    }
    if Spelling::from_edit(&pair.heard, &pair.written).is_none() {
        let (a, before) = version(&pair.heard)?;
        let (b, after) = version(&pair.written)?;
        if before != after || a.to_lowercase() != b.to_lowercase() {
            return None;
        }
    }
    Some(pair)
}

impl DictationStore {
    pub fn preview_glossary(&self, path: &Path) -> Result<GlossaryPreview> {
        self.glossary_preview(&read(path)?, &self.spelling_file()?)
    }

    fn glossary_preview(&self, source: &str, data: &FileContents) -> Result<GlossaryPreview> {
        let mut lines = source
            .strip_prefix('\u{feff}')
            .unwrap_or(source)
            .lines()
            .enumerate();
        if lines.next() != Some((0, "preferred\tvariant")) {
            return Err(invalid_file());
        }
        let mut rows = Vec::new();
        for (index, line) in lines {
            if line.trim().is_empty() {
                continue;
            }
            if rows.len() == MAX_PAIRS {
                return Err(invalid_file());
            }
            rows.push(GlossaryRow {
                line: index + 1,
                status: GlossaryStatus::Invalid,
                pair: parse_pair(line),
            });
        }
        if rows.is_empty() {
            return Err(invalid_file());
        }
        // A disagreement in the file disqualifies *every* proposal for
        // that variant. A conflicting first row must never silently win.
        let mut proposed = HashMap::new();
        let mut conflicts = HashSet::new();
        for pair in rows.iter().filter_map(|row| row.pair.as_ref()) {
            if proposed
                .insert(pair.heard.clone(), &pair.written)
                .is_some_and(|prior| prior != &pair.written)
            {
                conflicts.insert(pair.heard.clone());
            }
        }
        let mut seen = HashSet::new();
        for row in &mut rows {
            let Some(pair) = &row.pair else { continue };
            row.status = if let Some(saved) = data.pairs.iter().find(|p| p.heard == pair.heard) {
                if saved == pair {
                    GlossaryStatus::Duplicate
                } else {
                    GlossaryStatus::Conflict
                }
            } else if conflicts.contains(&pair.heard) {
                GlossaryStatus::Conflict
            } else if seen.insert(pair.heard.clone()) {
                GlossaryStatus::New
            } else {
                GlossaryStatus::Duplicate
            };
        }
        Ok(GlossaryPreview {
            revision: confirmation::digest(&(
                self.root.as_os_str().as_encoded_bytes(),
                source,
                data,
                &rows,
            ))?,
            available: MAX_PAIRS - data.pairs.len(),
            rows,
        })
    }

    /// Recompute the disclosure under the profile lock using one bounded
    /// snapshot of the chosen file. Never add anything the user didn't see.
    pub fn import_glossary(&self, path: &Path, choice: &SpellingSelection) -> Result<String> {
        let source = read(path)?;
        let (_lock, mut data) = self.locked_spellings()?;
        let preview = self.glossary_preview(&source, &data)?;
        if preview.revision != choice.revision {
            return Err(confirmation::changed());
        }
        let pairs: Vec<_> = preview
            .rows
            .into_iter()
            .filter(|row| row.status == GlossaryStatus::New && choice.selected.contains(&row.line))
            .filter_map(|row| row.pair)
            .collect();
        if pairs.is_empty() || pairs.len() != choice.selected.len() {
            return Err(Error::InvalidInput(
                "Select one or more new lines from the glossary preview.".into(),
            ));
        }
        let batch = format!("{:032x}", rand::random::<u128>());
        for pair in pairs {
            data.batches.insert(pair.heard.clone(), batch.clone());
            data.pairs.push(pair);
        }
        self.write_spellings(data)?;
        Ok(batch)
    }

    pub fn undo_glossary(&self, batch: &str) -> Result<usize> {
        let (_lock, mut data) = self.locked_spellings()?;
        let before = data.pairs.len();
        data.pairs
            .retain(|pair| data.batches.get(&pair.heard).is_none_or(|id| id != batch));
        let removed = before - data.pairs.len();
        if removed == 0 {
            return Err(confirmation::changed());
        }
        data.batches.retain(|_, id| id != batch);
        self.write_spellings(data)?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn choice(preview: &GlossaryPreview, lines: &[usize]) -> SpellingSelection {
        SpellingSelection {
            revision: preview.revision.clone(),
            selected: lines.iter().copied().collect(),
        }
    }

    #[test]
    fn glossary_discloses_conflicts_and_rechecks_selected_rows_without_partial_writes() {
        use GlossaryStatus::*;
        assert!(parse_pair("Cloud 9\tcloud9").is_some());
        assert!(parse_pair("Café Cloud 9\tCAFÉ Cloud9").is_some());
        assert!(parse_pair("Test 4\tTest-4").is_some());
        assert!(parse_pair("Test 4\tTest-5").is_none());
        assert!(parse_pair("Test 4 2\tTest42").is_none());
        assert!(parse_pair("Sync12\tSync1.2").is_none());
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let path = dir.path().join("glossary.tsv");
        let source = concat!(
            "\u{feff}preferred\tvariant\r\n",
            "Project BlueBird\tProject Blue Bird\r\n",
            "Project BlueBird\tProject Blue Bird\n",
            "BlueBird\tblue bird\n",
            "Bluebird\tblue bird\n",
            "V2\tV1\n",
            "New Place\tPlace\n",
            "Extra\textra\ten\n",
            "invalid private text\n",
            "\n",
            "Café\tcafé\n",
        );
        fs::write(&path, source).unwrap();
        let preview = store.preview_glossary(&path).unwrap();
        assert!(!store.root.exists());
        assert_eq!(
            preview.rows.iter().map(|r| r.status).collect::<Vec<_>>(),
            [
                New, Duplicate, Conflict, Conflict, Invalid, Invalid, Invalid, Invalid, New
            ]
        );
        assert_eq!(preview.rows.last().unwrap().line, 11);
        assert!(
            !serde_json::to_string(&preview)
                .unwrap()
                .contains("private text")
        );
        for lines in [&[][..], &[2, 3], &[2, 4], &[2, 6], &[2, 10], &[2, 12]] {
            assert!(
                store
                    .import_glossary(&path, &choice(&preview, lines))
                    .is_err()
            );
            assert!(store.spellings().unwrap().is_empty());
        }
        let approved = choice(&preview, &[2, 11]);
        fs::write(&path, source.replace("BlueBird", "BLUEBIRD")).unwrap();
        assert_eq!(
            store.import_glossary(&path, &approved).unwrap_err().code(),
            confirmation::CHANGED_CODE
        );
        fs::write(&path, source).unwrap();
        let pair = Spelling::from_edit("café", "CAFÉ").unwrap();
        store.set_spelling(&pair, true).unwrap();
        assert_eq!(
            store.import_glossary(&path, &approved).unwrap_err().code(),
            confirmation::CHANGED_CODE
        );
        assert_eq!(
            store
                .preview_glossary(&path)
                .unwrap()
                .rows
                .last()
                .unwrap()
                .status,
            Conflict
        );
        assert_eq!(store.spellings().unwrap(), [pair]);
    }

    #[test]
    fn glossary_refuses_unsupported_formats_and_over_capacity_batches() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let path = dir.path().join("glossary.tsv");
        let header = "preferred\tvariant\n";
        for invalid in [
            "variant\tpreferred\ntest\tTest".to_owned(),
            "preferred\tvariant\tlanguage\nTest\ttest\ten".to_owned(),
            format!("{header}{}", "Test\ttest\n".repeat(MAX_PAIRS + 1)),
            format!("{header}{}", "x".repeat(MAX_FILE as usize)),
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(store.preview_glossary(&path).is_err());
        }
        let one = Spelling::from_edit("other", "Other").unwrap();
        store.set_spelling(&one, true).unwrap();
        let rows: String = (0..MAX_PAIRS)
            .map(|i| format!("Term{i}\tterm{i}\n"))
            .collect();
        fs::write(&path, format!("{header}{rows}")).unwrap();
        let preview = store.preview_glossary(&path).unwrap();
        assert_eq!(preview.available, MAX_PAIRS - 1);
        let all: Vec<_> = preview.rows.iter().map(|r| r.line).collect();
        assert_eq!(
            store
                .import_glossary(&path, &choice(&preview, &all))
                .unwrap_err()
                .code(),
            "spelling_limit"
        );
        assert_eq!(store.spellings().unwrap(), [one]);
    }

    #[test]
    fn glossary_undo_removes_only_rules_still_owned_by_the_import() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let path = dir.path().join("glossary.tsv");
        fs::write(
            &path,
            "preferred\tvariant\nProject BlueBird\tProject Blue Bird\nCafé\tcafé\nZeta\tzeta",
        )
        .unwrap();
        let preview = store.preview_glossary(&path).unwrap();
        let batch = store
            .import_glossary(&path, &choice(&preview, &[2, 3]))
            .unwrap();
        assert_eq!(
            store.plain_text(
                "Blue Bird Project Blue Bird café café cafe zeta",
                Some("en"),
                false
            ),
            "Blue Bird Project BlueBird Café Café cafe zeta"
        );
        let next = store.preview_glossary(&path).unwrap();
        assert_eq!(next.rows[0].status, GlossaryStatus::Duplicate);
        let later = store.import_glossary(&path, &choice(&next, &[4])).unwrap();
        let pair = Spelling::from_edit("café", "Café").unwrap();
        store.set_spelling(&pair, false).unwrap();
        store.set_spelling(&pair, true).unwrap();
        let store = DictationStore::new(dir.path());
        assert_eq!(store.undo_glossary(&batch).unwrap(), 1);
        assert!(store.undo_glossary(&batch).is_err());
        assert_eq!(
            store.plain_text("Project Blue Bird café zeta", None, false),
            "Project Blue Bird Café Zeta"
        );
        assert_eq!(store.undo_glossary(&later).unwrap(), 1);
        assert_eq!(store.spellings().unwrap(), [pair]);
        assert_eq!(store.spelling_file().unwrap().version, 1);
    }
}
