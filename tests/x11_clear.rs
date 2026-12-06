#![cfg(target_os = "linux")]

use clipboard_master::{CallbackResult, ClipboardEmptyCheck, ClipboardHandler, Master};
use std::{sync::mpsc, thread, time::Duration};
use x11rb::{connection::Connection, protocol::xproto::ConnectionExt, CURRENT_TIME, NONE};

struct Events(
    mpsc::Sender<&'static str>,
    mpsc::Sender<ClipboardEmptyCheck>,
);

impl ClipboardHandler for Events {
    fn on_clipboard_ready(&mut self) {
        self.0.send("ready").unwrap();
    }

    fn on_clipboard_change(&mut self) -> CallbackResult {
        self.0.send("changed").unwrap();
        CallbackResult::Next
    }

    fn on_clipboard_cleared(&mut self, still_empty: ClipboardEmptyCheck) -> CallbackResult {
        self.1.send(still_empty).unwrap();
        self.0.send("cleared").unwrap();
        CallbackResult::Next
    }
}

#[test]
#[ignore = "requires an isolated X11 clipboard, run under xvfb-run"]
fn clear_immediately_after_copy() {
    let (connection, screen) = x11rb::connect(None).unwrap();
    let clipboard = connection
        .intern_atom(false, b"CLIPBOARD")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let (tx, rx) = mpsc::channel();
    let (verify_tx, verify_rx) = mpsc::channel();
    let mut master = Master::new(Events(tx, verify_tx)).unwrap();
    let stop = master.shutdown_channel();
    let listener = thread::spawn(move || master.run_x11());
    let next = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(next(), "ready");

    let owner = connection.setup().roots[screen].root;
    connection
        .set_selection_owner(owner, clipboard, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    connection
        .set_selection_owner(NONE, clipboard, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(next(), "changed");
    assert_eq!(next(), "cleared");
    let still_empty = verify_rx.recv().unwrap();
    assert!(still_empty().unwrap());
    connection
        .set_selection_owner(owner, clipboard, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    assert!(!still_empty().unwrap());
    stop.signal();
    listener.join().unwrap().unwrap();
}
