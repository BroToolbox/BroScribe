//! Which PipeWire `core::error` events end a connection or capture segment.

use std::cell::RefCell;

/// PipeWire's core proxy id (`PW_ID_CORE`).
pub(crate) const CORE_ID: u32 = 0;

/// Records a PipeWire `core::error` unless it is `-ENOENT` or `-ESTALE` on a
/// non-core proxy (a global that vanished before `registry.bind` reached the
/// server; its removal arrives separately, while stream and output failures
/// are caught by the stream listener and sink revision).
pub(crate) fn note_core_error(
    error: &RefCell<Option<String>>,
    id: u32,
    code: i32,
    message: &str,
    enoent: i32,
    estale: i32,
) {
    let gone = code
        .checked_neg()
        .is_some_and(|errno| errno == enoent || errno == estale);
    if id == CORE_ID || !gone {
        let mut slot = error.borrow_mut();
        if slot.is_none() {
            *slot = Some(message.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENOENT: i32 = 2;
    const ESTALE: i32 = 116;
    const ENOSPC: i32 = 28;
    const EPERM: i32 = 1;

    #[test]
    fn vanished_non_core_object_errors_are_ignored_while_core_and_other_codes_fail() {
        let error = RefCell::new(None);
        note_core_error(&error, 9, -ENOENT, "no global 40", ENOENT, ESTALE);
        note_core_error(&error, 10, -ESTALE, "stale global 41", ENOENT, ESTALE);
        assert_eq!(error.borrow().as_deref(), None);

        // Errors on the core itself still count, even with ENOENT/ESTALE.
        for code in [-ENOENT, -ESTALE, -EPERM] {
            let core_error = RefCell::new(None);
            note_core_error(&core_error, CORE_ID, code, "core failed", ENOENT, ESTALE);
            assert_eq!(core_error.borrow().as_deref(), Some("core failed"));
        }

        // Any other code on a non-core proxy counts, including boundary values.
        for code in [-ENOSPC, -EPERM, 0, ENOENT, i32::MIN] {
            let other = RefCell::new(None);
            note_core_error(&other, 2, code, "other failure", ENOENT, ESTALE);
            assert_eq!(other.borrow().as_deref(), Some("other failure"));
        }

        // Keep the first fatal error if more arrive before the loop drains.
        note_core_error(&error, 2, -ENOSPC, "first fatal", ENOENT, ESTALE);
        note_core_error(&error, CORE_ID, -EPERM, "second fatal", ENOENT, ESTALE);
        assert_eq!(error.borrow().as_deref(), Some("first fatal"));
    }
}
