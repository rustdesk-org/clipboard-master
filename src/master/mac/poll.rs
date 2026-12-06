use super::pasteboard_is_empty;
use objc::{msg_send, runtime::Object, sel, sel_impl};
use std::io;

#[derive(PartialEq)]
pub(super) enum PasteboardState {
    Observed(isize),
    PendingClear(isize),
    Cleared(isize),
}

impl PasteboardState {
    pub(super) fn new(pasteboard: &Object) -> Self {
        Self::Observed(unsafe { msg_send![pasteboard, changeCount] })
    }

    pub(super) fn poll(
        &mut self,
        pasteboard: &Object,
        on_clear_pending: impl FnOnce(),
    ) -> Option<io::Result<bool>> {
        let count: isize = unsafe { msg_send![pasteboard, changeCount] };
        if *self == Self::Observed(count) {
            return None;
        }
        // A local copy can publish items after clearContents without changing the count again.
        match pasteboard_is_empty(pasteboard) {
            Ok(true) if *self == Self::Cleared(count) => None,
            Ok(true) if *self == Self::PendingClear(count) => {
                *self = Self::Cleared(count);
                Some(Ok(true))
            }
            Ok(true) => {
                *self = Self::PendingClear(count);
                on_clear_pending();
                None
            }
            result => {
                *self = Self::Observed(count);
                Some(result)
            }
        }
    }
}

#[cfg(test)]
#[test]
fn local_copy_is_reported_even_when_publication_keeps_the_change_count() {
    use objc::{
        class, msg_send,
        rc::autoreleasepool,
        runtime::{Object, BOOL, YES},
        sel, sel_impl,
    };
    use objc_foundation::{INSString, NSString};
    use std::cell::Cell;

    autoreleasepool(|| unsafe {
        let board: *mut Object = msg_send![class!(NSPasteboard), pasteboardWithUniqueName];
        let board = board.as_ref().unwrap();
        let mut state = PasteboardState::new(board);
        let snapshot_current = Cell::new(true);
        let mut next = || {
            state
                .poll(board, || snapshot_current.set(false))
                .transpose()
                .unwrap()
        };
        let clear = || {
            let _: isize = msg_send![board, clearContents];
        };
        let publish = || {
            let text = NSString::from_str("local copy");
            let format = NSString::from_str("public.utf8-plain-text");
            let success: BOOL = msg_send![board, setString:&*text forType:&*format];
            assert_eq!(success, YES);
        };

        clear();
        assert_eq!(next(), None);
        assert!(
            !snapshot_current.get(),
            "a queued snapshot survived the first empty poll"
        );
        publish();
        assert_eq!(next(), Some(false));

        clear();
        assert_eq!(next(), None);
        assert_eq!(next(), Some(true));
        assert_eq!(next(), None);
        publish();
        assert_eq!(next(), Some(false));
        assert_eq!(next(), None);
        let _: () = msg_send![board, releaseGlobally];
    });
}
