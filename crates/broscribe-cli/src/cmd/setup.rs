//! `setup`: the terminal setup assistant (design §4.1, M1 steps). Interactive
//! on a terminal (prompts on stderr), flag-driven otherwise; `--json` implies
//! `--non-interactive`. Completed steps are saved in the config.

use std::cmp::Reverse;
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};

use broscribe_core::config::{Config, validate_preferred_languages};
use broscribe_core::index::Index;
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::schema::{
    Person, Strength, Voiceprint, VoiceprintKind, VoiceprintOrigin, VoiceprintSource,
    encode_vector, now, voiceprint_id,
};
use broscribe_core::{Error, Library, MeetingId, Result, WriteTx, names, ops};
use broscribe_models::{Health, ModelStore, PullOptions, PullOutcome, Registry, pull};
use broscribe_pipeline::audio::{
    CheckedFiles, decode_meeting_ranges, decode_ranges_16k, meeting_tracks,
};
use serde_json::{Value, json};

use super::models::{profile_models, role_name};
use crate::Ctx;
use crate::args::parse_range;
use crate::cli::{SetupArgs, SetupContact as Contact};

fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}

pub(super) fn mark(config: &mut Config, step: &str) {
    if !config.setup.completed_steps.iter().any(|s| s == step) {
        config.setup.completed_steps.push(step.to_owned());
    }
}

/// Run inside the config update. Another command may have changed the
/// active models while this setup was downloading its selection.
fn reconcile_models_step(config: &mut Config, data_dir: &Path) -> Result<()> {
    let registry = Registry::load(data_dir)?;
    let store = ModelStore::new(data_dir);
    let profile = config.effective_profile(data_dir);
    if profile_models(&registry, &profile)?
        .iter()
        .all(|(entry, _)| matches!(store.doctor(entry, false), Ok(Health::Installed)))
    {
        mark(config, "models");
    } else {
        config.setup.completed_steps.retain(|step| step != "models");
    }
    Ok(())
}

/// Saves the user's own name and e-mails in the config: the batch import
/// names a new Me and recognises the user by these.
pub(super) fn remember_me(config: &mut Config, name: Option<&str>, emails: &[String]) {
    if let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) {
        config.setup.name = Some(n.to_owned());
    }
    for e in emails.iter().map(|e| e.trim()).filter(|e| !e.is_empty()) {
        if !config.setup.emails.iter().any(|x| fold(x) == fold(e)) {
            config.setup.emails.push(e.to_owned());
        }
    }
}

/// The user's own name as given (`--name`, `--spec-stdin`, the prompt or the
/// name `setup` saved): absent or blank means not given; anything else must
/// pass the person-name policy every other name writer applies
/// ([`names::validate_name`]), before it reaches the Me person or the
/// config. Returns the trimmed name.
pub(super) fn admit_me_name(name: Option<&str>) -> Result<Option<&str>> {
    name.filter(|n| !n.trim().is_empty())
        .map(names::validate_name)
        .transpose()
}

/// Prompts on stderr and reads one line; empty input keeps `default`.
fn ask(ctx: &mut Ctx<'_>, question: &str, default: Option<&str>) -> Result<Option<String>> {
    match default {
        Some(d) if !d.is_empty() => {
            let _ = write!(ctx.err, "{question} [{d}]: ");
        }
        _ => {
            let _ = write!(ctx.err, "{question}: ");
        }
    }
    let _ = ctx.err.flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| Error::io("reading the answer", e))?;
    let line = line.trim();
    Ok(if line.is_empty() {
        default.filter(|d| !d.is_empty()).map(str::to_owned)
    } else {
        Some(line.to_owned())
    })
}

fn interview(ctx: &mut Ctx<'_>, a: &mut SetupArgs, config: &Config, lib: &Library) -> Result<()> {
    ctx.note("BroScribe setup. Press Enter to keep the value in brackets or skip a step.");
    if a.preferred_languages.is_none() && !a.auto_language && a.lang.is_none() {
        let current = (!config.preferred_languages().is_empty())
            .then(|| config.preferred_languages().join(", "));
        if let Some(langs) = ask(
            ctx,
            "Your languages, in order of use (comma-separated, e.g. pt, en, fr)",
            current.as_deref(),
        )? {
            a.preferred_languages = Some(
                langs
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
            );
        }
    }
    let me = lib.self_person()?;
    if a.name.is_none() {
        a.name = ask(ctx, "Your name", me.as_ref().map(|p| p.name.as_str()))?;
    }
    if a.emails.is_empty() {
        let current = me.as_ref().map(|p| p.emails.join(", ")).unwrap_or_default();
        if let Some(e) = ask(
            ctx,
            "Your e-mail addresses (comma-separated)",
            Some(current.as_str()),
        )? {
            a.emails = e
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    if a.words_file.is_none() {
        a.words_file = ask(
            ctx,
            "File of names and terms to recognise, one per line (optional)",
            None,
        )?
        .map(PathBuf::from);
    }
    if a.people_file.is_none() {
        a.people_file = ask(
            ctx,
            "Contacts file to seed people, CSV or vCard (optional)",
            None,
        )?
        .map(PathBuf::from);
    }
    if !a.pull_models {
        let answer = ask(ctx, "Download the models now? (y/N)", None)?;
        a.pull_models = answer.is_some_and(|s| matches!(fold(&s).as_str(), "y" | "yes"));
    }
    if a.enroll_me.is_none() {
        a.enroll_me = ask(
            ctx,
            "Enroll your voice from a meeting ID or an audio file (optional)",
            None,
        )?;
        if a.enroll_me.is_some() {
            a.range = ask(
                ctx,
                "Seconds where only you speak, start-end (e.g. 12-45)",
                None,
            )?;
            if a.range.is_none() {
                a.enroll_me = None;
            }
        }
    }
    Ok(())
}

/// The contacts of a people file, admitted whole before anything is saved:
/// a blank name counts as none (the contact goes by its e-mail), and the name
/// each contact would give a new person (its name, else its first e-mail)
/// must pass [`names::validate_name`]. One refused contact refuses the file,
/// naming its position, so no contact of it is seeded.
fn parse_people_file(path: &Path) -> Result<Vec<Contact>> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::io_at(path, e))?;
    // The byte order mark of Excel's "CSV UTF-8".
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let contacts = if text.to_ascii_uppercase().contains("BEGIN:VCARD") {
        parse_vcard(text)
    } else {
        parse_csv(text)
    };
    admit_contacts(contacts, "of the people file")
}

fn admit_contacts(contacts: Vec<Contact>, source: &str) -> Result<Vec<Contact>> {
    let mut admitted = Vec::with_capacity(contacts.len());
    for (n, Contact { name, emails }) in contacts.into_iter().enumerate() {
        let name = name.filter(|name| !name.trim().is_empty());
        let Some(shown) = name
            .as_deref()
            .or_else(|| emails.first().map(String::as_str))
        else {
            continue;
        };
        let valid = match names::validate_name(shown) {
            Ok(valid) => valid.to_owned(),
            Err(Error::InvalidInput(why)) => {
                return Err(Error::InvalidInput(format!(
                    "contact {} {source}: {why}",
                    n + 1
                )));
            }
            Err(e) => return Err(e),
        };
        // An e-mail-only contact keeps no name; seeding names it by e-mail.
        let name = name.map(|_| valid);
        admitted.push(Contact { name, emails });
    }
    Ok(admitted)
}

fn vcard_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push(' '),
            Some(escaped @ (',' | ';' | '\\')) => out.push(escaped),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out.trim().to_owned()
}

