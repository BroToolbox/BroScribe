//! Ordinary person edits and their Undo (UI31), and the read-only person
//! projection of `people show` / MCP `get_person` (CL17, CL20).

use super::*;
use crate::ops::{
    PersonEditSpec, PersonField, edit_person, person_state, person_view, undo_person_edit,
};

fn ana_named(meeting_id: &str, day: u32) -> Meeting {
    let mut s = spk(1, None);
    s.person_id = Some(pid(ANA));
    s.assignment = Assignment::Confirmed;
    meeting(meeting_id, day, vec![s])
}

fn library() -> (TempDir, Library) {
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.aliases.push("Aninha".into());
    ana.emails.push("ana@example.com".into());
    let bia = Person::new(pid(BIA), "Bia Example");
    setup(
        vec![(ana, vec![basis(0)]), (bia, vec![])],
        vec![ana_named(MA, 1)],
    )
}

fn edit(lib: &Library, spec: &PersonEditSpec) -> Result<crate::ops::PersonEditOutcome> {
    with_index(lib, |tx, index| edit_person(tx, index, &pid(ANA), spec))
}

fn undo(lib: &Library, undo_id: &str) -> Result<crate::ops::PersonEditOutcome> {
    with_index(lib, |tx, index| {
        undo_person_edit(tx, index, &pid(ANA), undo_id)
    })
}

fn code(r: Result<impl std::fmt::Debug>) -> &'static str {
    r.unwrap_err().code()
}

