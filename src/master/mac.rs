use crate::{ClipboardHandler, CallbackResult};
use std::{
    ffi::{c_ulong, c_void},
    io,
    sync::mpsc::{self, sync_channel, Receiver, SyncSender},
};

use objc::runtime::{Object, Class};
use objc_id::Id;

mod poll;

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

type PasteboardRef = *mut c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn PasteboardCreate(name: *const Object, board: *mut PasteboardRef) -> i32;
    fn PasteboardSynchronize(board: PasteboardRef) -> u32;
    fn PasteboardGetItemCount(board: PasteboardRef, count: *mut c_ulong) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: *const c_void);
}

fn pasteboard_is_empty(pasteboard: &Object) -> io::Result<bool> {
    use objc::{msg_send, rc::autoreleasepool, sel, sel_impl};

    autoreleasepool(|| unsafe {
        let name: *const Object = msg_send![pasteboard, name];
        if name.is_null() {
            return Err(io::Error::other("Unable to identify the pasteboard"));
        }
        // AppKit can cache an empty item list for the entire change count.
        // The owner can publish items after clearContents without advancing it.
        let mut board = std::ptr::null_mut();
        let status = PasteboardCreate(name, &mut board);
        if status != 0 || board.is_null() {
            return Err(io::Error::other(format!("PasteboardCreate failed ({status})")));
        }
        PasteboardSynchronize(board);
        let mut count = 0;
        let status = PasteboardGetItemCount(board, &mut count);
        CFRelease(board);
        if status != 0 {
            return Err(io::Error::other(format!("PasteboardGetItemCount failed ({status})")));
        }
        Ok(count == 0)
    })
}

fn general_pasteboard_is_empty() -> io::Result<bool> {
    use objc::{msg_send, rc::autoreleasepool, sel, sel_impl};

    autoreleasepool(|| {
        let cls = Class::get("NSPasteboard")
            .ok_or_else(|| io::Error::other("NSPasteboard unavailable"))?;
        let board: *mut Object = unsafe { msg_send![cls, generalPasteboard] };
        let board = unsafe { board.as_ref() }
            .ok_or_else(|| io::Error::other("No general pasteboard"))?;
        pasteboard_is_empty(board)
    })
}

#[cfg(test)]
#[test]
fn clearing_a_private_pasteboard_removes_its_custom_format() {
    use objc::{class, msg_send, rc::autoreleasepool, runtime::YES, sel, sel_impl};
    use objc_foundation::{INSString, NSString};

    autoreleasepool(|| unsafe {
        let board: *mut Object = msg_send![class!(NSPasteboard), pasteboardWithUniqueName];
        let board = board.as_ref().expect("create a private pasteboard");
        let data = NSString::from_str("clipboard test");
        let format = NSString::from_str("org.rustdesk.clipboard-test");
        let written: objc::runtime::BOOL = msg_send![board, setString:&*data forType:&*format];
        assert_eq!(written, YES);
        assert!(!pasteboard_is_empty(board).unwrap());
        let _: isize = msg_send![board, clearContents];
        assert!(pasteboard_is_empty(board).unwrap());
        let _: () = msg_send![board, releaseGlobally];
    });
}

#[cfg(test)]
#[test]
fn recheck_sees_a_file_published_in_the_same_change_count() {
    use objc::{class, msg_send, rc::autoreleasepool, sel, sel_impl};
    use objc_foundation::{INSData, INSString, NSData, NSString};
    extern "C" {
        fn PasteboardClear(board: PasteboardRef) -> i32;
        fn PasteboardPutItemFlavor(
            board: PasteboardRef,
            item: *mut c_void,
            format: *const c_void,
            data: *const c_void,
            flags: u32,
        ) -> i32;
    }
    autoreleasepool(|| unsafe {
        let board: *mut Object = msg_send![class!(NSPasteboard), pasteboardWithUniqueName];
        let board = board.as_ref().unwrap();
        let name: *const Object = msg_send![board, name];
        let mut writer = std::ptr::null_mut();
        assert_eq!(PasteboardCreate(name, &mut writer), 0);
        assert_eq!(PasteboardClear(writer), 0);
        assert!(pasteboard_is_empty(board).unwrap());
        let _: *mut Object = msg_send![board, types];
        let generation: isize = msg_send![board, changeCount];
        let format = NSString::from_str("public.file-url");
        let data = NSData::with_bytes(b"file:///tmp/clipboard-test");
        let status = PasteboardPutItemFlavor(
            writer,
            writer,
            (&*format as *const NSString).cast(),
            (&*data as *const NSData).cast(),
            0,
        );
        assert_eq!(status, 0);
        let empty = pasteboard_is_empty(board).unwrap();
        let after: isize = msg_send![board, changeCount];
        CFRelease(writer);
        let _: () = msg_send![board, releaseGlobally];
        assert_eq!(generation, after);
        assert!(!empty);
    });
}

