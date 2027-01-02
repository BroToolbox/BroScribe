//! An image save is independent of permission to read text, run OCR or
//! keep excerpts. There is no on-disk staging area for pixels.

use super::super::{checked_profile, consent, transfer};
use super::{
    Crop, Description, HEADER_BYTES, Header, MAX_CROPS, PIXEL_BYTES, SelectionFile,
    authorized_recording, views, with_selected_crops,
};
use crate::cleanup;
use crate::config::VisualSettingsSnapshot;
use crate::ledger::{Mark, Owner, Store};
use crate::{MeetingId, Result, WriteTx, lifecycle, schema};
use chrono::{DateTime, FixedOffset};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Weak;

/// One immutable choice of pixels and deadline. Changing either requires
/// a new preview. The host owns the separate, revocable image selection
/// grant. It must drop the grant on cancellation or loss of authorization.
pub struct CropPreview {
    header: Header,
    library: PathBuf,
    journal: PathBuf,
    settings: VisualSettingsSnapshot,
    grant: Weak<()>,
    bytes: Vec<u8>,
    reviewed: bool,
}

/// Only an explicit confirmation during recording permits keeping these
/// pixels in memory until finalization. Drop on expiry or cancellation.
pub struct ApprovedCrops(CropPreview);

impl CropPreview {
    /// Supply only already authorized, selected regions or windows from
    /// this recording, never a larger frame or a desktop screenshot.
    pub fn prepare(
        tx: &WriteTx<'_>,
        session: &str,
        started_at: DateTime<FixedOffset>,
        capture_ms: NonZeroU64,
        expires_at: DateTime<FixedOffset>,
        chosen: &[Crop<'_>],
        grant: Weak<()>,
    ) -> Result<Option<Self>> {
        if grant.strong_count() == 0
            || !(1..=MAX_CROPS).contains(&chosen.len())
            || expires_at <= started_at
            || expires_at <= schema::now()
        {
            return Ok(None);
        }
        let lib = tx.library();
        let Some((profile, journals)) = checked_profile(lib)? else {
            return Ok(None);
        };
        let Some((settings, config)) = lib
            .cleanup_data_dir()
            .and_then(VisualSettingsSnapshot::load)
        else {
            return Ok(None);
        };
        if !config.visual_context.meetings {
            return Ok(None);
        }
        let journal = lifecycle::session_dir(journals, session)?;
        let mut crops = Vec::with_capacity(chosen.len());
        let mut total = 0;
        for crop in chosen {
            let item = Description {
                id: crop.id,
                app: crop.app.clone(),
                area: crop.area,
                at_ms: crop.at_ms,
                width: crop.width,
                height: crop.height,
            };
            // Check each boundary before concatenation. A short row must
            // never borrow bytes from the next image.
            if config.visual_context.excluded_apps.contains(&item.app)
                || item.byte_len() != Some(crop.rgb.len())
                || crop.rgb.len() > PIXEL_BYTES - total
            {
                return Ok(None);
            }
            total += crop.rgb.len();
            crops.push(item);
        }
        let header = Header {
            version: 1,
            meeting: None,
            profile: profile.to_owned(),
            session: session.to_owned(),
            started_at,
            capture_ms,
            expires_at,
            crops,
        };
        // Leave room for the eventual meeting binding without making a
        // second full-sized copy of the selection during publication.
        let mut bytes = Vec::with_capacity(HEADER_BYTES + 1 + total);
        bytes.resize(HEADER_BYTES + 1, 0);
        for crop in chosen {
            bytes.extend_from_slice(crop.rgb);
        }
        let preview = Self {
            header,
            library: tx.root().to_owned(),
            journal,
            settings,
            grant,
            bytes,
            reviewed: false,
        };
        if preview.images().is_none() || !preview.live(tx)? {
            return Ok(None);
        }
        Ok(Some(preview))
    }

    fn images(&self) -> Option<Vec<Crop<'_>>> {
        views(&self.header, &self.bytes[HEADER_BYTES + 1..])
    }