fn parse_vcard(text: &str) -> Vec<Contact> {
    // Unfold continuation lines (RFC 6350 §3.2).
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let raw = raw.trim_end_matches('\r');
        if raw.starts_with([' ', '\t'])
            && let Some(last) = lines.last_mut()
        {
            last.push_str(&raw[1..]);
        } else {
            lines.push(raw.to_owned());
        }
    }
    let mut out = Vec::new();
    let mut card: Option<Contact> = None;
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let prop = key.split(';').next().unwrap_or("");
        let prop = prop.rsplit('.').next().unwrap_or(prop).to_ascii_uppercase();
        match prop.as_str() {
            "BEGIN" if value.trim().eq_ignore_ascii_case("VCARD") => {
                card = Some(Contact::default())
            }
            "END" if value.trim().eq_ignore_ascii_case("VCARD") => {
                if let Some(c) = card.take()
                    && (c.name.is_some() || !c.emails.is_empty())
                {
                    out.push(c);
                }
            }
            "FN" => {
                if let Some(c) = card.as_mut() {
                    let v = vcard_unescape(value);
                    if !v.is_empty() {
                        c.name = Some(v);
                    }
                }
            }
            "EMAIL" => {
                if let Some(c) = card.as_mut() {
                    let v = vcard_unescape(value);
                    if v.contains('@') {
                        c.emails.push(v);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Splits one CSV record at `separator` (double-quoted fields, `""` escapes).
fn csv_fields(line: &str, separator: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == separator && !quoted => {
                fields.push(std::mem::take(&mut cur).trim().to_owned());
            }
            _ => cur.push(c),
        }
    }
    fields.push(cur.trim().to_owned());
    fields
}

/// The words of a cell; an e-mail address is one.
fn words(cell: &str) -> impl Iterator<Item = &str> {
    cell.split(|c: char| c.is_whitespace() || ";,:<>".contains(c))
        .filter(|word| !word.is_empty())
}

/// The address a cell starts with.
fn leading_address(cell: &str) -> Option<&str> {
    words(cell).next().filter(|word| names::is_email(word))
}

/// CSV with a header naming a `name` and an `e-mail` column, or headerless
/// `name,email` rows. One e-mail column serves the whole file and gives each
/// row one address: any other can hold a manager's or a shared mailbox.
fn parse_csv(text: &str) -> Vec<Contact> {
    // One separator per file, since the others can be part of a name: the one
    // that leaves an address joined to other text in the fewest rows, then the
    // one that splits the first row most, then the comma.
    let rows = [';', '\t', ',']
        .into_iter()
        .map(|separator| -> Vec<Vec<String>> {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| csv_fields(line, separator))
                .collect()
        })
        .max_by_key(|rows| {
            let joined = |cell: &String| cell.contains('@') && !words(cell).all(names::is_email);
            let joined_rows = rows.iter().filter(|row| row.iter().any(joined)).count();
            (Reverse(joined_rows), rows.first().map_or(0, Vec::len))
        })
        .unwrap_or_default();
    let Some(first) = rows.first() else {
        return Vec::new();
    };
    // A word is looked for in the whole cell ("Ana Mendes" has no "name"), a
    // label of the lists below by its letters alone.
    let cells: Vec<String> = first.iter().map(|cell| fold(cell)).collect();
    let letters = |cell: &String| cell.chars().filter(|c| c.is_alphabetic()).collect();
    let labels: Vec<String> = cells.iter().map(letters).collect();
    let labelled = |known: &[&str]| labels.iter().position(|l| known.contains(&l.as_str()));
    let containing = |word: &str| cells.iter().position(|cell| cell.contains(word));
    let is_mail = |cell: &String| {
        let words = ["mail", "courriel", "messagerie", "correio"];
        words.iter().any(|word| cell.contains(word))
    };
    let known = cells.iter().any(is_mail) || containing("name").is_some();
    // "Nome" and "Nom" as words of their own: Nomura is a name.
    let nome = |cell: &String| words(cell).any(|word| ["nome", "nom"].contains(&word));
    let has_header = first.iter().all(|cell| leading_address(cell).is_none())
        && (known || cells.iter().any(nome));
    if !has_header {
        return rows
            .iter()
            .map(|row| {
                let name = row.first().filter(|cell| leading_address(cell).is_none());
                // After a blank cell an address is no longer surely their own.
                let address = row
                    .iter()
                    .enumerate()
                    .take_while(|(i, cell)| *i == 0 || !cell.is_empty())
                    .find_map(|(_, cell)| leading_address(cell));
                Contact {
                    name: name.cloned(),
                    emails: address.map(str::to_owned).into_iter().collect(),
                }
            })
            .collect();
    }
    // Choose by label alone, skipping a manager's address in any position.
    // Google puts a label or type column before each address.
    let email = (0..cells.len())
        .find(|&i| {
            is_mail(&cells[i])
                && !["emaillabel", "emailtype"].contains(&labels[i].as_str())
                && !["manager", "gestor", "gerente", "responsable", "supérieur"]
                    .iter()
                    .any(|role| labels[i].contains(role))
        })
        // "Nom;Adresse électronique": the second column, as without a header.
        .or((!known).then_some(1));
    let mut full = &[
        "name",
        "fullname",
        "displayname",
        "nomecompleto",
        "nomcomplet",
    ][..];
    let other = match labelled(full) {
        Some(_) => None,
        None => containing("name").or_else(|| containing("nom")),
    };
    let family = labelled(&[
        "lastname",
        "familyname",
        "surname",
        "sobrenome",
        "últimonome",
        "apelido",
        "nom",
    ]);
    let mut given = labelled(&["firstname", "givenname", "primeironome", "prénom", "nome"]);
    // "Name" beside a last name alone is the first name.
    if given.is_none() && family.is_some() {
        given = labelled(&["name"]);
        full = &full[1..];
    }
    rows[1..]
        .iter()
        .map(|row| {
            let cell = |i: Option<usize>| i.and_then(|i| row.get(i)).map_or("", String::as_str);
            let mut fulls = labels
                .iter()
                .zip(row)
                .filter(|(l, _)| full.contains(&l.as_str()));
            let (given, family) = (cell(given), cell(family));
            let name = if let Some((_, full)) = fulls.find(|(_, cell)| !cell.is_empty()) {
                full.clone()
            } else if given.is_empty() || family.is_empty() {
                let mut cells = [cell(other), given, family].into_iter();
                cells.find(|c| !c.is_empty()).unwrap_or_default().to_owned()
            } else if given
                .strip_suffix(family)
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(char::is_whitespace))
            {
                given.to_owned()
            } else {
                format!("{given} {family}")
            };
            // Alone or as in "Ana <ana@…>"; "c/o cy@…" is someone else's, and so
            // is what follows a second "<".
            let mut parts = cell(email).split('<').take(2);
            let address = parts.find_map(leading_address);
            Contact {
                name: Some(name),
                emails: address.map(str::to_owned).into_iter().collect(),
            }
        })
        .collect()
}

fn add_emails(person: &mut Person, emails: &[String]) -> bool {
    let mut changed = false;
    for e in emails {
        let e = e.trim();
        if !e.is_empty() && !person.emails.iter().any(|x| fold(x) == fold(e)) {
            person.emails.push(e.to_owned());
            changed = true;
        }
    }
    changed
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MeExpectation<'a> {
    pub self_id: Option<&'a str>,
    pub absent: bool,
    pub name: Option<&'a str>,
    pub emails: Option<&'a [String]>,
}

impl<'a> MeExpectation<'a> {
    pub(super) fn from_args(args: &'a crate::cli::MeExpectedArgs) -> Self {
        Self {
            self_id: args.self_id.as_deref(),
            absent: args.absent,
            name: args.name.as_deref(),
            emails: args.emails.as_deref(),
        }
    }
}

