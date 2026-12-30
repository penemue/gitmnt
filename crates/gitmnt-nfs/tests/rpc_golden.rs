//! Golden byte vectors for ONC-RPC framing (RFC 5531).
//!
//! Most vectors here are written out by hand from the RFC, not produced by
//! our encoder: a codec that only round-trips against itself can be
//! consistently wrong. The one exception is `auth_sys_credentials_round_trip`,
//! which checks only that encoding and decoding agree.

use gitmnt_nfs::rpc::{
    self, ACCEPT_PROC_UNAVAIL, ACCEPT_SUCCESS, AUTH_NONE, AUTH_SYS, Credentials, Error, MSG_CALL,
    MSG_REPLY, OpaqueAuth, PROC_COMPOUND, PROG_NFS, REJECT_AUTH_ERROR, REJECT_RPC_MISMATCH,
    RPC_VERSION,
};
use gitmnt_nfs::xdr::Decoder;

#[test]
fn protocol_constants_match_rfc_5531() {
    assert_eq!(ACCEPT_SUCCESS, 0);
    assert_eq!(REJECT_AUTH_ERROR, 1);
    assert_eq!(REJECT_RPC_MISMATCH, 0);
    assert_eq!(MSG_REPLY, 1);
    assert_eq!(MSG_CALL, 0);
    assert_eq!(RPC_VERSION, 2);
    assert_eq!(PROG_NFS, 100_003);
    assert_eq!(rpc::NFS_V4, 4);
    assert_eq!(PROC_COMPOUND, 1);
    assert_eq!(rpc::MSG_ACCEPTED, 0);
    assert_eq!(rpc::MSG_DENIED, 1);
    assert_eq!(rpc::ACCEPT_PROG_UNAVAIL, 1);
    assert_eq!(rpc::ACCEPT_PROG_MISMATCH, 2);
    assert_eq!(rpc::ACCEPT_GARBAGE_ARGS, 4);
    assert_eq!(rpc::ACCEPT_SYSTEM_ERR, 5);
    assert_eq!(AUTH_NONE, 0);
    assert_eq!(AUTH_SYS, 1);
    assert_eq!(rpc::AUTH_OK, 0);
    assert_eq!(rpc::AUTH_BADCRED, 1);
    assert_eq!(rpc::AUTH_REJECTEDCRED, 2);
    assert_eq!(rpc::AUTH_BADVERF, 3);
    assert_eq!(rpc::AUTH_REJECTEDVERF, 4);
    assert_eq!(rpc::AUTH_TOOWEAK, 5);
    assert_eq!(rpc::AUTH_INVALIDRESP, 6);
    assert_eq!(rpc::AUTH_FAILED, 7);
}

/// An NFSv4 COMPOUND call with AUTH_NONE credentials and verifier.
#[rustfmt::skip]
const CALL_NONE: [u8; 40] = [
    0x00, 0x00, 0x00, 0x01,  // xid = 1
    0x00, 0x00, 0x00, 0x00,  // msg_type = CALL
    0x00, 0x00, 0x00, 0x02,  // rpcvers = 2
    0x00, 0x01, 0x86, 0xa3,  // prog = 100003
    0x00, 0x00, 0x00, 0x04,  // vers = 4
    0x00, 0x00, 0x00, 0x01,  // proc = 1 (COMPOUND)
    0x00, 0x00, 0x00, 0x00,  // cred flavor = AUTH_NONE
    0x00, 0x00, 0x00, 0x00,  // cred length = 0
    0x00, 0x00, 0x00, 0x00,  // verf flavor = AUTH_NONE
    0x00, 0x00, 0x00, 0x00,  // verf length = 0
];

#[test]
fn call_with_auth_none_decodes_field_by_field() {
    let mut decoder = Decoder::new(&CALL_NONE);
    let call = rpc::decode_call(&mut decoder).expect("a valid call");

    assert_eq!(call.xid, 1);
    assert_eq!(call.program, PROG_NFS);
    assert_eq!(call.version, rpc::NFS_V4);
    assert_eq!(call.procedure, PROC_COMPOUND);
    assert_eq!(call.credentials.flavor, AUTH_NONE);
    assert!(call.credentials.body.is_empty());
    assert_eq!(call.verifier.flavor, AUTH_NONE);
    assert_eq!(decoder.remaining(), 0);
}