#[test]
fn an_edit_is_undone_to_the_exact_previous_values() {
    let (_tmp, lib) = library();
    let before = person_state(&lib, &pid(ANA)).unwrap();
    let saved = edit(
        &lib,
        &PersonEditSpec {
            expected: Some(before.revision.clone()),
            name: Some("Ana Silva".into()),
            aliases: Some(vec!["Ani".into()]),
            notes: Some("Prefers mornings.\n".into()),
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    assert!(saved.changed);
    assert_eq!(
        saved.fields,
        vec![PersonField::Name, PersonField::Aliases, PersonField::Notes]
    );
    assert_eq!(saved.meetings_rerendered, 1);
    assert!(md(&lib, MA).contains("Ana Silva"));
    let now = person_state(&lib, &pid(ANA)).unwrap();
    assert_eq!(now.revision, saved.revision, "the next edit's baseline");
    assert_eq!(now.person.emails, before.person.emails, "untouched");
    let undo_id = saved.undo_id.unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let file = lib.person_dir(&pid(ANA)).join(crate::ops::PERSON_UNDO_FILE);
        let mode = fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let undone = undo(&lib, &undo_id).unwrap();
    assert_eq!(undone.undo_id, None, "no redo");
    let after = person_state(&lib, &pid(ANA)).unwrap();
    assert_eq!(after.person, before.person);
    assert_eq!(after.notes, before.notes);
    assert_eq!(after.revision, before.revision);
    assert!(md(&lib, MA).contains("Ana Example"));
    assert_eq!(code(undo(&lib, &undo_id)), "undo_unavailable", "used once");
    assert_eq!(code(undo(&lib, "pu-unknown")), "undo_unavailable");
}

#[test]
fn an_undo_that_could_not_be_saved_can_be_tried_again() {
    let (_tmp, lib) = library();
    let spec = PersonEditSpec {
        name: Some("Ana Silva".into()),
        ..PersonEditSpec::default()
    };
    let undo_id = edit(&lib, &spec).unwrap().undo_id.unwrap();
    let journal = lib
        .root()
        .join(paths::INDEX_DIR)
        .join(crate::index::PENDING_REPAIR);
    fs::create_dir(&journal).unwrap();
    undo(&lib, &undo_id).unwrap_err();
    assert_eq!(lib.load_person(&pid(ANA)).unwrap().name, "Ana Silva");
    fs::remove_dir(&journal).unwrap();
    undo(&lib, &undo_id).unwrap();
    assert_eq!(lib.load_person(&pid(ANA)).unwrap().name, "Ana Example");

    // Once the profile is back the Undo is used up, also when a later step
    // fails: it never takes back the same edit made again.
    for step in ["person.md", "meeting.md"] {
        let undo_id = edit(&lib, &spec).unwrap().undo_id.unwrap();
        // A profile without a hue gets one in the same write.
        let profile = lib.person_dir(&pid(ANA)).join(paths::PERSON_MD);
        let text = fs::read_to_string(&profile).unwrap();
        let without: Vec<_> = text.lines().filter(|l| !l.starts_with("hue:")).collect();
        assert_eq!(without.len() + 1, text.lines().count());
        fs::write(&profile, without.join("\n") + "\n").unwrap();
        stop_after(step);
        let undone = undo(&lib, &undo_id).unwrap();
        let now = person_state(&lib, &pid(ANA)).unwrap();
        assert_eq!(now.person.name, "Ana Example");
        assert_eq!(undone.revision, now.revision);
        assert_eq!(listed(&lib), BTreeSet::from([mid(MA)]), "{step}");
        let again = edit(&lib, &spec).unwrap().undo_id.unwrap();
        assert_eq!(code(undo(&lib, &undo_id)), "undo_unavailable");
        undo(&lib, &again).unwrap();
    }
}

#[test]
fn concurrent_editors_conflict_only_on_the_same_field() {
    let (_tmp, lib) = library();
    let seen = person_state(&lib, &pid(ANA)).unwrap().revision;
    edit(
        &lib,
        &PersonEditSpec {
            expected: Some(seen.clone()),
            name: Some("Ana Silva".into()),
            ..PersonEditSpec::default()
        },
    )
    .unwrap();

    // Another field, same stale baseline: applies, the new name stays.
    edit(
        &lib,
        &PersonEditSpec {
            expected: Some(seen.clone()),
            notes: Some("Team lead.".into()),
            add_emails: vec!["ana.silva@example.com".into()],
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    let now = person_state(&lib, &pid(ANA)).unwrap();
    assert_eq!(now.person.name, "Ana Silva");
    assert_eq!(now.notes, "Team lead.");
    assert_eq!(now.person.emails.len(), 2);

    // The same field from the stale baseline: refused, nothing written.
    let stale = edit(
        &lib,
        &PersonEditSpec {
            expected: Some(seen),
            name: Some("Ana Costa".into()),
            notes: Some("overwritten".into()),
            ..PersonEditSpec::default()
        },
    );
    assert_eq!(code(stale), "stale_person");
    assert_eq!(person_state(&lib, &pid(ANA)).unwrap(), now);
}

#[test]
fn undo_is_refused_after_a_later_edit_of_the_same_field() {
    let (_tmp, lib) = library();
    let first = edit(
        &lib,
        &PersonEditSpec {
            name: Some("Ana Silva".into()),
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    edit(
        &lib,
        &PersonEditSpec {
            name: Some("Ana Costa".into()),
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    assert_eq!(code(undo(&lib, &first.undo_id.unwrap())), "stale_person");
    assert_eq!(
        person_state(&lib, &pid(ANA)).unwrap().person.name,
        "Ana Costa"
    );
}

#[test]
fn undo_never_takes_an_email_someone_else_now_has() {
    let (_tmp, lib) = library();
    let removed = edit(
        &lib,
        &PersonEditSpec {
            remove_emails: vec!["ANA@example.com".into()],
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    with_index(&lib, |tx, index| {
        edit_person(
            tx,
            index,
            &pid(BIA),
            &PersonEditSpec {
                emails: Some(vec!["ana@example.com".into()]),
                ..PersonEditSpec::default()
            },
        )
    })
    .unwrap();
    assert_eq!(
        code(undo(&lib, &removed.undo_id.unwrap())),
        "undo_unavailable"
    );
    assert!(
        person_state(&lib, &pid(ANA))
            .unwrap()
            .person
            .emails
            .is_empty()
    );
    // And an edit cannot take it either.
    let taken = edit(
        &lib,
        &PersonEditSpec {
            add_emails: vec!["ana@example.com".into()],
            ..PersonEditSpec::default()
        },
    );
    assert_eq!(code(taken), "invalid_input");
}

#[test]
fn forgetting_the_person_ends_every_undo_and_recreates_nothing() {
    let (_tmp, lib) = library();
    let saved = edit(
        &lib,
        &PersonEditSpec {
            name: Some("Ana Silva".into()),
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    with_index(&lib, |tx, index| forget_person(tx, index, ANA)).unwrap();
    assert!(!lib.person_dir(&pid(ANA)).exists());
    assert_eq!(code(undo(&lib, &saved.undo_id.unwrap())), "not_found");
    assert!(!lib.person_dir(&pid(ANA)).exists(), "no person, no voice");
    let stale = edit(
        &lib,
        &PersonEditSpec {
            name: Some("Ana Example".into()),
            ..PersonEditSpec::default()
        },
    );
    assert_eq!(code(stale), "not_found");
}

#[test]
fn undo_after_forget_voice_restores_names_only() {
    let (_tmp, lib) = library();
    let saved = edit(
        &lib,
        &PersonEditSpec {
            name: Some("Ana Silva".into()),
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    with_index(&lib, |tx, index| forget_voice(tx, index, ANA)).unwrap();
    undo(&lib, &saved.undo_id.unwrap()).unwrap();
    assert_eq!(
        person_state(&lib, &pid(ANA)).unwrap().person.name,
        "Ana Example"
    );
    assert!(
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    assert!(
        !lib.person_dir(&pid(ANA))
            .join(paths::VOICEPRINTS_JSON)
            .exists()
    );
}

#[test]
fn edits_keep_me_and_refuse_bad_values_without_writing() {
    let (_tmp, lib) = library();
    let mut me = lib.load_person(&pid(ANA)).unwrap();
    me.is_self = true;
    lib.write(|tx| tx.save_person(&me)).unwrap();
    let before = person_state(&lib, &pid(ANA)).unwrap();
    for bad in [
        PersonEditSpec {
            name: Some("Ana\u{202E}Evil".into()),
            ..PersonEditSpec::default()
        },
        PersonEditSpec {
            name: Some("   ".into()),
            ..PersonEditSpec::default()
        },
        PersonEditSpec {
            add_emails: vec!["not-an-address".into()],
            ..PersonEditSpec::default()
        },
        PersonEditSpec {
            aliases: Some(vec!["A".into()]),
            add_aliases: vec!["B".into()],
            ..PersonEditSpec::default()
        },
    ] {
        assert_eq!(code(edit(&lib, &bad)), "invalid_input");
    }
    assert_eq!(person_state(&lib, &pid(ANA)).unwrap(), before);
    let renamed = edit(
        &lib,
        &PersonEditSpec {
            name: Some("Ana Silva".into()),
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    assert!(renamed.person.is_self, "an edit never changes Me");
    let unchanged = edit(&lib, &PersonEditSpec::default()).unwrap();
    assert!(!unchanged.changed && unchanged.undo_id.is_none());
}

#[test]
fn new_emails_need_one_separator_but_existing_values_are_preserved() {
    let (_tmp, lib) = library();
    let invalid = "a@@example.invalid";
    let spec = PersonEditSpec {
        add_emails: vec![invalid.into()],
        ..Default::default()
    };
    assert_eq!(code(edit(&lib, &spec)), "invalid_input");
    let create = with_index(&lib, |tx, index| {
        add_person(
            tx,
            index,
            &NewPersonSpec {
                name: "Clara Fiction".into(),
                emails: vec![invalid.into()],
                ..Default::default()
            },
        )
    });
    assert_eq!(code(create), "invalid_input");
    let mut legacy = lib.load_person(&pid(ANA)).unwrap();
    legacy.emails.push(invalid.into());
    lib.write(|tx| tx.save_person(&legacy)).unwrap();
    let retained = edit(
        &lib,
        &PersonEditSpec {
            emails: Some(legacy.emails.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(retained.person.emails, legacy.emails);
}

#[test]
fn person_view_refuses_another_profiles_voiceprints() {
    let (_tmp, lib) = library();
    fs::copy(
        lib.person_dir(&pid(ANA)).join(paths::VOICEPRINTS_JSON),
        lib.person_dir(&pid(BIA)).join(paths::VOICEPRINTS_JSON),
    )
    .unwrap();
    let index = Index::open_readonly(lib.root()).unwrap();
    assert_eq!(code(person_view(&lib, &index, &pid(BIA))), "invalid_input");
}

#[test]
fn person_view_reads_the_indexed_meetings_files_decide() {
    let (_tmp, lib) = library();
    // Ana is only a participant here: the index lists the meeting, its
    // file says she never spoke.
    let mut listed = meeting(MB, 2, vec![spk(1, None)]);
    listed.participants.push(Participant {
        name: Some("Ana Example".into()),
        email: None,
        is_self: false,
        person_id: Some(pid(ANA)),
        evidence: Vec::new(),
    });
    // Named, newer, and grouped: S2 merged into S1 counts once.
    let mut newer = ana_named(MC, 3);
    newer.speakers.push(spk(2, None));
    newer.speaker_groups = vec![schema::SpeakerGroup::new(
        sid(1),
        [sid(2)],
        schema::GroupOrigin::User,
    )];
    with_index(&lib, |tx, index| {
        for m in [&listed, &newer] {
            tx.create_meeting_dir(m)?;
            tx.save_meeting(m)?;
            index.upsert_meeting(tx, m)?;
        }
        Ok(())
    })
    .unwrap();

    let index = Index::open_readonly(lib.root()).unwrap();
    let view = person_view(&lib, &index, &pid(ANA)).unwrap();
    assert_eq!(view.person.name, "Ana Example");
    assert_eq!(
        view.revision,
        person_state(&lib, &pid(ANA)).unwrap().revision
    );
    let meetings: Vec<(&str, Vec<SpeakerId>)> = view
        .meetings
        .iter()
        .map(|m| (m.meeting_id.as_str(), m.speakers.clone()))
        .collect();
    assert_eq!(meetings, vec![(MC, vec![sid(1)]), (MA, vec![sid(1)])]);
    let stored = lib.load_meeting(&mid(MC)).unwrap();
    assert_eq!(view.meetings[0].talk_s, effective_talk_s(&stored, sid(1)));
    assert_eq!(view.voiceprints.len(), 1);
    assert_eq!(view.voiceprints[0].count, 1);
    assert_eq!(view.voiceprints[0].strength, Strength::Confirmed);

    with_index(&lib, |tx, index| forget_person(tx, index, ANA)).unwrap();
    assert!(matches!(
        person_view(&lib, &index, &pid(ANA)),
        Err(Error::NotFound(_))
    ));
}

/// Cleanup class (undo history): an edit never overwrites an Undo history
/// it could not read — damaged, from a newer version, or out of reach. It
/// is refused before anything changed, saying which file and how to fix
/// it; the history's bytes stay. Once it reads again, editing works.
#[test]
fn an_edit_never_overwrites_an_undo_history_it_cannot_read() {
    let (_tmp, lib) = library();
    let history = lib.person_dir(&pid(ANA)).join(crate::ops::PERSON_UNDO_FILE);
    let rename = |name: &str| PersonEditSpec {
        name: Some(name.into()),
        ..PersonEditSpec::default()
    };
    let first = edit(&lib, &rename("Ana Silva")).unwrap();
    let kept = fs::read(&history).unwrap();
    for damaged in [
        b"{ torn".to_vec(),
        br#"{"schema_version": 99, "entries": []}"#.to_vec(),
    ] {
        fs::write(&history, &damaged).unwrap();
        let refused = edit(&lib, &rename("Ana Costa")).unwrap_err();
        assert_eq!(refused.code(), crate::cleanup::CANNOT_INSPECT);
        assert!(
            refused.to_string().contains(crate::ops::PERSON_UNDO_FILE),
            "{refused}"
        );
        assert_eq!(fs::read(&history).unwrap(), damaged, "never overwritten");
        assert_eq!(
            person_state(&lib, &pid(ANA)).unwrap().person.name,
            "Ana Silva"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::write(&history, &kept).unwrap();
        fs::set_permissions(&history, fs::Permissions::from_mode(0o000)).unwrap();
        let refused = edit(&lib, &rename("Ana Costa"));
        fs::set_permissions(&history, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(code(refused), crate::cleanup::CANNOT_INSPECT);
        assert_eq!(fs::read(&history).unwrap(), kept);
    }
    fs::write(&history, &kept).unwrap();
    let second = edit(&lib, &rename("Ana Costa")).unwrap();
    assert!(second.changed);
    // Both edits are in the history: the first one was never lost.
    undo(&lib, second.undo_id.as_deref().unwrap()).unwrap();
    undo(&lib, first.undo_id.as_deref().unwrap()).unwrap();
    assert_eq!(
        person_state(&lib, &pid(ANA)).unwrap().person.name,
        "Ana Example"
    );
    // The refusal's other way out: the damaged history moved out of the
    // person's folder (its Undo steps are lost), the edit goes on.
    fs::write(&history, b"{ torn").unwrap();
    edit(&lib, &rename("Ana Costa")).unwrap_err();
    fs::rename(&history, lib.root().join("set-aside.json")).unwrap();
    assert!(edit(&lib, &rename("Ana Costa")).unwrap().changed);
}

#[test]
fn company_and_role_validate_edit_clear_and_undo() {
    use crate::names::validate_optional_person_field;
    assert_eq!(
        validate_optional_person_field("company", None).unwrap(),
        None
    );
    assert_eq!(
        validate_optional_person_field("company", Some("   ")).unwrap(),
        None
    );
    assert_eq!(
        validate_optional_person_field("company", Some("  Northstar Labs  ")).unwrap(),
        Some("Northstar Labs".into())
    );
    assert_eq!(
        code(validate_optional_person_field(
            "company",
            Some("Line1\nLine2")
        )),
        "invalid_input"
    );
    assert_eq!(
        code(validate_optional_person_field(
            "company",
            Some("Acme\u{202E}Corp")
        )),
        "invalid_input"
    );
    assert_eq!(
        code(validate_optional_person_field("role", Some("Lead\x1b[31m"))),
        "invalid_input"
    );
    let too_long = "x".repeat(crate::names::NAME_MAX_CHARS + 1);
    assert_eq!(
        code(validate_optional_person_field("role", Some(&too_long))),
        "invalid_input"
    );

    let (_tmp, lib) = library();
    let created = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            add_person(
                tx,
                &mut index,
                &NewPersonSpec {
                    name: "Clara Fiction".into(),
                    aliases: vec!["  CF  ".into()],
                    emails: vec!["clara@example.invalid".into()],
                    company: Some("  Northstar Labs  ".into()),
                    role: Some("  Staff Engineer  ".into()),
                    notes: String::new(),
                },
            )
        })
        .unwrap();
    assert_eq!(created.aliases, vec!["CF"]);
    assert_eq!(created.company.as_deref(), Some("Northstar Labs"));
    assert_eq!(created.role.as_deref(), Some("Staff Engineer"));
    let listed = crate::index::Index::open_readonly(lib.root())
        .unwrap()
        .list_people()
        .unwrap();
    let clara_row = listed.iter().find(|p| p.id == created.id).unwrap();
    assert_eq!(clara_row.company.as_deref(), Some("Northstar Labs"));
    assert_eq!(clara_row.role.as_deref(), Some("Staff Engineer"));

    // None -> Some("Acme") -> Undo -> None, then Some("Beta") -> clear "" -> Undo -> Some("Beta").
    let bare = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            add_person(
                tx,
                &mut index,
                &NewPersonSpec {
                    name: "Dara Fiction".into(),
                    ..NewPersonSpec::default()
                },
            )
        })
        .unwrap();
    let set_crm = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            edit_person(
                tx,
                &mut index,
                &bare.id,
                &PersonEditSpec {
                    company: Some("  Acme Corp  ".into()),
                    role: Some("Director".into()),
                    ..PersonEditSpec::default()
                },
            )
        })
        .unwrap();
    assert_eq!(
        set_crm.fields,
        vec![PersonField::Company, PersonField::Role]
    );
    assert_eq!(set_crm.person.company.as_deref(), Some("Acme Corp"));
    assert_eq!(set_crm.person.role.as_deref(), Some("Director"));

    let undone = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            undo_person_edit(
                tx,
                &mut index,
                &bare.id,
                set_crm.undo_id.as_deref().unwrap(),
            )
        })
        .unwrap();
    assert_eq!(undone.person.company, None);
    assert_eq!(undone.person.role, None);

    lib.write(|tx| {
        let mut index = crate::index::Index::open(tx.library().root())?;
        edit_person(
            tx,
            &mut index,
            &bare.id,
            &PersonEditSpec {
                company: Some("Beta Inc".into()),
                ..PersonEditSpec::default()
            },
        )
    })
    .unwrap();
    let cleared = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            edit_person(
                tx,
                &mut index,
                &bare.id,
                &PersonEditSpec {
                    company: Some("   ".into()),
                    ..PersonEditSpec::default()
                },
            )
        })
        .unwrap();
    assert_eq!(cleared.person.company, None);
    let restored = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            undo_person_edit(
                tx,
                &mut index,
                &bare.id,
                cleared.undo_id.as_deref().unwrap(),
            )
        })
        .unwrap();
    assert_eq!(restored.person.company.as_deref(), Some("Beta Inc"));

    // An unrelated undo (only changing `name`) must leave `company` untouched.
    let renamed = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            edit_person(
                tx,
                &mut index,
                &bare.id,
                &PersonEditSpec {
                    name: Some("Dara Renamed".into()),
                    ..PersonEditSpec::default()
                },
            )
        })
        .unwrap();
    let rename_undone = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            undo_person_edit(
                tx,
                &mut index,
                &bare.id,
                renamed.undo_id.as_deref().unwrap(),
            )
        })
        .unwrap();
    assert_eq!(rename_undone.person.name, "Dara Fiction");
    assert_eq!(rename_undone.person.company.as_deref(), Some("Beta Inc"));

    // Legacy 5-field PersonRevision (without company/role) passes unrelated field fences and
    // fails closed with `stale_person` when editing company/role against a populated field.
    let current = person_state(&lib, &bare.id).unwrap().revision;
    let legacy: PersonRevision = serde_json::from_value(serde_json::json!({
        "revision": current.revision,
        "name": current.name,
        "aliases": current.aliases,
        "emails": current.emails,
        "notes": current.notes,
    }))
    .unwrap();
    assert_eq!(legacy.company, "");
    assert_eq!(legacy.role, "");
    let stale_company = lib.write(|tx| {
        let mut index = crate::index::Index::open(tx.library().root())?;
        edit_person(
            tx,
            &mut index,
            &bare.id,
            &PersonEditSpec {
                expected: Some(legacy.clone()),
                company: Some("Gamma".into()),
                ..PersonEditSpec::default()
            },
        )
    });
    assert_eq!(code(stale_company), "stale_person");
    let stale_unset_role = lib.write(|tx| {
        let mut index = crate::index::Index::open(tx.library().root())?;
        edit_person(
            tx,
            &mut index,
            &bare.id,
            &PersonEditSpec {
                expected: Some(legacy.clone()),
                role: Some("Advisor".into()),
                ..PersonEditSpec::default()
            },
        )
    });
    assert_eq!(code(stale_unset_role), "stale_person");
    let ok_notes = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            edit_person(
                tx,
                &mut index,
                &bare.id,
                &PersonEditSpec {
                    expected: Some(legacy),
                    notes: Some("Unrelated note".into()),
                    ..PersonEditSpec::default()
                },
            )
        })
        .unwrap();
    assert_eq!(ok_notes.person.company.as_deref(), Some("Beta Inc"));

    // Explicit legacy pre-E6 `.edit-undo.json` entry (without company/role) restores name
    // cleanly without touching existing CRM fields.
    let name_hash = crate::schema::sha256_hex(ok_notes.person.name.as_bytes());
    let pre_e6_history = serde_json::json!({
        "schema_version": 1,
        "entries": [{
            "id": "legacy-pre-e6",
            "at": chrono::Utc::now().to_rfc3339(),
            "before": { "name": "Pre-E6 Name" },
            "after": { "name": name_hash }
        }]
    });
    let history_path = lib.person_dir(&bare.id).join(PERSON_UNDO_FILE);
    fs::write(&history_path, serde_json::to_vec(&pre_e6_history).unwrap()).unwrap();
    let legacy_undone = lib
        .write(|tx| {
            let mut index = crate::index::Index::open(tx.library().root())?;
            undo_person_edit(tx, &mut index, &bare.id, "legacy-pre-e6")
        })
        .unwrap();
    assert_eq!(legacy_undone.person.name, "Pre-E6 Name");
    assert_eq!(legacy_undone.person.company.as_deref(), Some("Beta Inc"));
    assert_eq!(legacy_undone.person.role, None);
}

#[test]
fn meetings_follow_the_first_email_and_ignore_aliases() {
    let (_tmp, lib) = library();
    let alias = edit(
        &lib,
        &PersonEditSpec {
            add_aliases: vec!["Ani".into()],
            add_emails: vec!["ana.second@example.com".into()],
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    assert_eq!(alias.fields, [PersonField::Aliases, PersonField::Emails]);
    assert_eq!(alias.meetings_rerendered, 0, "meeting.md prints neither");

    let primary = edit(
        &lib,
        &PersonEditSpec {
            remove_emails: vec!["ana@example.com".into()],
            ..PersonEditSpec::default()
        },
    )
    .unwrap();
    assert_eq!(primary.meetings_rerendered, 1);
    let text = md(&lib, MA);
    assert!(text.contains("ana.second@example.com"), "{text}");
    assert!(!text.contains("ana@example.com"), "{text}");

    let undone = undo(&lib, &primary.undo_id.unwrap()).unwrap();
    assert_eq!(undone.meetings_rerendered, 1);
    assert!(md(&lib, MA).contains("ana@example.com"));
}

#[test]
fn a_copied_meeting_folder_never_replaces_the_current_meeting() {
    for (action, copy_name) in [
        ("rename", "copy"),
        ("merge", "copy"),
        ("forget", "copy"),
        ("forget", "backup"),
    ] {
        let (_tmp, lib) = library();
        let dir = lib.meeting_dir(&mid(MA)).unwrap();
        let copy = match copy_name {
            // As Finder names a duplicate.
            "copy" => PathBuf::from(format!("{} copy", dir.display())),
            name => dir.with_file_name(name),
        };
        fs::create_dir(&copy).unwrap();
        fs::copy(
            dir.join(paths::MEETING_JSON),
            copy.join(paths::MEETING_JSON),
        )
        .unwrap();
        // The meeting changed since the copy: it no longer names Ana.
        let mut current = lib.load_meeting(&mid(MA)).unwrap();
        current.title = Some("Current title".into());
        current.speakers[0].person_id = None;
        current.speakers[0].assignment = Assignment::None;
        lib.write(|tx| {
            tx.save_meeting(&current)?;
            Index::rebuild(tx).map(drop)
        })
        .unwrap();
        let files =
            || [&dir, &copy].map(|dir| fs::read_to_string(dir.join(paths::MEETING_JSON)).unwrap());
        let before = files();
        assert!(before[1].contains(ANA) && !before[0].contains(ANA));

        match action {
            "rename" => {
                let spec = PersonEditSpec {
                    name: Some("Ana Silva".into()),
                    ..PersonEditSpec::default()
                };
                assert_eq!(edit(&lib, &spec).unwrap().meetings_rerendered, 0);
            }
            "merge" => {
                let pair = PersonPair::new(pid(ANA), pid(BIA));
                let request = MergePeople {
                    source: pid(ANA),
                    keep: pid(BIA),
                    revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
                };
                let (merged, undo) = with_index(&lib, |tx, index| {
                    record_review_edit(tx, index, MODEL, |tx, index| {
                        merge_people(tx, index, &request, MODEL, None)
                    })
                })
                .unwrap();
                assert_eq!(merged.meetings_changed, 0);
                // The copy still names Ana: that is no newer use of her profile.
                let mut undo = undo.unwrap();
                for redo in [false, true] {
                    undo.replay(&lib, redo).unwrap();
                }
            }
            _ => {
                let left = [crate::cleanup::LeftItem {
                    path: copy.clone(),
                    reason: crate::cleanup::Left::MeetingCopy,
                }];
                let preview = preview_forget(&lib, ANA, true, |_, _| {}).unwrap();
                assert_eq!(preview.left_in_place, left);
                assert_eq!(preview.named_meetings, 0);
                let out = with_index(&lib, |tx, index| forget_person(tx, index, ANA)).unwrap();
                assert!(out.person_deleted);
                assert!(out.meetings_changed.is_empty());
                assert_eq!(out.left_in_place, left);
            }
        }
        assert_eq!(files(), before, "{action} {copy_name}");
    }
}

/// Every file of the library but the derived index, the pending list and
/// the lock files.
fn library_files(lib: &Library) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![lib.root().to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if [
                paths::INDEX_DIR,
                ".cleanup-pending.json",
                ".cleanup-fence",
                ".lock",
            ]
            .iter()
            .any(|name| path.ends_with(name))
            {
                continue;
            }
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    files
}

fn changed_files(lib: &Library, before: &BTreeMap<PathBuf, Vec<u8>>) -> Vec<String> {
    let after = library_files(lib);
    let files: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    files
        .into_iter()
        .filter(|file| before.get(*file) != after.get(*file))
        .map(|file| file.display().to_string())
        .collect()
}

#[test]
fn a_conflicting_folder_stops_an_edit_before_its_first_change() {
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.emails.push("ana@example.com".into());
    let bia = Person::new(pid(BIA), "Bia Example");
    let (_tmp, lib) = setup(
        vec![(ana, vec![basis(0)]), (bia, vec![])],
        vec![ana_named(MA, 1), ana_named(MB, 2)],
    );
    let name = PersonEditSpec {
        name: Some("Ana Silva".into()),
        ..PersonEditSpec::default()
    };
    let edited = edit(&lib, &name).unwrap().undo_id.unwrap();
    kept_enrollment(&lib, &pid(ANA), b"synthetic");
    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let request = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
    };
    // The second meeting's folder is duplicated with its ID at the end.
    let dir = lib.meeting_dir(&mid(MB)).unwrap();
    let name = dir.file_name().unwrap().to_str().unwrap();
    let copy = dir.with_file_name(format!("Copy of {name}"));
    fs::create_dir(&copy).unwrap();
    for with_record in [false, true] {
        if with_record {
            fs::copy(
                dir.join(paths::MEETING_JSON),
                copy.join(paths::MEETING_JSON),
            )
            .unwrap();
        }
        let before = library_files(&lib);
        for action in ["rename", "email", "undo", "merge", "preview", "forget"] {
            let error = match action {
                "rename" => edit(
                    &lib,
                    &PersonEditSpec {
                        name: Some("Ana Souza".into()),
                        ..PersonEditSpec::default()
                    },
                )
                .map(drop),
                "email" => edit(
                    &lib,
                    &PersonEditSpec {
                        emails: Some(vec!["new@example.com".into()]),
                        ..PersonEditSpec::default()
                    },
                )
                .map(drop),
                "undo" => undo(&lib, &edited).map(drop),
                "merge" => with_index(&lib, |tx, index| {
                    merge_people(tx, index, &request, MODEL, None).map(drop)
                }),
                "preview" => preview_forget(&lib, ANA, true, |_, _| {}).map(drop),
                _ => with_index(&lib, |tx, index| forget_person(tx, index, ANA).map(drop)),
            }
            .unwrap_err();
            let expected = match action {
                "preview" | "forget" => crate::cleanup::PENDING,
                _ => "invalid_input",
            };
            assert_eq!(error.code(), expected, "{action}: {error}");
            assert_eq!(changed_files(&lib, &before), [""; 0], "{action}");
        }
    }
    let target = crate::cleanup::Target::Person(pid(ANA));
    let pending = crate::cleanup::pending_entry(lib.root(), &target).unwrap();
    let mut listed: Vec<_> = pending.unwrap().items.into_iter().collect();
    listed.retain(|item| item.reason == crate::cleanup::Doubt::DuplicateMeeting);
    assert_eq!(listed.len(), 2, "both folders are named: {listed:?}");

    fs::remove_dir_all(&copy).unwrap();
    assert_eq!(undo(&lib, &edited).unwrap().meetings_rerendered, 2);
}

#[test]
fn a_merge_shows_the_first_email_in_every_meeting_of_the_kept_profile() {
    let ana = Person::new(pid(ANA), "Ana Example");
    let mut bia = Person::new(pid(BIA), "Bia Example");
    bia.emails.push("bia@example.com".into());
    let (_tmp, lib) = setup(vec![(ana, vec![]), (bia, vec![])], vec![ana_named(MA, 1)]);
    let shows = || md(&lib, MA).contains("bia@example.com");
    let request = MergePeople {
        source: pid(BIA),
        keep: pid(ANA),
        revision: preview_person_merge(&lib, &PersonPair::new(pid(ANA), pid(BIA)), MODEL)
            .unwrap()
            .revision,
    };
    let merge = || {
        with_index(&lib, |tx, index| {
            record_review_edit(tx, index, MODEL, |tx, index| {
                merge_people(tx, index, &request, MODEL, None)
            })
        })
    };
    let (merged, edit) = merge().unwrap();
    assert_eq!(merged.meetings_changed, 0);
    assert!(shows());
    let mut edit = edit.unwrap();
    edit.replay(&lib, false).unwrap();
    assert!(!shows(), "Undo takes the address away");
    edit.replay(&lib, true).unwrap();
    assert!(shows(), "Redo gives it back");
    edit.replay(&lib, false).unwrap();

    // Stopped right after the profile, a repair alone shows it.
    stop_after("person.md");
    assert!(merge().is_err());
    assert_eq!(lib.load_person(&pid(ANA)).unwrap().emails.len(), 1);
    assert!(!shows());
    lib.write(|tx| Index::repair_pending(tx).map(drop)).unwrap();
    assert!(shows());

    // Interrupted after the profile was saved, the resumed merge still owes it.
    let file = lib.meeting_dir(&mid(MA)).unwrap().join(paths::MEETING_MD);
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(merge().is_err());
    assert_eq!(lib.load_person(&pid(ANA)).unwrap().emails.len(), 1);
    fs::remove_dir(&file).unwrap();
    merge().unwrap();
    assert!(shows());
}

#[test]
#[cfg(unix)]
fn a_forget_lists_a_copy_whose_name_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt as _;
    let (_tmp, lib) = library();
    let dir = lib.meeting_dir(&mid(MA)).unwrap();
    let copy = dir.with_file_name(std::ffi::OsStr::from_bytes(b"backup-\xff"));
    // Some file systems refuse such a name (APFS does).
    if fs::create_dir(&copy).is_err() {
        return;
    }
    fs::copy(
        dir.join(paths::MEETING_JSON),
        copy.join(paths::MEETING_JSON),
    )
    .unwrap();
    let preview = preview_forget(&lib, ANA, true, |_, _| {}).unwrap();
    serde_json::to_value(&preview).unwrap();
    let out = with_index(&lib, |tx, index| forget_person(tx, index, ANA)).unwrap();
    let value = serde_json::to_value(&out).unwrap();
    assert!(
        value["left_in_place"][0]["path"]
            .as_str()
            .unwrap()
            .contains("backup-")
    );
}

#[test]
fn an_unreadable_meeting_never_stops_a_person_edit() {
    let bia = Person::new(pid(BIA), "Bia Example");
    for name in ["2026-11-02-1000-damaged-0000b2", "backup copy"] {
        let (_tmp, lib) = library();
        lib.write(|tx| tx.save_person(&bia)).unwrap();
        let damaged = lib
            .meeting_dir(&mid(MA))
            .unwrap()
            .with_file_name(name)
            .join(paths::MEETING_JSON);
        fs::create_dir(damaged.parent().unwrap()).unwrap();
        fs::write(&damaged, "{ not json").unwrap();

        let renamed = edit(
            &lib,
            &PersonEditSpec {
                name: Some("Ana Silva".into()),
                emails: Some(vec!["ana.new@example.com".into()]),
                ..PersonEditSpec::default()
            },
        )
        .unwrap();
        assert_eq!(renamed.meetings_rerendered, 1);
        let text = md(&lib, MA);
        assert!(text.contains("Ana Silva") && text.contains("ana.new@example.com"));
        let undone = undo(&lib, &renamed.undo_id.unwrap()).unwrap();
        assert_eq!(undone.meetings_rerendered, 1);

        // A meeting's own folder may name the profile a merge removes.
        let pair = PersonPair::new(pid(ANA), pid(BIA));
        let request = MergePeople {
            source: pid(ANA),
            keep: pid(BIA),
            revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
        };
        let merged = with_index(&lib, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        });
        assert_eq!(merged.is_ok(), name == "backup copy", "{name}: {merged:?}");
    }
}

#[test]
fn a_conflicting_folder_stops_a_merge_replay_before_its_first_change() {
    let people = [(ANA, "Ana Example"), (BIA, "Bia Example")]
        .map(|(id, name)| (Person::new(pid(id), name), vec![]));
    let (_tmp, lib) = setup(people.into(), vec![ana_named(MA, 1), ana_named(MB, 2)]);
    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let request = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
    };
    let mut merge = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
    })
    .unwrap()
    .1
    .unwrap();
    let dir = lib.meeting_dir(&mid(MB)).unwrap();
    let second = dir.with_file_name("Copy of 0000b2-0000b2");
    for redo in [false, true] {
        fs::create_dir(&second).unwrap();
        let before = library_files(&lib);
        let refused = merge.replay(&lib, redo).unwrap_err();
        assert_eq!(refused.code(), "invalid_input", "redo: {redo}");
        assert_eq!(changed_files(&lib, &before), [""; 0], "redo: {redo}");
        fs::remove_dir(&second).unwrap();
        merge.replay(&lib, redo).unwrap();
    }
}

