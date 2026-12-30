//! XDR codec (RFC 4506).
//!
//! Covers the subset ONC-RPC and NFSv4 use: 32- and 64-bit signed and unsigned
//! integers, booleans, and fixed- and variable-length opaque data with the
//! four-byte padding the encoding requires.
//!
//! Decoding borrows from the input: a length prefix is checked against the
//! bytes actually present, so a hostile length can neither allocate nor copy.
//!
//! # Padding
//!
//! The encoder always writes zero padding. The decoder accepts any padding
//! byte: RFC 4506 requires a sender to zero the padding and says nothing about
//! a receiver rejecting it, so rejecting would only break interoperability.
//!
//! # Alignment
//!
//! Everything XDR encodes is a whole number of four-byte words, so a finished
//! message always has a length divisible by four. Every typed write method
//! upholds that invariant; [`Encoder::raw`] is the one that can break it and
//! says so.
//!
//! # Arrays and unions
//!
//! XDR has no self-describing containers, so the codec offers no `array` or
//! `union` methods. The patterns are:
//!
//! * a variable-length array is a length word written with
//!   [`Encoder::array_len`] (or read with [`Decoder::array_len`]) followed by
//!   one loop iteration per element, encoding each element with the typed
//!   methods;
//! * a fixed-length array is the same loop with a count both sides already
//!   know, written with no length word at all;
//! * a discriminated union is its discriminant written with [`Encoder::u32`]
//!   followed by the fields of the selected variant.

use std::fmt;

/// An XDR decoding failure.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The input ended before the value was complete.
    Truncated,
    /// A length prefix or element count exceeded the caller's limit.
    TooLong,
    /// A boolean was neither `0` nor `1`.
    InvalidBool,
    /// A string was not valid UTF-8.
    InvalidUtf8,
    /// Bytes were left over after the value was decoded.
    Trailing,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Truncated => "truncated input",
            Self::TooLong => "length exceeds the limit",
            Self::InvalidBool => "invalid boolean",
            Self::InvalidUtf8 => "invalid UTF-8 string",
            Self::Trailing => "trailing bytes",
        };
        f.write_str(text)
    }
}

impl std::error::Error for Error {}

/// Number of bytes a value of `len` bytes occupies once padded to a four-byte
/// boundary.
///
/// Returns `None` when `len` is so large that the padded length would not fit
/// in a `usize`.
#[must_use]
pub const fn padded_len(len: usize) -> Option<usize> {
    match len.checked_add(3) {
        Some(value) => Some(value & !3),
        None => None,
    }
}

/// Number of padding bytes XDR appends after `len` bytes of data.
#[must_use]
pub const fn padding(len: usize) -> usize {
    (4 - len % 4) % 4
}

