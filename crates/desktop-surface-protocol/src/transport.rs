//! Cross-platform nonce authentication helpers and local IPC transport exports.

use subtle::ConstantTimeEq;
use zeroize::Zeroize;

use crate::ProtocolError;

#[cfg(unix)]
pub use crate::transport_unix::{resolve_socket_endpoint, SurfaceIpcListener, SurfaceIpcStream};

#[cfg(windows)]
pub use crate::transport_win32::{resolve_socket_endpoint, SurfaceIpcListener, SurfaceIpcStream};

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Generates a 256-bit CSPRNG nonce encoded as 64 lowercase hexadecimal chars.
pub fn generate_nonce_hex() -> Result<String, ProtocolError> {
    let mut raw = [0_u8; 32];
    if let Err(err) = getrandom::getrandom(&mut raw) {
        raw.zeroize();
        return Err(ProtocolError::RandomFailed(err.to_string()));
    }

    let mut hex = String::with_capacity(64);
    for byte in raw {
        hex.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        hex.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    raw.zeroize();
    Ok(hex)
}

/// Compares two nonces in constant time using `subtle::ConstantTimeEq`.
///
/// Empty nonces are always rejected.
pub fn verify_nonce_constant_time(expected: &str, actual: &str) -> bool {
    if expected.is_empty() || actual.is_empty() {
        return false;
    }
    bool::from(expected.as_bytes().ct_eq(actual.as_bytes()))
}