/// The meetings whose `meeting.md` still shows `old`.
fn showing(lib: &Library, old: &str) -> BTreeSet<MeetingId> {
    [MA, MB, MC]
        .into_iter()
        .filter(|id| md(lib, id).contains(old))
        .map(mid)
        .collect()
}

fn listed(lib: &Library) -> BTreeSet<MeetingId> {
    Index::health(lib.root()).unwrap().meetings
}

fn stop_after(step: &str) {
    match step {
        "meeting.json" => crate::library::FAIL_AFTER_MEETING_JSON.set(true),
        file => fsutil::FAIL_DIR_SYNC_FOR.set(Some(match file {
            "person.md" => paths::PERSON_MD,
            _ => paths::MEETING_MD,
        })),
    }
}

fn three_meetings() -> (TempDir, Library) {
    let bia = Person::new(pid(BIA), "Bia Example");
    setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![basis(0)]),
            (bia, vec![]),
        ],
        vec![ana_named(MA, 1), ana_named(MB, 2), ana_named(MC, 3)],
    )
}

#[test]
fn a_rename_stopped_between_two_steps_is_finished_by_the_next_repair() {
    rename_stopped_then("repair", "");
}

#[test]
fn a_rename_stopped_between_two_steps_is_finished_by_a_rebuild() {
    rename_stopped_then("rebuild", "");
}