#[cfg(test)]
#[test]
fn unreadable_change_keeps_monitoring_the_next_copy() {
    struct Changes(usize);
    impl ClipboardHandler for Changes {
        fn on_clipboard_change(&mut self) -> CallbackResult {
            self.0 += 1;
            CallbackResult::Next
        }
    }
    let mut master = Master::new(Changes(0)).unwrap();
    let failed = Err(io::Error::new(io::ErrorKind::Other, "items unavailable"));
    assert!(matches!(master.notify_change(failed), CallbackResult::Next));
    let count = master.handler.0;
    assert!(matches!(master.notify_change(Ok(false)), CallbackResult::Next));
    assert_eq!(master.handler.0, count + 1);
}

///Shutdown channel
///
///On drop requests shutdown to gracefully close clipboard listener as soon as possible.
pub struct Shutdown {
    sender: SyncSender<()>,
}

impl Drop for Shutdown {
    #[inline(always)]
    fn drop(&mut self) {
        let _ = self.sender.send(());
    }
}

///Clipboard master.
///
///Tracks changes of clipboard and invokes corresponding callbacks.
///
///# Platform notes:
///
///- On `windows` it creates dummy window that monitors each clipboard change message.
pub struct Master<H> {
    handler: H,
    sender: SyncSender<()>,
    recv: Receiver<()>
}

impl<H: ClipboardHandler> Master<H> {
    fn notify_change(&mut self, empty: io::Result<bool>) -> CallbackResult {
        match empty {
            Ok(true) => self.handler
                .on_clipboard_cleared(std::sync::Arc::new(general_pasteboard_is_empty)),
            Ok(false) => self.handler.on_clipboard_change(),
            Err(error) => {
                // A failed item read only affects this change. The change counter still works.
                eprintln!("Unable to classify pasteboard change: {error}");
                self.handler.on_clipboard_change()
            }
        }
    }

    #[inline(always)]
    ///Creates new instance.
    pub fn new(handler: H) -> io::Result<Self> {
        let (sender, recv) = sync_channel(0);

        Ok(Self {
            handler,
            sender,
            recv,
        })
    }

    #[inline(always)]
    ///Creates shutdown channel.
    pub fn shutdown_channel(&self) -> Shutdown {
        Shutdown {
            sender: self.sender.clone()
        }
    }

    ///Starts Master by polling clipboard for change
    pub fn run(&mut self) -> io::Result<()> {
        use objc::{msg_send, sel, sel_impl};

        let cls = match Class::get("NSPasteboard") {
            Some(cls) => cls,
            None => return Err(io::Error::new(io::ErrorKind::Other, "Unable to create mac pasteboard")),
        };
        let pasteboard: *mut Object = unsafe { msg_send![cls, generalPasteboard] };

        if pasteboard.is_null() {
            return Err(io::Error::new(io::ErrorKind::Other, "Unable to create mac pasteboard"));
        }

        let pasteboard: Id<Object> = unsafe { Id::from_ptr(pasteboard) };

        let mut state = poll::PasteboardState::new(&pasteboard);
        let mut result = Ok(());

        loop {
            let Some(empty) = state.poll(&pasteboard, || self.handler.on_clipboard_clear_pending())
            else {
                match self.recv.recv_timeout(self.handler.sleep_interval()) {
                    Ok(()) => break,
                    //timeout
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            };

            let callback = self.notify_change(empty);
            match callback {
                CallbackResult::Next => (),
                CallbackResult::Stop => break,
                CallbackResult::StopWithError(error) => {
                    result = Err(error);
                    break;
                }
            }

            match self.recv.try_recv() {
                Ok(()) => break,
                Err(mpsc::TryRecvError::Empty) => continue,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }

        result
    }
}
