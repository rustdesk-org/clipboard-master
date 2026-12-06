use crate::{CallbackResult, ClipboardHandler};

use std::io;
use std::sync::{Arc, Mutex};
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, SyncSender, Receiver, sync_channel};

use x11rb::protocol::xfixes;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;

mod mutter;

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
    recv: Arc<Mutex<Receiver<()>>>
}

enum WaylandRunError {
    Init(io::Error),
    Runtime(io::Error),
}

impl<H: ClipboardHandler> Master<H> {
    #[inline(always)]
    ///Creates new instance.
    pub fn new(handler: H) -> io::Result<Self> {
        let (sender, recv) = sync_channel(0);

        Ok(Self {
            handler,
            sender,
            recv: Arc::new(Mutex::new(recv)),
        })
    }

    #[inline(always)]
    ///Creates shutdown channel.
    pub fn shutdown_channel(&self) -> Shutdown {
        Shutdown {
            sender: self.sender.clone()
        }
    }


    ///Starts Master by waiting for any change
    pub fn run_x11(&mut self) -> io::Result<()> {
        let clipboard = match Self::x11_clipboard() {
            Ok(clipboard) => clipboard,
            Err(error) => {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("Failed to initialize clipboard: {:?}", error),
                ))
            }
        };


        if let Err(error) = xfixes::query_version(&clipboard.getter.connection, 5, 0) {
            return Err(io::Error::new(io::ErrorKind::Other, error));
        }

        let mutter = mutter::Bridge::detect(&clipboard.getter);
        let mut result = Ok(());
        let mut ready_notified = false;
        'main: loop {
            let selection = clipboard.getter.atoms.clipboard;

            let screen = match clipboard.getter.connection.setup().roots.get(clipboard.getter.screen) {
                Some(screen) => screen,
                None => match self.handler.on_clipboard_error(io::Error::new(io::ErrorKind::Other, "Screen is not available")) {
                    CallbackResult::Next => continue,
                    CallbackResult::Stop => break,
                    CallbackResult::StopWithError(error) => {
                        result = Err(error);
                        break;
                    }
                }
            };

            // Clear selection sources...
            let cookie = xfixes::select_selection_input(
                &clipboard.getter.connection,
                screen.root,
                clipboard.getter.atoms.primary,
                xfixes::SelectionEventMask::default()
            ).and_then(|_| xfixes::select_selection_input(
                &clipboard.getter.connection,
                screen.root,
                clipboard.getter.atoms.clipboard,
                xfixes::SelectionEventMask::default()
            // ...and set the one requested now
            )).and_then(|_| xfixes::select_selection_input(
                &clipboard.getter.connection,
                screen.root,
                selection,
                xfixes::SelectionEventMask::SET_SELECTION_OWNER | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
            ));

            if let Err(error) = clipboard.getter.connection.flush() {
                match self.handler.on_clipboard_error(io::Error::new(io::ErrorKind::Other, error)) {
                    CallbackResult::Next => continue,
                    CallbackResult::Stop => break,
                    CallbackResult::StopWithError(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }

            let sequence_number = match cookie {
                Ok(cookie) => {
                    let sequence_number = cookie.sequence_number();
                    if let Err(error) = cookie.check() {
                        match self.handler.on_clipboard_error(io::Error::new(io::ErrorKind::Other, error)) {
                            CallbackResult::Next => continue,
                            CallbackResult::Stop => break,
                            CallbackResult::StopWithError(error) => {
                                result = Err(error);
                                break;
                            }
                        }
                    }
                    sequence_number
                },
                Err(error) => match self.handler.on_clipboard_error(io::Error::new(io::ErrorKind::Other, error)) {
                    CallbackResult::Next => continue,
                    CallbackResult::Stop => break,
                    CallbackResult::StopWithError(error) => {
                        result = Err(error);
                        break;
                    }
                }
            };

            if !ready_notified {
                ready_notified = true;
                self.handler.on_clipboard_ready();
            }

            'poll: loop {
                match clipboard.getter.connection.poll_for_event_with_sequence() {
                    Ok(Some((event, seq))) if seq >= sequence_number => {
                        let callback = match event {
                            x11rb::protocol::Event::XfixesSelectionNotify(notify)
                                if notify.selection == selection && notify.owner == x11rb::NONE =>
                            {
                                let check: fn() -> io::Result<bool> = Self::x11_selection_is_empty;
                                self.handler.on_clipboard_cleared(Arc::new(check))
                            }
                            x11rb::protocol::Event::XfixesSelectionNotify(notify)
                                if notify.selection == selection =>
                            {
                                match mutter.as_ref().and_then(|bridge| bridge.clear_check(notify.owner)) {
                                    Some(check) => self.handler.on_clipboard_cleared(check),
                                    None => self.handler.on_clipboard_change(),
                                }
                            }
                            _ => self.handler.on_clipboard_change(),
                        };
                        match callback {
                            // Re-subscribing here would discard selection changes already in the queue.
                            CallbackResult::Next => match self.recv.lock().unwrap().try_recv() {
                                Err(mpsc::TryRecvError::Empty) => continue 'poll,
                                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break 'main,
                            },
                            CallbackResult::Stop => break 'main,
                            CallbackResult::StopWithError(error) => {
                                result = Err(error);
                                break 'main;
                            }
                        }
                    },
                    Ok(_) => {
                        match self.recv.lock().unwrap().recv_timeout(self.handler.sleep_interval()) {
                            Ok(()) => break 'main,
                            //timeout
                            Err(mpsc::RecvTimeoutError::Timeout) => continue 'poll,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break 'main,
                        }
                    }
                    Err(error) => {
                        let error = io::Error::new(
                            io::ErrorKind::Other,
                            format!("Failed to load clipboard: {:?}", error),
                        );

                        match self.handler.on_clipboard_error(error) {
                            CallbackResult::Next => break 'poll,
                            CallbackResult::Stop => break 'main,
                            CallbackResult::StopWithError(error) => {
                                result = Err(error);
                                break 'main;
                            }
                        }
                    }
                }
            }

            let delete = clipboard.getter.connection.delete_property(clipboard.getter.window, clipboard.getter.atoms.property)
                                                    .map_err(|error| io::Error::new(io::ErrorKind::Other, error))
                                                    .and_then(|cookie| cookie.check().map_err(|error| io::Error::new(io::ErrorKind::Other, error)));
            if let Err(error) = delete {
                match self.handler.on_clipboard_error(error) {
                    CallbackResult::Next => (),
                    CallbackResult::Stop => break,
                    CallbackResult::StopWithError(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }

            match self.recv.lock().unwrap().recv_timeout(self.handler.sleep_interval()) {
                Ok(()) => break,
                //timeout
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        match clipboard.getter.connection.delete_property(clipboard.getter.window, clipboard.getter.atoms.property) {
            Ok(cookie) => match cookie.check() {
                Ok(_) => result,
                Err(error) => Err(io::Error::new(io::ErrorKind::Other, error)),
            },
            Err(error) => Err(io::Error::new(io::ErrorKind::Other, error)),
        }
    }

    fn x11_selection_is_empty() -> io::Result<bool> {
        let clipboard = Self::x11_clipboard().as_ref()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let getter = &clipboard.getter;
        let reply = getter.connection
            .get_selection_owner(getter.atoms.clipboard).map_err(io::Error::other)?
            .reply().map_err(io::Error::other)?;
        Ok(reply.owner == x11rb::NONE)
    }

    ///Gets one time initialized x11 clipboard.
    ///
    ///This is only available on linux
    ///
    ///Prefer to use it on Linux as underlying `x11-clipboard` crate has buggy dtor
    ///and doesn't clean up all resources associated with `Clipboard`
    pub fn x11_clipboard() -> &'static Result<x11_clipboard::Clipboard, x11_clipboard::error::Error> {
        static CLIP: OnceLock<Result<x11_clipboard::Clipboard, x11_clipboard::error::Error>> = OnceLock::new();
        CLIP.get_or_init(x11_clipboard::Clipboard::new)
    }

    fn run_wayland(&mut self) -> Result<(), WaylandRunError> {
        let exit_flag = Arc::new(AtomicBool::new(false));
        let exit_flag_clone = exit_flag.clone();

        let (listen_tx, listen_rx) = sync_channel(0);
        let recv = self.recv.clone();
        let t = std::thread::spawn(move || {
            let recv_timeout_dur = std::time::Duration::from_millis(100);
            loop {
                match recv.lock().unwrap().recv_timeout(recv_timeout_dur) {
                    Ok(()) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                match listen_rx.recv_timeout(recv_timeout_dur) {
                    Ok(()) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            exit_flag_clone.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        let mut result = Ok(());
        use super::wayland::{SelectionChange, WlClipboardListener};
        match WlClipboardListener::init(exit_flag.clone()) {
            Ok(listener) => {
                let still_empty = listener.empty_check();
                self.handler.on_clipboard_ready();
                for context in listener.into_iter() {
                    if exit_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let selection = match context {
                        Ok(context) => context.selection,
                        Err(error) => {
                            let error = io::Error::new(
                                io::ErrorKind::Other,
                                format!("Wayland clipboard listener failed: {error}"),
                            );
                            eprintln!("Wayland clipboard listener stopped with error: {}", error);
                            match self.handler.on_clipboard_error(error) {
                                // The Wayland listener cannot recover once the stream fails, so
                                // even `Next` means stopping this run loop.
                                CallbackResult::Next => break,
                                CallbackResult::Stop => break,
                                CallbackResult::StopWithError(error) => {
                                    result = Err(WaylandRunError::Runtime(error));
                                    break;
                                }
                            }
                        }
                    };
                    let callback_result = match selection {
                        SelectionChange::Initial => self.handler.on_clipboard_initial_selection(),
                        SelectionChange::Changed => self.handler.on_clipboard_change(),
                        SelectionChange::Cleared => self.handler.on_clipboard_cleared(still_empty.clone()),
                    };
                    match callback_result {
                        CallbackResult::StopWithError(error) => {
                            result = Err(WaylandRunError::Runtime(error));
                            break;
                        }
                        CallbackResult::Stop => {
                            break;
                        }
                        CallbackResult::Next => {}
                    }
                }
            }
            Err(_) if exit_flag.load(std::sync::atomic::Ordering::Relaxed) => {}
            Err(error) => {
                result = Err(WaylandRunError::Init(io::Error::new(io::ErrorKind::Other, error)));
            }
        }
        listen_tx.send(()).ok();
        t.join().ok();
        result
    }

   ///Starts Master by waiting for any change
    pub fn run(&mut self) -> io::Result<()> {
        use wl_clipboard_rs::utils::is_primary_selection_supported;
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            // https://github.com/1Password/arboard/blob/151e679ee5c208403b06ba02d28f92c5891f7867/src/platform/linux/wayland.rs#L50
            if let Err(error) = is_primary_selection_supported() {
                println!("Failed to start wayland: {:?}, fall back to x11", error);
            } else {
                match self.run_wayland() {
                    Ok(()) => return Ok(()),
                    Err(WaylandRunError::Init(error)) => {
                        eprintln!("Wayland clipboard listener initialization failed after probe succeeded: {}. Falling back to X11.", error);
                    }
                    Err(WaylandRunError::Runtime(error)) => {
                        // Runtime failures are reported to the caller instead of silently
                        // switching backends after the listener has already started.
                        return Err(error);
                    }
                }
            }
        }
        self.run_x11()
    }
}
