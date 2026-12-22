//! Optional, non-prompting visual/OCR fallback for meeting-app tiles on macOS
//! (design §9).
//!
//! Only runs when Screen Recording is already granted
//! (`CGPreflightScreenCaptureAccess`); never prompts the user, never writes
//! images to disk or sends them over the network. Captures the matching window
//! once per cycle via ScreenCaptureKit (`SCScreenshotManager`), crops requested
//! tile regions in memory with `CGImage::with_image_in_rect`, inspects badge
//! pixels for animated speaking bars, and runs local Apple Vision OCR
//! (`VNRecognizeTextRequest`) on unnamed tile nameplates.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use broscribe_platform::visual::{
    CaptureAbort, TileCacheKey, VisualCache, accept_ocr_candidate, pixel_crop_bounds,
    select_unambiguous_window,
};
pub use broscribe_platform::visual::{
    badge_crop, detect_speaking_badge, nameplate_crop, to_window_local,
};
use broscribe_platform::{
    AxRect, Result, VisualInspectOutcome, VisualTileQuery, VisualTileReader, VisualTileResult,
};
use objc2::encode::{Encode, Encoding};
use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, CGPreflightScreenCaptureAccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString};

#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Vision", kind = "framework")]
unsafe extern "C" {}

/// Timeout waiting for an asynchronous ScreenCaptureKit callback.
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Typed pointer wrapper with exact Objective-C `^{CGImage=}` encoding so
/// `objc2`'s debug-build signature verification passes for
/// `VNImageRequestHandler -initWithCGImage:options:`.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct CGImagePtr(*const CGImage);

// SAFETY: `CGImageRef` is a C pointer to the opaque `CGImage` struct, whose
// Objective-C type encoding is `^{CGImage=}`.
unsafe impl Encode for CGImagePtr {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

/// macOS [`VisualTileReader`] over ScreenCaptureKit + Apple Vision.
#[derive(Default)]
pub struct MacVisualTileReader {
    cache: VisualCache,
}

impl VisualTileReader for MacVisualTileReader {
    fn screen_capture_permitted(&self) -> bool {
        CGPreflightScreenCaptureAccess()
    }

    fn clear_cache(&self, pid: Option<u32>) {
        self.cache.clear(pid);
    }

