//! Hardware breakpoints and watchpoints, opi-hub refuses software

use opi_client::{Client, Session};
use opi_protocol::{BreakpointKind, WatchAccess};

use crate::commands::{Access, AddressArg, BpVerb, WpVerb};
use crate::lease;
use crate::output::{Failure, Rendered};
use crate::session::pick;

/// Run bp command
pub async fn breakpoint(client: &Client, verb: &BpVerb) -> Result<Rendered, Failure> {
    let (set, at) = match verb {
        BpVerb::Set { at } => (true, at),
        BpVerb::Clear { at } => (false, at),
    };
    let AddressArg { address, session } = at;
    let id = pick(client, session.session).await?;
    let leased = lease::with_control(client, id, async |session: &Session<'_>| {
        if set {
            session
                .set_breakpoint(*address, BreakpointKind::Hardware)
                .await
        } else {
            session.clear_breakpoint(*address).await
        }
    })
    .await?;
    let verb = if set { "set" } else { "clear" };
    lease::acked(&format!("bp {verb} {address:#x}"), &leased)
}

/// Run wp command
pub async fn watchpoint(client: &Client, verb: &WpVerb) -> Result<Rendered, Failure> {
    let (access, len, at) = match verb {
        WpVerb::Set { at, access, len } => (Some(*access), *len, at),
        WpVerb::Clear { at } => (None, None, at),
    };
    let AddressArg { address, session } = at;
    let id = pick(client, session.session).await?;
    let leased = lease::with_control(client, id, async |session: &Session<'_>| match access {
        Some(access) => {
            session
                .set_watchpoint_with_length(*address, len, wire(access))
                .await
        }
        None => session.clear_watchpoint(*address).await,
    })
    .await?;
    let what = match access {
        Some(access) => format!("wp set {address:#x} ({})", name(access)),
        None => format!("wp clear {address:#x}"),
    };
    lease::acked(&what, &leased)
}

fn wire(access: Access) -> WatchAccess {
    match access {
        Access::Read => WatchAccess::Read,
        Access::Write => WatchAccess::Write,
        Access::Access => WatchAccess::Access,
    }
}

fn name(access: Access) -> &'static str {
    match access {
        Access::Read => "read",
        Access::Write => "write",
        Access::Access => "access",
    }
}