#[test]
fn a_rename_stopped_between_two_steps_is_finished_by_a_repair_of_one_meeting() {
    rename_stopped_then("one meeting", "");
}

#[test]
fn a_stopped_rename_is_finished_while_a_rebuild_is_due() {
    rename_stopped_then("repair", "rebuild due");
    rename_stopped_then("one meeting", "rebuild due");
}

#[test]
fn a_stopped_rename_is_finished_after_the_repair_list_was_damaged() {
    rename_stopped_then("repair", "damaged");
    rename_stopped_then("one meeting", "damaged");
}

/// A copied folder of a meeting that names nobody keeps a rebuild due.
fn keep_a_rebuild_due(lib: &Library) {
    let other = meeting(MD, 4, Vec::new());
    let dir = lib
        .write(|tx| {
            let dir = tx.create_meeting_dir(&other)?;
            tx.save_meeting(&other)?;
            Ok(dir)
        })
        .unwrap();
    let copy = dir.with_file_name(format!(
        "{} copy",
        dir.file_name().unwrap().to_str().unwrap()
    ));
    fs::create_dir(&copy).unwrap();
    fs::copy(
        dir.join(paths::MEETING_JSON),
        copy.join(paths::MEETING_JSON),
    )
    .unwrap();
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    let health = Index::health(lib.root()).unwrap();
    assert!(health.rebuild && health.meetings.is_empty());
}

