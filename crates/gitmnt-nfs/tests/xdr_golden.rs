//! Golden byte tests for the XDR codec.
//!
//! The first half pins the wire format: the vectors are hand-written from
//! RFC 4506 rather than produced by the encoder, so a change to the encoding
//! cannot silently move both sides. The second half pins how the decoder
//! behaves on malformed input.

use gitmnt_nfs::xdr::{Decoder, Encoder, Error};

mod golden_bytes {
    use super::*;

    #[test]
    fn a_32_bit_integer_is_big_endian() {
        let mut encoder = Encoder::new();
        encoder.u32(0x0102_0304);
        assert_eq!(encoder.as_bytes(), [1, 2, 3, 4]);
        assert_eq!(encoder.len(), 4);
        assert!(!encoder.is_empty());

        let mut decoder = Decoder::new(&[1, 2, 3, 4]);
        assert_eq!(decoder.u32(), Ok(0x0102_0304));
        assert_eq!(decoder.remaining(), 0);
        assert!(decoder.is_empty());
    }

    #[test]
    fn a_signed_32_bit_integer_is_big_endian_twos_complement() {
        let mut encoder = Encoder::new();
        encoder.i32(-1);
        encoder.i32(i32::MIN);
        assert_eq!(
            encoder.as_bytes(),
            [0xff, 0xff, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00]
        );

        let mut decoder = Decoder::new(&[0xff, 0xff, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00]);
        assert_eq!(decoder.i32(), Ok(-1));
        assert_eq!(decoder.i32(), Ok(i32::MIN));
    }

    #[test]
    fn a_64_bit_integer_is_big_endian() {
        let mut encoder = Encoder::new();
        encoder.u64(0x0102_0304_0506_0708);
        assert_eq!(encoder.as_bytes(), [1, 2, 3, 4, 5, 6, 7, 8]);

        let mut decoder = Decoder::new(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(decoder.u64(), Ok(0x0102_0304_0506_0708));
    }

    #[test]
    fn a_signed_64_bit_integer_is_big_endian_twos_complement() {
        let mut encoder = Encoder::new();
        encoder.i64(-1);
        encoder.i64(i64::MIN);
        assert_eq!(
            encoder.as_bytes(),
            [
                0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00
            ]
        );

        let bytes = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.i64(), Ok(-1));
        assert_eq!(decoder.i64(), Ok(i64::MIN));
    }