fn emails_match(current: &[String], expected: &[String]) -> bool {
    let fold_set = |list: &[String]| {
        list.iter()
            .map(|e| fold(e))
            .filter(|e| !e.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
    };
    fold_set(current) == fold_set(expected)
}

fn stale_me_error() -> Error {
    Error::Service {
        code: "stale_person",
        message: "your profile changed in People while Setup was open; review the updated details and try again".into(),
    }
}

/// Creates or updates the Me person: the existing self person, else the
/// person matching one of the e-mails or the name, else a new one. A name
/// [`admit_me_name`] refuses changes nothing, nor does a misplaced voice file
/// when the caller goes on to `enroll`.
#[cfg(test)]
pub(super) fn upsert_me(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    name: Option<&str>,
    emails: &[String],
    enroll: bool,
) -> Result<(Person, bool)> {
    upsert_me_checked(tx, index, name, emails, None, enroll)
}

/// Creates or updates the Me person with optional baseline expectations on the
/// existing self person, fencing conflicting Setup edits against concurrent
/// People edits.
pub(super) fn upsert_me_checked(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    name: Option<&str>,
    emails: &[String],
    expect: Option<MeExpectation<'_>>,
    enroll: bool,
) -> Result<(Person, bool)> {
    let name = admit_me_name(name)?;
    let lib = tx.library().clone();
    let (people, skipped) = lib.list_people_with_skipped()?;
    let mut found = people.into_iter().find(|p| p.is_self);
    if let Some(expect) = expect {
        if expect.absent {
            if found.is_some() {
                return Err(stale_me_error());
            }
            if !skipped.is_empty() {
                return Err(Error::Schema("person profile could not be read".into()));
            }
        }
        if let Some(expected_id) = expect.self_id
            && found.as_ref().is_none_or(|p| p.id.as_str() != expected_id)
        {
            return Err(stale_me_error());
        }
        if name.is_some()
            && let Some(expected_name) = expect.name
            && found.as_ref().is_none_or(|p| p.name != expected_name)
        {
            return Err(stale_me_error());
        }
        if !emails.is_empty()
            && let Some(expected_emails) = expect.emails
            && found
                .as_ref()
                .is_none_or(|p| !emails_match(&p.emails, expected_emails))
        {
            return Err(stale_me_error());
        }
    }
    if found.is_none() {
        for e in emails {
            if let Some(p) = lib.find_person_by_email(e)? {
                found = Some(p);
                break;
            }
        }
    }
    if found.is_none()
        && let Some(n) = name
    {
        found = lib.find_person_by_name(n)?;
    }
    let created = found.is_none();
    let mut me = found.unwrap_or_else(|| Person::new(lib.new_person_id(), name.unwrap_or("")));
    if enroll {
        lib.load_own_voiceprints(&me.id)?;
    }
    let before = me.clone();
    me.is_self = true;
    if let Some(n) = name {
        n.clone_into(&mut me.name);
    }
    add_emails(&mut me, emails);
    if created || me != before {
        // No meeting names a person created here.
        let known = (!created).then_some((&before, &me));
        let refresh = ops::meetings_to_refresh(tx, known)?;
        tx.mark_meetings(&refresh)?;
        tx.save_person(&me)?;
        index.upsert_person(tx, &me)?;
        ops::rerender_meetings(tx, index, &refresh)?;
    }
    Ok((me, created))
}

/// Seeds people from contacts; returns (created, updated). A contact is the
/// person with one of its addresses, else the one with its name, unless that
/// one belongs to another contact with an address: people share names.
fn seed_people(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    contacts: &[Contact],
) -> Result<(usize, usize)> {
    use std::collections::{BTreeSet, HashMap, HashSet};

    let lib = tx.library().clone();
    let mut people = lib.list_people()?;
    let existing_count = people.len();
    let mut used_ids: HashSet<broscribe_core::PersonId> =
        people.iter().map(|p| p.id.clone()).collect();
    let mut by_email: HashMap<String, usize> = HashMap::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let insert_min =
        |map: &mut HashMap<String, usize>, key: String, idx: usize, people: &[Person]| {
            if key.is_empty() {
                return;
            }
            map.entry(key)
                .and_modify(|cur| {
                    if people[idx].id < people[*cur].id {
                        *cur = idx;
                    }
                })
                .or_insert(idx);
        };
    let register = |idx: usize,
                    people: &[Person],
                    by_email: &mut HashMap<String, usize>,
                    by_name: &mut HashMap<String, usize>| {
        let p = &people[idx];
        for e in &p.emails {
            insert_min(by_email, fold(e), idx, people);
        }
        insert_min(by_name, fold(&p.name), idx, people);
        for a in &p.aliases {
            insert_min(by_name, fold(a), idx, people);
        }
    };
    for idx in 0..people.len() {
        register(idx, &people, &mut by_email, &mut by_name);
    }

    let (mut created, mut updated) = (0, 0);
    let mut dirty = BTreeSet::new();
    let addresses = contacts.iter().flat_map(|c| &c.emails);
    let mut taken: HashSet<usize> = addresses
        .filter_map(|e| by_email.get(&fold(e)).copied())
        .collect();
    for c in contacts {
        let mut found = None;
        for e in &c.emails {
            let k = fold(e);
            if !k.is_empty()
                && let Some(&idx) = by_email.get(&k)
            {
                found = Some(idx);
                break;
            }
        }
        if found.is_none()
            && let Some(n) = &c.name
        {
            let k = fold(n);
            if !k.is_empty() {
                let free = |idx: &usize| c.emails.is_empty() || !taken.contains(idx);
                found = by_name.get(&k).copied().filter(free);
            }
        }
        if !c.emails.is_empty() {
            taken.insert(found.unwrap_or(people.len()));
        }
        match found {
            Some(idx) => {
                if add_emails(&mut people[idx], &c.emails) {
                    let added_keys: Vec<String> =
                        people[idx].emails.iter().map(|e| fold(e)).collect();
                    for k in added_keys {
                        insert_min(&mut by_email, k, idx, &people);
                    }
                    dirty.insert(idx);
                    updated += 1;
                }
            }
            None => {
                let name = c
                    .name
                    .clone()
                    .or_else(|| c.emails.first().cloned())
                    .unwrap_or_default();
                let mut id = lib.new_person_id();
                while !used_ids.insert(id.clone()) {
                    id = lib.new_person_id();
                }
                let mut p = Person::new(id, name);
                add_emails(&mut p, &c.emails);
                let idx = people.len();
                people.push(p);
                register(idx, &people, &mut by_email, &mut by_name);
                dirty.insert(idx);
                created += 1;
            }
        }
    }
    if !dirty.is_empty() {
        let dirty_indices: Vec<usize> = dirty.into_iter().collect();
        let mut notes: Vec<String> = Vec::with_capacity(dirty_indices.len());
        let mut known = Vec::new();
        for &idx in &dirty_indices {
            if idx < existing_count {
                let (before, existing_notes) = match lib.load_person_with_notes(&people[idx].id) {
                    Ok(pair) => pair,
                    Err(Error::NotFound(_)) => (people[idx].clone(), String::new()),
                    Err(e) => return Err(e),
                };
                notes.push(existing_notes);
                known.push((before, &people[idx]));
            } else {
                notes.push(String::new());
            }
        }
        let batch: Vec<(&Person, &str)> = dirty_indices
            .iter()
            .zip(notes.iter())
            .map(|(&idx, note)| (&people[idx], note.as_str()))
            .collect();
        let refresh = ops::meetings_to_refresh(tx, known.iter().map(|(a, b)| (a, *b)))?;
        tx.mark_meetings(&refresh)?;
        let saved = tx.save_people_batch_returning(&batch)?;
        index.upsert_saved_people(tx, &saved)?;
        ops::rerender_meetings(tx, index, &refresh)?;
    }
    Ok((created, updated))
}

/// The words of a words file: one per line; blank lines and `#` comments
/// skipped, a control character in a word refused.
fn read_word_list(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::io_at(path, e))?;
    let words: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|w| !w.starts_with('#'))
        .map(str::to_owned)
        .collect();
    Config::normalize_hotwords(&words)
}

