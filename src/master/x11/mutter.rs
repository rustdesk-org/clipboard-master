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
        let check = move || targets_refused(owner).map_err(io::Error::other);
        // A failed or inconclusive probe must still deliver the ordinary change.
        matches!(check(), Ok(true)).then(|| Arc::new(check) as ClipboardEmptyCheck)
    }
}

// Mutter can keep its X11 bridge window as owner after a native clear. It refuses
// TARGETS when there are no MIME types, and advertises even unsupported types otherwise.
fn targets_refused(owner: Window) -> Result<bool, Error> {
    const REPLY_TIMEOUT: Duration = Duration::from_millis(250);
    const REPLY_INTERVAL: Duration = Duration::from_millis(2);
    // A private requestor keeps this conversion and its reply out of the listener's event queue.
    let ctx = Context::new(None)?;
    let conn = &ctx.connection;
    let selection = ctx.atoms.clipboard;
    let current_owner =
        || -> Result<Window, Error> { Ok(conn.get_selection_owner(selection)?.reply()?.owner) };
    if current_owner()? != owner {
        return Ok(false);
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
    while Instant::now() < deadline {
        match conn.poll_for_event()? {
            Some(Event::SelectionNotify(event))
                if event.requestor == ctx.window
                    && event.selection == selection
                    && event.target == ctx.atoms.targets =>
            {
                return Ok(event.property == NONE && current_owner()? == owner);
            }
            Some(_) => {}
            None => std::thread::sleep(REPLY_INTERVAL),
        }
    }
    Err(Error::Timeout)
}
