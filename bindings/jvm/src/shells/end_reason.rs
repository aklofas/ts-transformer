//! `tst_core::transport::EndReason` → the wire values
//! `org.tstrans.shells.EndReason.fromWireValue` switches on.
//!
//! The values are cross-surface pinned (the C `TstStreamEndReason`
//! discriminants and Python's `EndReason` `IntEnum`): CLEAN_TEARDOWN=1,
//! SESSION_EXPIRED=2, KEEPALIVE_FAILED=3, TRANSPORT_FAILED=4,
//! PROTOCOL_ERROR=5, CANCELLED=6, END_OF_STREAM=7, RECONNECT_EXHAUSTED=8,
//! REDIRECTED=9.
//! `-1` is "has not ended, or ended through a path this type does not
//! instrument", which Java maps to an empty `Optional`.
//!
//! A recorded end reason is data, not a failure: the free-text detail is read
//! off the `msg` the `KeepaliveFailed` / `TransportFailed` / `ProtocolError`
//! variants carry, or a redirect's location, never through an exception.
//!
//! # Why `nClose` returns the reason
//!
//! A JVM handle is zeroed before `nClose` runs and the registry key is gone
//! once it returns, so there is nothing left to pass to a later
//! `nEndReason`. `nClose` therefore reads the reason itself, after the shell's
//! teardown recorded `Cancelled`, and returns it as an
//! `org.tstrans.internal.EndReasonSnapshot` the Java class caches.

use crate::jutil::FindClass;
use jni::Env;
use jni::jni_sig;
use jni::jni_str;
use jni::objects::{JObject, JValue};
use jni::sys::jint;
use tst_core::transport::EndReason;

/// The wire value for `r`; `-1` for `None` and for a future `#[non_exhaustive]`
/// variant this binding does not map yet.
pub(crate) fn wire_value(r: Option<&EndReason>) -> jint {
    match r {
        Some(EndReason::CleanTeardown) => 1,
        Some(EndReason::SessionExpired) => 2,
        Some(EndReason::KeepaliveFailed { .. }) => 3,
        Some(EndReason::TransportFailed { .. }) => 4,
        Some(EndReason::ProtocolError { .. }) => 5,
        Some(EndReason::Cancelled) => 6,
        Some(EndReason::EndOfStream) => 7,
        Some(EndReason::ReconnectExhausted) => 8,
        Some(EndReason::Redirected { .. }) => 9,
        Some(_) | None => -1,
    }
}

/// The free-text `msg` of the three variants that carry one, and a
/// redirect's location with the secrets a URL can carry redacted.
pub(crate) fn detail(r: &EndReason) -> Option<String> {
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

/// Build the `org.tstrans.internal.EndReasonSnapshot` `nClose` returns.
pub(crate) fn build_close_snapshot<'local>(
    env: &mut Env<'local>,
    reason: Option<EndReason>,
) -> jni::errors::Result<JObject<'local>> {
    let wire = wire_value(reason.as_ref());
    let detail_obj: JObject = match reason.as_ref().and_then(detail) {
        Some(d) => env.new_string(d)?.into(),
        None => JObject::null(),
    };
    env.new_object(
        FindClass(jni_str!("org/tstrans/internal/EndReasonSnapshot")),
        jni_sig!("(ILjava/lang/String;)V"),
        &[JValue::Int(wire), JValue::Object(&detail_obj)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the numbers `EndReason.fromWireValue` switches on; reordering
    /// either side alone silently re-maps a variant.
    #[test]
    fn wire_values_match_the_cross_surface_numbering() {
        assert_eq!(wire_value(Some(&EndReason::CleanTeardown)), 1);
        assert_eq!(wire_value(Some(&EndReason::SessionExpired)), 2);
        assert_eq!(
            wire_value(Some(&EndReason::KeepaliveFailed { msg: String::new() })),
            3
        );
        assert_eq!(
            wire_value(Some(&EndReason::TransportFailed { msg: String::new() })),
            4
        );
        assert_eq!(
            wire_value(Some(&EndReason::ProtocolError { msg: String::new() })),
            5
        );
        assert_eq!(wire_value(Some(&EndReason::Cancelled)), 6);
        assert_eq!(wire_value(Some(&EndReason::EndOfStream)), 7);
        assert_eq!(wire_value(Some(&EndReason::ReconnectExhausted)), 8);
        assert_eq!(
            wire_value(Some(&EndReason::Redirected { location: None })),
            9
        );
        assert_eq!(wire_value(None), -1);
    }

    #[test]
    fn only_three_variants_carry_a_detail() {
        assert_eq!(
            detail(&EndReason::TransportFailed { msg: "x".into() }).as_deref(),
            Some("x")
        );
        assert_eq!(detail(&EndReason::Cancelled), None);
    }

    /// A redirect's detail is its location without a user name or password
    /// and with no value of its query.
    #[test]
    fn a_redirect_carries_its_location_as_the_detail() {
        let r = EndReason::Redirected {
            location: Some("rtsp://u5er:pa55@other.example/live?channel=s3cret".into()),
        };
        assert_eq!(
            detail(&r).as_deref(),
            Some("rtsp://other.example/live?channel=<redacted>")
        );
        assert_eq!(detail(&EndReason::Redirected { location: None }), None);
    }
}
