//! Review and consolidate person records across the library.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map::Entry},
    fs,
    io::{ErrorKind, Read as _, Seek as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use super::{
    Clip,
    identity_review::{review_min, review_revision},
    person_names,
};
use crate::{
    Error, Library, MeetingId, PersonId, Result, WriteTx,
    cleanup::StoreRoot,
    config::Thresholds,
    fsutil, identity,
    index::Index,
    learning, live_identity,
    schema::{
        self, Meeting, Person, Strength, VoiceprintKind, VoiceprintOrigin, VoiceprintSource,
        Voiceprints,
    },
};

const PENDING: &str = ".merge-pending.json";
const REDIRECTS: &str = ".merge-redirects";
pub(super) const SEPARATE: &str = ".merge-exclusions.json";

#[cfg(test)]
thread_local! {
    pub(in crate::ops) static BEFORE_ENROLLMENT_COPY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PersonPair(pub PersonId, pub PersonId);

impl PersonPair {
    pub fn new(a: PersonId, b: PersonId) -> Self {
        if a <= b { Self(a, b) } else { Self(b, a) }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersonDuplicate {
    pub pair: PersonPair,
    pub names: [String; 2],
    #[serde(default)]
    pub companies: [Option<String>; 2],
    #[serde(default)]
    pub roles: [Option<String>; 2],
    pub samples: [Option<VoiceprintSource>; 2],
    /// Where each sample plays ([`super::clip_of_sample`]), read with it.
    #[serde(skip)]
    pub sample_clips: [Option<Clip>; 2],
    pub score: f32,
    pub meeting_count: usize,
    pub keep: PersonId,
    pub keep_locked: bool,
    pub revision: String,
}

/// A comparison opened for two explicitly selected profiles.
#[derive(Clone, Debug, Serialize)]
pub struct PersonMergePreview {
    pub pair: PersonPair,
    pub names: [String; 2],
    pub companies: [Option<String>; 2],
    pub roles: [Option<String>; 2],
    pub samples: [Option<VoiceprintSource>; 2],
    /// Where each sample plays ([`super::clip_of_sample`]), read with it.
    #[serde(skip)]
    pub sample_clips: [Option<Clip>; 2],
    pub keep: PersonId,
    pub keep_locked: bool,
    pub revision: String,
}

impl From<&PersonDuplicate> for PersonMergePreview {
    fn from(suggestion: &PersonDuplicate) -> Self {
        Self {
            pair: suggestion.pair.clone(),
            names: suggestion.names.clone(),
            companies: suggestion.companies.clone(),
            roles: suggestion.roles.clone(),
            samples: suggestion.samples.clone(),
            sample_clips: suggestion.sample_clips.clone(),
            keep: suggestion.keep.clone(),
            keep_locked: suggestion.keep_locked,
            revision: suggestion.revision.clone(),
        }
    }
}

const MANUAL_REVISION: &str = "manual:";

pub fn preview_person_merge(
    lib: &Library,
    pair: &PersonPair,
    model: &str,
) -> Result<PersonMergePreview> {
    preview_person_merge_with_clips(lib, pair, model, true)
}

fn preview_person_merge_with_clips(
    lib: &Library,
    pair: &PersonPair,
    model: &str,
    resolve_clips: bool,
) -> Result<PersonMergePreview> {
    if pending_person_merge(lib)?.is_some() {
        return Err(Error::InvalidInput(
            "Finish the pending profile merge first.".into(),
        ));
    }
    let pair = PersonPair::new(pair.0.clone(), pair.1.clone());
    if pair.0 == pair.1 {
        return Err(Error::InvalidInput("Select two different people.".into()));
    }
    let index = Index::open_unmigrated(lib.root())?;
    let read_profile = |id: &PersonId| -> Result<_> {
        let (person, notes) = lib.load_person_with_notes(id)?;
        let prints = lib.load_own_voiceprints(id)?;
        let sample = super::reference_sample(&prints, id, Some(model));
        let meetings: BTreeSet<_> = index
            .person_meeting_candidates(id)?
            .into_iter()
            .map(|candidate| candidate.meeting_id)
            .collect();
        let revision = review_revision(&(&person, notes, prints, &meetings))?;
        Ok((person, sample, meetings.len(), revision))
    };
    let (a, a_sample, a_meetings, a_revision) = read_profile(&pair.0)?;
    let (b, b_sample, b_meetings, b_revision) = read_profile(&pair.1)?;
    if a.is_self && b.is_self {
        return Err(Error::InvalidInput(
            "Two profiles marked as you cannot be merged.".into(),
        ));
    }
    let keep_id = if b.is_self
        || (!a.is_self
            && ((a.needs_review && !b.needs_review)
                || (a.needs_review == b.needs_review && b_meetings > a_meetings)))
    {
        b.id.clone()
    } else {
        a.id.clone()
    };
    let revision = review_revision(&(model, a_revision, b_revision))?;
    let clip = |id: &PersonId, sample: &Option<VoiceprintSource>| {
        resolve_clips
            .then(|| super::clip_of_sample(lib, id, sample.as_ref()?))
            .flatten()
    };
    Ok(PersonMergePreview {
        sample_clips: [clip(&pair.0, &a_sample), clip(&pair.1, &b_sample)],
        names: [super::review_person_name(&a), super::review_person_name(&b)],
        companies: [a.company, b.company],
        roles: [a.role, b.role],
        samples: [a_sample, b_sample],
        pair,
        keep: keep_id,
        keep_locked: a.is_self || b.is_self,
        revision: format!("{MANUAL_REVISION}{revision}"),
    })
}

pub(super) fn file(lib: &Library, name: &str) -> PathBuf {
    lib.root().join(crate::paths::PEOPLE_DIR).join(name)
}

pub(super) fn read_optional<T: serde::de::DeserializeOwned>(
    lib: &Library,
    name: &str,
) -> Result<Option<T>> {
    match fsutil::read_json(&file(lib, name)) {
        Ok(value) => Ok(Some(value)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) struct DuplicateVoice {
    id: PersonId,
    voice: Vec<f32>,
    norm: f64,
    prints: Arc<Voiceprints>,
    sample: Option<VoiceprintSource>,
}

struct Profile {
    meetings: BTreeSet<MeetingId>,
    revision: String,
}

impl Profile {
    fn read(index: &Index, voice: &DuplicateVoice, person: &Person, notes: &str) -> Result<Self> {
        let meetings = index
            .person_meeting_candidates(&person.id)?
            .into_iter()
            .filter(|candidate| {
                candidate.relations.iter().any(|r| {
                    matches!(
                        r,
                        crate::index::PersonRelation::Speaker | crate::index::PersonRelation::Line
                    )
                })
            })
            .map(|candidate| candidate.meeting_id)
            .collect();
        Ok(Self {
            meetings,
            revision: review_revision(&(person, notes, voice.prints.as_ref()))?,
        })
    }
}

pub fn person_duplicates(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<Vec<PersonDuplicate>> {
    duplicates_using(
        lib,
        model,
        thresholds,
        None,
        |lib, id| lib.load_voiceprints(id).map(Arc::new),
        |person, sample| super::clip_of_sample(lib, person, sample),
    )
}

pub fn review_person_duplicates(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    files: &mut super::ReviewFiles<'_>,
) -> Result<Vec<PersonDuplicate>> {
    duplicates_using(
        lib,
        model,
        thresholds,
        None,
        super::review_voice_files::read,
        |person, sample| files.sample_clip(person, sample),
    )
}

pub(super) fn review_person_duplicate_count(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<usize> {
    let mut count = 0;
    visit_duplicates(
        lib,
        model,
        thresholds,
        None,
        super::review_voice_files::read,
        |_, _, _, _, _| {
            count += 1;
            Ok(())
        },
    )?;
    Ok(count)
}

fn duplicates_using(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    only: Option<&PersonPair>,
    read_prints: impl Fn(&Library, &PersonId) -> Result<Arc<Voiceprints>>,
    mut clip_of_sample: impl FnMut(&PersonId, &VoiceprintSource) -> Option<Clip>,
) -> Result<Vec<PersonDuplicate>> {
    let mut pairs = Vec::new();
    let mut profiles = BTreeMap::new();
    let mut clips: BTreeMap<PersonId, Option<Clip>> = BTreeMap::new();
    visit_duplicates(
        lib,
        model,
        thresholds,
        only,
        read_prints,
        |index, pair, a, b, score| {
            let (a_voice, a_person, _) = a;
            let (b_voice, b_person, _) = b;
            for (voice, person, notes) in [a, b] {
                if let Entry::Vacant(entry) = profiles.entry(person.id.clone()) {
                    entry.insert(Profile::read(index, voice, person, notes)?);
                }
            }
            let a = &profiles[&a_person.id];
            let b = &profiles[&b_person.id];
            let keep = if b_person.is_self
                || (!a_person.is_self
                    && ((a_person.needs_review && !b_person.needs_review)
                        || (a_person.needs_review == b_person.needs_review
                            && b.meetings.len() > a.meetings.len())))
            {
                &b_person.id
            } else {
                &a_person.id
            };
            pairs.push(PersonDuplicate {
                pair,
                names: [
                    super::review_person_name(a_person),
                    super::review_person_name(b_person),
                ],
                companies: [a_person.company.clone(), b_person.company.clone()],
                roles: [a_person.role.clone(), b_person.role.clone()],
                samples: [a_voice.sample.clone(), b_voice.sample.clone()],
                sample_clips: [(a_person, a_voice), (b_person, b_voice)].map(|(person, voice)| {
                    clips
                        .entry(person.id.clone())
                        .or_insert_with(|| clip_of_sample(&person.id, voice.sample.as_ref()?))
                        .clone()
                }),
                score,
                meeting_count: a.meetings.union(&b.meetings).count(),
                keep: keep.clone(),
                keep_locked: a_person.is_self || b_person.is_self,
                revision: review_revision(&(
                    model,
                    &a.revision,
                    &b.revision,
                    &a.meetings,
                    &b.meetings,
                ))?,
            });
            Ok(())
        },
    )?;
    pairs.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.meeting_count.cmp(&a.meeting_count))
            .then_with(|| a.pair.cmp(&b.pair))
    });
    Ok(pairs)
}

type DuplicateSide<'a> = (&'a DuplicateVoice, &'a Person, &'a str);

/// Compares every two profiles, or just the two of `only`.
fn visit_duplicates(
    lib: &Library,
    model: &str,
    thresholds: Option<&Thresholds>,
    only: Option<&PersonPair>,
    read_prints: impl Fn(&Library, &PersonId) -> Result<Arc<Voiceprints>>,
    mut visit: impl FnMut(&Index, PersonPair, DuplicateSide<'_>, DuplicateSide<'_>, f32) -> Result<()>,
) -> Result<()> {
    let index = match Index::open_unmigrated(lib.root()) {
        Ok(index) => index,
        Err(Error::NotFound(_)) => return Ok(()),
        Err(e) => return Err(e),
    };
    let excluded: BTreeSet<PersonPair> = read_optional(lib, SEPARATE)?.unwrap_or_default();
    let pending = pending_person_merge(lib)?;
    let mut voices = Vec::new();
    for id in index.duplicate_person_ids()? {
        if only.is_some_and(|pair| pair.0 != id && pair.1 != id)
            || pending
                .as_ref()
                .is_some_and(|p| p.keep == id || p.source == id)
        {
            continue;
        }
        let prints = read_prints(lib, &id)?;
        if super::voiceprints_match(&id, &prints)
            && let Some(voice) = duplicate_voice(id, prints, model)?
        {
            voices.push(voice);
        }
    }

    // Only a possible duplicate needs its current person record. Count and
    // detail consult the same records, including self flags and removals.
    let mut people = BTreeMap::new();
    let min = review_min(thresholds);
    for (i, a) in voices.iter().enumerate() {
        for b in &voices[i + 1..] {
            if a.voice.len() != b.voice.len() {
                continue;
            }
            let score = identity::cosine_with_norms(&a.voice, a.norm, &b.voice, b.norm);
            if score < min {
                continue;
            }
            let pair = PersonPair::new(a.id.clone(), b.id.clone());
            if excluded.contains(&pair) {
                continue;
            }
            for voice in [a, b] {
                if let Entry::Vacant(entry) = people.entry(&voice.id) {
                    entry.insert(match lib.load_person_with_notes(&voice.id) {
                        Ok(profile) => Some(profile),
                        Err(Error::NotFound(_)) => None,
                        Err(error) => return Err(error),
                    });
                }
            }
            if let (Some((a_person, a_notes)), Some((b_person, b_notes))) =
                (&people[&a.id], &people[&b.id])
                && !(a_person.is_self && b_person.is_self)
            {
                visit(
                    &index,
                    pair,
                    (a, a_person, a_notes),
                    (b, b_person, b_notes),
                    score,
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn duplicate_voice(
    id: PersonId,
    prints: Arc<Voiceprints>,
    model: &str,
) -> Result<Option<DuplicateVoice>> {
    let mut voices = Vec::new();
    let mut sample = None;
    for print in prints
        .embeddings
        .iter()
        .filter(|p| p.model == model && p.strength == Strength::Confirmed)
    {
        if let Some(vector) = identity::usable_vector(&print.vector_b64, print.dim)?
            && vector.iter().any(|x| *x != 0.0)
        {
            voices.push(vector);
            if sample.is_none()
                && print.source.end > print.source.start
                && (print.source.meeting_id.is_some()
                    || (print.source.kind == crate::schema::VoiceprintKind::Enrollment
                        && print.source.sha256.is_some()))
            {
                sample = Some(print.source.clone());
            }
        }
    }
    Ok(identity::mean_normalized(&voices)
        .and_then(identity::vector_with_norm)
        .map(|(voice, norm)| DuplicateVoice {
            id,
            voice,
            norm,
            prints,
            sample,
        }))
}

pub fn dismiss_person_duplicate(tx: &mut WriteTx<'_>, pair: &PersonPair) -> Result<()> {
    let lib = tx.library().clone();
    let pair = PersonPair::new(pair.0.clone(), pair.1.clone());
    if pair.0 == pair.1 {
        return Err(Error::InvalidInput("Select two different people.".into()));
    }
    lib.load_person(&pair.0)?;
    lib.load_person(&pair.1)?;
    let mut excluded: BTreeSet<PersonPair> = read_optional(&lib, SEPARATE)?.unwrap_or_default();
    if let Some(edit) = &mut tx.review_edit {
        edit.exclusions(&lib)?;
    }
    excluded.insert(pair);
    fsutil::write_json_atomic(&file(&lib, SEPARATE), &excluded)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePeople {
    pub keep: PersonId,
    pub source: PersonId,
    pub revision: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingMerge {
    request: MergePeople,
    /// Meetings whose identity JSON may already be written even if the
    /// rendered Markdown or index did not finish.
    affected: BTreeSet<MeetingId>,
    cleanup: bool,
    /// The kept profile gets its first e-mail, which all its meetings show.
    #[serde(default)]
    first_email: bool,
    /// Marks observed on enrollment samples in `keep` before source retirement.
    /// Earlier pending merges listed every file in the folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified_enrollment: Vec<(String, crate::ledger::Mark)>,
    /// Whether committing this merge requested a background speaker recheck.
    #[serde(default)]
    learning_requested: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct MergePeopleOutcome {
    pub keep: PersonId,
    pub source: PersonId,
    pub meetings_changed: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_in_place: Vec<PathBuf>,
    /// Whether committing this merge queued a background speaker recheck.
    /// Kept off the serialized CLI/MCP JSON wire shape.
    #[serde(skip)]
    pub learning_requested: bool,
}

pub fn pending_person_merge(lib: &Library) -> Result<Option<MergePeople>> {
    Ok(read_optional::<PendingMerge>(lib, PENDING)?.map(|merge| merge.request))
}

/// Resolves attendance recorded before a merge. A restored profile (Undo)
/// takes precedence over its saved redirect, and a missing target is unlinked.
pub fn resolve_merged_person(lib: &Library, source: &PersonId) -> Result<Option<Person>> {
    // Attendance needs the full profile and leaves cycles unresolved.
    Ok(walk_redirects(lib, source, |id| match lib.load_person(id) {
        Ok(person) => Ok(Some(person)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    })?
    .and_then(|(_, person)| person))
}

pub fn resolve_merged_person_id(lib: &Library, source: &PersonId) -> Result<Option<PersonId>> {
    let (terminal, present) = owner_redirects(lib, source)?;
    Ok(present.then_some(terminal))
}

/// Keep the ID of an unreadable owner. A new assignment still requires
/// a readable profile, and forgetting one still requires RestoreProfile.
pub(super) fn owner_redirects(lib: &Library, source: &PersonId) -> Result<(PersonId, bool)> {
    let (id, present) = walk_redirects(lib, source, |id| {
        let path = lib.person_dir(id).join(crate::paths::PERSON_MD);
        match path.try_exists() {
            Ok(present) => Ok(present.then_some(())),
            // Without a redirect this ID is terminal either way. With one,
            // we must distinguish a merged profile from a restored one.
            Err(error) if crate::cleanup::present(&merge_redirect_path(lib.root(), id))? => {
                Err(Error::io_at(&path, error))
            }
            Err(_) => Ok(Some(())),
        }
    })?
    .ok_or_else(|| Error::Schema("Profile redirects form a cycle.".into()))?;
    Ok((id, present.is_some()))
}

fn walk_redirects<T>(
    lib: &Library,
    source: &PersonId,
    profile: impl Fn(&PersonId) -> Result<Option<T>>,
) -> Result<Option<(PersonId, Option<T>)>> {
    let mut id = source.clone();
    let mut visited = HashSet::new();
    while visited.insert(id.clone()) {
        if let Some(person) = profile(&id)? {
            return Ok(Some((id, Some(person))));
        }
        id = match fsutil::read_json(&merge_redirect_path(lib.root(), &id)) {
            Ok(keep) => keep,
            Err(Error::NotFound(_)) => return Ok(Some((id, None))),
            Err(error) => return Err(error),
        };
    }
    Ok(None)
}

pub(crate) fn merge_redirect_path(root: &Path, source: &PersonId) -> PathBuf {
    root.join(crate::paths::PEOPLE_DIR)
        .join(REDIRECTS)
        .join(format!("{source}.json"))
}

/// Write the redirect before deleting the source, under the writer lock.
pub(super) fn save_merge_redirect(
    tx: &WriteTx<'_>,
    source: &PersonId,
    keep: &PersonId,
) -> Result<()> {
    fsutil::create_dir_durable(&file(tx.library(), REDIRECTS))?;
    fsutil::write_json_atomic(&merge_redirect_path(tx.root(), source), keep)
}

/// Undo removes the redirect before the source can be forgotten again.
pub(super) fn remove_merge_redirect(tx: &WriteTx<'_>, source: &PersonId) -> Result<()> {
    let path = merge_redirect_path(tx.root(), source);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io_at(&path, e)),
    }
    match fsutil::sync_dir(&file(tx.library(), REDIRECTS)) {
        Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Apply the reviewed merge or resume the exact operation that was interrupted.
pub fn merge_people(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    request: &MergePeople,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<MergePeopleOutcome> {
    let lib = tx.library().clone();
    let path = file(&lib, PENDING);
    let existing = read_optional::<PendingMerge>(&lib, PENDING)?;
    // Finish any pending unconfirms touching `source` or `keep` before
    // capturing the merge baseline or validating its preview, so a rejected
    // sample cannot be copied onto the surviving profile and stranded.
    if existing.is_none() {
        super::finish_pending_unconfirms_for_people(tx, index, &[&request.source, &request.keep])?;
    }
    // A resumed merge may already have published part of its original state.
    if let Some(edit) = &mut tx.review_edit {
        edit.incomplete_baseline = existing.is_some();
        if existing.is_none() {
            edit.merge(&lib, request)?;
        }
    }
    let mut pending = if let Some(pending) = existing {
        if pending.request != *request {
            return Err(Error::InvalidInput(
                "Finish the pending profile merge first.".into(),
            ));
        }
        pending
    } else {
        let pair = PersonPair::new(request.keep.clone(), request.source.clone());
        let matches = if request.revision.starts_with(MANUAL_REVISION) {
            preview_person_merge_with_clips(&lib, &pair, model, false)?.revision == request.revision
        } else {
            duplicates_using(
                &lib,
                model,
                thresholds,
                Some(&pair),
                super::review_voice_files::read,
                |_, _| None,
            )?
            .iter()
            .any(|candidate| candidate.pair == pair && candidate.revision == request.revision)
        };
        if !matches {
            return Err(Error::InvalidInput(
                if request.revision.starts_with(MANUAL_REVISION) {
                    "These profiles changed. Open the merge preview again."
                } else {
                    "This duplicate suggestion changed. Review it again."
                }
                .into(),
            ));
        }
        PendingMerge {
            request: request.clone(),
            affected: BTreeSet::new(),
            cleanup: false,
            first_email: false,
            verified_enrollment: Vec::new(),
            learning_requested: false,
        }
    };

    let store = enrollment_store(&lib)?;
    let to = lib.person_dir(&request.keep).join(super::ENROLLMENT_DIR);
    if !pending.cleanup {
        let (mut keep, keep_notes) = lib.load_person_with_notes(&request.keep)?;
        let (source, source_notes) = lib.load_person_with_notes(&request.source)?;
        if source.is_self {
            return Err(Error::InvalidInput(
                "Keep your own profile when merging these people.".into(),
            ));
        }
        let source_prints = lib.load_own_voiceprints(&request.source)?;
        let mut prints = lib.load_own_voiceprints(&request.keep)?;
        pending.first_email |= keep.emails.is_empty() && !source.emails.is_empty();
        let enrollment = verified_enrollment_files(&lib, &source_prints)?;
        let mut enrollment_copies = Vec::new();
        pending.verified_enrollment.clear();
        for sample in enrollment {
            let dest = to.join(&sample.name);
            let present = match store.read_marked_bytes(&dest)? {
                Some((bytes, _)) if bytes == sample.bytes => true,
                Some(_) => return Err(enrollment_conflict(&dest)),
                None => false,
            };
            enrollment_copies.push((sample, present));
        }
        let source_fence = live_identity::forget_fence(&lib, source.id.as_str())?;
        let keep_fence = live_identity::forget_fence(&lib, keep.id.as_str())?;

        // Prepare every canonical meeting before making changes. An
        // unreadable meeting may hold a reference to the source profile.
        let mut meetings = Vec::new();
        let mut refresh = Vec::new();
        for home in lib.pick_meeting_homes(|probe| {
            let touches_source = super::meeting_references_person(&probe, &source.id)
                || probe
                    .live_attributions
                    .iter()
                    .any(|r| r.person_id.as_ref() == Some(&source.id))
                || pending.affected.contains(&probe.id);
            (touches_source
                || pending.first_email && super::meeting_references_person(&probe, &keep.id))
            .then_some((probe.id, touches_source))
        })? {
            let (id, touches_source) = home?;
            if !touches_source {
                tx.find_meeting_without_segments(&id)?;
                refresh.push(id);
                continue;
            }
            let mut meeting = tx.load_meeting(&id)?;
            let changed =
                remap_meeting(&mut meeting, &source.id, &keep, &source_fence, &keep_fence);
            if changed {
                super::check_overlay(&meeting, None).map_err(|e| {
                    Error::InvalidInput(format!(
                        "Review the conflicting speaker decisions in {} before merging: {e}",
                        meeting.id
                    ))
                })?;
                pending.affected.insert(meeting.id.clone());
            }
            if pending.affected.contains(&meeting.id) {
                super::guard_automatic_names(&mut meeting);
                meetings.push(meeting);
            }
        }

        append_unique(
            &mut keep.aliases,
            std::iter::once(source.name).chain(source.aliases),
            &keep.name,
        );
        append_unique(&mut keep.emails, source.emails, "");
        keep.company = keep.company.or(source.company);
        keep.role = keep.role.or(source.role);
        keep.needs_review &= source.needs_review;
        // The same note, or the one an interrupted merge already added below.
        let added = |rest: &str| rest.is_empty() || rest.ends_with("\n\n");
        let has_source = keep_notes.trim_end().strip_suffix(source_notes.trim_end());
        let notes = if source_notes.trim().is_empty() || has_source.is_some_and(added) {
            keep_notes
        } else if keep_notes.trim().is_empty() {
            source_notes
        } else {
            format!("{}\n\n{}", keep_notes.trim_end(), source_notes)
        };
        merge_voiceprints(&mut prints, source_prints);
        let models = prints
            .embeddings
            .iter()
            .map(|p| p.model.clone())
            .collect::<BTreeSet<_>>();
        strip_cleared_merge_samples(&meetings, &mut prints);
        for model in &models {
            super::cap_confirmed_voiceprints(&mut prints, model)?;
        }
        // Finish all fallible in-memory preparation before installing or
        // updating `.merge-pending.json`.
        fsutil::write_json_atomic(&path, &pending)?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_ENROLLMENT_COPY.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        for (sample, present) in enrollment_copies {
            let dest = to.join(&sample.name);
            let mark = copy_enrollment(&store, &dest, &sample.bytes, present)?;
            if mark != sample.mark {
                return Err(enrollment_conflict(&dest));
            }
            if let Some(edit) = &mut tx.review_edit {
                edit.enrollment_preflight(&sample.name, present);
            }
            pending.verified_enrollment.push((sample.name, mark));
        }
        let learning = learning::request_all(tx, models)?;
        pending.learning_requested = !learning.is_empty();
        // Record every affected meeting's repair mark in a single durable batch
        // before the profile, whose first e-mail they show, is published. So
        // saving M meetings does 1 journal write instead of M.
        tx.mark_meetings(meetings.iter().map(|m| &m.id).chain(&refresh))?;
        tx.save_person_with_notes(&keep, &notes)?;
        tx.save_voiceprints(&prints)?;
        index.upsert_person(tx, &keep)?;

        let names = person_names(&lib)?;
        let mut kept_templates = Vec::new();
        // Commit all index updates in one SQLite transaction.
        let mut saved_meetings = Vec::with_capacity(meetings.len());
        for mut meeting in meetings {
            live_identity::refresh_review_notes(&mut meeting, &names);
            meeting.updated_at = schema::now();
            tx.save_meeting_keeping_templates(&meeting, Some(&mut kept_templates))?;
            saved_meetings.push(meeting);
        }
        index.upsert_meetings_batch(tx, &saved_meetings)?;
        super::person_edit::rerender_keeping_templates(tx, index, &refresh, &mut kept_templates)?;
        crate::library::publish_kept_templates(&lib, &kept_templates);
        live_identity::replace_person_in_sidecars(
            tx,
            &request.source,
            &request.keep,
            &source_fence,
            &keep_fence,
        )?;
        remap_exclusions(&lib, request)?;
        pending.cleanup = true;
        fsutil::write_json_atomic(&path, &pending)?;
    }

    for (name, mark) in &pending.verified_enrollment {
        let dest = to.join(name);
        let Some(sha) = name.strip_suffix(".wav").filter(|sha| enrollment_hash(sha)) else {
            return Err(enrollment_conflict(&dest));
        };
        if !store
            .read_marked_bytes(&dest)?
            .is_some_and(|(bytes, current)| mark == &current && schema::sha256_hex(&bytes) == sha)
        {
            return Err(enrollment_conflict(&dest));
        }
    }
    let refresh = crate::manual_actions::before_owner_change(tx)?;
    save_merge_redirect(tx, &request.source, &request.keep)?;
    let listed: Vec<_> = pending
        .verified_enrollment
        .iter()
        .map(|(name, mark)| (std::ffi::OsString::from(name), mark.clone()))
        .collect();
    let left_in_place = match tx.delete_person_dir_listed(&request.source, &listed) {
        Ok(left) => left,
        Err(Error::NotFound(_)) => Vec::new(),
        Err(e) => return Err(e),
    };
    if !left_in_place.is_empty() {
        let retained: Vec<_> = left_in_place
            .iter()
            .map(|path| crate::cleanup::LeftItem {
                path: path.clone(),
                reason: crate::cleanup::Left::Unlisted,
            })
            .collect();
        crate::activity::CleanupReceipt::ProfileMerge.publish(
            &lib,
            "Profiles merged.".into(),
            &retained,
        )?;
    }
    let people = lib.root().join(crate::paths::PEOPLE_DIR);
    fsutil::sync_dir(&people)?;
    index.remove_person(tx, &request.source)?;
    if refresh {
        crate::manual_actions::after_owner_change(tx, index);
    }
    fs::remove_file(&path).map_err(|e| Error::io_at(&path, e))?;
    fsutil::sync_dir(&people)?;
    Ok(MergePeopleOutcome {
        keep: request.keep.clone(),
        source: request.source.clone(),
        meetings_changed: pending.affected.len(),
        left_in_place,
        learning_requested: pending.learning_requested,
    })
}

fn enrollment_conflict(path: &Path) -> Error {
    Error::InvalidInput(format!(
        "Conflicting enrollment file at {}. Move it aside and try again.",
        path.display()
    ))
}

pub(super) fn enrollment_store(lib: &Library) -> Result<StoreRoot> {
    StoreRoot::open(lib.root())?
        .ok_or_else(|| Error::NotFound(format!("library {}", lib.root().display())))
}

pub(super) fn copy_enrollment(
    store: &StoreRoot,
    path: &Path,
    bytes: &[u8],
    present: bool,
) -> Result<crate::ledger::Mark> {
    if present {
        return match store.read_marked_bytes(path)? {
            Some((current, mark)) if current == bytes => Ok(mark),
            _ => Err(enrollment_conflict(path)),
        };
    }
    store.create_marked_file(path, bytes)
}

fn enrollment_hash(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn append_unique(target: &mut Vec<String>, incoming: impl IntoIterator<Item = String>, own: &str) {
    let mut seen: HashSet<_> = target.iter().map(|v| super::fold(v)).collect();
    seen.insert(super::fold(own));
    target.extend(
        incoming
            .into_iter()
            .filter(|v| !v.trim().is_empty() && seen.insert(super::fold(v))),
    );
}

fn merge_voiceprints(keep: &mut Voiceprints, source: Voiceprints) {
    // A profile merge is not a new confirmation. Keep the survivor's
    // decisions on overlap and transfer the other removals with the audio.
    keep.inherit_removals(source.removed_confirmations);
    for mut print in source.embeddings {
        if keep.explicitly_removed(&print) {
            continue;
        }
        if let Some(origin) = VoiceprintOrigin::of_source(&print.source) {
            print.id = print.source.id_for(&keep.person_id, &print.model, origin);
        }
        if let Some(existing) = keep.embeddings.iter_mut().find(|p| p.id == print.id) {
            if existing.strength == Strength::Weak && print.strength == Strength::Confirmed {
                *existing = print;
            }
        } else {
            keep.embeddings.push(print);
        }
    }
}

/// Drops weak auto/reader samples (and conflicting reader samples on genuine
/// line conflicts) for affected speakers (both displayed and hidden grouped raw
/// members) whose automatic assignment to `keep` did not survive remapping or
/// `guard_automatic_names`, including on resumed merges. Preserves valid frozen
/// members, non-conflicting live-line reader samples, confirmed reader samples
/// on rejection-only, unrelated speakers, ambiguous legacy audio, and avoids
/// decoding centroids when no legacy ID-less Auto sample needs them.
fn strip_cleared_merge_samples(meetings: &[Meeting], prints: &mut Voiceprints) {
    if prints.embeddings.is_empty() || meetings.is_empty() {
        return;
    }
    let keep = prints.person_id.clone();
    let candidate_meetings: HashSet<MeetingId> = prints
        .embeddings
        .iter()
        .filter(|print| {
            print.source.line.is_none()
                && matches!(
                    print.source.kind,
                    VoiceprintKind::Auto | VoiceprintKind::Captions | VoiceprintKind::UiActivity
                )
        })
        .filter_map(|print| print.source.meeting_id.clone())
        .collect();
    if candidate_meetings.is_empty() {
        return;
    }

    for meeting in meetings {
        if !candidate_meetings.contains(&meeting.id) {
            continue;
        }
        let evidence = super::UserSpeakerEvidence::of(meeting);
        let mut policies: HashMap<crate::SpeakerId, (bool, bool)> = HashMap::new();
        for speaker in &meeting.speakers {
            if speaker.assignment == crate::schema::Assignment::Confirmed
                || super::auto_person(speaker) == Some(&keep)
            {
                continue;
            }
            let (line_conflict, drop_weak) = if super::is_grouped_member(meeting, speaker.id) {
                let raw_line_conflict = evidence
                    .raw_lines(speaker.id)
                    .iter()
                    .any(|line| line.person_id != keep);
                let raw_drop_weak =
                    raw_line_conflict || speaker.rejected_person_ids.contains(&keep);
                (raw_line_conflict, raw_drop_weak)
            } else {
                let shown_line_conflict = evidence.has_line_conflict(meeting, speaker.id, &keep);
                let shown_drop_weak = evidence
                    .conflict(meeting, speaker.id, Some(&keep))
                    .is_some();
                (shown_line_conflict, shown_drop_weak)
            };
            policies.insert(speaker.id, (line_conflict, drop_weak));
        }
        if policies.is_empty() {
            continue;
        }

        // Compute deterministic legacy weak-sample IDs at most once per meeting
        // and only when an ID-less legacy Auto sample in this namespace exists,
        // using model/timing metadata directly (no vector decode) so a damaged
        // centroid still collides and never makes an ambiguous print unique.
        let needs_legacy_ids = prints.embeddings.iter().any(|print| {
            print.source.line.is_none()
                && print.source.meeting_id.as_ref() == Some(&meeting.id)
                && print.source.kind == VoiceprintKind::Auto
                && print.source.speaker_id.is_none()
                && print.source.speaker_namespace == meeting.speaker_namespace
        });
        let unique_auto_ids: HashMap<crate::SpeakerId, String> = if needs_legacy_ids {
            let mut counts: HashMap<String, usize> = HashMap::new();
            let mut by_speaker: Vec<(crate::SpeakerId, String)> = Vec::new();
            for sp in &meeting.speakers {
                if let Some(id) = super::weak_sample_id(meeting, sp.id, &keep) {
                    *counts.entry(id.clone()).or_default() += 1;
                    by_speaker.push((sp.id, id));
                }
            }
            by_speaker
                .into_iter()
                .filter(|(_, id)| counts.get(id).copied().unwrap_or(0) == 1)
                .collect()
        } else {
            HashMap::new()
        };

        let should_drop =
            |print: &crate::schema::Voiceprint, line_conflict: bool, drop_weak: bool| -> bool {
                if line_conflict {
                    return true;
                }
                print.strength == Strength::Weak
                    && (print.source.kind == VoiceprintKind::Auto || drop_weak)
            };

        prints.embeddings.retain(|print| {
            if print.source.line.is_some()
                || print.source.meeting_id.as_ref() != Some(&meeting.id)
                || !matches!(
                    print.source.kind,
                    VoiceprintKind::Auto | VoiceprintKind::Captions | VoiceprintKind::UiActivity
                )
            {
                return true;
            }
            if let Some(recorded) = print.source.speaker_id
                && print.source.speaker_namespace == meeting.speaker_namespace
            {
                let Some(&(line_conflict, drop_weak)) = policies.get(&recorded) else {
                    return true;
                };
                if print.source.speaker_track.as_ref().is_some_and(|track| {
                    meeting.speaker(recorded).is_some_and(|s| &s.track != track)
                }) {
                    return true;
                }
                return !should_drop(print, line_conflict, drop_weak);
            }
            // Legacy / cross-namespace fallback: match unambiguously to one speaker;
            // leave genuinely ambiguous multi-speaker ranges untouched.
            let mut matched: Option<crate::SpeakerId> = None;
            for sp in &meeting.speakers {
                if super::sample_of_speaker(print, meeting, sp.id, unique_auto_ids.get(&sp.id)) {
                    if matched.is_some() {
                        return true;
                    }
                    matched = Some(sp.id);
                }
            }
            let Some(speaker_id) = matched else {
                return true;
            };
            let Some(&(line_conflict, drop_weak)) = policies.get(&speaker_id) else {
                return true;
            };
            !should_drop(print, line_conflict, drop_weak)
        });
    }
}

pub(super) struct VerifiedEnrollment {
    pub name: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
    pub mark: crate::ledger::Mark,
}

/// Only standalone readings listed by the person's voiceprints can move.
/// The enrollment writer records the full SHA-256 used in the WAV's name.
pub(super) fn verified_enrollment_files(
    lib: &Library,
    prints: &Voiceprints,
) -> Result<Vec<VerifiedEnrollment>> {
    let from = lib
        .person_dir(&prints.person_id)
        .join(super::ENROLLMENT_DIR);
    let Some(store) = crate::cleanup::StoreRoot::open(lib.root())? else {
        return Ok(Vec::new());
    };
    let hashes: BTreeSet<_> = prints
        .embeddings
        .iter()
        .map(|print| &print.source)
        .filter(|source| source.kind == VoiceprintKind::Enrollment && source.meeting_id.is_none())
        .filter_map(|source| source.sha256.as_ref())
        .filter(|sha| sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    let mut listed = Vec::new();
    for sha256 in hashes {
        let name = format!("{sha256}.wav");
        let Ok(Some(path)) = store.check(&from.join(&name), fs::Metadata::is_file) else {
            continue;
        };
        let mut file = fs::File::open(&path).map_err(|e| Error::io_at(&path, e))?;
        let mark = crate::ledger::opened_file_mark(&path, &mut file)?;
        let mut bytes = Vec::new();
        file.rewind()
            .and_then(|()| file.read_to_end(&mut bytes))
            .map_err(|e| Error::io_at(&path, e))?;
        if schema::sha256_hex(&bytes) == *sha256 {
            listed.push(VerifiedEnrollment {
                name,
                sha256: sha256.clone(),
                bytes,
                mark,
            });
        }
    }
    Ok(listed)
}

/// The source may already have been copied and be awaiting deletion.
pub(crate) fn check_profile_write(lib: &Library, person: &PersonId) -> Result<()> {
    check_profile_writes(lib, &[person])
}

/// Batch variant of [`check_profile_write`] that reads `.merge-pending.json`
/// once for all target profiles.
pub(crate) fn check_profile_writes(lib: &Library, people: &[&PersonId]) -> Result<()> {
    if let Some(merge) = pending_person_merge(lib)?
        && people.iter().any(|person| **person == merge.source)
    {
        return Err(source_write_busy());
    }
    Ok(())
}

/// Returns the source person of an active cleanup-phase merge, if any.
/// Batch preflights read this once and pass it to [`check_meeting_write_against`].
pub(crate) fn pending_meeting_write_source(lib: &Library) -> Result<Option<PersonId>> {
    Ok(read_optional::<PendingMerge>(lib, PENDING)?
        .filter(|merge| merge.cleanup)
        .map(|merge| merge.request.source))
}

pub(crate) fn check_meeting_write_against(
    pending_source: Option<&PersonId>,
    meeting: &Meeting,
) -> Result<()> {
    if let Some(source) = pending_source
        && (super::meeting_references_person(meeting, source)
            || meeting
                .live_attributions
                .iter()
                .any(|turn| turn.person_id.as_ref() == Some(source)))
    {
        return Err(source_write_busy());
    }
    Ok(())
}

pub(crate) fn check_meeting_write(lib: &Library, meeting: &Meeting) -> Result<()> {
    let source = pending_meeting_write_source(lib)?;
    check_meeting_write_against(source.as_ref(), meeting)
}

fn source_write_busy() -> Error {
    Error::LibraryBusy(
        "Finish the pending profile merge before editing or linking the source profile.".into(),
    )
}

pub(super) fn check_forget(lib: &Library, person: &PersonId) -> Result<()> {
    if pending_person_merge(lib)?
        .is_some_and(|merge| merge.source == *person || merge.keep == *person)
    {
        return Err(Error::InvalidInput(
            "Finish their pending profile merge before forgetting this person or voice.".into(),
        ));
    }
    Ok(())
}

pub(super) fn forget_exclusions(lib: &Library, person: &PersonId) -> Result<()> {
    let Some(mut pairs) = read_optional::<BTreeSet<PersonPair>>(lib, SEPARATE)? else {
        return Ok(());
    };
    let before = pairs.len();
    pairs.retain(|pair| pair.0 != *person && pair.1 != *person);
    if pairs.len() != before {
        fsutil::write_json_atomic(&file(lib, SEPARATE), &pairs)?;
    }
    Ok(())
}

fn remap_exclusions(lib: &Library, request: &MergePeople) -> Result<()> {
    let Some(old) = read_optional::<BTreeSet<PersonPair>>(lib, SEPARATE)? else {
        return Ok(());
    };
    let new: BTreeSet<_> = old
        .into_iter()
        .filter_map(|PersonPair(a, b)| {
            let a = if a == request.source {
                request.keep.clone()
            } else {
                a
            };
            let b = if b == request.source {
                request.keep.clone()
            } else {
                b
            };
            (a != b).then(|| PersonPair::new(a, b))
        })
        .collect();
    fsutil::write_json_atomic(&file(lib, SEPARATE), &new)
}

fn remap_meeting(
    meeting: &mut Meeting,
    source: &PersonId,
    keep: &Person,
    source_fence: &str,
    keep_fence: &str,
) -> bool {
    let replace = |person: &mut PersonId| {
        if person == source {
            *person = keep.id.clone();
            true
        } else {
            false
        }
    };
    let mut changed = false;
    let mut remapped_conflicts = Vec::new();
    for speaker in &mut meeting.speakers {
        let mut touched = speaker.person_id.as_mut().is_some_and(&replace);
        if let Some(promotion) = &mut speaker.live_promotion {
            touched |= replace(&mut promotion.person_id);
        }
        // Older meetings rely on the source person's tombstone. Once the
        // name points elsewhere, keep that decision with the original speech.
        if touched && source_fence != live_identity::NEVER_FORGOTTEN {
            meeting
                .speaker_forget_revisions
                .entry(speaker.id)
                .or_insert_with(|| format!("{:032x}", rand::random::<u128>()));
        }
        let mut remapped_evidence = false;
        if let Some(conflict) = &mut speaker.identity_conflict {
            remapped_evidence |= conflict.candidate.as_mut().is_some_and(&replace);
            for line in &mut conflict.lines {
                remapped_evidence |= replace(&mut line.person_id);
            }
        }
        if let Some(suggestion) = &mut speaker.suggestion {
            touched |= replace(&mut suggestion.person_id);
        }
        for person in &mut speaker.rejected_person_ids {
            remapped_evidence |= replace(person);
        }
        if remapped_evidence
            && speaker
                .identity_conflict
                .as_ref()
                .is_some_and(|c| c.unlinked_caption.is_none())
        {
            remapped_conflicts.push(speaker.id);
        }
        if !touched && !remapped_evidence {
            continue;
        }
        changed = true;
        speaker.rejected_person_ids.sort();
        speaker.rejected_person_ids.dedup();
        if let Some(person) = speaker.named_person().cloned() {
            if speaker.assignment == crate::schema::Assignment::Confirmed {
                speaker
                    .rejected_person_ids
                    .retain(|rejected| *rejected != person);
            } else if speaker.rejected_person_ids.contains(&person) {
                speaker.person_id = None;
                speaker.assignment = crate::schema::Assignment::None;
                speaker.auto_source = None;
                speaker.score = None;
            }
        } else if speaker
            .suggestion
            .as_ref()
            .is_some_and(|s| speaker.rejected_person_ids.contains(&s.person_id))
        {
            speaker.suggestion = None;
            speaker.assignment = crate::schema::Assignment::None;
            speaker.auto_source = None;
            speaker.score = None;
        }
    }
    for participant in &mut meeting.participants {
        if participant.person_id.as_mut().is_some_and(&replace) {
            participant.is_self = keep.is_self;
            changed = true;
        }
    }
    for correction in &mut meeting.utterance_people {
        changed |= replace(&mut correction.person_id);
    }
    for review in &mut meeting.live_attributions {
        if review.person_id.as_mut().is_some_and(&replace) {
            live_identity::remap_forget_fence(&mut review.forget_fence, source_fence, keep_fence);
            changed = true;
        }
    }
    for generated in meeting.generated_mut() {
        for person in generated.line_people_mut().values_mut() {
            changed |= replace(person);
        }
    }
    if changed {
        // The normal guard rechecks shown speakers. A grouped speaker's own
        // evidence still matters when it is eventually shown on its own.
        remapped_conflicts.retain(|&id| super::is_grouped_member(meeting, id));
        if !remapped_conflicts.is_empty() {
            let evidence = super::UserSpeakerEvidence::of(meeting);
            for id in remapped_conflicts {
                let speaker = meeting.speaker_mut(id).expect("existing speaker");
                let candidate = speaker
                    .identity_conflict
                    .as_ref()
                    .and_then(|c| c.candidate.as_ref());
                speaker.identity_conflict = evidence.raw_conflict(speaker, candidate);
            }
        }
        super::mark_generated_stale(meeting);
    }
    changed
}