    fn inspect_tiles(&self, pid: u32, queries: &[VisualTileQuery]) -> Result<VisualInspectOutcome> {
        self.cache.inspect_with(
            self.screen_capture_permitted(),
            pid,
            queries,
            capture_and_inspect,
        )
    }
}

/// Crops `local_rect` (in window-local points) from a full-window `CGImage`.
fn crop_window_image(
    full_image: &CGImage,
    window_frame: AxRect,
    local_rect: AxRect,
) -> Option<CFRetained<CGImage>> {
    let img_w = CGImage::width(Some(full_image));
    let img_h = CGImage::height(Some(full_image));
    let (px, py, pw, ph) = pixel_crop_bounds(window_frame, local_rect, img_w, img_h)?;
    let rect = CGRect::new(
        CGPoint::new(px as f64, py as f64),
        CGSize::new(pw as f64, ph as f64),
    );
    CGImage::with_image_in_rect(Some(full_image), rect)
}

fn capture_and_inspect(
    cache: &VisualCache,
    pid: u32,
    queries: &[VisualTileQuery],
    now: Instant,
    epoch: u64,
) -> std::result::Result<Vec<VisualTileResult>, CaptureAbort> {
    autoreleasepool(|_| {
        let (window, window_frame) = find_sc_window(pid, queries).ok_or(CaptureAbort::Failed)?;
        // Capture the target window ONCE (single ScreenCaptureKit call), then
        // crop badge and nameplate regions cleanly in memory.
        let full_image = capture_window(&window, window_frame).ok_or(CaptureAbort::Failed)?;
        let mut results = Vec::new();
        for query in queries {
            let key = TileCacheKey::of(pid, query);
            let mut speaking = false;
            if query.needs_speaking {
                let screen_badge = badge_crop(query.frame, query.badge_frame);
                if let Some(local) = to_window_local(screen_badge, window_frame)
                    && let Some(cropped) = crop_window_image(&full_image, window_frame, local)
                    && let Some((rgba, w, h)) = cgimage_to_rgba(&cropped)
                {
                    speaking = detect_speaking_badge(&rgba, w, h);
                }
                if !cache.record_speaking(epoch, key.clone(), speaking) {
                    return Err(CaptureAbort::Stale);
                }
            }

            let mut ocr_name = None;
            if query.needs_name {
                if let Some(cached) = cache.cached_ocr(epoch, &key, now)? {
                    ocr_name = cached;
                } else if cache.allow_ocr()
                    && let Some(local) = to_window_local(nameplate_crop(query.frame), window_frame)
                    && let Some(cropped) = crop_window_image(&full_image, window_frame, local)
                {
                    let recognized = recognize_name_vision(&cropped);
                    if !cache.record_ocr(epoch, key, recognized.clone()) {
                        return Err(CaptureAbort::Stale);
                    }
                    ocr_name = recognized;
                }
            }

            if speaking || ocr_name.is_some() {
                results.push(VisualTileResult {
                    tile_id: query.tile_id.clone(),
                    speaking,
                    ocr_name,
                });
            }
        }
        Ok(results)
    })
}

/// Transfer wrapper for an immutable `SCShareableContent` snapshot returned on
/// ScreenCaptureKit's internal completion queue.
struct SendObj(Retained<AnyObject>);
// SAFETY: `SCShareableContent` is an immutable snapshot whose properties are
// only read on the receiving thread after the completion block finishes.
unsafe impl Send for SendObj {}

/// Finds the on-screen `SCWindow` owned by `pid` that best overlaps `queries`.
fn find_sc_window(pid: u32, queries: &[VisualTileQuery]) -> Option<(Retained<AnyObject>, AxRect)> {
    let cls = AnyClass::get(c"SCShareableContent")?;
    let (tx, rx) = mpsc::sync_channel::<Option<SendObj>>(1);
    let block = RcBlock::new(move |content: *mut AnyObject, _err: *mut NSError| {
        // SAFETY: ScreenCaptureKit passes either NULL or a valid borrowed
        // `SCShareableContent` instance; retaining extends its lifetime safely.
        let retained = unsafe { Retained::retain(content) }.map(SendObj);
        let _ = tx.send(retained);
    });
    // SAFETY: `SCShareableContent` class method taking two BOOLs and a
    // completion handler block.
    unsafe {
        let _: () = msg_send![
            cls,
            getShareableContentExcludingDesktopWindows: Bool::YES,
            onScreenWindowsOnly: Bool::YES,
            completionHandler: &*block
        ];
    }
    let content = rx.recv_timeout(CAPTURE_TIMEOUT).ok()??.0;
    // SAFETY: `windows` returns an `NSArray<SCWindow>`.
    let windows: Retained<NSArray<AnyObject>> = unsafe { msg_send![&content, windows] };
    let target_pid = i32::try_from(pid).ok()?;

    let mut candidates = Vec::new();
    for win in windows.iter() {
        // SAFETY: `owningApplication` returns `SCRunningApplication?`.
        let app: Option<Retained<AnyObject>> = unsafe { msg_send![&win, owningApplication] };
        let Some(app) = app else { continue };
        let win_pid: i32 = unsafe { msg_send![&app, processID] };
        if win_pid != target_pid {
            continue;
        }
        let layer: isize = unsafe { msg_send![&win, windowLayer] };
        if layer != 0 {
            continue;
        }
        let frame: CGRect = unsafe { msg_send![&win, frame] };
        let rect = AxRect {
            x: frame.origin.x,
            y: frame.origin.y,
            width: frame.size.width,
            height: frame.size.height,
        };
        candidates.push((win, rect));
    }
    select_unambiguous_window(candidates, queries)
}

/// Captures `sc_window` once via `SCScreenshotManager`, returning an in-memory
/// `CGImage` at 1× point resolution (cropped in memory per tile afterwards).
fn capture_window(sc_window: &AnyObject, window_frame: AxRect) -> Option<CFRetained<CGImage>> {
    let filter_cls = AnyClass::get(c"SCContentFilter")?;
    let cfg_cls = AnyClass::get(c"SCStreamConfiguration")?;
    let mgr_cls = AnyClass::get(c"SCScreenshotManager")?;

    // SAFETY: documented `SCContentFilter` initializer for a single window.
    let filter: Retained<AnyObject> = unsafe {
        let alloc: *mut AnyObject = msg_send![filter_cls, alloc];
        let raw: *mut AnyObject = msg_send![alloc, initWithDesktopIndependentWindow: sc_window];
        Retained::from_raw(raw)?
    };
    // SAFETY: default `SCStreamConfiguration` initializer and property setters.
    let cfg: Retained<AnyObject> = unsafe {
        let alloc: *mut AnyObject = msg_send![cfg_cls, alloc];
        let raw: *mut AnyObject = msg_send![alloc, init];
        let cfg = Retained::from_raw(raw)?;
        let w = window_frame.width.round().clamp(1.0, 4096.0) as usize;
        let h = window_frame.height.round().clamp(1.0, 4096.0) as usize;
        let _: () = msg_send![&cfg, setWidth: w];
        let _: () = msg_send![&cfg, setHeight: h];
        let _: () = msg_send![&cfg, setShowsCursor: Bool::NO];
        cfg
    };

    let (tx, rx) = mpsc::sync_channel::<Option<CFRetained<CGImage>>>(1);
    let block = RcBlock::new(move |img: *const c_void, _err: *mut NSError| {
        let retained = NonNull::new(img.cast::<CGImage>().cast_mut()).map(|p| {
            // SAFETY: callback passes a valid borrowed `CGImageRef`; retaining
            // creates an owned reference safe to send to the waiting thread.
            unsafe {
                let borrowed: &CGImage = p.as_ref();
                CFRetained::from(borrowed)
            }
        });
        let _ = tx.send(retained);
    });

    // SAFETY: macOS 14+ `SCScreenshotManager` class method.
    unsafe {
        let _: () = msg_send![
            mgr_cls,
            captureImageWithFilter: &*filter,
            configuration: &*cfg,
            completionHandler: &*block
        ];
    }
    rx.recv_timeout(CAPTURE_TIMEOUT).ok()?
}

/// Renders a `CGImage` into a tightly packed RGBA8 buffer in memory.
fn cgimage_to_rgba(image: &CGImage) -> Option<(Vec<u8>, usize, usize)> {
    thread_local! {
        static DEVICE_RGB: Option<CFRetained<CGColorSpace>> = CGColorSpace::new_device_rgb();
    }
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }
    let bytes_per_row = width.checked_mul(4)?;
    let mut buf = vec![0u8; bytes_per_row.checked_mul(height)?];
    let bitmap_info = CGImageByteOrderInfo::Order32Big.0 | CGImageAlphaInfo::PremultipliedLast.0;
    // SAFETY: `buf` is valid for `bytes_per_row * height` bytes for the
    // lifetime of the bitmap context, which is dropped before `buf` returns.
    let ctx = DEVICE_RGB.with(|space| {
        let space = space.as_deref()?;
        unsafe {
            CGBitmapContextCreate(
                buf.as_mut_ptr().cast::<c_void>(),
                width,
                height,
                8,
                bytes_per_row,
                Some(space),
                bitmap_info,
            )
        }
    })?;
    let rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&ctx), rect, Some(image));
    drop(ctx);
    Some((buf, width, height))
}

