//! `tst_core::transport::EndReason` → `tstrans.shells.EndReason`.
//!
//! The member class is pure Python (`shells.py`), not a `#[pyclass]`: the
//! type only ever flows Rust → Python as a return value, so an `IntEnum`
//! behaves the same whether a caller names a member or receives one from
//! here. A recorded end reason is data, not a failure, so nothing here
//! raises through `tstrans.exceptions`.

use pyo3::intern;
use pyo3::prelude::*;

use tst_core::transport::EndReason;

/// Convert a recorded [`EndReason`] to the matching `EndReason` member.
///
/// `EndReason` is `#[non_exhaustive]`; a future variant this binding does
/// not know yet returns `Ok(None)` rather than erroring, the "ended through
/// a path this type does not instrument" contract of `EndReasonHandle::get`.
pub(crate) fn end_reason_to_py(py: Python<'_>, r: &EndReason) -> PyResult<Option<Py<PyAny>>> {
    let Some(name) = member_name(r) else {
        return Ok(None);
    };
    let shells = py.import(intern!(py, "tstrans.shells"))?;
    let enum_cls = shells.getattr(intern!(py, "EndReason"))?;
    Ok(Some(enum_cls.getattr(name)?.unbind()))
}

/// The `EndReason` member `r` maps to; `None` for a variant not mapped yet.
fn member_name(r: &EndReason) -> Option<&'static str> {
    Some(match r {
        EndReason::CleanTeardown => "CLEAN_TEARDOWN",
        EndReason::SessionExpired => "SESSION_EXPIRED",
        EndReason::KeepaliveFailed { .. } => "KEEPALIVE_FAILED",
        EndReason::TransportFailed { .. } => "TRANSPORT_FAILED",
        EndReason::ProtocolError { .. } => "PROTOCOL_ERROR",
        EndReason::Cancelled => "CANCELLED",
        EndReason::EndOfStream => "END_OF_STREAM",
        EndReason::ReconnectExhausted => "RECONNECT_EXHAUSTED",
        EndReason::Redirected { .. } => "REDIRECTED",
        _ => return None,
    })
}

/// The free-text `msg` carried by `KeepaliveFailed` / `TransportFailed` /
/// `ProtocolError`, and a redirect's location without a user name or
/// password and with the names of its query's keys only; `None` for every
/// other variant.
pub(crate) fn end_detail(r: &EndReason) -> Option<String> {
    match r {
        EndReason::KeepaliveFailed { msg }
        | EndReason::TransportFailed { msg }
        | EndReason::ProtocolError { msg } => Some(msg.clone()),
        EndReason::Redirected { location } => {
            location.as_deref().map(tst_core::url::redact_foreign_url)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A redirect is its own member, and its detail is the location
    /// without a user name or password and with no value of its query.
    #[test]
    fn a_redirect_maps_to_its_member_with_its_location_as_the_detail() {
        let r = EndReason::Redirected {
            location: Some("rtsp://u5er:pa55@other.example/live?channel=s3cret".into()),
        };
        assert_eq!(member_name(&r), Some("REDIRECTED"));
        assert_eq!(
            end_detail(&r).as_deref(),
            Some("rtsp://other.example/live?channel=<redacted>")
        );
        assert_eq!(end_detail(&EndReason::Redirected { location: None }), None);
    }
}
