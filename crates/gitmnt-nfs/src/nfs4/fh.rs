//! Opaque NFSv4.1 filehandles.
//!
//! Encoding from `docs/architecture.md` §9: 16 bytes on the wire inside an
//! `nfs_fh4` length-prefixed field: `epoch: u32` (big endian), `NodeId: u64`
//! (big endian) and `reserved: u32 = 0` (big endian). `epoch` is chosen per
//! server instance so handles from a previous mount fail with `NFS4ERR_STALE`.

use gitmnt_core::NodeId;

/// Encoded filehandle length in bytes.
pub(crate) const FH_LEN: usize = 16;

/// Why a raw filehandle could not be decoded into a node of this server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FhError {
    /// Length is not 16 bytes or the reserved word is non-zero.
    BadHandle,
    /// Handle belongs to another server instance (`epoch` mismatch).
    Stale,
}

/// Encodes `(epoch, node)` as a 16-byte handle.
pub(crate) fn encode(epoch: u32, node: NodeId) -> [u8; FH_LEN] {
    let mut out = [0u8; FH_LEN];
    out[0..4].copy_from_slice(&epoch.to_be_bytes());
    out[4..12].copy_from_slice(&node.to_be_bytes());
    out
}

/// Decodes a 16-byte handle.
///
/// Length and reserved bytes are checked first (`BadHandle`), and only then
/// `epoch` (`Stale`), so a structurally malformed handle is always reported
/// as `NFS4ERR_BADHANDLE` even if its epoch also differs.
pub(crate) fn decode(raw: &[u8], expected_epoch: u32) -> Result<NodeId, FhError> {
    if raw.len() != FH_LEN {
        return Err(FhError::BadHandle);
    }
    if raw[12] != 0 || raw[13] != 0 || raw[14] != 0 || raw[15] != 0 {
        return Err(FhError::BadHandle);
    }
    let epoch = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if epoch != expected_epoch {
        return Err(FhError::Stale);
    }
    let node = u64::from_be_bytes([
        raw[4], raw[5], raw[6], raw[7], raw[8], raw[9], raw[10], raw[11],
    ]);
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_round_trips_and_checks_epoch_and_length() {
        let raw = encode(7, 0x0102_0304_0506_0708);
        assert_eq!(raw.len(), 16);
        assert_eq!(decode(&raw, 7), Ok(0x0102_0304_0506_0708));
        assert_eq!(decode(&raw, 8), Err(FhError::Stale));
        assert_eq!(decode(&raw[..15], 7), Err(FhError::BadHandle));
    }

    #[test]
    fn bad_reserved_beats_wrong_epoch() {
        let mut raw = encode(7, 5);
        raw[12] = 0xFF;
        assert_eq!(decode(&raw, 999), Err(FhError::BadHandle));
    }
}
