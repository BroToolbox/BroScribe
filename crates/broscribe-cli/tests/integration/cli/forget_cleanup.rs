use super::*;
use broscribe_core::{ops, schema::Person};

/// Block the tombstone write for "Fixture Person" using the expected on-disk key.
pub(super) fn block_name_tombstone(lib: &Library) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(b"fixture person");
    let key: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let tombstone = lib.root().join(ops::FORGOTTEN_DIR).join(key);
    std::fs::create_dir_all(&tombstone).unwrap();
    tombstone
}

#[test]
fn retry_recovers_name_keys_after_a_tombstone_write_fails() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let id = lib.new_person_id();
    let name = "Fixture Person";
    let person = Person::new(id.clone(), name);
    lib.write(|tx| tx.save_person(&person)).unwrap();

    let hints = owned_hints(
        &lib,
        "tombstone",
        serde_json::json!([{"person_key":"fixture person"}]),
    );
    let tombstone = block_name_tombstone(&lib);

    let (rc, fail) = json_fail(&f, &["people", "forget", id.as_str(), "--yes"]);
    assert_eq!(rc, 1, "{fail}");
    assert_eq!(fail["error"]["code"], "cleanup_pending", "{fail}");
    assert!(lib.person_dir(&id).join("person.md").is_file());
    let listed = f.json(&["cleanup", "list"]);
    assert_eq!(
        listed["pending"][0]["items"][0]["path"],
        tombstone.to_str().unwrap(),
        "{listed}"
    );
    std::fs::rename(&tombstone, f.data_dir().join("blocked-tombstone")).unwrap();

    let retry = f.json(&["cleanup", "retry", &format!("person:{id}")]);
    assert_eq!(retry["state"], "deleted", "{retry}");
    let hints: Value = serde_json::from_slice(&std::fs::read(hints).unwrap()).unwrap();
    assert_eq!(hints["people"], serde_json::json!([]));
    assert!(ops::name_forgotten_since(&lib, name).unwrap().is_some());
    assert!(!lib.person_dir(&id).exists());
}

#[test]
fn retry_removes_cached_photos_after_an_unreadable_meeting() {
    let f = Fixture::new();
    let meeting = copied_meeting(&f);
    let lib = f.library();
    let id = lib.new_person_id();
    let person = Person::new(id.clone(), "Fixture Person");
    lib.write(|tx| tx.save_person(&person)).unwrap();

    let photos = [
        "integrations/google/photos",
        "integrations/google/photos/2",
        "integrations/microsoft-graph/accounts/synthetic/photos/5",
    ]
    .map(|dir| f.data_dir().join(dir).join(format!("{id}.img")));
    for photo in &photos {
        std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
        std::fs::write(photo, b"synthetic photo").unwrap();
    }

    let meeting_file = lib.meeting_dir(&meeting).unwrap().join("meeting.json");
    let original = std::fs::read(&meeting_file).unwrap();
    std::fs::write(&meeting_file, b"malformed").unwrap();
    let (rc, fail) = json_fail(&f, &["people", "forget", id.as_str(), "--yes"]);
    assert_eq!(rc, 1, "{fail}");
    assert_eq!(fail["error"]["code"], "cleanup_pending", "{fail}");
    assert!(photos.iter().all(|photo| photo.is_file()));

    std::fs::write(meeting_file, original).unwrap();
    let retry = f.json(&["cleanup", "retry", &format!("person:{id}")]);
    assert_eq!(retry["state"], "deleted", "{retry}");
    assert!(photos.iter().all(|photo| !photo.exists()));
    assert!(!lib.person_dir(&id).exists());
}

#[test]
fn a_retried_forget_lists_the_meeting_copies_it_left() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let person = Person::new(lib.new_person_id(), "Fixture Person");
    let mut meeting = lib.load_meeting(&id).unwrap();
    meeting
        .participants
        .push(serde_json::from_value(serde_json::json!({ "person_id": person.id })).unwrap());
    lib.write(|tx| {
        tx.save_person(&person)?;
        tx.save_meeting(&meeting)
    })
    .unwrap();
    let dir = lib.meeting_dir(&id).unwrap();
    let copy = std::path::PathBuf::from(format!("{} copy", dir.display()));
    std::fs::create_dir(&copy).unwrap();
    let record = dir.join("meeting.json");
    std::fs::copy(&record, copy.join("meeting.json")).unwrap();

    let original = std::fs::read(&record).unwrap();
    std::fs::write(&record, b"malformed").unwrap();
    let (_, fail) = json_fail(&f, &["people", "forget", person.id.as_str(), "--yes"]);
    assert_eq!(fail["error"]["code"], "cleanup_pending", "{fail}");
    std::fs::write(&record, original).unwrap();

    let retry = f.json(&["cleanup", "retry", &format!("person:{}", person.id)]);
    assert_eq!(retry["state"], "deleted", "{retry}");
    assert_eq!(
        retry["left_in_place"],
        serde_json::json!([{ "path": copy, "reason": "meeting_copy" }])
    );
    assert!(copy.join("meeting.json").is_file());
}