    fn current(&self) -> bool {
        self.settings.current()
            && self.grant.strong_count() != 0
            && schema::now() < self.header.expires_at
    }

    fn live(&self, tx: &WriteTx<'_>) -> Result<bool> {
        let Some((profile, journals)) = checked_profile(tx.library())? else {
            return Ok(false);
        };
        let h = &self.header;
        if tx.root() != self.library
            || profile != h.profile
            || journals.join(&h.session) != self.journal
            || lifecycle::discard_requested(tx.root(), journals, &h.session)?
        {
            return Ok(false);
        }
        let store = Store::journal(journals, tx.root());
        let Some((records, _)) = consent::journal_entry(&store, &self.journal, &h.session)? else {
            return Ok(false);
        };
        if let Owner::Meeting(id) = &records.owner
            && lifecycle::deletion_pending(tx.library(), id)?
        {
            return Ok(false);
        }
        Ok(
            lifecycle::active_capture_matches(tx.root(), &self.journal, &h.session, h.started_at)?
                && self.current(),
        )
    }

    /// Show these exact images and deadline with the synchronized-folder
    /// and backup warning. Return true from the callback only on success.
    /// Clear the display on denial, expiry or error.
    pub fn review(
        &mut self,
        tx: &WriteTx<'_>,
        show: impl FnOnce(&[Crop<'_>], DateTime<FixedOffset>) -> bool,
    ) -> Result<bool> {
        self.reviewed = false;
        if !self.live(tx)? {
            return Ok(false);
        }
        let Some(images) = self.images() else {
            return Ok(false);
        };
        self.reviewed = show(&images, self.header.expires_at) && self.current();
        Ok(self.reviewed)
    }

    /// Consume the reviewed choice only after a separate save decision.
    /// No image data or approval receipt goes into the capture journal.
    pub fn confirm(self, tx: &WriteTx<'_>) -> Result<Option<ApprovedCrops>> {
        cleanup::fenced(tx.root(), || {
            Ok((self.reviewed && self.live(tx)?).then_some(ApprovedCrops(self)))
        })
    }
}

impl ApprovedCrops {
    pub fn expires_at(&self) -> DateTime<FixedOffset> {
        self.0.header.expires_at
    }

    /// Call once after the recording has been saved. Only its final job
    /// selects the destination. A sync error can leave a visible file.
    pub fn publish(self, tx: &WriteTx<'_>) -> Result<Option<(MeetingId, Mark)>> {
        cleanup::fenced(tx.root(), || {
            let mut choice = self.0;
            if tx.root() != choice.library || !choice.current() {
                return Ok(None);
            }
            let h = &mut choice.header;
            let Some(meeting) =
                lifecycle::published_session_meeting(tx.library(), &choice.journal, &h.session)?
            else {
                return Ok(None);
            };
            let id = meeting.id;
            let Some(recording) = authorized_recording(tx, &id)? else {
                return Ok(None);
            };
            if recording.session != h.session
                || recording.started_at != h.started_at
                || recording.profile != h.profile
                || recording.journals.join(&h.session) != choice.journal
                || (cleanup::present(&choice.journal)?
                    && !lifecycle::stopped_capture_matches(
                        tx.root(),
                        &choice.journal,
                        &h.session,
                        h.started_at,
                    )?)
            {
                return Ok(None);
            }
            h.meeting = Some(id.clone());
            let Ok(line) = serde_json::to_vec(h) else {
                return Ok(None);
            };
            let Some(start) = HEADER_BYTES.checked_sub(line.len()) else {
                return Ok(None);
            };
            choice.bytes[start..HEADER_BYTES].copy_from_slice(&line);
            choice.bytes[HEADER_BYTES] = b'\n';
            let Some(mark) = transfer::publish_selection(
                tx,
                &id,
                &recording,
                SelectionFile::Crops,
                &choice.bytes[start..],
                h.expires_at,
                || choice.current(),
            )?
            else {
                return Ok(None);
            };
            drop(choice);
            Ok(with_selected_crops(tx, &id, &mark, |_, _| ())?.map(|()| (id, mark)))
        })
    }
}