/// `--enroll-me <meeting|file> --range a-b`: embeds the range outside the
/// lock, then stores enrollment voiceprints on the Me person.
#[expect(
    clippy::too_many_arguments,
    reason = "CLI enrollment coordinates checked identity, source range and context"
)]
fn enroll_me(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    source: &str,
    range: (f64, f64),
    name: Option<&str>,
    emails: &[String],
    enrolled_me_id: Option<&broscribe_core::PersonId>,
    expect: Option<MeExpectation<'_>>,
) -> Result<Value> {
    let deps = ctx.deps;
    let model = config.profile.speaker_embedding.clone();
    let embedder = deps.models.load_embedder(&model)?;
    let mut checked = CheckedFiles::default();
    let (samples, offset_s, publication, sha) = match MeetingId::parse(source.trim()) {
        Ok(id) => {
            let m = lib.load_meeting(&id)?;
            // The first track, as recorded: tracks are never mixed for a voice.
            let (Some(track), Some(rec)) =
                (meeting_tracks(&m).into_iter().next(), m.recording.as_ref())
            else {
                return Err(Error::NotFound(format!(
                    "the recording of {id} is not available"
                )));
            };
            let sha = rec.sha256.clone();
            let samples =
                decode_meeting_ranges(lib, &deps.decoder, &m, &track, &[range], &mut checked)?;
            let revision = TranscriptRevision::capture(&m)?;
            (samples, track.offset_s, Some(revision), sha)
        }
        Err(_) => {
            let path = PathBuf::from(source);
            if !path.is_file() {
                return Err(Error::NotFound(format!(
                    "{source} is neither a meeting ID nor an audio file"
                )));
            }
            let (sha, bytes) = checked.hash(&path)?;
            let samples = decode_ranges_16k(&deps.decoder, &path, &[range])?;
            checked.check(&path, &sha, bytes)?;
            (samples, 0.0, None, sha)
        }
    };
    let meeting_id = publication
        .as_ref()
        .map(|revision| revision.meeting().clone());
    ctx.note(format!(
        "Embedding {:.1}-{:.1} s of {source}…",
        range.0, range.1,
    ));
    let samples = broscribe_pipeline::confirm::embed_confirmation_turns(
        &samples,
        embedder.as_ref(),
        &[range],
        offset_s,
    )?;
    if samples.is_empty() {
        return Err(Error::InvalidInput(format!(
            "no usable speech in {:.1}-{:.1} s: pick a longer range where only you speak",
            range.0, range.1
        )));
    }
    // Enrollment always has its audio: key by the recording.
    let origin = VoiceprintOrigin::Recording { sha256: &sha };
    let (me, created) = ops::with_index(lib, |tx, index| {
        let (me, created) = if let Some(expected_id) = enrolled_me_id {
            upsert_me_checked(
                tx,
                index,
                None,
                &[],
                Some(MeExpectation {
                    self_id: Some(expected_id.as_str()),
                    ..Default::default()
                }),
                true,
            )?
        } else {
            upsert_me_checked(tx, index, name, emails, expect, true)?
        };
        let prints: Vec<Voiceprint> = samples
            .iter()
            .map(|s| {
                let (start, end) = (f64::from(s.start), f64::from(s.end));
                Voiceprint {
                    id: voiceprint_id(
                        &me.id,
                        &model,
                        origin,
                        start,
                        end,
                        VoiceprintKind::Enrollment,
                    ),
                    model: model.clone(),
                    dim: s.vector.len(),
                    vector_b64: encode_vector(&s.vector),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Enrollment,
                        meeting_id: meeting_id.clone(),
                        sha256: Some(sha.clone()),
                        start,
                        end,
                        ranges: Vec::new(),
                        speaker_id: None,
                        speaker_track: None,
                        speaker_namespace: String::new(),
                        line: None,
                    },
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: now(),
                }
            })
            .collect();
        let before = tx.library().load_own_voiceprints(&me.id)?;
        let mut voiceprints = before.clone();
        voiceprints.upsert(prints);
        ops::cap_confirmed_voiceprints(&mut voiceprints, &model)?;
        let current_publication = match &publication {
            Some(revision) => match revision.require_current(tx) {
                Ok(_) => Some(revision),
                Err(Error::NotFound(_) | Error::ConsentRequired(_)) => None,
                Err(error) => return Err(error),
            },
            None => None,
        };
        if let Some(revision) = current_publication {
            broscribe_core::learning::request_for_publication(tx, &model, revision)?;
        } else {
            broscribe_core::learning::request(tx, &model, None)?;
        }
        if voiceprints != before {
            tx.save_voiceprints(&voiceprints)?;
        }
        index.upsert_person(tx, &me)?;
        Ok((me, created))
    })?;
    let _ = super::kick_agent(ctx);
    Ok(json!({
        "person_id": me.id,
        "created": created,
        "model": model,
        "voiceprints": samples.len(),
        "source": source,
        "range": [range.0, range.1],
    }))
}

pub(super) fn set_deferred(ctx: &mut Ctx<'_>, deferred: bool) -> Result<()> {
    Config::update(ctx.data_dir(), |config| {
        ctx.check_request_cancelled()?;
        config.setup.defer_assistant = deferred;
        Ok(())
    })?;
    ctx.emit(json!({"deferred": deferred}), |out| {
        let message = if deferred {
            "Setup assistant deferred."
        } else {
            "Setup assistant deferral cleared."
        };
        writeln!(out, "{message}")
    })
}

pub(super) fn complete_step(ctx: &mut Ctx<'_>, step: &'static str) -> Result<()> {
    let config = Config::update(ctx.data_dir(), |config| {
        ctx.check_request_cancelled()?;
        mark(config, step);
        Ok(())
    })?
    .0;
    super::daemon::emit(
        ctx,
        json!({"completed_steps": config.setup.completed_steps}),
    )
}

fn recording_permissions_answered(value: &Value) -> bool {
    ["microphone", "system_audio"].iter().all(|key| {
        matches!(
            value[key].as_str(),
            Some("granted" | "denied" | "restricted" | "unsupported")
        )
    })
}

pub(super) fn recording_access(
    ctx: &mut Ctx<'_>,
    request: Option<crate::cli::SetupAudioPermission>,
) -> Result<()> {
    use crate::cli::SetupAudioPermission::{Microphone, SystemAudio};
    use broscribe_ipc::Call;
    let call = match request {
        Some(request) => Call::PermissionsRequest {
            permission: match request {
                Microphone => "microphone",
                SystemAudio => "system_audio",
            }
            .into(),
        },
        None => Call::PermissionsStatus,
    };
    let permissions = super::daemon::required_call(ctx, call)?;
    let completed = recording_permissions_answered(&permissions);
    let config = if completed {
        Config::update(ctx.data_dir(), |config| {
            ctx.check_request_cancelled()?;
            mark(config, "permissions");
            Ok(())
        })?
        .0
    } else {
        ctx.config()?
    };
    super::daemon::emit(
        ctx,
        json!({
            "permissions": permissions,
            "setup_completed": completed,
            "completed_steps": config.setup.completed_steps,
        }),
    )
}