fn rename_stopped_then(finish: &str, list: &str) {
    // A rename leaves `meeting.json` alone, so that stop is right before the
    // first `meeting.md`.
    for step in ["person.md", "meeting.json", "meeting.md"] {
        for undoing in [false, true] {
            let case = format!("{step}, {finish}, {list}, undo {undoing}");
            let (_tmp, lib) = three_meetings();
            if list == "rebuild due" {
                keep_a_rebuild_due(&lib);
            }
            let spec = PersonEditSpec {
                name: Some("Ana Silva".into()),
                ..PersonEditSpec::default()
            };
            let (old, new) = if undoing {
                ("Ana Silva", "Ana Example")
            } else {
                ("Ana Example", "Ana Silva")
            };
            let undo_id = undoing.then(|| edit(&lib, &spec).unwrap().undo_id.unwrap());

            stop_after(step);
            // An Undo counts as done once the profile is back.
            match &undo_id {
                Some(id) => drop(undo(&lib, id).unwrap()),
                None => drop(edit(&lib, &spec).unwrap_err()),
            }
            assert_eq!(lib.load_person(&pid(ANA)).unwrap().name, new, "{case}");
            let left = showing(&lib, old);
            assert!(left.len() >= 2, "{case}: {left:?}");
            if list == "damaged" {
                let journal = lib.root().join(paths::INDEX_DIR);
                fs::write(journal.join(crate::index::PENDING_REPAIR), "{").unwrap();
            }
            assert!(listed(&lib).is_superset(&left), "{case}");

            // Another writer gets in before the repair.
            with_index(&lib, |tx, index| {
                tag(tx, index, &mid(MB), &["later".into()], &[])
            })
            .unwrap();
            let left = showing(&lib, old);
            assert!(!left.contains(&mid(MB)), "{case}");
            assert!(listed(&lib).is_superset(&left), "{case}");

            if finish == "one meeting" {
                lib.write(|tx| {
                    let meeting = tx.load_meeting(&mid(MC))?;
                    let dir = tx.meeting_dir(&mid(MC))?;
                    Index::repair_meeting(tx, &meeting, &dir)
                })
                .unwrap();
                assert!(!listed(&lib).contains(&mid(MC)), "{case}");
                assert!(!showing(&lib, old).contains(&mid(MC)), "{case}");
                assert!(listed(&lib).is_superset(&showing(&lib, old)), "{case}");
                continue;
            }
            lib.write(|tx| match finish {
                "repair" => Index::repair_pending(tx).map(drop),
                _ => Index::rebuild(tx).map(drop),
            })
            .unwrap();
            assert_eq!(showing(&lib, old), BTreeSet::new(), "{case}");
            assert_eq!(showing(&lib, new).len(), 3, "{case}");
            assert_eq!(listed(&lib), BTreeSet::new(), "{case}");
            let health = Index::health(lib.root()).unwrap();
            assert_eq!(health.rebuild, list == "rebuild due", "{case}");
        }
    }
}

#[test]
fn a_repair_keeps_a_meeting_listed_until_its_files_can_be_written() {
    let (_tmp, lib) = three_meetings();
    let spec = PersonEditSpec {
        name: Some("Ana Silva".into()),
        ..PersonEditSpec::default()
    };
    stop_after("person.md");
    edit(&lib, &spec).unwrap_err();
    let file = lib.meeting_dir(&mid(MB)).unwrap().join(paths::MEETING_MD);
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    for rebuild in [false, true, false] {
        lib.write(|tx| {
            let skipped = if rebuild {
                Index::rebuild(tx)?.skipped
            } else {
                Index::repair_pending(tx)?.skipped
            };
            let skipped: Vec<_> = skipped.iter().map(|s| &s.path).collect();
            assert_eq!(skipped, [&file], "rebuild {rebuild}");
            Ok(())
        })
        .unwrap();
        assert_eq!(listed(&lib), BTreeSet::from([mid(MB)]));
    }
    fs::remove_dir(&file).unwrap();
    lib.write(|tx| Index::repair_pending(tx).map(drop)).unwrap();
    assert!(Index::health(lib.root()).unwrap().is_current());
    assert_eq!(showing(&lib, "Ana Silva").len(), 3);
}

#[test]
fn a_rename_leaves_the_meeting_records_alone() {
    let (_tmp, lib) = three_meetings();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let records = [MA, MB, MC].map(|id| lib.meeting_dir(&mid(id)).unwrap().join("meeting.json"));
    for record in &records {
        let file = fs::OpenOptions::new().write(true).open(record).unwrap();
        file.set_modified(old).unwrap();
    }
    let spec = PersonEditSpec {
        name: Some("Ana Silva".into()),
        ..PersonEditSpec::default()
    };
    assert_eq!(edit(&lib, &spec).unwrap().meetings_rerendered, 3);
    assert_eq!(showing(&lib, "Ana Silva").len(), 3);
    for record in &records {
        assert_eq!(fs::metadata(record).unwrap().modified().unwrap(), old);
    }
}

#[test]
fn a_rename_and_a_repair_render_the_same_files_without_the_word_timings() {
    let mut spoken = ana_named(MA, 1);
    spoken.segments[0].words = vec![schema::Word {
        text: "words".into(),
        start: 0.0,
        end: 0.5,
    }];
    spoken.template_results.push(
        serde_json::from_value(serde_json::json!({
            "template_id": "notes", "template_name": "Notes", "instructions_sha256": "",
            "provider": "synthetic", "created_at": spoken.started_at, "markdown": "By {{S1}}",
        }))
        .unwrap(),
    );
    let ana = Person::new(pid(ANA), "Ana Example");
    let (_tmp, lib) = setup(vec![(ana, vec![])], vec![spoken]);
    let dir = lib.meeting_dir(&mid(MA)).unwrap();
    let files = || {
        let template = dir.join(paths::MEETING_TEMPLATES_DIR).join("notes.md");
        [dir.join(paths::MEETING_MD), template].map(|file| fs::read_to_string(file).unwrap())
    };
    let words = |work: &dyn Fn()| {
        crate::library::reset_read_counters();
        work();
        crate::library::transcript_reads().1
    };
    let rename = || {
        let spec = PersonEditSpec {
            name: Some("Ana Silva".into()),
            ..PersonEditSpec::default()
        };
        assert_eq!(edit(&lib, &spec).unwrap().meetings_rerendered, 1);
    };
    assert_eq!(words(&rename), 0);
    let renamed = files();
    assert!(renamed.iter().all(|text| text.contains("Ana Silva")));
    let repair = || {
        lib.write(|tx| tx.mark_meetings(&[mid(MA)])).unwrap();
        lib.write(|tx| Index::repair_pending(tx).map(drop)).unwrap();
    };
    assert_eq!(words(&repair), 0);
    assert_eq!(files(), renamed);

    // A complete save writes the same bytes and still has the timings.
    lib.write(|tx| tx.save_meeting(&tx.load_meeting(&mid(MA))?))
        .unwrap();
    assert_eq!(files(), renamed);
    let saved = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(saved.segments[0].words.len(), 1);
}

fn index_db(lib: &Library) -> rusqlite::Connection {
    rusqlite::Connection::open(Index::path(lib.root())).unwrap()
}

/// Fails the index write of meeting `id`, as a full disk would.
fn refuse_indexing(lib: &Library, id: &str) {
    index_db(lib)
        .execute_batch(&format!(
            "CREATE TRIGGER stop BEFORE INSERT ON meetings WHEN NEW.id = '{id}'
             BEGIN SELECT RAISE(ABORT, 'stopped'); END"
        ))
        .unwrap();
}

/// The meetings whose index rows still link Ana or hold a voice vector.
fn indexed(lib: &Library) -> BTreeSet<MeetingId> {
    let db = index_db(lib);
    let mut rows = db
        .prepare(
            "SELECT meeting_id FROM speakers WHERE person_id = ?1 OR suggested_person_id = ?1
                 OR check_evidence IS NOT NULL
             UNION SELECT meeting_id FROM utterances WHERE person_id = ?1",
        )
        .unwrap();
    rows.query_map([ANA], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|id| mid(&id.unwrap()))
        .collect()
}

