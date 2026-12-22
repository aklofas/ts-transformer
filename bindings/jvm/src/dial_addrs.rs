//! The addresses of a `connectTo` setting, packed by
//! `org.tstrans.internal.DialAddrs`: for each address its length in one byte
//! (4 or 16) and its bytes.

use std::net::IpAddr;

use jni::objects::{JByteArray, JObject, JValue};
use jni::strings::JNIString;
use jni::{Env, jni_sig, jni_str};
use tst_core::net::dial::checked_dial_addrs;

use crate::jutil::{FindClass, read_bytes};

/// The address of `InetAddress.getAddress()`'s 4 or 16 bytes; `None` for any
/// other length.
pub(crate) fn address_from_bytes(bytes: &[u8]) -> Option<IpAddr> {
    match <[u8; 4]>::try_from(bytes) {
        Ok(v4) => Some(IpAddr::from(v4)),
        Err(_) => <[u8; 16]>::try_from(bytes).ok().map(IpAddr::from),
    }
}

/// The packed addresses, or `None` for bytes in another layout.
fn unpack(mut packed: &[u8]) -> Option<Vec<IpAddr>> {
    let mut ips = Vec::new();
    while let Some((&len, rest)) = packed.split_first() {
        let (ip, rest) = rest.split_at_checked(len.into())?;
        ips.push(address_from_bytes(ip)?);
        packed = rest;
    }
    Some(ips)
}

/// Read packed addresses. `None` with `IllegalArgumentException` pending for
/// an empty list or an address that names no single host.
pub(crate) fn read_packed(env: &mut Env, packed: &JByteArray) -> Option<Vec<IpAddr>> {
    let bytes = read_bytes(env, packed)?;
    // The port is the URL's; only the list is checked here.
    let checked = unpack(&bytes)
        .ok_or_else(|| "malformed address bytes".to_owned())
        .and_then(|ips| checked_dial_addrs(&ips, 0).map(|_| ips));
    match checked {
        Ok(ips) => Some(ips),
        Err(text) => {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/IllegalArgumentException")),
                JNIString::from(format!("connectTo: {text}")),
            );
            None
        }
    }
}

/// Read a Java `List<InetAddress>`; `DialAddrs.encode` packs it. `None` with
/// its `NullPointerException` or `IllegalArgumentException`, or
/// [`read_packed`]'s, pending.
pub(crate) fn read_list(env: &mut Env, addrs: &JObject) -> Option<Vec<IpAddr>> {
    let packed = env
        .call_static_method(
            FindClass(jni_str!("org/tstrans/internal/DialAddrs")),
            jni_str!("encode"),
            jni_sig!("(Ljava/util/List;)[B"),
            &[JValue::Object(addrs)],
        )
        .and_then(|v| v.l())
        .and_then(|o| env.cast_local::<JByteArray>(o))
        .ok()?;
    read_packed(env, &packed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_addresses_are_read_back_in_order() {
        let mut packed = vec![4, 10, 0, 0, 5, 16];
        packed.extend([0; 15]);
        packed.push(1);
        let ips = unpack(&packed).unwrap();
        assert_eq!(
            ips,
            ["10.0.0.5", "::1"].map(|t| t.parse::<IpAddr>().unwrap())
        );
        assert_eq!(unpack(&[]), Some(Vec::new()));
    }

    #[test]
    fn a_cut_or_mislabelled_address_is_refused() {
        for packed in [&[4, 10, 0, 0][..], &[5, 10, 0, 0, 5, 1], &[0]] {
            assert_eq!(unpack(packed), None, "{packed:?}");
        }
    }
}