pub(super) fn setup(ctx: &mut Ctx<'_>, mut a: SetupArgs) -> Result<()> {
    // A refused name, invalid language, or invalid language list stops setup
    // before the library or config changes.
    admit_me_name(a.name.as_deref())?;
    let lang = match a.lang.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
        Some(l) if l.eq_ignore_ascii_case("auto") => {
            a.auto_language = true;
            None
        }
        Some(l) if broscribe_core::config::valid_recording_language_tag(l) => Some(l.to_owned()),
        Some(_) => {
            return Err(Error::InvalidInput(
                "Use a language such as en or pt-BR, or --auto-language.".into(),
            ));
        }
        None => None,
    };
    let mut preferred_languages = a
        .preferred_languages
        .as_deref()
        .map(validate_preferred_languages)
        .transpose()?;
    let data_dir = ctx.data_dir().to_path_buf();
    let mut config = ctx.config()?;
    let lib = if ctx.request_cancel.is_some() {
        ctx.library_existing(&config)?
    } else {
        ctx.create_library(&config)?
    };
    let interactive = !a.non_interactive && !ctx.json && std::io::stdin().is_terminal();
    if interactive {
        interview(ctx, &mut a, &config, &lib)?;
    }
    // The answer to the prompt too, and every contact of the people file,
    // before any step below saves anything.
    let name = admit_me_name(a.name.as_deref())?;
    let contacts = match a.contacts.take() {
        Some(contacts) => Some(admit_contacts(contacts, "of the request")?),
        None => a
            .people_file
            .as_deref()
            .map(parse_people_file)
            .transpose()?,
    };
    let range = a.range.as_deref().map(parse_range).transpose()?;
    if preferred_languages.is_none()
        && let Some(langs) = a.preferred_languages.as_deref()
    {
        preferred_languages = Some(validate_preferred_languages(langs)?);
    }
    // Profiles come from the built-in registry (design §8.3).
    let profile = a
        .profile
        .as_deref()
        .map(|p| Registry::builtin().and_then(|r| r.profile(p.trim()).cloned()))
        .transpose()?;
    let mut report = serde_json::Map::new();

    ctx.check_request_cancelled()?;

    // Every config write below reloads the file under the data directory's
    // config lock and applies only what this step sets, so settings written
    // meanwhile (by the app or another command) survive.
    let words = match a.words.take() {
        Some(words) => Some(
            words
                .into_iter()
                .filter_map(|word| {
                    let word = word.trim();
                    (!word.is_empty() && !word.starts_with('#')).then(|| word.to_owned())
                })
                .collect(),
        ),
        None => a.words_file.as_deref().map(read_word_list).transpose()?,
    };
    // 3. Models: a profile that changes the speaker-embedding model takes
    // the `models use speaker_embedding` path: the new model loads before
    // anything is saved, and the library is re-embedded after. With
    // `--pull-models` every model the profile needs (live preview included)
    // is downloaded first, so the new embedder can load; a failed load
    // still leaves the config untouched.
    let target = profile.as_ref().map(|p| {
        let mut next = config.clone();
        next.profile = p.apply(&config.profile);
        next
    });
    let registry = (target.is_some() || a.pull_models)
        .then(|| Registry::load(&data_dir))
        .transpose()?;
    if let (Some(registry), Some(next)) = (&registry, &target) {
        // The chosen profile is complete (its live model included) before
        // anything is downloaded or saved.
        let entries = profile_models(registry, &next.profile)?;
        if ctx.request_library.is_some() {
            for (entry, _) in entries {
                entry.check_license(false)?;
            }
        }
    }
    let pulled = if let (true, Some(registry)) = (a.pull_models, &registry) {
        use std::sync::{Arc, atomic::AtomicBool};
        let mut opts = PullOptions::from_env(a.allow_unverified_license);
        let cancel = match &ctx.request_cancel {
            Some(cancel) => Arc::clone(cancel),
            None => {
                let cancel = Arc::new(AtomicBool::new(false));
                if a.cancel_on_stdin_eof {
                    super::models::watch_pull_stdin(Arc::clone(&cancel), None);
                }
                super::enrich::watch_interrupts(
                    Arc::clone(&cancel),
                    super::models::PULL_STOP_NOTICE,
                    ctx.background_notes(),
                );
                cancel
            }
        };
        let stopped = ctx.stop_check(&cancel);
        opts.cancel = Some(Arc::clone(&stopped));
        let speech = &target.as_ref().unwrap_or(&config).profile;
        let entries = profile_models(registry, speech)?;
        let space = model_space(&data_dir, entries.iter().map(|(entry, _)| *entry), false)?;
        for (entry, _) in &entries {
            entry.check_license(a.allow_unverified_license)?;
        }
        space.require_disk()?;
        if space.low_memory {
            ctx.note("Large speech models may be slow with less than 8 GiB of memory.");
        }
        let mut pulled = Vec::new();
        let model_count = entries.len() as f64;
        for (position, (entry, roles)) in entries.into_iter().enumerate() {
            let progress_updates = ctx.request_progress.clone();
            let id = entry.id.as_str();
            let err = &mut *ctx.err;
            let mut last = u64::MAX;
            let mut progress = |done: u64, total: u64| {
                let pct = (done * 100).checked_div(total).unwrap_or(100);
                if pct / 10 != last / 10 {
                    last = pct;
                    if let Some(updates) = &progress_updates {
                        let done = (position as f64 + pct as f64 / 100.0) / model_count;
                        updates.send_replace(Some((done, 1.0)));
                    }
                    let _ = writeln!(err, "{id}: {pct}%");
                }
            };
            let outcome = match pull(entry, &data_dir, &opts, &mut progress, &ctx.deps.execution) {
                Ok(outcome) => outcome,
                Err(_) if stopped() => {
                    return Err(Error::Service {
                        code: "cancelled",
                        message: format!("download of {id} cancelled; completed installs are kept"),
                    });
                }
                Err(e) => return Err(e),
            };
            pulled.push(json!({
                "roles": roles.iter().map(|r| role_name(*r)).collect::<Vec<_>>(),
                "id": id,
                "outcome": match outcome {
                    PullOutcome::AlreadyInstalled => "already_installed",
                    PullOutcome::Installed => "installed",
                },
            }));
        }
        Some(pulled)
    } else {
        None
    };
    let reembed_with = match &target {
        Some(next) => {
            let raw_speaker = ctx.raw_config()?.profile.speaker_embedding;
            super::models::speaker_switch_embedder(ctx, next, &raw_speaker)?
        }
        None => None,
    };
    let mut words_added = 0;
    if a.auto_language
        || lang.is_some()
        || preferred_languages.is_some()
        || profile.is_some()
        || words.is_some()
    {
        config = Config::update(&data_dir, |c| {
            // What a saved choice still needs (re-embedding, completed
            // steps) runs even if the request is cancelled after this.
            ctx.check_request_cancelled()?;
            // 1. Languages.
            if let Some(preferred) = &preferred_languages {
                c.set_preferred_languages(preferred)?;
                mark(c, "languages");
            }
            if a.auto_language || lang.is_some() {
                c.default_language = lang.clone();
                mark(c, "languages");
            }
            // 3. Models: profile.
            if let Some(p) = &profile {
                c.profile = p.apply(&c.profile);
                c.setup.asr_chosen = true;
                reconcile_models_step(c, &data_dir)?;
            }
            // 7. Words.
            if let Some(words) = &words {
                words_added = c.add_hotwords(words)?;
                mark(c, "words");
            }
            Ok(())
        })?
        .0
        .into_effective(&data_dir);
    }
    if a.auto_language || lang.is_some() {
        report.insert("language".into(), json!(lang));
    }
    if let Some(preferred) = &preferred_languages {
        report.insert("preferred_languages".into(), json!(preferred));
    }
    if let Some(p) = &profile {
        report.insert("profile".into(), json!(p.id));
    }
    let mut reembed_error = None;
    if let Some(embedder) = reembed_with {
        match super::models::reembed_library(ctx, &config, embedder.as_ref()) {
            Ok(r) => {
                report.insert(
                    "reembed".into(),
                    serde_json::to_value(r).map_err(|e| Error::Internal(e.to_string()))?,
                );
            }
            Err(e) => reembed_error = Some(e),
        }
    }
    if words.is_some() {
        report.insert("words_added".into(), json!(words_added));
    }

    // 3. Models: download (done above).
    if let Some(pulled) = pulled {
        // A profile saved or a model installed above still owes its step.
        let owed = profile.is_some() || pulled.iter().any(|m| m["outcome"] == "installed");
        config = Config::update(&data_dir, |c| {
            if !owed {
                ctx.check_request_cancelled()?;
            }
            reconcile_models_step(c, &data_dir)
        })?
        .0
        .into_effective(&data_dir);
        report.insert("models".into(), json!(pulled));
    }

    // 4. Your voice: the Me person.
    let mut self_present = false;
    let mut enrolled_me_id = None;
    let emails: Vec<String> = a
        .emails
        .iter()
        .map(|e| e.trim())
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
        .collect();
    let expect = a.expected.as_deref().map(MeExpectation::from_args);
    let blank_absent_check = name.is_none()
        && emails.is_empty()
        && expect.is_some_and(|e| e.absent && e.self_id.is_none());
    if blank_absent_check {
        ops::with_index_checked(
            &lib,
            || ctx.check_request_cancelled(),
            |tx, _| {
                let (people, skipped) = tx.library().list_people_with_skipped()?;
                if people.iter().any(|p| p.is_self) {
                    return Err(stale_me_error());
                }
                if !skipped.is_empty() {
                    return Err(Error::Schema("person profile could not be read".into()));
                }
                Ok(())
            },
        )?;
    } else if name.is_some() || !emails.is_empty() || expect.is_some() {
        let (me, created) = ops::with_index_checked(
            &lib,
            || ctx.check_request_cancelled(),
            |tx, index| upsert_me_checked(tx, index, name, &emails, expect, a.enroll_me.is_some()),
        )?;
        self_present = true;
        enrolled_me_id = Some(me.id.clone());
        config = Config::update(&data_dir, |c| {
            remember_me(c, name, &emails);
            mark(c, "me");
            Ok(())
        })?
        .0
        .into_effective(&data_dir);
        report.insert(
            "me".into(),
            json!({ "person_id": me.id, "name": me.name, "emails": me.emails, "created": created }),
        );
    }
    // 7. People.
    if let Some(contacts) = &contacts {
        let (created, updated) = ops::with_index_checked(
            &lib,
            || ctx.check_request_cancelled(),
            |tx, index| seed_people(tx, index, contacts),
        )?;
        config = Config::update(&data_dir, |c| {
            mark(c, "people");
            Ok(())
        })?
        .0
        .into_effective(&data_dir);
        report.insert(
            "people".into(),
            json!({ "contacts": contacts.len(), "created": created, "updated": updated }),
        );
    }
    // 4. Your voice: enrollment.
    if let (Some(source), Some(range)) = (a.enroll_me.as_deref(), range) {
        let enrolled = enroll_me(
            ctx,
            &lib,
            &config,
            source,
            range,
            name,
            &emails,
            enrolled_me_id.as_ref(),
            expect,
        )?;
        self_present = true;
        config = Config::update(&data_dir, |c| {
            mark(c, "voice");
            Ok(())
        })?
        .0
        .into_effective(&data_dir);
        report.insert("enrollment".into(), enrolled);
    }
    // One bad file must not keep the other steps from running.
    if let Some(e) = reembed_error {
        return Err(Error::Service {
            code: e.code(),
            message: format!("setup did its other steps, but re-embedding the library failed: {e}"),
        });
    }

    let mut missing = Vec::new();
    if !config
        .setup
        .completed_steps
        .iter()
        .any(|step| step == "languages")
    {
        missing.push("--preferred-languages");
    }
    if !self_present && lib.self_person()?.is_none() {
        missing.push("--name/--email");
    }
    report.insert(
        "completed_steps".into(),
        json!(config.setup.completed_steps),
    );
    report.insert("next".into(), json!(missing));
    report.insert("deferred".into(), json!(config.setup.defer_assistant));
    // Never prompts: the grant itself is an explicit action in the app.
    let accessibility = accessibility_report(
        broscribe_platform_native::NativePlatform::app_ui_reader().is_trusted(),
    );
    report.insert("accessibility".into(), accessibility.clone());
    let value = Value::Object(report);
    ctx.emit(value.clone(), |out| {
        if let Value::Object(map) = &value {
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "next" | "completed_steps" | "accessibility" | "deferred"
                ) {
                    continue;
                }
                writeln!(out, "{}:", k.replace('_', " "))?;
                super::write_value(out, v, 1)?;
            }
        }
        writeln!(
            out,
            "Completed steps: {}",
            if config.setup.completed_steps.is_empty() {
                "none".to_owned()
            } else {
                config.setup.completed_steps.join(", ")
            }
        )?;
        if config.setup.defer_assistant {
            writeln!(out, "Setup assistant deferred.")?;
        }
        if !missing.is_empty() {
            writeln!(out, "Still to do: {}", missing.join(", "))?;
        }
        writeln!(out, "{}", accessibility_line(&accessibility))?;
        writeln!(out, "Run `broscribe doctor` to check everything.")
    })
}

