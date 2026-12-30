//! Object ids.

use std::fmt;
use std::str::FromStr;

use crate::error::Error;

/// Length in bytes of a SHA-1 object id.
pub(crate) const SHA1_BYTES: usize = 20;

/// Length in bytes of the widest object id this crate can represent.
///
/// The bound used by callers that store ids in fixed-size buffers.
pub const OID_MAX_BYTES: usize = SHA1_BYTES;

/// Length in characters of a SHA-256 object id, recognised only to reject it.
const SHA256_HEX_LEN: usize = 64;

/// An id of a git object, stored inline.
///
/// Only SHA-1 ids are supported: a repository that hashes with anything else is
/// rejected when it is opened, so an id here is always 20 bytes. The text form
/// is 40 lower-case hexadecimal digits; upper-case digits are rejected, so that
/// one object has exactly one textual spelling and one filesystem path.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId {
    bytes: [u8; SHA1_BYTES],
}

impl ObjectId {
    /// Builds an id from its big-endian bytes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidObjectId`] unless the slice is exactly 20 bytes
    /// long: the id of a SHA-256 object cannot be represented.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let bytes: [u8; SHA1_BYTES] = bytes.try_into().map_err(|_| Error::InvalidObjectId)?;
        Ok(Self { bytes })
    }

    /// Parses a full hexadecimal id: 40 lower-case hexadecimal digits.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedHash`] for a well-formed SHA-256 id (64
    /// lower-case hexadecimal digits), which cannot be represented here, and
    /// [`Error::InvalidObjectId`] for anything else.
    pub fn from_hex(hex: &str) -> Result<Self, Error> {
        let raw = hex.as_bytes();
        if raw.len() == SHA256_HEX_LEN && raw.iter().all(|byte| hex_digit(*byte).is_some()) {
            return Err(Error::UnsupportedHash);
        }
        if raw.len() != SHA1_BYTES * 2 {
            return Err(Error::InvalidObjectId);
        }
        let (pairs, rest) = raw.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(Error::InvalidObjectId);
        }
        let mut bytes = [0u8; SHA1_BYTES];
        for (slot, pair) in bytes.iter_mut().zip(pairs) {
            let high = hex_digit(pair[0]).ok_or(Error::InvalidObjectId)?;
            let low = hex_digit(pair[1]).ok_or(Error::InvalidObjectId)?;
            *slot = (high << 4) | low;
        }
        Ok(Self { bytes })
    }

    /// The bytes of the id.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The number of bytes in the id, always 20.
    #[must_use]
    pub fn len(&self) -> usize {
        SHA1_BYTES
    }

    /// Always `false`: a SHA-1 id is never empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        false
    }

    /// The id as 40 lower-case hexadecimal digits.
    #[must_use]
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(SHA1_BYTES * 2);
        for byte in self.bytes {
            out.push(HEX_CHARS[usize::from(byte >> 4)]);
            out.push(HEX_CHARS[usize::from(byte & 0x0f)]);
        }
        out
    }
}

const HEX_CHARS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", self.to_hex())
    }
}

impl FromStr for ObjectId {
    type Err = Error;

    fn from_str(hex: &str) -> Result<Self, Self::Err> {
        Self::from_hex(hex)
    }
}
