//! URL openers for the language bindings' shells: parse the URL, open the
//! transport the way the URL says, and return it type-erased with its
//! cancel handle and error domain (`tst_pipeline::binding::Opened`). The
//! binding wraps it in `MuxSender` / `Sender` / `DemuxReceiver` /
//! `Receiver`; the same URL keys as every other entry point apply.
//!
//! **Stability: Provisional** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).

use std::sync::Arc;

use tst_core::cancel::CancelSlot;
use tst_core::transport::{RecvTransport, Transport, TransportError};
use tst_pipeline::binding::opened::{cancel_of, recv_cancel_of};
use tst_pipeline::binding::{BindingError, BindingErrorKind, Domain, Opened};

use crate::error::SrtError;
use crate::url::{Mode, SrtUrl};

/// Open an `srt://` sender: `?mode=caller` (the default) connects.
///
/// Dials through [`SrtUrl::connect_recv`]: the URL's keys only, no sender preset,
/// the way the bindings' plain senders always have.
///
/// # Errors
/// `ConfigInvalid` for another mode; the URL and connect errors' kinds otherwise.
pub fn open_sender(url: &str) -> Result<Opened<Box<dyn Transport>>, BindingError> {
    open_sender_with_cancel(url, &Arc::new(CancelSlot::new()))
}

/// [`open_sender`] whose dial a cancel of `dial` ends. A slot cancelled
/// before the call refuses the open with the `Closed` kind after the URL
/// and its keys are checked (a bad URL or another mode is reported first)
/// and before its host is resolved; a cancel during the dial ends
/// it once its address is resolved, with the same kind. A dial that had
/// connected when the cancel came is returned (a success wins).
///
/// # Errors
/// `ConfigInvalid` for another mode; `Closed` for a cancel before or during
/// the dial; the URL and connect errors' kinds otherwise.
pub fn open_sender_with_cancel(
    url: &str,
    dial: &Arc<CancelSlot>,
) -> Result<Opened<Box<dyn Transport>>, BindingError> {
    let parsed = SrtUrl::parse(url)?;
    if parsed.mode != Mode::Caller {
        return Err(BindingError::new(
            BindingErrorKind::ConfigInvalid,
            format!(
                "an srt:// sender requires ?mode=caller (default); got mode={:?}",
                parsed.mode
            ),
        ));
    }
    if dial.is_cancelled() {
        return Err(SrtError::Transport(TransportError::ExplicitClose).into());
    }
    let t = crate::shells::failure_under_cancel(parsed.connect_recv_with_slot(dial), dial)?;
    let cancel = cancel_of(&t);
    Ok(Opened::new(Box::new(t), cancel, Domain::Srt))
}

/// Open an `srt://` receiver: `?mode=listener` binds and accepts one caller.
/// `accept` lets the caller (and a host's interpreter-exit hook) cancel the
/// accept before the shell exists.
///
/// `Opened::local_addr` is the accepted connection's local address, the
/// listener's port. It is known only once a caller has connected, so a
/// port-0 URL cannot be used to learn the port a caller should dial.
///
/// # Errors
/// `ConfigInvalid` for another mode; the URL, bind and accept errors' kinds otherwise.
pub fn open_recv(
    url: &str,
    accept: &Arc<CancelSlot>,
) -> Result<Opened<Box<dyn RecvTransport>>, BindingError> {
    let parsed = SrtUrl::parse(url)?;
    if parsed.mode != Mode::Listener {
        return Err(BindingError::new(
            BindingErrorKind::ConfigInvalid,
            format!(
                "an srt:// receiver requires ?mode=listener; got mode={:?}",
                parsed.mode
            ),
        ));
    }
    let t = parsed.accept_one(accept)?;
    let cancel = recv_cancel_of(&t);
    let local_addr = t.local_addr();
    let mut opened = Opened::new(Box::new(t) as Box<dyn RecvTransport>, cancel, Domain::Srt);
    if let Some(addr) = local_addr {
        opened = opened.with_local_addr(addr);
    }
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::dial_hooks;
    use std::cell::Cell;

    thread_local! {
        static LOOKED_UP: Cell<bool> = const { Cell::new(false) };
    }

    fn note_the_lookup(_: srt_sys::SRTSOCKET) {
        LOOKED_UP.with(|l| l.set(true));
    }

    /// A slot cancelled before the open refuses it with the `Closed` kind
    /// before the host is looked up (a host under `.invalid` never
    /// resolves, RFC 6761).
    #[test]
    fn a_cancelled_slot_refuses_the_sender_before_its_host_is_looked_up() {
        let slot = Arc::new(CancelSlot::new());
        slot.cancel();
        LOOKED_UP.with(|l| l.set(false));
        dial_hooks::arm(&dial_hooks::BEFORE_RESOLVE, note_the_lookup);
        let r = open_sender_with_cancel("srt://no-such-host.invalid:9000", &slot);
        dial_hooks::BEFORE_RESOLVE.with(Cell::take);
        let err = r.err().expect("a cancelled open is refused");
        assert_eq!(err.kind, BindingErrorKind::Closed, "{err:?}");
        assert!(!LOOKED_UP.with(Cell::get), "the host was looked up");
    }
}