const ACCESSIBILITY_ABOUT: &str = "Accessibility is optional. It reads participant names and captions from meeting apps; audio recording works without it.";
/// macOS grants Accessibility per app: what this command can check is the
/// terminal running it, never BroScribe.app.
const ACCESSIBILITY_SCOPE: &str =
    "This checks the terminal running this command, not BroScribe.app, which has its own grant.";
const ACCESSIBILITY_GRANT: &str = "To let BroScribe read meeting apps, choose Continue on Meeting app names in the app's setup assistant, or turn BroScribe on in the system's accessibility settings.";

fn accessibility_report(terminal_granted: bool) -> Value {
    json!({
        "optional": true,
        "terminal_granted": terminal_granted,
        "scope": ACCESSIBILITY_SCOPE,
        "about": ACCESSIBILITY_ABOUT,
        "grant": ACCESSIBILITY_GRANT,
    })
}

fn accessibility_line(report: &Value) -> String {
    let terminal = if report["terminal_granted"] == json!(true) {
        "granted"
    } else {
        "not granted"
    };
    format!(
        "Accessibility for this terminal: {terminal}. {ACCESSIBILITY_SCOPE} {ACCESSIBILITY_ABOUT} \
         {ACCESSIBILITY_GRANT}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_reports_terminal_accessibility_and_how_to_grant_the_app() {
        let denied = accessibility_report(false);
        assert_eq!(denied["optional"], json!(true));
        assert_eq!(denied["terminal_granted"], json!(false));
        assert!(denied.get("granted").is_none());
        assert!(
            denied["scope"]
                .as_str()
                .unwrap()
                .contains("not BroScribe.app")
        );
        let line = accessibility_line(&denied);
        assert!(line.starts_with("Accessibility for this terminal: not granted."));
        assert!(line.contains("not BroScribe.app"));
        assert!(line.contains("recording works without it"));
        assert!(line.contains("Meeting app names"));
        // A terminal's grant says nothing about the app: the app guidance stays.
        let granted = accessibility_report(true);
        assert!(
            granted["grant"]
                .as_str()
                .unwrap()
                .contains("choose Continue on Meeting app names")
        );
        let line = accessibility_line(&granted);
        assert!(line.starts_with("Accessibility for this terminal: granted."));
        assert!(line.contains("not BroScribe.app"));
    }

    #[test]
    fn finishing_a_pull_rechecks_the_current_profile() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        Config::update(data, |c| {
            mark(c, "models");
            c.profile.asr = "whisper-large-v3-turbo".into();
            Ok(())
        })
        .unwrap();
        let (saved, ()) = Config::update(data, |c| reconcile_models_step(c, data)).unwrap();
        assert_eq!(saved.profile.asr, "whisper-large-v3-turbo");
        assert!(
            !saved
                .setup
                .completed_steps
                .iter()
                .any(|step| step == "models")
        );
    }

    #[test]
    fn csv_with_header_and_quotes() {
        let c = parse_csv("Full Name,E-mail\n\"Example, Ana\",ana@example.com\nBo Test,\n");
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].name.as_deref(), Some("Example, Ana"));
        assert_eq!(c[0].emails, ["ana@example.com"]);
        assert!(c[1].emails.is_empty());
        let split = parse_csv("First Name,Last Name,E-mail\nJoAnn,Ann,jo@example.com\n");
        assert_eq!(split[0].name.as_deref(), Some("JoAnn Ann"));
    }

    #[test]
    fn csv_without_header() {
        let c = parse_csv("Ana Example,ana@example.com\n");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].name.as_deref(), Some("Ana Example"));
    }

    #[test]
    fn vcard_names_and_emails() {
        assert_eq!(
            vcard_unescape(r"Bi\\n\;Test\,\NName\*"),
            r"Bi\n;Test, Name\*"
        );
        let text = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ana\r\n  Example\r\nitem1.EMAIL;TYPE=INTERNET:ana@example.com\r\nTEL:123\r\nEND:VCARD\r\nBEGIN:VCARD\r\nFN:Bo Test\r\nEND:VCARD\r\n";
        let c = parse_vcard(text);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].name.as_deref(), Some("Ana Example"));
        assert_eq!(c[0].emails, ["ana@example.com"]);
        assert_eq!(c[1].name.as_deref(), Some("Bo Test"));
    }
}