#[test]
fn auth_sys_credential_matches_the_hand_written_vector() {
    let auth = OpaqueAuth::auth_sys(1000, 100, &[10, 20], "host");

    #[rustfmt::skip]
    let expected: [u8; 40] = [
        0x00, 0x00, 0x00, 0x01,  // flavor = AUTH_SYS
        0x00, 0x00, 0x00, 0x20,  // body length = 32
        0x00, 0x00, 0x00, 0x00,  // stamp
        0x00, 0x00, 0x00, 0x04,  // machine length = 4
        b'h',  b'o',  b's',  b't',
        0x00, 0x00, 0x03, 0xe8,  // uid = 1000
        0x00, 0x00, 0x00, 0x64,  // gid = 100
        0x00, 0x00, 0x00, 0x02,  // groups count = 2
        0x00, 0x00, 0x00, 0x0a,  // group 10
        0x00, 0x00, 0x00, 0x14,  // group 20
    ];

    let mut encoder = gitmnt_nfs::xdr::Encoder::new();
    auth.encode(&mut encoder);
    assert_eq!(encoder.into_bytes(), expected);
}

#[test]
fn auth_sys_credentials_round_trip() {
    let auth = OpaqueAuth::auth_sys(1000, 100, &[10, 20], "host");
    let mut encoder = gitmnt_nfs::xdr::Encoder::new();
    auth.encode(&mut encoder);
    let bytes = encoder.into_bytes();

    let mut decoder = Decoder::new(&bytes);
    let decoded = OpaqueAuth::decode(&mut decoder).expect("a well-formed opaque auth");
    assert_eq!(decoded.flavor, AUTH_SYS);

    let credentials = Credentials::decode(&decoded).expect("AUTH_SYS credentials");
    assert_eq!(credentials.stamp, 0);
    assert_eq!(credentials.machine, "host");
    assert_eq!(credentials.uid, 1000);
    assert_eq!(credentials.gid, 100);
    assert_eq!(credentials.groups, vec![10, 20]);
}

#[test]
fn accepted_success_with_no_results_is_twenty_four_bytes() {
    #[rustfmt::skip]
    let expected: [u8; 24] = [
        0x00, 0x00, 0x00, 0x01,  // xid = 1
        0x00, 0x00, 0x00, 0x01,  // msg_type = REPLY
        0x00, 0x00, 0x00, 0x00,  // reply_stat = MSG_ACCEPTED
        0x00, 0x00, 0x00, 0x00,  // verf flavor = AUTH_NONE
        0x00, 0x00, 0x00, 0x00,  // verf length = 0
        0x00, 0x00, 0x00, 0x00,  // accept_stat = SUCCESS
    ];

    assert_eq!(rpc::accepted_success(1, &[]), expected);
}

#[test]
fn accepted_success_appends_the_result_words() {
    #[rustfmt::skip]
    let expected: [u8; 28] = [
        0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,  // accept_stat = SUCCESS
        0x00, 0x00, 0x00, 0x00,  // one result word
    ];
    assert_eq!(rpc::accepted_success(1, &[0, 0, 0, 0]), expected);

    let with_results = rpc::accepted_success(1, &[0, 0, 0, 0, 0, 0, 0, 7]);
    assert_eq!(&with_results[24..], &[0, 0, 0, 0, 0, 0, 0, 7]);
}

#[test]
fn accepted_error_vectors_match_the_rfc() {
    #[rustfmt::skip]
    let proc_unavail: [u8; 24] = [
        0x00, 0x00, 0x00, 0x07,
        0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x03,  // ACCEPT_PROC_UNAVAIL
    ];
    assert_eq!(rpc::accepted_error(7, ACCEPT_PROC_UNAVAIL), proc_unavail);

    #[rustfmt::skip]
    let prog_mismatch_vector: [u8; 32] = [
        0x00, 0x00, 0x00, 0x02,
        0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x02,  // ACCEPT_PROG_MISMATCH
        0x00, 0x00, 0x00, 0x04,  // low = 4
        0x00, 0x00, 0x00, 0x04,  // high = 4
    ];
    assert_eq!(rpc::prog_mismatch(2, 4, 4), prog_mismatch_vector);
}

#[test]
fn denied_replies_match_the_rfc() {
    #[rustfmt::skip]
    let version_mismatch: [u8; 24] = [
        0x00, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x00, 0x01,  // REPLY
        0x00, 0x00, 0x00, 0x01,  // MSG_DENIED
        0x00, 0x00, 0x00, 0x00,  // REJECT_RPC_MISMATCH
        0x00, 0x00, 0x00, 0x02,  // low
        0x00, 0x00, 0x00, 0x02,  // high
    ];
    assert_eq!(rpc::rpc_mismatch(3, 2, 2), version_mismatch);

    #[rustfmt::skip]
    let too_weak: [u8; 20] = [
        0x00, 0x00, 0x00, 0x04,
        0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x01,  // REJECT_AUTH_ERROR
        0x00, 0x00, 0x00, 0x05,  // AUTH_TOOWEAK
    ];
    assert_eq!(rpc::auth_error(4, rpc::AUTH_TOOWEAK), too_weak);
}

