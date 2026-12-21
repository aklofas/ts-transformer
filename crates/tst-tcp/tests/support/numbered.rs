//! Numbered TS packets, shared by the tst-tcp test binaries that include
//! this file with `#[path]`. It is not a test target of its own (Cargo
//! discovers only `tests/*.rs` and `tests/*/main.rs`).

/// `len` bytes of numbered TS packets: packet `k` is `0x47`, the null PID,
/// then `k` big-endian, so a duplicated or lost stretch shows at its place.
pub fn numbered(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 188);
    let mut k = 0u32;
    while out.len() < len {
        let mut p = [0xA5u8; 188];
        p[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        p[4..8].copy_from_slice(&k.to_be_bytes());
        out.extend_from_slice(&p);
        k += 1;
    }
    out.truncate(len);
    out
}