#[derive(serde::Serialize)]
pub(super) struct ModelSpace {
    download_bytes: u64,
    required_free_bytes: u64,
    free_bytes: Option<u64>,
    memory_bytes: Option<u64>,
    low_disk: bool,
    low_memory: bool,
    unverified_licences: Vec<String>,
}

impl ModelSpace {
    pub(super) fn require_disk(&self) -> Result<()> {
        if self.low_disk {
            return Err(Error::Service {
                code: "disk_low",
                message: format!(
                    "{} bytes needed, {} bytes free on this disk",
                    self.required_free_bytes,
                    self.free_bytes.unwrap_or_default()
                ),
            });
        }
        Ok(())
    }
}

pub(super) fn model_space<'a>(
    data_dir: &Path,
    entries: impl IntoIterator<Item = &'a broscribe_models::ModelEntry>,
    force: bool,
) -> Result<ModelSpace> {
    let store = ModelStore::new(data_dir);
    let mut download_bytes = 0u64;
    let mut cached = 0u64;
    let mut occupied = 0u64;
    let mut unverified_licences = Vec::new();
    for m in entries {
        if !m.license_verified {
            unverified_licences.push(m.id.clone());
        }
        if force || store.doctor(m, false)? != broscribe_models::Health::Installed {
            download_bytes = download_bytes.saturating_add(m.total_bytes());
            let (saved, disk) = store.resume_bytes(m);
            cached = cached.saturating_add(saved);
            occupied = occupied.saturating_add(disk);
        }
    }
    let system = broscribe_platform_native::NativePlatform::system_info();
    let model_dir = data_dir.join("models");
    let disk_root = model_dir
        .ancestors()
        .find(|p| p.is_dir())
        .unwrap_or(data_dir);
    let free_bytes = system.free_disk_bytes(disk_root).ok();
    let memory_bytes = Some(system.memory_bytes()).filter(|bytes| *bytes > 0);
    let required_free_bytes = broscribe_platform::model_disk_required(download_bytes, occupied);
    Ok(ModelSpace {
        required_free_bytes,
        download_bytes: download_bytes.saturating_sub(cached),
        free_bytes,
        memory_bytes,
        low_disk: free_bytes.is_some_and(|free| free < required_free_bytes),
        low_memory: broscribe_platform::model_download_low_memory(memory_bytes),
        unverified_licences,
    })
}

