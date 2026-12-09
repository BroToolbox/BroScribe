//! Read peak levels from the same local source as sample playback.
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_platform::PcmSink;
use broscribe_platform_native::NativePlatform;

use super::*;
use crate::views::people::{Clip, ClipFiles, locate_clip};

const BARS: usize = 48;
const STOP: &str = "review sample waveform complete";

#[derive(Default)]
pub(in crate::views::review) struct Waveform {
    clip: Option<Clip>,
    request: Option<Arc<AtomicBool>>,
    peaks: Option<[f32; BARS]>,
    finished: bool,
    read_during_playback: bool,
}

impl Drop for Waveform {
    fn drop(&mut self) {
        if let Some(request) = &self.request {
            request.store(true, Ordering::Relaxed);
        }
    }
}

impl ReviewView {
    pub(super) fn read_waveform(&mut self, cx: &mut Context<Self>) {
        let clip = self.waveform_clip();
        let playing = self
            .focus_row()
            .is_some_and(|row| self.playback.is_playing(&playback_key(&row.key())));
        let retry = self.waveform.finished
            && self.waveform.peaks.is_none()
            && playing
            && !self.waveform.read_during_playback;
        if self.waveform.clip == clip && !retry {
            return;
        }
        self.waveform = Waveform::default();
        let Some(clip) = clip else {
            cx.notify();
            return;
        };
        self.waveform.read_during_playback = playing;
        let request = Arc::new(AtomicBool::new(false));
        self.waveform.clip = Some(clip.clone());
        self.waveform.request = Some(request.clone());
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let cache = app.paths().cache_dir.clone();
        let worker_request = request.clone();
        let task = cx.background_executor().spawn(async move {
            let ClipFiles::Found {
                audio,
                cache,
                mix_required,
            } = locate_clip(&lib, &cache, &clip.source).ok()?
            else {
                return None;
            };
            let path = match cache.filter(|cache| cache.exists) {
                Some(cache) => cache.path,
                None if !mix_required => audio,
                None => return None,
            };
            let mut sink = Peaks::new(&clip, &worker_request);
            let result = NativePlatform::decoder_chain().decode(&path, &mut sink);
            if worker_request.load(Ordering::Relaxed)
                || (result.is_err_and(
                    |error| !matches!(error, broscribe_core::Error::Decode(words) if words == STOP),
                ))
                || sink.position <= sink.start
            {
                return None;
            }
            Some(sink.bars)
        });
        cx.spawn(async move |view, cx| {
            let peaks = task.await;
            view.update(cx, |view, cx| {
                if view
                    .waveform
                    .request
                    .as_ref()
                    .is_some_and(|pending| Arc::ptr_eq(pending, &request))
                {
                    view.waveform.peaks = peaks;
                    view.waveform.finished = true;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn waveform_clip(&self) -> Option<Clip> {
        let row = self.focus_row()?;
        let source = row.source.as_ref()?;
        let ix = self
            .cursor
            .index(&playback_key(&row.key()), row.samples.len());
        row.samples.get(ix).map(|sample| clip_of(source, sample))
    }

    pub(super) fn render_waveform(&self, compact: bool, cx: &Context<Self>) -> Option<Div> {
        let peaks = self.waveform.peaks.as_ref()?;
        if self.waveform.clip != self.waveform_clip() {
            return None;
        }
        let ink = cx.theme().input;
        Some(
            div()
                .flex()
                .items_center()
                .gap(kit::SPACE_HALF)
                .h(if compact {
                    kit::SPACE_8
                } else {
                    gpui::rems(3.5)
                })
                .children(peaks.iter().map(|peak| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .rounded(kit::RADIUS_SMALL)
                        .bg(ink)
                        .h(gpui::relative(peak.clamp(0., 1.).sqrt() * 0.92 + 0.08))
                })),
        )
    }
}

struct Peaks<'a> {
    clip: &'a Clip,
    cancelled: &'a AtomicBool,
    start: usize,
    end: usize,
    position: usize,
    bars: [f32; BARS],
}

impl<'a> Peaks<'a> {
    fn new(clip: &'a Clip, cancelled: &'a AtomicBool) -> Self {
        Self {
            clip,
            cancelled,
            start: 0,
            end: 0,
            position: 0,
            bars: [0.; BARS],
        }
    }
}

impl PcmSink for Peaks<'_> {
    fn format(&mut self, rate: u32) -> Result<()> {
        self.start = (self.clip.start_s * f64::from(rate)) as usize;
        self.end = (self.clip.end_s * f64::from(rate)) as usize;
        Ok(())
    }

    fn samples(&mut self, samples: &[f32]) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(broscribe_core::Error::Decode(STOP.into()));
        }
        let buffer_end = self.position.saturating_add(samples.len());
        let start = self.position.max(self.start);
        let end = buffer_end.min(self.end);
        for index in start..end {
            let bin = (index - self.start) * BARS / (self.end - self.start);
            self.bars[bin] = self.bars[bin].max(samples[index - self.position].abs());
        }
        self.position = buffer_end;
        if buffer_end >= self.end {
            return Err(broscribe_core::Error::Decode(STOP.into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaks_only_measure_the_selected_clip() {
        let clip = Clip {
            source: ClipSource::Meeting {
                meeting_id: MeetingId::random(),
                sha256: None,
            },
            start_s: 1.,
            end_s: 2.,
        };
        let cancelled = AtomicBool::new(false);
        let mut sink = Peaks::new(&clip, &cancelled);
        sink.format(48).unwrap();
        sink.samples(&[1.; 48]).unwrap();
        assert!(sink.samples(&[-0.25; 50]).is_err());
        assert_eq!(sink.bars, [0.25; BARS]);
    }
}