/// Builder for an XDR-encoded message.
#[derive(Debug, Default)]
pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    /// Creates an empty encoder.
    #[must_use]
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Writes a 32-bit unsigned integer, big endian.
    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a 32-bit signed integer, big endian.
    pub fn i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a 64-bit unsigned integer, big endian.
    pub fn u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a 64-bit signed integer, big endian.
    pub fn i64(&mut self, value: i64) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Writes a boolean as `0` or `1`.
    pub fn bool(&mut self, value: bool) {
        self.u32(u32::from(value));
    }

    /// Writes the element count of a variable-length array.
    ///
    /// The elements follow, one encoding call each; a fixed-length array has
    /// no count word at all.
    ///
    /// # Panics
    ///
    /// Panics when `len` is larger than [`u32::MAX`], a count XDR cannot
    /// express.
    pub fn array_len(&mut self, len: usize) {
        let count = u32::try_from(len).expect("an XDR array count must fit in 32 bits");
        self.u32(count);
    }

    /// Writes variable-length opaque data: a 32-bit length, the bytes, and the
    /// padding to a four-byte boundary.
    ///
    /// # Panics
    ///
    /// Panics when `raw` is longer than [`u32::MAX`] bytes, a length XDR cannot
    /// express.
    pub fn bytes(&mut self, raw: &[u8]) {
        let len = u32::try_from(raw.len()).expect("an XDR opaque length must fit in 32 bits");
        self.u32(len);
        self.fixed(raw);
    }

    /// Writes a string: its bytes as variable-length opaque data.
    ///
    /// # Panics
    ///
    /// Panics when `value` is longer than [`u32::MAX`] bytes.
    pub fn string(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }

    /// Writes fixed-length opaque data: the bytes and the padding to a
    /// four-byte boundary, with no length prefix.
    ///
    /// Both sides know the length in advance, so there is nothing to check
    /// against [`u32::MAX`] here.
    pub fn fixed(&mut self, raw: &[u8]) {
        self.buf.extend_from_slice(raw);
        self.buf.resize(self.buf.len() + padding(raw.len()), 0);
    }

    /// Appends an already encoded message verbatim.
    ///
    /// The argument must be a whole XDR message — a length divisible by four —
    /// otherwise the alignment invariant of the encoder no longer holds and
    /// every subsequent word would be written at an unaligned offset.
    ///
    /// # Panics
    ///
    /// Panics if `encoded.len()` is not a multiple of four. This is a caller
    /// bug, not an input error, so it is checked in release builds as well.
    pub fn raw(&mut self, encoded: &[u8]) {
        assert_eq!(encoded.len() % 4, 0, "raw XDR must be word-aligned");
        assert_eq!(self.buf.len() % 4, 0, "encoder must be word-aligned");
        self.buf.extend_from_slice(encoded);
    }

    /// Number of bytes written so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether nothing has been written yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The encoded bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the encoder and returns the encoded bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

