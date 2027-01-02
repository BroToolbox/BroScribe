//! One bounded JSON line followed by exactly the selected opaque pixels.
//! No encoded image metadata, hidden alpha channels, row padding or thumbnails.

use super::{Area, Recording, SelectionFile, authorized_recording, read_selection};
use crate::config::VisualAppId;
use crate::ledger::Mark;
use crate::{MeetingId, Result, WriteTx, schema};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::num::NonZeroU64;

mod approval;
pub use approval::{ApprovedCrops, CropPreview};

const HEADER_BYTES: usize = 64 * 1024;
const PIXEL_BYTES: usize = 64 * 1024 * 1024;
const MAX_EDGE: u32 = 8192;
const MAX_CROPS: usize = 32;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u32,
    profile: String,
    meeting: Option<MeetingId>,
    session: String,
    started_at: DateTime<FixedOffset>,
    capture_ms: NonZeroU64,
    expires_at: DateTime<FixedOffset>,
    crops: Vec<Description>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Description {
    id: NonZeroU64,
    app: VisualAppId,
    area: Area,
    at_ms: u64,
    width: u32,
    height: u32,
}

/// One local view. The RGB8 rows run from top to bottom, left to right.
pub struct Crop<'a> {
    pub id: NonZeroU64,
    pub app: VisualAppId,
    pub area: Area,
    pub at_ms: u64,
    pub width: u32,
    pub height: u32,
    pub rgb: &'a [u8],
}

fn decode<'a>(
    bytes: &'a [u8],
    recording: &Recording,
    id: &MeetingId,
    end: DateTime<FixedOffset>,
) -> Option<Vec<Crop<'a>>> {
    let mut parts = bytes.splitn(2, |&byte| byte == b'\n');
    let line = parts.next()?;
    let pixels = parts.next()?;
    if line.len() > HEADER_BYTES || pixels.len() > PIXEL_BYTES {
        return None;
    }
    let header: Header = serde_json::from_slice(line).ok()?;
    if header.version != 1
        || header.profile != recording.profile
        || header.meeting.as_ref() != Some(id)
        || header.session != recording.session
        || header.started_at != recording.started_at
        || header.expires_at != end
        || end <= header.started_at
    {
        return None;
    }
    views(&header, pixels)
}

impl Description {
    fn byte_len(&self) -> Option<usize> {
        if !(1..=MAX_EDGE).contains(&self.width) || !(1..=MAX_EDGE).contains(&self.height) {
            return None;
        }
        (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(3)
    }
}

fn views<'a>(header: &Header, mut pixels: &'a [u8]) -> Option<Vec<Crop<'a>>> {
    if !(1..=MAX_CROPS).contains(&header.crops.len()) {
        return None;
    }
    let mut ids = BTreeSet::new();
    let mut crops = Vec::with_capacity(header.crops.len());
    for item in &header.crops {
        if !ids.insert(item.id) || item.at_ms > header.capture_ms.get() {
            return None;
        }
        let (rgb, rest) = pixels.split_at_checked(item.byte_len()?)?;
        pixels = rest;
        crops.push(Crop {
            id: item.id,
            app: item.app.clone(),
            area: item.area,
            at_ms: item.at_ms,
            width: item.width,
            height: item.height,
            rgb,
        });
    }
    pixels.is_empty().then_some(crops)
}

/// Begin a new local operation. Never refresh a pending request's mark.
pub fn selected_crops_revision(tx: &WriteTx<'_>, id: &MeetingId) -> Result<Option<Mark>> {
    read_crops(tx, id, None, |mark, _, _| mark)
}

/// Recheck the same revision immediately before display. Clear any preview
/// on expiry, denial or error. Do not retain or export the pixels.
pub fn with_selected_crops<T>(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    expected: &Mark,
    read: impl FnOnce(&[Crop<'_>], DateTime<FixedOffset>) -> T,
) -> Result<Option<T>> {
    read_crops(tx, id, Some(expected), |_, crops, end| read(crops, end))
}

fn read_crops<T>(
    tx: &WriteTx<'_>,
    id: &MeetingId,
    expected: Option<&Mark>,
    read: impl FnOnce(Mark, &[Crop<'_>], DateTime<FixedOffset>) -> T,
) -> Result<Option<T>> {
    let Some(recording) = authorized_recording(tx, id)? else {
        return Ok(None);
    };
    let Some(file) = read_selection(
        tx,
        id,
        &recording,
        SelectionFile::Crops,
        expected,
        HEADER_BYTES + 1 + PIXEL_BYTES,
    )?
    else {
        return Ok(None);
    };
    let Some(crops) = decode(&file.bytes, &recording, id, file.end) else {
        return Ok(None);
    };
    Ok((schema::now() < file.end).then(|| read(file.mark, &crops, file.end)))
}