    #[test]
    fn booleans_are_one_word() {
        let mut encoder = Encoder::new();
        encoder.bool(true);
        encoder.bool(false);
        assert_eq!(encoder.as_bytes(), [0, 0, 0, 1, 0, 0, 0, 0]);

        let mut decoder = Decoder::new(&[0, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(decoder.bool(), Ok(true));
        assert_eq!(decoder.bool(), Ok(false));
    }

    #[test]
    fn a_string_is_a_length_word_then_padded_bytes() {
        let mut encoder = Encoder::new();
        encoder.string("abc");
        assert_eq!(encoder.as_bytes(), [0, 0, 0, 3, b'a', b'b', b'c', 0]);

        let mut decoder = Decoder::new(&[0, 0, 0, 3, b'a', b'b', b'c', 0]);
        assert_eq!(decoder.string(), Ok("abc"));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn an_aligned_string_has_no_padding() {
        let mut encoder = Encoder::new();
        encoder.string("abcd");
        assert_eq!(encoder.as_bytes(), [0, 0, 0, 4, b'a', b'b', b'c', b'd']);
    }

    #[test]
    fn a_multi_byte_utf8_string_counts_bytes_not_characters() {
        // "héllo" is 5 characters but 6 UTF-8 bytes.
        let mut encoder = Encoder::new();
        encoder.string("héllo");
        assert_eq!(
            encoder.as_bytes(),
            [0, 0, 0, 6, b'h', 0xc3, 0xa9, b'l', b'l', b'o', 0, 0]
        );

        let bytes = [0, 0, 0, 6, b'h', 0xc3, 0xa9, b'l', b'l', b'o', 0, 0];
        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.string(), Ok("héllo"));
        assert!(decoder.is_empty());
    }

    #[test]
    fn an_empty_string_is_a_zero_length_word() {
        let mut encoder = Encoder::new();
        encoder.string("");
        assert_eq!(encoder.as_bytes(), [0, 0, 0, 0]);

        let mut decoder = Decoder::new(&[0, 0, 0, 0]);
        assert_eq!(decoder.string(), Ok(""));
    }

    #[test]
    fn an_array_count_is_one_word() {
        let mut encoder = Encoder::new();
        encoder.array_len(2);
        assert_eq!(encoder.as_bytes(), [0, 0, 0, 2]);

        let mut decoder = Decoder::new(&[0, 0, 0, 2]);
        assert_eq!(decoder.array_len(2), Ok(2));
    }

    #[test]
    fn fixed_opaque_data_has_no_length_word() {
        let mut encoder = Encoder::new();
        encoder.fixed(&[1, 2, 3]);
        assert_eq!(encoder.as_bytes(), [1, 2, 3, 0]);

        let mut decoder = Decoder::new(&[1, 2, 3, 0]);
        assert_eq!(decoder.fixed(3), Ok(&[1, 2, 3][..]));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn an_empty_fixed_opaque_is_empty() {
        let mut encoder = Encoder::new();
        encoder.fixed(&[]);
        assert!(encoder.as_bytes().is_empty());

        let mut decoder = Decoder::new(&[]);
        assert_eq!(decoder.fixed(0), Ok(&[][..]));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn raw_bytes_are_appended_verbatim() {
        let mut encoder = Encoder::new();
        encoder.u32(1);
        encoder.raw(&[9, 9, 9, 9]);
        encoder.u32(2);
        assert_eq!(encoder.as_bytes(), [0, 0, 0, 1, 9, 9, 9, 9, 0, 0, 0, 2]);
    }
}

mod malformed_input {
    use super::*;

    #[test]
    fn a_short_input_is_truncated() {
        assert_eq!(Decoder::new(&[]).u32(), Err(Error::Truncated));
        assert_eq!(Decoder::new(&[1, 2, 3]).u32(), Err(Error::Truncated));
        assert_eq!(Decoder::new(&[1, 2, 3, 4, 5]).u64(), Err(Error::Truncated));
        assert_eq!(Decoder::new(&[0, 0]).string(), Err(Error::Truncated));
        assert_eq!(Decoder::new(&[0, 0]).i32(), Err(Error::Truncated));
        assert_eq!(Decoder::new(&[0, 0]).i64(), Err(Error::Truncated));
    }

    #[test]
    fn a_length_longer_than_the_input_is_truncated() {
        // Length says three bytes, only two follow.
        let mut decoder = Decoder::new(&[0, 0, 0, 3, b'a', b'b']);
        assert_eq!(decoder.bytes(), Err(Error::Truncated));

        // Length says one byte, the data is there but its padding is not.
        let mut decoder = Decoder::new(&[0, 0, 0, 1, b'a']);
        assert_eq!(decoder.bytes(), Err(Error::Truncated));
    }

    #[test]
    fn a_length_of_u32_max_is_truncated() {
        let mut decoder = Decoder::new(&[0xff, 0xff, 0xff, 0xff, b'a']);
        assert_eq!(decoder.bytes(), Err(Error::Truncated));
    }

    #[test]
    fn a_failed_fixed_read_leaves_the_cursor_alone() {
        // The failed read must not move the cursor.
        let mut decoder = Decoder::new(&[1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(decoder.fixed(8), Err(Error::Truncated));
        assert_eq!(decoder.pos(), 0);
        assert_eq!(decoder.fixed(4), Ok(&[1, 2, 3, 4][..]));
    }

    #[test]
    fn a_bounded_read_at_the_limit_succeeds() {
        let bytes = [0, 0, 0, 2, 1, 2, 0, 0, 0, 0, 0, 1, b'a', 0, 0, 0];
        let mut decoder = Decoder::new(&bytes);
        assert_eq!(decoder.bytes_max(2), Ok(&[1, 2][..]));
        assert_eq!(decoder.string_max(1), Ok("a"));
        assert!(decoder.is_empty());
    }

    #[test]
    fn a_fixed_length_over_the_input_is_truncated() {
        let mut decoder = Decoder::new(&[1, 2, 3]);
        assert_eq!(decoder.fixed(4), Err(Error::Truncated));

        let mut decoder = Decoder::new(&[1, 2, 3, 0]);
        assert_eq!(decoder.fixed(4), Ok(&[1, 2, 3, 0][..]));

        let mut decoder = Decoder::new(&[1, 2, 3, 0]);
        assert_eq!(decoder.fixed(usize::MAX), Err(Error::Truncated));
    }

    #[test]
    fn a_boolean_word_other_than_zero_or_one_is_rejected() {
        let mut decoder = Decoder::new(&[0xff, 0xff, 0xff, 0xff]);
        assert_eq!(decoder.bool(), Err(Error::InvalidBool));
    }

    #[test]
    fn invalid_utf8_in_a_string_is_rejected() {
        let mut decoder = Decoder::new(&[0, 0, 0, 2, 0xff, 0xfe, 0, 0]);
        assert_eq!(decoder.string(), Err(Error::InvalidUtf8));
    }

    #[test]
    fn a_string_with_invalid_utf8_can_still_be_read_as_bytes() {
        let mut decoder = Decoder::new(&[0, 0, 0, 2, 0xff, 0xfe, 0, 0]);
        assert_eq!(decoder.bytes(), Ok(&[0xff, 0xfe][..]));
    }

    #[test]
    fn trailing_bytes_are_reported_by_finish() {
        let decoder = Decoder::new(&[0, 0, 0, 1, 0]);
        assert_eq!(decoder.finish(), Err(Error::Trailing));
    }

    #[test]
    fn non_zero_padding_is_accepted() {
        let mut decoder = Decoder::new(&[0, 0, 0, 1, b'a', 0xff, 0xff, 0xff]);
        assert_eq!(decoder.string(), Ok("a"));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn a_length_over_the_maximum_is_too_long() {
        let mut decoder = Decoder::new(&[0, 0, 0, 5, b'a', b'b', b'c', b'd', b'e', 0, 0, 0]);
        assert_eq!(decoder.string_max(4), Err(Error::TooLong));
        assert_eq!(decoder.bytes_max(4), Err(Error::TooLong));

        let mut decoder = Decoder::new(&[0, 0, 0, 5, b'a', b'b', b'c', b'd', b'e', 0, 0, 0]);
        assert_eq!(decoder.string_max(5), Ok("abcde"));
    }

    #[test]
    fn an_array_count_over_the_maximum_is_too_long() {
        let mut decoder = Decoder::new(&[0, 0, 0, 3]);
        assert_eq!(decoder.array_len(2), Err(Error::TooLong));

        let mut decoder = Decoder::new(&[0, 0, 0, 3]);
        assert_eq!(decoder.array_len(3), Ok(3));
    }

    #[test]
    fn error_messages_are_terse_lowercase_phrases() {
        assert_eq!(Error::Truncated.to_string(), "truncated input");
        assert_eq!(Error::TooLong.to_string(), "length exceeds the limit");
        assert_eq!(Error::InvalidBool.to_string(), "invalid boolean");
        assert_eq!(Error::InvalidUtf8.to_string(), "invalid UTF-8 string");
        assert_eq!(Error::Trailing.to_string(), "trailing bytes");
    }

    #[test]
    fn an_error_is_a_std_error() {
        fn assert_error<E: std::error::Error>(_: &E) {}
        let error = Error::Truncated;
        assert_error(&error);
        assert!(!error.to_string().is_empty());
    }
}