pub(super) fn model_check(ctx: &mut Ctx<'_>) -> Result<()> {
    let config = ctx.config()?;
    let registry = Registry::load(ctx.data_dir())?;
    let models = profile_models(&registry, &config.profile)?;
    let space = model_space(
        ctx.data_dir(),
        models.iter().map(|(entry, _)| *entry),
        false,
    )?;
    ctx.emit(crate::to_value(&space)?, |out| {
        writeln!(out, "{} bytes to download", space.download_bytes)?;
        if let Some(free) = space.free_bytes {
            writeln!(out, "{free} bytes free on this disk")?;
        }
        if let Some(memory) = space.memory_bytes {
            writeln!(out, "{memory} bytes of memory")?;
        }
        if space.low_disk {
            writeln!(out, "Free up disk space before downloading.")?;
        }
        if space.low_memory {
            writeln!(
                out,
                "Large speech models may be slow with less than 8 GiB of memory."
            )?;
        }
        for id in &space.unverified_licences {
            writeln!(out, "{id}: licence acknowledgement required")?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod seed_tests {
    use super::*;
    use broscribe_core::PersonId;

    #[test]
    fn seed_people_keeps_lowest_person_id_precedence_on_shared_email() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let id_a = PersonId::parse("p-000001").unwrap();
        let id_b = PersonId::parse("p-000002").unwrap();
        let mut a = Person::new(id_a.clone(), "Alpha Example");
        a.emails.push("a@example.test".into());
        let mut b = Person::new(id_b.clone(), "Beta Example");
        b.emails.push("b@example.test".into());
        lib.write(|tx| {
            tx.save_person_with_notes(&a, "keep alpha notes")?;
            tx.save_person(&b)
        })
        .unwrap();

        let contacts = vec![
            Contact {
                name: Some("Alpha".into()),
                emails: vec!["a@example.test".into(), "b@example.test".into()],
            },
            Contact {
                name: Some("Followup".into()),
                emails: vec!["b@example.test".into(), "c@example.test".into()],
            },
        ];
        let (created, updated) =
            ops::with_index(&lib, |tx, index| seed_people(tx, index, &contacts)).unwrap();
        assert_eq!((created, updated), (0, 2));

        let (loaded_a, notes_a) = lib.load_person_with_notes(&id_a).unwrap();
        let loaded_b = lib.load_person(&id_b).unwrap();
        assert_eq!(notes_a, "keep alpha notes");
        assert!(loaded_a.emails.contains(&"b@example.test".to_owned()));
        assert!(loaded_a.emails.contains(&"c@example.test".to_owned()));
        assert!(!loaded_b.emails.contains(&"c@example.test".to_owned()));
    }

    #[test]
    fn setup_me_refreshes_every_meeting_and_lists_every_kept_template() {
        use broscribe_core::schema::{Assignment, Meeting, Source, Speaker};
        use broscribe_core::{SpeakerId, paths};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(tmp.path());
        let mut me = Person::new(PersonId::parse("p-000001").unwrap(), "Alpha Example");
        me.is_self = true;
        let guest = Person::new(PersonId::parse("p-000002").unwrap(), "Beta Example");
        let meetings = ["m-0000a1", "m-0000b2"].map(|id| {
            let mut m = Meeting::new(MeetingId::parse(id).unwrap(), Source::Import, now());
            for (n, person) in [(1, &me), (2, &guest)] {
                let mut speaker = Speaker::new(SpeakerId::new(n).unwrap(), "t0");
                speaker.assignment = Assignment::Confirmed;
                speaker.person_id = Some(person.id.clone());
                m.speakers.push(speaker);
            }
            m.template_results.push(
                serde_json::from_value(json!({
                    "template_id": "notes", "template_name": "Notes", "instructions_sha256": "",
                    "provider": "synthetic", "created_at": m.started_at, "markdown": "Rendered",
                }))
                .unwrap(),
            );
            m
        });
        let dirs = ops::with_index(&lib, |tx, index| {
            for person in [&me, &guest] {
                tx.save_person(person)?;
                index.upsert_person(tx, person)?;
            }
            let mut dirs = Vec::new();
            for m in &meetings {
                dirs.push(tx.create_meeting_dir(m)?);
                tx.save_meeting(m)?;
                index.upsert_meeting(tx, m)?;
            }
            Ok(dirs)
        })
        .unwrap();
        // A meeting that cannot be read keeps nobody from being edited.
        let damaged = dirs[0].with_file_name("damaged-0000c3");
        std::fs::create_dir(&damaged).unwrap();
        std::fs::write(damaged.join(paths::MEETING_JSON), "{ not json").unwrap();
        let templates: Vec<_> = dirs
            .iter()
            .map(|dir| dir.join(paths::MEETING_TEMPLATES_DIR).join("notes.md"))
            .collect();
        for file in &templates {
            std::fs::write(file, "Edited by hand").unwrap();
        }
        let shows = |text: &str| {
            dirs.iter().all(|dir| {
                std::fs::read_to_string(dir.join(paths::MEETING_MD))
                    .unwrap()
                    .contains(text)
            })
        };

        let emails = ["alpha@example.test".to_owned()];
        ops::with_index(&lib, |tx, index| upsert_me(tx, index, None, &emails, false)).unwrap();
        assert!(shows("alpha@example.test"), "a first e-mail, same name");

        let contacts = [Contact {
            name: Some("Beta Example".into()),
            emails: vec!["beta@example.test".into()],
        }];
        ops::with_index(&lib, |tx, index| seed_people(tx, index, &contacts)).unwrap();
        assert!(shows("beta@example.test"), "an imported first e-mail");

        ops::with_index(&lib, |tx, index| {
            upsert_me(tx, index, Some("Alpha Renamed"), &[], false)
        })
        .unwrap();
        assert!(shows("Alpha Renamed"));
        let activity = broscribe_core::activity::snapshot(
            &lib,
            &broscribe_platform::fakes::FakeProcessProbe::new(1),
            now(),
        )
        .unwrap();
        let kept = &activity.cleanup_details["template-files"].text;
        for file in &templates {
            assert!(kept.contains(&file.display().to_string()), "{kept}");
        }

        // Stopped right after the person's file, either way leaves every
        // meeting to the next index repair.
        let contacts = [Contact {
            name: Some("Beta Example".into()),
            emails: vec!["second@example.test".into()],
        }];
        let mut beta = lib.load_person(&guest.id).unwrap();
        beta.emails.clear();
        ops::with_index(&lib, |tx, index| {
            tx.save_person(&beta)?;
            index.upsert_person(tx, &beta)
        })
        .unwrap();
        for (seeding, new) in [(false, "Alpha Again"), (true, "second@example.test")] {
            broscribe_core::fsutil::fail_next_dir_sync_for(Some(paths::PERSON_MD));
            ops::with_index(&lib, |tx, index| {
                if seeding {
                    seed_people(tx, index, &contacts).map(drop)
                } else {
                    upsert_me(tx, index, Some("Alpha Again"), &[], false).map(drop)
                }
            })
            .unwrap_err();
            assert!(!shows(new));
            assert_eq!(Index::health(lib.root()).unwrap().meetings.len(), 2);
            lib.write(|tx| Index::repair_pending(tx).map(drop)).unwrap();
            assert!(shows(new));
        }
    }

    #[test]
    fn upsert_me_checked_fences_conflicting_edits_and_preserves_untouched_fields() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let mut me = Person::new(lib.new_person_id(), "Jordan Current");
        me.is_self = true;
        me.emails = vec!["current@example.test".into()];
        ops::with_index(&lib, |tx, index| {
            tx.save_person(&me)?;
            index.upsert_person(tx, &me)
        })
        .unwrap();

        // Untouched name & emails leave the existing self person untouched.
        let (unchanged, created) = ops::with_index(&lib, |tx, index| {
            upsert_me_checked(tx, index, None, &[], None, false)
        })
        .unwrap();
        assert!(!created);
        assert_eq!(unchanged.name, "Jordan Current");
        assert_eq!(unchanged.emails, ["current@example.test"]);

        // Expected absence rejects first enrollment when a Me person was created concurrently.
        let err = ops::with_index(&lib, |tx, index| {
            upsert_me_checked(
                tx,
                index,
                Some("First User"),
                &["first@example.test".into()],
                Some(MeExpectation {
                    absent: true,
                    ..Default::default()
                }),
                false,
            )
        })
        .unwrap_err();
        assert_eq!(err.code(), "stale_person");
        assert_eq!(lib.self_person().unwrap().unwrap().name, "Jordan Current");

        // Wrong expected_self_id rejects even when name and emails are untouched.
        let err = ops::with_index(&lib, |tx, index| {
            upsert_me_checked(
                tx,
                index,
                None,
                &[],
                Some(MeExpectation {
                    self_id: Some("p-wrong-id"),
                    ..Default::default()
                }),
                false,
            )
        })
        .unwrap_err();
        assert_eq!(err.code(), "stale_person");

        // Conflicting name edit is rejected with stale_person without overwriting.
        let err = ops::with_index(&lib, |tx, index| {
            upsert_me_checked(
                tx,
                index,
                Some("Jordan Setup"),
                &[],
                Some(MeExpectation {
                    self_id: Some(me.id.as_str()),
                    name: Some("Jordan Stale"),
                    ..Default::default()
                }),
                false,
            )
        })
        .unwrap_err();
        assert_eq!(err.code(), "stale_person");
        assert_eq!(lib.self_person().unwrap().unwrap().name, "Jordan Current");

        // Conflicting email addition is rejected when baseline emails changed.
        let err = ops::with_index(&lib, |tx, index| {
            upsert_me_checked(
                tx,
                index,
                None,
                &["added@example.test".into()],
                Some(MeExpectation {
                    self_id: Some(me.id.as_str()),
                    emails: Some(&["old@example.test".into()]),
                    ..Default::default()
                }),
                false,
            )
        })
        .unwrap_err();
        assert_eq!(err.code(), "stale_person");
        assert_eq!(
            lib.self_person().unwrap().unwrap().emails,
            ["current@example.test"]
        );

        // Matching baseline allows an explicit email addition without changing name.
        let (updated, _) = ops::with_index(&lib, |tx, index| {
            upsert_me_checked(
                tx,
                index,
                None,
                &["added@example.test".into()],
                Some(MeExpectation {
                    self_id: Some(me.id.as_str()),
                    emails: Some(&["current@example.test".into()]),
                    ..Default::default()
                }),
                false,
            )
        })
        .unwrap();
        assert_eq!(updated.name, "Jordan Current");
        assert_eq!(
            updated.emails,
            ["current@example.test", "added@example.test"]
        );

        // Expected absence fails closed when any person profile file is unreadable.
        let lib_unreadable = Library::open(dir.path().join("lib-unreadable")).unwrap();
        let corrupt_dir = lib_unreadable.person_dir(&lib_unreadable.new_person_id());
        std::fs::create_dir_all(&corrupt_dir).unwrap();
        std::fs::write(
            corrupt_dir.join(broscribe_core::paths::PERSON_MD),
            "---\nbad: [yaml\n---\n",
        )
        .unwrap();
        let err = ops::with_index(&lib_unreadable, |tx, index| {
            upsert_me_checked(
                tx,
                index,
                Some("First User"),
                &[],
                Some(MeExpectation {
                    absent: true,
                    ..Default::default()
                }),
                false,
            )
        })
        .unwrap_err();
        assert_eq!(err.code(), "schema");
        assert!(lib_unreadable.self_person().unwrap().is_none());
    }
}
