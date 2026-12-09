#![cfg(target_os = "linux")]

use clipboard_master::{CallbackResult, ClipboardEmptyCheck, ClipboardHandler, Master};
use std::{
    sync::{mpsc, Mutex},
    thread,
    time::Duration,
};
use x11_clipboard::{Clipboard, Context};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt, Window},
    CURRENT_TIME, NONE,
};

const TIMEOUT: Duration = Duration::from_secs(3);
const QUIET_PERIOD: Duration = Duration::from_millis(200);
// The tests share the display's CLIPBOARD selection.
static CLIPBOARD: Mutex<()> = Mutex::new(());

struct Events<F>(
    mpsc::Sender<&'static str>,
    mpsc::Sender<ClipboardEmptyCheck>,
    F,
);

impl<F: FnMut()> ClipboardHandler for Events<F> {
    fn on_clipboard_ready(&mut self) {
        self.0.send("ready").unwrap();
    }

    fn on_clipboard_change(&mut self) -> CallbackResult {
        (self.2)();
        self.0.send("changed").unwrap();
        CallbackResult::Next
    }

    fn on_clipboard_cleared(&mut self, still_empty: ClipboardEmptyCheck) -> CallbackResult {
        self.1.send(still_empty).unwrap();
        self.0.send("cleared").unwrap();
        CallbackResult::Next
    }

    fn sleep_interval(&self) -> Duration {
        Duration::from_millis(20)
    }
}

fn with_listener(
    on_change: impl FnMut() + Send,
    test: impl FnOnce(&mpsc::Receiver<&str>, &mpsc::Receiver<ClipboardEmptyCheck>),
) {
    let _guard = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    let (tx, events) = mpsc::channel();
    let (verify_tx, verify) = mpsc::channel();
    let mut master = Master::new(Events(tx, verify_tx, on_change)).unwrap();
    thread::scope(|scope| {
        let stop = master.shutdown_channel();
        let listener = scope.spawn(move || master.run_x11());
        assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), "ready");
        test(&events, &verify);
        stop.signal();
        listener.join().unwrap().unwrap();
    });
}

fn set_owner(ctx: &Context, owner: Window) {
    ctx.connection
        .set_selection_owner(owner, ctx.atoms.clipboard, CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
}

#[test]
#[ignore = "requires an isolated X11 clipboard, run under xvfb-run"]
fn clear_immediately_after_copy() {
    let ctx = Context::new(None).unwrap();
    with_listener(
        || {},
        |events, verify| {
            set_owner(&ctx, ctx.window);
            set_owner(&ctx, NONE);
            assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), "changed");
            assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), "cleared");
            let still_empty = verify.recv_timeout(TIMEOUT).unwrap();
            assert!(still_empty().unwrap());
            set_owner(&ctx, ctx.window);
            assert!(!still_empty().unwrap());
        },
    );
}

#[test]
#[ignore = "requires an isolated X11 clipboard, run under xvfb-run"]
fn shared_getter_preserves_changes_queued_during_a_callback() {
    let first_owner = Clipboard::new().unwrap();
    let owner = Clipboard::new().unwrap();
    let atoms = &owner.setter.atoms;
    let (entered, started) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let mut first = Some((entered, wait));
    let read = move || {
        if let Some((entered, wait)) = first.take() {
            entered.send(()).unwrap();
            wait.recv_timeout(TIMEOUT).unwrap();
        }
        let getter = Master::<Events<fn()>>::x11_clipboard().as_ref().unwrap();
        let atoms = &getter.getter.atoms;
        assert_eq!(
            getter
                .load(atoms.clipboard, atoms.utf8_string, atoms.property, TIMEOUT)
                .unwrap(),
            b"second"
        );
    };
    with_listener(read, |events, _| {
        first_owner
            .store(atoms.clipboard, atoms.utf8_string, "first")
            .unwrap();
        started.recv_timeout(TIMEOUT).unwrap();
        // Both notifications are queued before the first callback reads the current owner.
        set_owner(&first_owner.setter, NONE);
        owner
            .store(atoms.clipboard, atoms.utf8_string, "second")
            .unwrap();
        resume.send(()).unwrap();
        for expected in ["changed", "cleared", "changed"] {
            assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), expected);
        }
        assert_eq!(
            events.recv_timeout(QUIET_PERIOD),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    });
}

#[test]
#[ignore = "requires an isolated X11 clipboard, run under xvfb-run"]
fn shutdown_with_queued_changes() {
    let ctx = Context::new(None).unwrap();
    let root = ctx.connection.setup().roots[ctx.screen].root;
    let mut next_owner = ctx.window;
    with_listener(
        || {
            // Queue another real event before returning, so shutdown always has work to interrupt.
            set_owner(&ctx, next_owner);
            next_owner = if next_owner == ctx.window {
                root
            } else {
                ctx.window
            };
        },
        |events, _| {
            set_owner(&ctx, root);
            assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), "changed");
        },
    );
}