/// How many index rows hold a voice vector or a suggestion.
fn voices(lib: &Library) -> i64 {
    index_db(lib)
        .query_row(
            "SELECT COUNT(*) FROM speakers
             WHERE check_evidence IS NOT NULL OR suggested_person_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn ana_heard(meeting_id: &str, day: u32) -> Meeting {
    let mut meeting = ana_named(meeting_id, day);
    meeting.speakers[0].centroid = Some(Centroid::new(MODEL, &basis(0), 3));
    meeting
}

#[test]
fn a_forget_stopped_between_two_steps_leaves_no_data_unlisted() {
    for step in ["meeting.json", "meeting.md", "index commit"] {
        for state in ["", "rebuild due", "repaired", "no index", "older entry"] {
            let case = format!("{step}, {state}");
            let ana = Person::new(pid(ANA), "Ana Example");
            let (_tmp, lib) = setup(
                vec![(ana, vec![basis(0)])],
                vec![ana_heard(MA, 1), ana_heard(MB, 2), ana_heard(MC, 3)],
            );
            if state == "rebuild due" {
                keep_a_rebuild_due(&lib);
            }
            assert_eq!(indexed(&lib).len(), 3);
            if step == "index commit" {
                refuse_indexing(&lib, MC);
            } else {
                stop_after(step);
            }
            let forget = || with_index(&lib, |tx, index| forget_person(tx, index, ANA));
            forget().unwrap_err();
            let exposed = || &showing(&lib, "Ana Example") | &indexed(&lib);
            assert!(!exposed().is_empty(), "{case}");
            assert!(listed(&lib).is_superset(&exposed()), "{case}");

            if step == "index commit" {
                index_db(&lib).execute_batch("DROP TRIGGER stop").unwrap();
            }
            match state {
                "repaired" => lib.write(|tx| Index::repair_pending(tx).map(drop)).unwrap(),
                "no index" => fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap(),
                // As version 0.6.0 writes it.
                "older entry" => {
                    let file = lib.root().join(".cleanup-pending.json");
                    let mut list: serde_json::Value =
                        serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                    let ids = list[0].as_object_mut().unwrap().remove("forget_meetings");
                    assert_eq!(ids.unwrap().as_array().unwrap().len(), 3);
                    fs::write(&file, list.to_string()).unwrap();
                }
                _ => {}
            }
            forget().unwrap();
            assert_eq!(exposed(), BTreeSet::new(), "{case}");
            assert_eq!(listed(&lib), BTreeSet::new(), "{case}");
            for (file, bytes) in library_files(&lib) {
                let text = String::from_utf8_lossy(&bytes);
                assert!(!text.contains("Ana Example"), "{case}: {}", file.display());
            }
        }
    }
}

#[test]
fn a_retried_forget_stays_pending_until_every_meeting_it_changed_is_indexed() {
    // The second group of 20 is the one that cannot be indexed.
    let ids: Vec<_> = (0..21).map(|n| format!("m-{n:06x}")).collect();
    for voice_only in [false, true] {
        let ana = Person::new(pid(ANA), "Ana Example");
        let mut meetings: Vec<_> = ids.iter().map(|id| ana_heard(id, 1)).collect();
        // A forgotten voice clears a suggestion, so nothing in this record
        // names Ana for the retry.
        let suggested = &mut meetings[20].speakers[0];
        if voice_only {
            suggested.person_id = None;
            suggested.assignment = Assignment::Suggested;
            suggested.suggestion = Some(schema::Suggestion {
                person_id: pid(ANA),
                score: 0.9,
            });
        }
        let (_tmp, lib) = setup(vec![(ana, vec![basis(0)])], meetings);
        assert_eq!(voices(&lib), 21);
        let forget = || {
            with_index(&lib, |tx, index| {
                if voice_only {
                    forget_voice(tx, index, ANA)
                } else {
                    forget_person(tx, index, ANA)
                }
            })
        };
        refuse_indexing(&lib, &ids[20]);
        for _ in 0..2 {
            assert_eq!(forget().unwrap_err().code(), crate::cleanup::PENDING);
            assert_eq!(voices(&lib), 1, "voice only {voice_only}");
            assert_eq!(listed(&lib), BTreeSet::from([mid(&ids[20])]));
        }
        index_db(&lib).execute_batch("DROP TRIGGER stop").unwrap();
        forget().unwrap();
        assert_eq!(voices(&lib), 0, "voice only {voice_only}");
        assert_eq!(indexed(&lib).is_empty(), !voice_only, "a name stays");
        assert!(Index::health(lib.root()).unwrap().is_current());
    }
}

#[test]
fn a_forget_finishes_what_the_other_forget_of_the_person_left() {
    for voice_first in [true, false] {
        for keep_index in [true, false] {
            let case = format!("voice first {voice_first}, index kept {keep_index}");
            // Once changed, the first record names Ana nowhere.
            let mut suggested = ana_heard(MA, 1);
            suggested.speakers[0].person_id = None;
            suggested.speakers[0].assignment = Assignment::Suggested;
            suggested.speakers[0].suggestion = Some(schema::Suggestion {
                person_id: pid(ANA),
                score: 0.9,
            });
            let (_tmp, lib) = setup(
                vec![(Person::new(pid(ANA), "Ana Example"), vec![basis(0)])],
                vec![suggested, ana_heard(MB, 2)],
            );
            let voice = || with_index(&lib, |tx, index| forget_voice(tx, index, ANA));
            let person = || with_index(&lib, |tx, index| forget_person(tx, index, ANA));
            assert_eq!(voices(&lib), 2);
            stop_after("meeting.json");
            if voice_first { voice() } else { person() }.unwrap_err();
            if !keep_index {
                // Only the entry knows the meetings now.
                fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();
                lib.write(|tx| Index::rebuild(tx)).unwrap();
            }
            if !voice_first {
                voice().unwrap();
                assert_eq!(voices(&lib), 0, "{case}");
                let person = crate::cleanup::Target::Person(pid(ANA));
                let entry = crate::cleanup::pending_entry(lib.root(), &person).unwrap();
                assert!(entry.is_some(), "{case}: the rest is still to do");
            }
            person().unwrap();
            assert_eq!(indexed(&lib), BTreeSet::new(), "{case}");
            assert_eq!(listed(&lib), BTreeSet::new(), "{case}");
            let entries = crate::cleanup::pending_entries(lib.root()).unwrap();
            assert_eq!(entries, [], "{case}");
            for (file, bytes) in library_files(&lib) {
                let text = String::from_utf8_lossy(&bytes);
                assert!(!text.contains("Ana Example"), "{case}: {}", file.display());
            }
        }
    }
}

#[test]
fn a_person_forget_leaves_the_pending_voice_forget_of_another_profile() {
    for started in [true, false] {
        let ana = Person::new(pid(ANA), "Ana Example");
        let (tmp, lib) = setup(
            vec![(ana, vec![basis(0)])],
            vec![ana_heard(MA, 1), ana_heard(MB, 2)],
        );
        kept_enrollment(&lib, &pid(ANA), b"synthetic");
        let [first, second] = ["first", "second"]
            .map(|name| lib.clone().with_cleanup_profile(&tmp.path().join(name)));
        let voice = || with_index(&first, |tx, index| forget_voice(tx, index, ANA));
        let record = lib.meeting_dir(&mid(MB)).unwrap().join(paths::MEETING_JSON);
        let saved = fs::read(&record).unwrap();
        if started {
            stop_after("meeting.json");
        } else {
            fs::write(&record, "{ not json").unwrap();
        }
        voice().unwrap_err();
        if !started {
            fs::write(&record, saved).unwrap();
        }
        let entries = || crate::cleanup::pending_entries(lib.root()).unwrap();
        let entry = entries();
        assert_eq!(entry.len(), 1);
        assert_eq!(entry[0].untouched, !started);

        let before = library_files(&lib);
        let preview = preview_forget(&second, ANA, true, |_, _| {}).map(drop);
        let write = with_index(&second, |tx, index| forget_person(tx, index, ANA)).map(drop);
        for refused in [preview, write] {
            assert_eq!(refused.unwrap_err().code(), "cleanup_other_profile");
        }
        assert_eq!(changed_files(&lib, &before), [""; 0], "started {started}");
        assert_eq!(entries(), entry);

        with_index(&first, |tx, index| forget_person(tx, index, ANA)).unwrap();
        assert_eq!(entries(), []);
        assert_eq!(indexed(&lib), BTreeSet::new());
    }
}

/// A copied folder of `id` whose name also ends with the ID, so no save can
/// choose between the two.
fn copy_with_its_id(lib: &Library, id: &str, with_record: bool) -> PathBuf {
    let dir = lib.meeting_dir(&mid(id)).unwrap();
    let name = dir.file_name().unwrap().to_str().unwrap();
    let copy = dir.with_file_name(format!("Copy of {name}"));
    fs::create_dir(&copy).unwrap();
    if with_record {
        let record = paths::MEETING_JSON;
        fs::copy(dir.join(record), copy.join(record)).unwrap();
    }
    copy
}

fn break_profile(lib: &Library, person: &str) -> (PathBuf, Vec<u8>) {
    let profile = lib.person_dir(&pid(person)).join(paths::PERSON_MD);
    let saved = fs::read(&profile).unwrap();
    fs::write(&profile, "---\nnot: [valid\n").unwrap();
    (profile, saved)
}

/// Ana in the first meeting, Cai in the second.
fn two_people(shared: bool) -> (TempDir, Library) {
    let mut first = ana_heard(MA, 1);
    let mut cai = spk(2, None);
    cai.person_id = Some(pid(CAI));
    cai.assignment = Assignment::Confirmed;
    if shared {
        first.speakers.push(cai.clone());
    }
    setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![basis(0)]),
            (Person::new(pid(CAI), "Cai Example"), vec![]),
        ],
        vec![first, meeting(MB, 2, vec![cai])],
    )
}

#[test]
fn an_unrelated_listed_meeting_never_holds_a_forget_back() {
    for reason in ["another profile", "a copied folder"] {
        for (stopped, voice_only) in [(false, false), (true, false), (false, true), (true, true)] {
            let case = format!("{reason}, stopped {stopped}, voice only {voice_only}");
            let (_tmp, lib) = two_people(false);
            if voice_only {
                // Being a guest there does not make it a meeting of her voice.
                let guest = schema::Participant {
                    person_id: Some(pid(ANA)),
                    ..Default::default()
                };
                lib.write(|tx| {
                    tx.update_meeting(&mid(MB), |m| {
                        m.participants.push(guest);
                        Ok(())
                    })
                })
                .unwrap();
            }
            lib.write(|tx| tx.mark_meetings(&[mid(MB)])).unwrap();
            if reason == "another profile" {
                break_profile(&lib, CAI);
            } else {
                copy_with_its_id(&lib, MB, true);
            }
            let forget = || {
                with_index(&lib, |tx, index| {
                    if voice_only {
                        forget_voice(tx, index, ANA)
                    } else {
                        forget_person(tx, index, ANA)
                    }
                })
            };
            if stopped {
                stop_after("meeting.json");
                forget().unwrap_err();
            }
            forget().unwrap_or_else(|error| panic!("{case}: {error}"));
            assert_eq!(listed(&lib), [mid(MB)].into(), "{case}: left to the repair");
            assert_eq!(indexed(&lib).is_empty(), !voice_only, "{case}");
        }
    }
}

#[test]
fn a_forget_names_what_keeps_its_own_meeting_unfinished() {
    let (_tmp, lib) = two_people(true);
    let forget = || with_index(&lib, |tx, index| forget_person(tx, index, ANA));
    let blockers = || -> Vec<PathBuf> {
        assert_eq!(forget().unwrap_err().code(), crate::cleanup::PENDING);
        let target = crate::cleanup::Target::Person(pid(ANA));
        let entry = crate::cleanup::pending_entry(lib.root(), &target).unwrap();
        let items = entry.unwrap().items;
        items.into_iter().map(|item| item.path).collect()
    };
    stop_after("meeting.json");
    forget().unwrap_err();

    // Its record no longer names Ana, but still names Cai.
    let (profile, saved) = break_profile(&lib, CAI);
    for _ in 0..2 {
        assert_eq!(blockers(), std::slice::from_ref(&profile));
    }
    fs::write(&profile, saved).unwrap();

    let copy = copy_with_its_id(&lib, MA, true);
    let home = lib.list_meeting_dirs().unwrap();
    assert!(blockers().iter().all(|path| home.contains(path)));
    assert!(blockers().contains(&copy));
    fs::remove_dir_all(&copy).unwrap();

    // The blocked retries kept the IDs of the first attempt.
    fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();
    forget().unwrap();
    assert!(!md(&lib, MA).contains("Ana Example"));
    assert_eq!(indexed(&lib), BTreeSet::new());
}