/// Cursor over an XDR-encoded message.
///
/// Cloning is cheap and the clone starts at the same position, which lets a
/// caller read a discriminant, try one variant, and back out to the clone if
/// the variant does not fit.
///
/// A read that fails leaves the position where it was, so a caller may try one
/// variant and continue with the next without the help of a clone.
#[derive(Clone, Debug)]
pub struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    /// Creates a decoder positioned at the start of `input`.
    ///
    /// `input` must begin at the start of an XDR message: the four-byte
    /// alignment of everything encoded is relative to that first byte.
    #[must_use]
    pub fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    /// Number of bytes consumed so far.
    #[must_use]
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// Bytes not yet consumed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.input.len() - self.pos
    }

    /// Whether every byte has been consumed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Reads a 32-bit unsigned integer.
    pub fn u32(&mut self) -> Result<u32, Error> {
        let raw = self.take(4)?;
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(raw);
        Ok(u32::from_be_bytes(bytes))
    }

    /// Reads a 32-bit signed integer.
    pub fn i32(&mut self) -> Result<i32, Error> {
        let raw = self.take(4)?;
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(raw);
        Ok(i32::from_be_bytes(bytes))
    }

    /// Reads a 64-bit unsigned integer.
    pub fn u64(&mut self) -> Result<u64, Error> {
        let raw = self.take(8)?;
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(raw);
        Ok(u64::from_be_bytes(bytes))
    }

    /// Reads a 64-bit signed integer.
    pub fn i64(&mut self) -> Result<i64, Error> {
        let raw = self.take(8)?;
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(raw);
        Ok(i64::from_be_bytes(bytes))
    }

    /// Reads a boolean; anything but `0` or `1` is [`Error::InvalidBool`].
    pub fn bool(&mut self) -> Result<bool, Error> {
        let start = self.pos;
        match self.u32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => {
                self.pos = start;
                Err(Error::InvalidBool)
            }
        }
    }

    /// Reads the element count of a variable-length array.
    ///
    /// `max` is the largest count the caller is willing to see; a larger one
    /// fails with [`Error::TooLong`] before anything is allocated or read. The
    /// elements follow, read one call each; a fixed-length array has no count
    /// word at all.
    pub fn array_len(&mut self, max: usize) -> Result<usize, Error> {
        let start = self.pos;
        let count = self.length()?;
        if count > max {
            self.pos = start;
            return Err(Error::TooLong);
        }
        Ok(count)
    }

    /// Reads variable-length opaque data: a 32-bit length, the bytes and the
    /// padding. The result borrows from the input.
    pub fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let start = self.pos;
        let len = self.length()?;
        match self.fixed(len) {
            Ok(data) => Ok(data),
            Err(error) => {
                self.pos = start;
                Err(error)
            }
        }
    }

    /// Reads variable-length opaque data and fails with [`Error::TooLong`]
    /// when it is longer than `max` bytes.
    ///
    /// The check happens before any byte is handed out, so a caller that knows
    /// the expected maximum never sees a slice it has to reject afterwards.
    pub fn bytes_max(&mut self, max: usize) -> Result<&'a [u8], Error> {
        let start = self.pos;
        let len = self.length()?;
        if len > max {
            self.pos = start;
            return Err(Error::TooLong);
        }
        match self.fixed(len) {
            Ok(data) => Ok(data),
            Err(error) => {
                self.pos = start;
                Err(error)
            }
        }
    }

    /// Reads a string: variable-length opaque data that must be valid UTF-8.
    pub fn string(&mut self) -> Result<&'a str, Error> {
        let start = self.pos;
        let raw = self.bytes()?;
        std::str::from_utf8(raw).map_err(|_| {
            self.pos = start;
            Error::InvalidUtf8
        })
    }

    /// Reads a string and fails with [`Error::TooLong`] when it is longer than
    /// `max` bytes.
    pub fn string_max(&mut self, max: usize) -> Result<&'a str, Error> {
        let start = self.pos;
        let raw = self.bytes_max(max)?;
        std::str::from_utf8(raw).map_err(|_| {
            self.pos = start;
            Error::InvalidUtf8
        })
    }

    /// Reads `len` bytes of fixed-length opaque data together with the padding
    /// that follows it. The result borrows from the input.
    pub fn fixed(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let start = self.pos;
        let data = self.take(len)?;
        if let Err(error) = self.take(padding(len)) {
            self.pos = start;
            return Err(error);
        }
        Ok(data)
    }

    /// Fails with [`Error::Trailing`] unless every byte has been consumed.
    pub fn finish(self) -> Result<(), Error> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(Error::Trailing)
        }
    }

    /// Reads one length word without consuming the data it describes.
    fn length(&mut self) -> Result<usize, Error> {
        let start = self.pos;
        let len = self.u32()?;
        match usize::try_from(len) {
            Ok(len) => Ok(len),
            Err(_) => {
                self.pos = start;
                Err(Error::TooLong)
            }
        }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(len).ok_or(Error::Truncated)?;
        let chunk = self.input.get(self.pos..end).ok_or(Error::Truncated)?;
        self.pos = end;
        Ok(chunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_follows_the_length_modulo_four() {
        assert_eq!(padding(0), 0);
        assert_eq!(padding(1), 3);
        assert_eq!(padding(2), 2);
        assert_eq!(padding(3), 1);
        assert_eq!(padding(4), 0);
        assert_eq!(padding(5), 3);
    }

    #[test]
    fn padded_len_rounds_up_to_a_four_byte_boundary() {
        assert_eq!(padded_len(0), Some(0));
        assert_eq!(padded_len(1), Some(4));
        assert_eq!(padded_len(4), Some(4));
        assert_eq!(padded_len(5), Some(8));
        assert_eq!(padded_len(usize::MAX - 3), Some((usize::MAX - 3 + 3) & !3));
    }

    #[test]
    fn padded_len_agrees_with_padding() {
        for len in [0usize, 1, 2, 3, 4, 5, 7, 8, 1001] {
            assert_eq!(padded_len(len), Some(len + padding(len)));
        }
    }

    #[test]
    fn padded_len_reports_overflow() {
        assert_eq!(padded_len(usize::MAX), None);
        assert_eq!(padded_len(usize::MAX - 2), None);
    }

    #[test]
    fn a_fresh_encoder_is_empty() {
        let encoder = Encoder::new();
        assert!(encoder.is_empty());
        assert_eq!(encoder.len(), 0);
        assert!(encoder.as_bytes().is_empty());
    }

    #[test]
    fn every_typed_write_leaves_the_encoder_word_aligned() {
        let mut encoder = Encoder::new();
        encoder.u32(1);
        assert_eq!(encoder.len() % 4, 0);
        encoder.i32(-1);
        assert_eq!(encoder.len() % 4, 0);
        encoder.u64(1);
        assert_eq!(encoder.len() % 4, 0);
        encoder.i64(-1);
        assert_eq!(encoder.len() % 4, 0);
        encoder.bool(true);
        assert_eq!(encoder.len() % 4, 0);
        encoder.array_len(7);
        assert_eq!(encoder.len() % 4, 0);
        encoder.bytes(&[1, 2, 3]);
        assert_eq!(encoder.len() % 4, 0);
        encoder.string("abcde");
        assert_eq!(encoder.len() % 4, 0);
        encoder.fixed(&[1, 2, 3, 4, 5]);
        assert_eq!(encoder.len() % 4, 0);
        encoder.raw(&[0, 0, 0, 0]);
        assert_eq!(encoder.len() % 4, 0);
    }

    #[test]
    fn integers_round_trip() {
        let mut encoder = Encoder::new();
        encoder.u32(0x0102_0304);
        encoder.i32(-1);
        encoder.u64(0x0102_0304_0506_0708);
        encoder.i64(i64::MIN);
        encoder.u32(u32::MAX);
        let bytes = encoder.into_bytes();

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.u32(), Ok(0x0102_0304));
        assert_eq!(decoder.i32(), Ok(-1));
        assert_eq!(decoder.u64(), Ok(0x0102_0304_0506_0708));
        assert_eq!(decoder.i64(), Ok(i64::MIN));
        assert_eq!(decoder.u32(), Ok(u32::MAX));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn booleans_round_trip() {
        let mut encoder = Encoder::new();
        encoder.bool(true);
        encoder.bool(false);
        let bytes = encoder.into_bytes();

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.bool(), Ok(true));
        assert_eq!(decoder.bool(), Ok(false));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn a_boolean_other_than_zero_or_one_is_rejected() {
        let bytes = [0, 0, 0, 2];
        assert_eq!(Decoder::new(&bytes).bool(), Err(Error::InvalidBool));
    }

    #[test]
    fn bytes_round_trip_for_every_padding_case() {
        for len in 0..=8usize {
            let raw: Vec<u8> = (0..len).map(|byte| byte as u8 + 1).collect();
            let mut encoder = Encoder::new();
            encoder.bytes(&raw);
            let bytes = encoder.into_bytes();
            assert_eq!(bytes.len(), 4 + padded_len(len).unwrap());

            let mut decoder = Decoder::new(&bytes);
            assert_eq!(decoder.bytes(), Ok(raw.as_slice()));
            assert_eq!(decoder.finish(), Ok(()));
        }
    }

    #[test]
    fn strings_round_trip() {
        let mut encoder = Encoder::new();
        encoder.string("привет/мир");
        encoder.string("");
        let bytes = encoder.into_bytes();

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.string(), Ok("привет/мир"));
        assert_eq!(decoder.string(), Ok(""));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn fixed_opaque_data_round_trips_without_a_length_prefix() {
        let mut encoder = Encoder::new();
        encoder.fixed(&[1, 2, 3, 4, 5]);
        encoder.fixed(&[7, 8, 9, 10]);
        let bytes = encoder.into_bytes();
        assert_eq!(bytes, [1, 2, 3, 4, 5, 0, 0, 0, 7, 8, 9, 10]);

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.fixed(5), Ok(&[1, 2, 3, 4, 5][..]));
        assert_eq!(decoder.fixed(4), Ok(&[7, 8, 9, 10][..]));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn array_counts_round_trip_and_respect_the_limit() {
        let mut encoder = Encoder::new();
        encoder.array_len(3);
        encoder.array_len(0);
        let bytes = encoder.into_bytes();

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.array_len(3), Ok(3));
        assert_eq!(decoder.array_len(0), Ok(0));
        assert_eq!(decoder.finish(), Ok(()));

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.array_len(2), Err(Error::TooLong));
    }

    #[test]
    fn a_length_over_the_maximum_is_too_long() {
        let mut encoder = Encoder::new();
        encoder.string("abcd");
        encoder.string("ab");
        let bytes = encoder.into_bytes();

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.string_max(3), Err(Error::TooLong));
        assert_eq!(decoder.bytes_max(3), Err(Error::TooLong));
        assert_eq!(decoder.string_max(4), Ok("abcd"));
        assert_eq!(decoder.string_max(2), Ok("ab"));

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.bytes_max(2), Err(Error::TooLong));
    }

    #[test]
    fn a_failed_read_leaves_the_position_unchanged() {
        let mut encoder = Encoder::new();
        encoder.string("abc");
        encoder.u32(2);
        encoder.u64(0);
        let bytes = encoder.into_bytes();

        // TooLong after the length word was read.
        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.string_max(2), Err(Error::TooLong));
        assert_eq!(decoder.pos(), 0);

        // Truncated inside the padding of a string.
        let mut decoder = Decoder::new(&bytes[..7]);
        assert_eq!(decoder.string(), Err(Error::Truncated));
        assert_eq!(decoder.pos(), 0);

        // Truncated inside the padding of fixed opaque data.
        let mut decoder = Decoder::new(&bytes[4..7]);
        assert_eq!(decoder.fixed(3), Err(Error::Truncated));
        assert_eq!(decoder.pos(), 0);

        // InvalidBool after the word was read.
        let bad = [0, 0, 0, 2];
        let mut decoder = Decoder::new(&bad);
        assert_eq!(decoder.bool(), Err(Error::InvalidBool));
        assert_eq!(decoder.pos(), 0);

        // TooLong on an array count.
        let mut decoder = Decoder::new(&bytes[4..]);
        assert_eq!(decoder.array_len(1), Err(Error::TooLong));
        assert_eq!(decoder.pos(), 0);

        // InvalidUtf8 after the whole string was read.
        let bad = [0, 0, 0, 2, 0xff, 0xfe, 0, 0];
        let mut decoder = Decoder::new(&bad);
        assert_eq!(decoder.string(), Err(Error::InvalidUtf8));
        assert_eq!(decoder.pos(), 0);
    }

    #[test]
    fn a_cloned_decoder_resumes_at_the_same_position() {
        let mut encoder = Encoder::new();
        encoder.u32(1);
        encoder.u32(2);
        let bytes = encoder.into_bytes();

        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.u32(), Ok(1));
        assert_eq!(decoder.pos(), 4);
        let mut clone = decoder.clone();
        assert_eq!(clone.pos(), 4);
        assert_eq!(clone.u32(), Ok(2));
        assert_eq!(decoder.remaining(), 4);
        assert_eq!(decoder.u32(), Ok(2));
    }

    #[test]
    fn error_messages_are_terse_lowercase_phrases() {
        for error in [
            Error::Truncated,
            Error::TooLong,
            Error::InvalidBool,
            Error::InvalidUtf8,
            Error::Trailing,
        ] {
            let text = error.to_string();
            assert!(!text.is_empty());
            assert!(text.chars().next().is_some_and(|c| c.is_lowercase()));
            assert!(!text.ends_with('.'));
        }
    }
}
