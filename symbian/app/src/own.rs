// SPDX-License-Identifier: GPL-3.0-only
//! D4: Files as the owner of its own data (protocol 1.20 owner work, docs neoui-shell/protocol.md "Owner work";
//! what counts and what goes: `files_ops::own`). Settings → Apps → Files measures it and clears the cache and the
//! recent/favourites/index records; documents and the Recycle bin are never touched. Nothing is deleted before the
//! claim answered; a report the shell didn't take is kept and sent again ([`Unsent`]), never made again.

use crate::State;
use alloc::string::String;
use e32::dprintln;
use files_ops::own;
use neoapp::App;
use neoui_proto::settings_app::owner::Unsent;
use neoui_proto::settings_app::wire::{
    self, DriveUsage, OwnerReport, capability, coverage, scope, state,
};

// the bits Files names are the wire's
const _: () = assert!(own::CACHE == scope::CACHE && own::FILES_INDEX == scope::FILES_INDEX);

/// Tell the shell Files measures and clears its data (after every connect).
pub(crate) fn register(app: &App) {
    if let Err(e) = app.register_owner(capability::MEASURE | capability::CLEAR) {
        dprintln!("files: not an owner ({})", e);
    }
}

/// `AppEvent::OwnerWork` / `AppEvent::ClearTicket`: take `ticket`, do it, report.
pub(crate) fn work(app: &App, st: &mut State, ticket: u32) {
    if st.unsent.as_ref().is_some_and(|u| u.ticket == ticket) {
        return resend(app, st);
    }
    resend(app, st); // an older one first
    if st.unsent.is_some() {
        // not claimed: nothing is done while a report waits
        dprintln!("files: work {} waits: a report is still unsent", ticket);
        return;
    }
    let w = match app.claim_owner_work(ticket) {
        Ok(w) => w,
        Err(e) => {
            dprintln!("files: work {} not claimed ({})", ticket, e);
            return;
        }
    };
    let report = if w.work == wire::WORK_CLEAR {
        let r = own::clear(&*st.fs, w.scope).map_err(|e| e.code());
        // what is in memory goes too (the index is the next walk's)
        crate::fa3::load(st);
        match r {
            Ok(()) => measured(st, w.scope),
            // stopped at the first error: some of it may be gone
            Err(e) => OwnerReport {
                state: state::PARTIAL,
                result: e,
                ..measured(st, 0)
            },
        }
    } else {
        measured(st, 0)
    };
    dprintln!(
        "files: work {} ({}) state {} result {}",
        ticket,
        w.work,
        report.state,
        report.result
    );
    st.unsent = Some(Unsent::new(ticket, report));
    resend(app, st);
}

/// Send the report the shell didn't take yet, exactly as made.
pub(crate) fn resend(app: &App, st: &mut State) {
    if let Some(u) = st.unsent.take() {
        let r = app.finish_owner_work(u.ticket, &u.report);
        if let Err(e) = r {
            dprintln!("files: report {} not taken ({})", u.ticket, e);
        }
        st.unsent = u.after(r);
    }
}

/// A committed report with what is there now (`committed` = the scope cleared, 0 for a measurement); a failed one
/// when it can't be counted.
fn measured(st: &State, committed: u32) -> OwnerReport {
    let at = e32::time::utc_now().0;
    match own::measure(&*st.fs) {
        Ok(u) => OwnerReport {
            state: state::COMMITTED,
            committed_scope: committed,
            result: 0,
            coverage: coverage::COMPLETE,
            measured_utc: at,
            version: String::from(concat!("files ", env!("CARGO_PKG_VERSION"))),
            drives: alloc::vec![DriveUsage {
                drive: 2, // C:
                installed: None,
                data: Some(u.data),
                cache: Some(u.cache),
                logs: Some(0),
            }],
        },
        Err(e) => OwnerReport {
            state: state::FAILED,
            result: e.code(),
            coverage: coverage::FAILED,
            measured_utc: at,
            ..OwnerReport::default()
        },
    }
}
