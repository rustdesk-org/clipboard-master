use std::io;

#[derive(PartialEq)]
pub(super) enum PasteboardState {
    Observed(isize),
    PendingClear(isize),
    Cleared(isize),
}

impl PasteboardState {
    pub(super) fn poll(
        &mut self,
        count: isize,
        read_empty: impl FnOnce() -> io::Result<bool>,
        on_clear_pending: impl FnOnce(),
    ) -> Option<io::Result<bool>> {
        if *self == Self::Observed(count) {
            return None;
        }
        // A local copy can publish items after clearContents without changing the count again.
        match read_empty() {
            Ok(true) if *self == Self::Cleared(count) => None,
            // A failed read must not mark an unconfirmed clear as a reported change.
            Err(error) if *self == Self::PendingClear(count) || *self == Self::Cleared(count) => {
                eprintln!("Unable to recheck cleared pasteboard: {error}");
                None
            }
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
fn confirmed_clear_retries_a_failed_read_until_publication() {
    const COUNT: isize = 1;
    let mut state = PasteboardState::Cleared(COUNT);
    let failed = || Err(io::Error::other("item count unavailable"));
    assert!(state.poll(COUNT, failed, || {}).is_none());
    assert!(state == PasteboardState::Cleared(COUNT));
    assert!(!state.poll(COUNT, || Ok(false), || {}).unwrap().unwrap());
}

#[cfg(test)]
#[test]
fn pending_clear_survives_a_failed_confirmation_read() {
    const COUNT: isize = 1;
    let mut state = PasteboardState::PendingClear(COUNT);
    let failed = || Err(io::Error::other("item count unavailable"));
    assert!(state.poll(COUNT, failed, || {}).is_none());
    assert!(state.poll(COUNT, || Ok(true), || {}).unwrap().unwrap());
}

#[cfg(test)]
#[test]
fn local_copy_is_reported_even_when_publication_keeps_the_change_count() {
    let mut state = PasteboardState::Observed(0);
    let mut sample = |count, empty| {
        let mut pending = false;
        let change = state
            .poll(count, || Ok(empty), || pending = true)
            .transpose()
            .unwrap();
        (change, pending)
    };
    assert_eq!(sample(0, true), (None, false));
    assert_eq!(sample(1, true), (None, true));
    assert_eq!(sample(1, false), (Some(false), false));

    assert_eq!(sample(2, true), (None, true));
    assert_eq!(sample(2, true), (Some(true), false));
    assert_eq!(sample(2, true), (None, false));
    assert_eq!(sample(2, false), (Some(false), false));
    assert_eq!(sample(2, false), (None, false));
}