/// Also from a guest row that was never linked to them, and after an attempt
/// that stopped once the profile was gone.
#[test]
fn a_forget_takes_the_address_from_every_participant_row_of_the_person() {
    use crate::follow_up::FollowUp;
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.emails = vec!["ana@example.com".into()];
    let guest = |name: &str, email: &str, id: Option<&str>| Participant {
        name: Some(name.into()),
        email: Some(email.into()),
        is_self: false,
        person_id: id.map(pid),
        evidence: vec!["calendar".into()],
    };
    let mut linked = meeting(MA, 1, vec![]);
    linked.participants = vec![
        guest("Ana Example", "ana@work.example", Some(ANA)),
        guest("Bia Example", "bia@example.com", None),
    ];
    let mut unlinked = meeting(MB, 2, vec![]);
    // The second is linked to somebody else by a name they share.
    unlinked.participants = vec![
        guest("A. Example", "Ana@example.com", None),
        guest("Ana Example", "ana@example.com", Some(CAI)),
    ];
    for stopped in [false, true] {
        let (_tmp, lib) = setup(
            vec![
                (ana.clone(), vec![basis(0)]),
                (Person::new(pid(CAI), "Ana Example"), vec![]),
            ],
            vec![linked.clone(), unlinked.clone()],
        );
        let offered = |id: &str| {
            let meeting = lib.load_meeting(&mid(id)).unwrap();
            FollowUp::participant_addresses(&lib, &meeting).unwrap()
        };
        let both = ["ana@work.example", "bia@example.com"];
        assert_eq!(offered(MA), both);
        // Forgetting only the voice says nothing about an address.
        with_index(&lib, |tx, index| forget_voice(tx, index, ANA)).unwrap();
        assert_eq!(offered(MA), both);
        assert_eq!(offered(MB), ["Ana@example.com"]);
        let forget = || with_index(&lib, |tx, index| forget_person(tx, index, ANA));
        if stopped {
            // At the mark of the ID: the others are still from the voice.
            let id: &'static str = Box::leak(key_digest(ANA).into_boxed_str());
            fsutil::FAIL_DIR_SYNC_FOR.set(Some(id));
            forget().unwrap_err();
            // Someone else has the address of the invitation linked to her.
            let mut cai = lib.load_person(&pid(CAI)).unwrap();
            cai.emails = vec!["ana@work.example".into()];
            lib.write(|tx| tx.save_person(&cai)).unwrap();
            let address = tombstone_path(lib.root(), "ana@example.com");
            assert!(fs::read_to_string(address).unwrap().contains(VOICE_ONLY));
            let leaving = people_leaving(&lib).unwrap();
            let since = linked.started_at;
            let gone = |address| person_forgotten_since(&lib, &leaving, since, Some(address), None);
            assert!(gone("Ana@example.com").unwrap() && !gone("bia@example.com").unwrap());
            assert_eq!(offered(MA), ["bia@example.com"]);
            assert!(offered(MB).is_empty());

            stop_after("meeting.json");
            forget().unwrap_err();
            // The profile is still there, and so is the address in this row.
            assert!(lib.load_person(&pid(ANA)).is_ok());
            assert!(offered(MB).is_empty());
        }
        let list = lib.root().join(crate::cleanup::PENDING_FILE);
        let pending = stopped.then(|| fs::read(&list).unwrap());
        forget().unwrap();
        assert_eq!(offered(MA), ["bia@example.com"], "stopped {stopped}");
        if let Some(pending) = pending {
            // All is done but taking it off the list.
            fs::write(&list, pending).unwrap();
            assert!(people_leaving(&lib).unwrap().contains_key(&pid(ANA)));
            assert_eq!(offered(MA), ["bia@example.com"]);
        }
        for id in [MA, MB] {
            let row = lib.load_meeting(&mid(id)).unwrap().participants.remove(0);
            assert_eq!(
                (row.email, row.person_id),
                (None, None),
                "stopped {stopped}"
            );
            assert!(row.name.is_some(), "the calendar's name stays");
        }
        let namesake = lib.load_meeting(&mid(MB)).unwrap().participants.remove(1);
        assert_eq!((namesake.email, namesake.person_id), (None, Some(pid(CAI))));
        // An earlier version left the address: it is not offered either.
        lib.write(|tx| {
            tx.update_meeting(&mid(MB), |m| {
                m.participants[0].email = Some("Ana@example.com".into());
                Ok(())
            })
        })
        .unwrap();
        assert!(offered(MB).is_empty());
    }
}

/// Leaves only the time in every mark, as the first versions wrote them.
fn as_old_marks(lib: &Library) {
    for entry in fs::read_dir(lib.root().join(FORGOTTEN_DIR)).unwrap() {
        let path = entry.unwrap().path();
        let mark = fs::read_to_string(&path).unwrap();
        fs::write(&path, mark.split_whitespace().next().unwrap()).unwrap();
    }
}

/// Typing a name on a voice makes a profile without an address, and leaves the
/// invited guest of that name unlinked.
#[test]
fn a_guest_forgotten_by_name_is_not_offered() {
    guest_forgotten_by_name("Ana Example", Person::new(pid(CAI), "Ana Example"));
    // The user's own marks have one of this name too.
    let mut me = Person::new(pid(CAI), "Cai Example");
    me.is_self = true;
    guest_forgotten_by_name("Self", me);
}

fn guest_forgotten_by_name(name: &str, namesake: Person) {
    use crate::follow_up::FollowUp;
    let mut invited = meeting(MA, 1, vec![]);
    invited.participants = vec![Participant {
        name: Some(name.into()),
        email: Some("ana@work.example".into()),
        evidence: vec!["calendar".into()],
        ..Default::default()
    }];
    let ana = Person::new(pid(ANA), name);
    let (_tmp, lib) = setup(vec![(ana, vec![]), (namesake, vec![])], vec![invited]);
    let offered = || {
        let meeting = lib.load_meeting(&mid(MA)).unwrap();
        FollowUp::participant_addresses(&lib, &meeting).unwrap()
    };
    let forget_voice_of =
        |id: &str| with_index(&lib, |tx, index| forget_voice(tx, index, id)).unwrap();
    // Also when an earlier version forgot the voice, and again after that.
    for _ in 0..2 {
        forget_voice_of(ANA);
        assert_eq!(offered(), ["ana@work.example"]);
        as_old_marks(&lib);
        assert_eq!(offered(), ["ana@work.example"]);
    }
    with_index(&lib, |tx, index| forget_person(tx, index, ANA)).unwrap();
    as_old_marks(&lib);
    assert!(offered().is_empty());
    // The voice of a namesake later does not bring the address back.
    for _ in 0..2 {
        forget_voice_of(CAI);
        assert!(offered().is_empty());
    }
}

/// Nothing says whose address it is: the profile waits for repair, and the
/// marks of the voice are settled.
#[test]
fn an_unreadable_person_to_forget_leaves_no_address_to_offer() {
    use crate::follow_up::FollowUp;
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.emails = vec!["ana@example.com".into()];
    let mut invited = meeting(MA, 1, vec![]);
    invited.participants = vec![Participant {
        email: Some("ana@example.com".into()),
        evidence: vec!["calendar".into()],
        ..Default::default()
    }];
    let (_tmp, lib) = setup(vec![(ana, vec![])], vec![invited]);
    let offered = || {
        let meeting = lib.load_meeting(&mid(MA)).unwrap();
        FollowUp::participant_addresses(&lib, &meeting)
    };
    with_index(&lib, |tx, index| forget_voice(tx, index, ANA)).unwrap();
    assert_eq!(offered().unwrap(), ["ana@example.com"]);
    let (profile, saved) = break_profile(&lib, ANA);
    let forget = || with_index(&lib, |tx, index| forget_person(tx, index, ANA));
    forget().unwrap_err();
    offered().unwrap_err();
    // Also when it was moved out instead of repaired.
    fs::remove_file(&profile).unwrap();
    offered().unwrap_err();
    fs::write(&profile, saved).unwrap();
    assert!(offered().unwrap().is_empty());
    forget().unwrap();
    assert!(offered().unwrap().is_empty());
}

/// The clock went back between the two forgets.
#[test]
fn a_person_forgotten_later_than_a_voice_stays_forgotten() {
    let (_tmp, lib) = setup(vec![], vec![]);
    let path = tombstone_path(lib.root(), "guest@example.com");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mark = "2026-11-01T09:00:00+00:00 00 voice person:2026-11-01T11:00:00+00:00";
    fs::write(path, mark).unwrap();
    let forgotten = |since: &str| {
        let since = DateTime::parse_from_rfc3339(since).unwrap();
        let address = Some("guest@example.com");
        person_forgotten_since(&lib, &BTreeMap::new(), since, address, None).unwrap()
    };
    assert!(forgotten("2026-11-01T10:00:00+00:00"));
    assert!(!forgotten("2026-11-01T12:00:00+00:00"));
}

/// The merge removes the profile that the marks of the voice were for.
#[test]
fn a_voice_forgotten_before_a_merge_hides_no_address() {
    use crate::follow_up::FollowUp;
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.emails = vec!["ana@work.example".into()];
    let mut invited = meeting(MA, 1, vec![]);
    invited.participants = vec![Participant {
        name: Some("Ana Example".into()),
        email: Some("ana@work.example".into()),
        person_id: Some(pid(ANA)),
        evidence: vec!["calendar".into()],
        ..Default::default()
    }];
    let bia = Person::new(pid(BIA), "Bia Example");
    let (_tmp, lib) = setup(vec![(ana, vec![]), (bia, vec![])], vec![invited]);
    with_index(&lib, |tx, index| forget_voice(tx, index, ANA)).unwrap();
    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let request = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
    };
    with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    })
    .unwrap();
    let meeting = lib.load_meeting(&mid(MA)).unwrap();
    let offered = FollowUp::participant_addresses(&lib, &meeting).unwrap();
    assert_eq!(offered, ["ana@work.example"]);
}

#[test]
fn a_forget_removes_nothing_before_a_repair_list_it_cannot_read() {
    let ana = Person::new(pid(ANA), "Ana Example");
    let (_tmp, lib) = setup(vec![(ana, vec![basis(0)])], vec![]);
    kept_enrollment(&lib, &pid(ANA), b"synthetic");
    let list = lib
        .root()
        .join(paths::INDEX_DIR)
        .join(crate::index::PENDING_REPAIR);
    fs::create_dir(&list).unwrap();
    let before = library_files(&lib);
    let forgot = with_index(&lib, |tx, index| forget_voice(tx, index, ANA)).is_ok();
    let changed = changed_files(&lib, &before);
    assert_eq!(forgot, !changed.is_empty(), "{changed:?}");
}

#[test]
fn a_rebuild_reports_every_listed_meeting_it_could_not_finish_once() {
    let (_tmp, lib) = three_meetings();
    lib.write(|tx| tx.mark_meetings(&[mid(MA), mid(MB)]))
        .unwrap();
    // Two folders for one ID, one of them without a record, and a damaged one.
    copy_with_its_id(&lib, MA, false);
    let record = lib.meeting_dir(&mid(MB)).unwrap().join(paths::MEETING_JSON);
    fs::write(&record, "{ not json").unwrap();
    let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
    let mut skipped: Vec<_> = report.skipped.iter().map(|file| &file.path).collect();
    skipped.sort();
    let mut expected = [lib.root().join(MA), record];
    expected.sort();
    assert_eq!(skipped, expected.iter().collect::<Vec<_>>());
    assert_eq!(listed(&lib), [MA, MB].map(mid).into());
}

#[test]
#[cfg(unix)]
fn a_damaged_repair_list_stays_while_a_month_cannot_be_listed() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_tmp, lib) = three_meetings();
    let spec = PersonEditSpec {
        name: Some("Ana Silva".into()),
        ..PersonEditSpec::default()
    };
    stop_after("person.md");
    edit(&lib, &spec).unwrap_err();
    let list = lib
        .root()
        .join(paths::INDEX_DIR)
        .join(crate::index::PENDING_REPAIR);
    fs::write(&list, "{").unwrap();
    let month = lib.meeting_dir(&mid(MA)).unwrap();
    let month = month.parent().unwrap();
    let allow = |mode| fs::set_permissions(month, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o000);
    let unreadable = fs::read_dir(month).is_err();
    let repaired = lib.write(|tx| Index::repair_pending(tx).map(drop));
    allow(0o755);
    if !unreadable {
        return; // A privileged user reads it anyway.
    }
    repaired.unwrap_err();
    assert_eq!(fs::read(&list).unwrap(), b"{");
    lib.write(|tx| Index::repair_pending(tx).map(drop)).unwrap();
    assert_eq!(showing(&lib, "Ana Silva").len(), 3);
}

