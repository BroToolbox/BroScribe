//! Publish the synthetic screenshot meetings through the library writer.

use std::{env, fs, io};

use broscribe_core::{
    ledger::{Kind, Owner, Store},
    library::Library,
    lifecycle::owned_recording_file,
    schema::Meeting,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = env::args_os()
        .nth(1)
        .ok_or("expected the showcase audio path")?;
    let meetings: Vec<Meeting> = serde_json::from_reader(io::stdin().lock())?;
    let library =
        Library::open(env::var_os("BROSCRIBE_LIBRARY").ok_or("expected BROSCRIBE_LIBRARY")?)?;
    let store = Store::library(library.root());

    library.write(|tx| {
        for meeting in meetings {
            let folder = tx.create_meeting_dir(&meeting)?;
            if let Some(audio) = owned_recording_file(&folder, &meeting) {
                fs::copy(&source, &audio)?;
                store.record(&Owner::Meeting(meeting.id.clone()), &audio, Kind::Recording)?;
            }
            tx.save_meeting(&meeting)?;
        }
        Ok(())
    })?;
    Ok(())
}