#[test]
fn a_reply_where_a_call_is_expected_is_refused() {
    let mut decoder = Decoder::new(&[0, 0, 0, 1, 0, 0, 0, 1]);
    let error = rpc::decode_call(&mut decoder).expect_err("a reply is not a call");
    assert!(matches!(
        error,
        Error::NotACall {
            xid: 1,
            message_type: MSG_REPLY
        }
    ));
    assert_eq!(decoder.pos(), 0);
}

#[test]
fn an_unknown_rpc_version_names_the_version_it_saw() {
    let mut bytes = CALL_NONE;
    bytes[8..12].copy_from_slice(&3u32.to_be_bytes());
    let mut decoder = Decoder::new(&bytes);
    let error = rpc::decode_call(&mut decoder).expect_err("version 3 is not RPC v2");
    assert!(matches!(error, Error::RpcVersion { xid: 1, version: 3 }));
    assert_eq!(decoder.pos(), 0);
}

#[test]
fn a_truncated_call_reports_the_short_read() {
    let mut decoder = Decoder::new(&CALL_NONE[..12]);
    let error = rpc::decode_call(&mut decoder).expect_err("the header is incomplete");
    assert!(matches!(error, Error::Xdr(_)));
    assert_eq!(decoder.pos(), 0);
}

#[test]
fn auth_sys_machine_name_of_three_bytes_is_padded() {
    let auth = OpaqueAuth::auth_sys(1, 2, &[], "abc");
    let mut encoder = gitmnt_nfs::xdr::Encoder::new();
    auth.encode(&mut encoder);

    #[rustfmt::skip]
    let expected: [u8; 32] = [
        0x00, 0x00, 0x00, 0x01,  // flavor = AUTH_SYS
        0x00, 0x00, 0x00, 0x18,  // body length = 24
        0x00, 0x00, 0x00, 0x00,  // stamp
        0x00, 0x00, 0x00, 0x03,  // machine length = 3
        b'a',  b'b',  b'c',  0x00, // machine "abc" plus one padding byte
        0x00, 0x00, 0x00, 0x01,  // uid = 1
        0x00, 0x00, 0x00, 0x02,  // gid = 2
        0x00, 0x00, 0x00, 0x00,  // groups count = 0
    ];
    assert_eq!(encoder.into_bytes(), expected);

    let mut decoder = Decoder::new(&expected);
    let decoded = OpaqueAuth::decode(&mut decoder).expect("valid opaque auth");
    let credentials = Credentials::decode(&decoded).expect("valid auth_sys");
    assert_eq!(credentials.uid, 1);
    assert_eq!(credentials.gid, 2);
    assert_eq!(credentials.machine, "abc");
}

#[test]
fn procedure_arguments_stay_in_the_decoder() {
    let mut call = Vec::from(CALL_NONE.as_slice());
    // tag, minorversion, argarray count, one op number
    for word in [0x1234u32, 1, 1, 3] {
        call.extend_from_slice(&word.to_be_bytes());
    }

    let mut decoder = Decoder::new(&call);
    let header = rpc::decode_call(&mut decoder).expect("a valid call");
    assert_eq!(header.procedure, PROC_COMPOUND);
    assert_eq!(decoder.remaining(), 16);
    assert_eq!(decoder.u32().expect("tag"), 0x1234);
    assert_eq!(decoder.u32().expect("minorversion"), 1);
    assert_eq!(decoder.u32().expect("argarray count"), 1);
    assert_eq!(decoder.u32().expect("op"), 3);
    assert_eq!(decoder.remaining(), 0);
}

#[test]
fn write_record_puts_a_single_last_fragment_header() {
    let mut out = Vec::new();
    rpc::write_record(&mut out, &[0xde, 0xad, 0xbe, 0xef]).expect("a small payload");
    assert_eq!(out, [0x80, 0x00, 0x00, 0x04, 0xde, 0xad, 0xbe, 0xef]);
}

#[test]
fn a_multifragment_record_is_read_back_byte_for_byte() {
    #[rustfmt::skip]
    let wire: [u8; 16] = [
        0x00, 0x00, 0x00, 0x04,  1, 2, 3, 4,          // not last, 4 bytes
        0x80, 0x00, 0x00, 0x04,  5, 6, 7, 8,          // last, 4 bytes
    ];
    let mut cursor: &[u8] = &wire;
    let record = rpc::read_record(&mut cursor)
        .expect("a well-formed stream")
        .expect("a record");
    assert_eq!(record, vec![1, 2, 3, 4, 5, 6, 7, 8]);
}