#[test]
fn a_repair_waits_for_a_profile_it_cannot_read() {
    for finish in ["repair", "rebuild", "one meeting"] {
        let mut bia = meeting(MC, 3, vec![spk(1, None)]);
        bia.speakers[0].person_id = Some(pid(BIA));
        bia.speakers[0].assignment = Assignment::Confirmed;
        let (_tmp, lib) = setup(
            vec![
                (Person::new(pid(ANA), "Ana Example"), vec![]),
                (Person::new(pid(BIA), "Bia Example"), vec![]),
            ],
            vec![ana_named(MA, 1), ana_named(MB, 2), bia],
        );
        let spec = PersonEditSpec {
            name: Some("Ana Silva".into()),
            ..PersonEditSpec::default()
        };
        stop_after("person.md");
        edit(&lib, &spec).unwrap_err();
        // A meeting that does not name Ana is listed too.
        lib.write(|tx| tx.mark_meetings(&[mid(MC)])).unwrap();
        let other = lib.meeting_dir(&mid(MC)).unwrap().join(paths::MEETING_MD);
        fs::write(&other, "an older version").unwrap();

        let profile = lib.person_dir(&pid(ANA)).join(paths::PERSON_MD);
        let saved = fs::read(&profile).unwrap();
        fs::write(&profile, "---\nnot: [valid\n").unwrap();
        let run = || -> Vec<bool> {
            if finish != "one meeting" {
                lib.write(|tx| match finish {
                    "repair" => Index::repair_pending(tx).map(drop),
                    _ => Index::rebuild(tx).map(drop),
                })
                .unwrap();
                return Vec::new();
            }
            let one = |id| {
                lib.write(|tx| {
                    let meeting = tx.load_meeting(&mid(id))?;
                    let dir = tx.meeting_dir(&mid(id))?;
                    Index::repair_meeting(tx, &meeting, &dir)
                })
            };
            [MA, MB, MC].map(|id| one(id).is_ok()).into()
        };
        let done = run();
        assert!(done.is_empty() || done == [false, false, true], "{done:?}");
        assert_eq!(showing(&lib, "Ana Example").len(), 2, "{finish}");
        assert_eq!(listed(&lib), [MA, MB].map(mid).into(), "{finish}");
        assert!(md(&lib, MC).contains("Bia Example"), "{finish}");

        fs::write(&profile, saved).unwrap();
        run();
        assert_eq!(showing(&lib, "Ana Silva").len(), 2, "{finish}");
        assert_eq!(listed(&lib), BTreeSet::new(), "{finish}");
    }
}

#[test]
fn a_forget_indexes_its_meetings_in_one_commit() {
    let commits = |meetings: Vec<Meeting>| {
        let ana = Person::new(pid(ANA), "Ana Example");
        let (_tmp, lib) = setup(vec![(ana, vec![basis(0)])], meetings);
        let revision = || -> i64 {
            index_db(&lib)
                .query_row(
                    "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'revision'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let before = revision();
        with_index(&lib, |tx, index| forget_person(tx, index, ANA)).unwrap();
        revision() - before
    };
    assert_eq!(
        commits(vec![ana_named(MA, 1)]),
        commits(vec![ana_named(MA, 1), ana_named(MB, 2), ana_named(MC, 3)])
    );
}

fn merged(lib: &Library) -> crate::ops::ReviewEdit {
    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let request = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(lib, &pair, MODEL).unwrap().revision,
    };
    with_index(lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
    })
    .unwrap()
    .1
    .unwrap()
}

#[test]
fn an_undo_lists_every_meeting_before_its_first_change() {
    for step in ["person.md", "meeting.json", "meeting.md"] {
        for count in [1, 3] {
            let case = format!("{step}, {count} meetings");
            let mut meetings = vec![ana_named(MA, 1), ana_named(MB, 2), ana_named(MC, 3)];
            meetings.truncate(count);
            let (_tmp, lib) = setup(
                vec![
                    (Person::new(pid(ANA), "Ana Example"), vec![basis(0)]),
                    (Person::new(pid(BIA), "Bia Example"), vec![]),
                ],
                meetings,
            );
            let mut edit = merged(&lib);
            stop_after(step);
            edit.replay(&lib, false).unwrap_err();
            assert_eq!(listed(&lib).len(), count, "{case}");
            edit.replay(&lib, false).unwrap();
            assert!(md(&lib, MA).contains("Ana Example"), "{case}");
            assert!(Index::health(lib.root()).unwrap().is_current(), "{case}");
        }
    }
}

/// A queued enrichment of `meeting` whose record reads as `state`.
fn enrichment(lib: &Library, meeting: &str, state: &str) -> (crate::queue::JobId, PathBuf) {
    let queue = crate::queue::Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| {
            queue.enqueue(
                tx,
                crate::queue::ENRICH_KIND,
                meeting,
                serde_json::Value::Null,
            )
        })
        .unwrap();
    let record = lib
        .root()
        .join(paths::QUEUE_DIR)
        .join(job.as_str())
        .join("job.json");
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    value["state"] = state.into();
    value["attempts"] = 1.into();
    fs::write(&record, serde_json::to_vec(&value).unwrap()).unwrap();
    (job, record)
}

#[test]
fn an_undo_reads_the_queue_twice_and_refuses_a_job_that_starts_in_between() {
    use crate::queue::AFTER_ACTIVE_JOBS;
    for meetings in [
        vec![ana_named(MA, 1)],
        vec![ana_named(MA, 1), ana_named(MB, 2), ana_named(MC, 3)],
    ] {
        let last = meetings.last().unwrap().id.clone();
        let (_tmp, lib) = setup(
            vec![
                (Person::new(pid(ANA), "Ana Example"), vec![basis(0)]),
                (Person::new(pid(BIA), "Bia Example"), vec![]),
            ],
            meetings,
        );
        let mut edit = merged(&lib);
        let (_, record) = enrichment(&lib, last.as_str(), "queued");
        let queued = fs::read(&record).unwrap();
        fs::remove_dir_all(record.parent().unwrap()).unwrap();
        enrichment(&lib, last.as_str(), "done");
        let done = fs::read(&record).unwrap();

        let before = library_files(&lib);
        let path = record.clone();
        AFTER_ACTIVE_JOBS.set(Some(Box::new(move || fs::write(&path, &queued).unwrap())));
        let error = edit.replay(&lib, false).unwrap_err();
        AFTER_ACTIVE_JOBS.set(None);
        assert_eq!(error.code(), "library_busy", "{error}");
        fs::write(&record, done).unwrap();
        assert_eq!(changed_files(&lib, &before), [""; 0], "nothing changed");

        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = reads.clone();
        AFTER_ACTIVE_JOBS.set(Some(Box::new(move || count.set(count.get() + 1))));
        edit.replay(&lib, false).unwrap();
        AFTER_ACTIVE_JOBS.set(None);
        assert_eq!(reads.get(), 2, "not once per meeting");
    }
}

struct OwnProcess;
impl crate::process::ProcessProbe for OwnProcess {
    fn is_alive(&self, pid: u32) -> bool {
        pid == self.current_pid()
    }
    fn current_pid(&self) -> u32 {
        4242
    }
}

#[test]
fn a_job_claimed_at_the_last_check_waits_for_the_whole_undo_or_redo() {
    let (_tmp, lib) = three_meetings();
    let mut edit = merged(&lib);
    for (redo, shown) in [(false, ANA), (true, BIA)] {
        // A failed job is not active, and a worker may claim it for a retry
        // without the library lock.
        let (job, record) = enrichment(&lib, MC, "failed");
        let (sender, claimed) = std::sync::mpsc::channel();
        let mut reads = 0;
        let writer = lib.clone();
        crate::queue::AFTER_ACTIVE_JOBS.set(Some(Box::new(move || {
            reads += 1;
            if reads != 2 {
                return;
            }
            let (lib, job, sender) = (writer.clone(), job.clone(), sender.clone());
            let (started, held) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let fence =
                    crate::lock::CleanupFence::acquire(lib.root(), std::time::Duration::ZERO);
                started.send(fence.is_err()).unwrap();
                let queue = crate::queue::Queue::open(lib.root()).unwrap();
                let lease = queue.claim(&lib, &job, &OwnProcess).unwrap();
                let named = lib.load_meeting(&mid(MC)).unwrap().speakers[0]
                    .person_id
                    .clone();
                sender.send((lease.is_some(), named)).unwrap();
            });
            assert!(held.recv().unwrap(), "no claim passes the last check");
        })));
        edit.replay(&lib, redo).unwrap();
        crate::queue::AFTER_ACTIVE_JOBS.set(None);
        let claimed = claimed.recv_timeout(std::time::Duration::from_secs(20));
        assert_eq!(claimed.unwrap(), (true, Some(pid(shown))), "redo {redo}");
        fs::remove_dir_all(record.parent().unwrap()).unwrap();
    }
}

#[test]
fn a_suggested_merge_reads_only_its_two_profiles() {
    let people = [
        (ANA, "Ana Example"),
        (BIA, "Bia Example"),
        (CAI, "Cai Example"),
    ];
    let (_tmp, lib) = setup(
        people
            .map(|(id, name)| (Person::new(pid(id), name), vec![basis(0)]))
            .into(),
        vec![ana_named(MA, 1)],
    );
    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let shown = person_duplicates(&lib, MODEL, None).unwrap();
    let shown = shown.iter().find(|row| row.pair == pair).unwrap();
    let request = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: shown.revision.clone(),
    };
    // An unrelated damaged profile no longer stands in the way.
    let voice = lib.person_dir(&pid(CAI)).join(paths::VOICEPRINTS_JSON);
    fs::write(voice, "{ not json").unwrap();
    let merge = |request: &MergePeople| {
        with_index(&lib, |tx, index| {
            merge_people(tx, index, request, MODEL, None)
        })
    };
    let stale = MergePeople {
        revision: "another".into(),
        ..request.clone()
    };
    assert_eq!(merge(&stale).unwrap_err().code(), "invalid_input");
    assert_eq!(merge(&request).unwrap().meetings_changed, 1);
}
