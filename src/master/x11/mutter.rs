use crate::ClipboardEmptyCheck;
use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};
use x11_clipboard::{error::Error, Context};
use x11rb::{
    connection::Connection,
    protocol::{
        res::{self, Client},
        xproto::{AtomEnum, ConnectionExt, Window},
        Event,
    },
    CURRENT_TIME, NONE,
};

pub(super) struct Bridge(Client);

impl Bridge {
    pub(super) fn detect(ctx: &Context) -> Option<Self> {
        std::env::var_os("WAYLAND_DISPLAY")?;
        let conn = &ctx.connection;
        let root = conn.setup().roots.get(ctx.screen)?.root;
        let wm_check = ctx.get_atom("_NET_SUPPORTING_WM_CHECK").ok()?;
        let wm = conn
            .get_property(false, root, wm_check, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()?;
        let name = ctx.get_atom("_NET_WM_NAME").ok()?;
        let name = conn
            .get_property(false, wm, name, AtomEnum::ANY, 0, 16)
            .ok()?
            .reply()
            .ok()?;
        if !matches!(name.value.as_slice(), b"GNOME Shell" | b"Mutter") {
            return None;
        }
        res::query_clients(conn)
            .ok()?
            .reply()
            .ok()?
            .clients
            .into_iter()
            .find(|client| wm & !client.resource_mask == client.resource_base)
            .map(Self)
    }

    pub(super) fn clear_check(&self, owner: Window) -> Option<ClipboardEmptyCheck> {
        if owner & !self.0.resource_mask != self.0.resource_base {
            return None;
        }
        let check = move || targets_refused(owner, true).map_err(io::Error::other);
        // A failed or inconclusive probe must still deliver the ordinary change.
        matches!(targets_refused(owner, false), Ok(true))
            .then(|| Arc::new(check) as ClipboardEmptyCheck)
    }
}

// Mutter can keep its X11 bridge window as owner after a native clear. It refuses
// TARGETS when there are no MIME types, and advertises even unsupported types otherwise.
fn targets_refused(owner: Window, recheck: bool) -> Result<bool, Error> {
    const REPLY_TIMEOUT: Duration = Duration::from_millis(250);
    const REPLY_INTERVAL: Duration = Duration::from_millis(2);
    // A private requestor keeps this conversion and its reply out of the listener's event queue.
    let ctx = Context::new(None)?;
    let conn = &ctx.connection;
    let selection = ctx.atoms.clipboard;
    let current_owner =
        || -> Result<Window, Error> { Ok(conn.get_selection_owner(selection)?.reply()?.owner) };
    let current = current_owner()?;
    if current != owner {
        // A queued ownerless notification reports its own clear. A delayed check sees it now.
        return Ok(recheck && current == NONE);
    }
    conn.convert_selection(
        ctx.window,
        selection,
        ctx.atoms.targets,
        ctx.atoms.property,
        CURRENT_TIME,
    )?
    .check()?;
    let deadline = Instant::now() + REPLY_TIMEOUT;
    let refused = loop {
        match conn.poll_for_event()? {
            Some(Event::SelectionNotify(event))
                if event.requestor == ctx.window
                    && event.selection == selection
                    && event.target == ctx.atoms.targets =>
            {
                break Ok(event.property == NONE);
            }
            _ if Instant::now() >= deadline => break Err(Error::Timeout),
            Some(_) => {}
            None => std::thread::sleep(REPLY_INTERVAL),
        }
    };
    let current = current_owner()?;
    if current == owner {
        refused
    } else {
        Ok(recheck && current == NONE)
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires an isolated X11 clipboard, run under xvfb-run"]
fn recheck_observes_an_owner_that_disappears() {
    const TIMEOUT: Duration = Duration::from_secs(2);
    let ctx = Context::new(None).unwrap();
    let set_owner = |owner| {
        ctx.connection
            .set_selection_owner(owner, ctx.atoms.clipboard, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
    };
    set_owner(NONE);
    assert!(!targets_refused(ctx.window, false).unwrap());
    assert!(targets_refused(ctx.window, true).unwrap());

    set_owner(ctx.window);
    std::thread::scope(|scope| {
        let recheck = scope.spawn(|| targets_refused(ctx.window, true));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(Event::SelectionRequest(_)) = ctx.connection.poll_for_event().unwrap() {
                set_owner(NONE);
                break;
            }
            assert!(Instant::now() < deadline, "missing TARGETS request");
            std::thread::yield_now();
        }
        assert!(recheck.join().unwrap().unwrap());
    });
}