/// Runs local Apple Vision `VNRecognizeTextRequest` on an in-memory `CGImage`
/// nameplate crop and returns the leftmost high-confidence candidate.
fn recognize_name_vision(image: &CGImage) -> Option<String> {
    autoreleasepool(|_| {
        let req_cls = AnyClass::get(c"VNRecognizeTextRequest")?;
        let handler_cls = AnyClass::get(c"VNImageRequestHandler")?;

        // SAFETY: standard Apple Vision request configuration and synchronous run.
        unsafe {
            let req_alloc: *mut AnyObject = msg_send![req_cls, alloc];
            let req_raw: *mut AnyObject = msg_send![req_alloc, init];
            let request = Retained::from_raw(req_raw)?;
            // VNRequestTextRecognitionLevelAccurate == 0
            let _: () = msg_send![&request, setRecognitionLevel: 0_isize];
            let _: () = msg_send![&request, setUsesLanguageCorrection: Bool::NO];
            let _: () = msg_send![&request, setAutomaticallyDetectsLanguage: Bool::YES];

            let opts = NSDictionary::<NSString, AnyObject>::new();
            let handler_alloc: *mut AnyObject = msg_send![handler_cls, alloc];
            let img_ptr = CGImagePtr(ptr::from_ref(image));
            let handler_raw: *mut AnyObject = msg_send![
                handler_alloc,
                initWithCGImage: img_ptr,
                options: &*opts
            ];
            let handler = Retained::from_raw(handler_raw)?;

            let requests = NSArray::from_retained_slice(std::slice::from_ref(&request));
            let mut err: *mut NSError = ptr::null_mut();
            let ok: Bool = msg_send![&handler, performRequests: &*requests, error: &mut err];
            if !ok.as_bool() {
                return None;
            }
            let obs: Option<Retained<NSArray<AnyObject>>> = msg_send![&request, results];
            let obs = obs?;
            let mut best: Option<(f64, String)> = None;
            for item in obs.iter() {
                let box_rect: CGRect = msg_send![&item, boundingBox];
                let candidates: Retained<NSArray<AnyObject>> =
                    msg_send![&item, topCandidates: 1_usize];
                let Some(top) = candidates.firstObject() else {
                    continue;
                };
                let confidence: f32 = msg_send![&top, confidence];
                if confidence < 0.5 {
                    continue;
                }
                let text: Retained<NSString> = msg_send![&top, string];
                let Some(clean) = accept_ocr_candidate(&text.to_string()) else {
                    continue;
                };
                if best.as_ref().is_none_or(|(x, _)| box_rect.origin.x < *x) {
                    best = Some((box_rect.origin.x, clean));
                }
            }
            best.map(|(_, s)| s)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgimage_ptr_encoding_matches_vision_method_signature() {
        assert_eq!(CGImagePtr::ENCODING.to_string(), "^{CGImage=}");
    }
}
