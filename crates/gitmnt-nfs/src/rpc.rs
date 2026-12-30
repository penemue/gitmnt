//! ONC-RPC framing: record marking, call and reply headers, `AUTH_SYS`.
//!
//! RFC 5531. This module is pure: it turns bytes into a [`CallHeader`] and
//! builds reply records; it never opens a socket itself. The only I/O it
//! touches is the [`Read`]/[`Write`] pair used for record marking.

use std::fmt;
use std::io::{self, Read, Write};

use crate::xdr::{self, Decoder, Encoder};

/// The only ONC-RPC version this server speaks.
pub const RPC_VERSION: u32 = 2;

/// `CALL` message type.
pub const MSG_CALL: u32 = 0;
/// `REPLY` message type.
pub const MSG_REPLY: u32 = 1;

/// `AUTH_NONE` flavour: no credentials.
pub const AUTH_NONE: u32 = 0;
/// `AUTH_SYS` flavour: `uid`, `gid`, and a group list.
pub const AUTH_SYS: u32 = 1;

/// Program number of NFS.
pub const PROG_NFS: u32 = 100_003;
/// NFS version 4; the minor version rides inside the COMPOUND arguments.
pub const NFS_V4: u32 = 4;
/// Procedure 1 of NFSv4 is `COMPOUND`.
pub const PROC_COMPOUND: u32 = 1;

/// Reply was accepted.
pub const MSG_ACCEPTED: u32 = 0;
/// Reply was denied.
pub const MSG_DENIED: u32 = 1;

/// The call was executed successfully.
pub const ACCEPT_SUCCESS: u32 = 0;
/// The server does not serve this program.
pub const ACCEPT_PROG_UNAVAIL: u32 = 1;
/// The server does not serve this version of the program.
pub const ACCEPT_PROG_MISMATCH: u32 = 2;
/// The server does not implement this procedure.
pub const ACCEPT_PROC_UNAVAIL: u32 = 3;
/// The arguments did not decode.
pub const ACCEPT_GARBAGE_ARGS: u32 = 4;
/// The server failed in an unspecified way.
pub const ACCEPT_SYSTEM_ERR: u32 = 5;

/// The RPC version of the call is not supported.
pub const REJECT_RPC_MISMATCH: u32 = 0;
/// The credentials or the verifier were rejected.
pub const REJECT_AUTH_ERROR: u32 = 1;

/// The credentials were accepted.
pub const AUTH_OK: u32 = 0;
/// The credentials were malformed.
pub const AUTH_BADCRED: u32 = 1;
/// The client must begin a new session.
pub const AUTH_REJECTEDCRED: u32 = 2;
/// The verifier was malformed.
pub const AUTH_BADVERF: u32 = 3;
/// The verifier expired or was replayed.
pub const AUTH_REJECTEDVERF: u32 = 4;
/// The flavour carries less authentication than the server requires.
pub const AUTH_TOOWEAK: u32 = 5;
/// The reply carried a bogus verifier.
pub const AUTH_INVALIDRESP: u32 = 6;
/// Authentication failed for a reason not covered above.
pub const AUTH_FAILED: u32 = 7;

/// Upper bound on a single RPC record, enforced while fragments are read, so
/// a peer cannot make the server allocate without limit.
pub const MAX_RECORD_SIZE: usize = 2 * 1024 * 1024;

/// Byte length of an `ACCEPT_SUCCESS` reply header with an `AUTH_NONE` verifier
/// (`xid`, `MSG_REPLY`, `MSG_ACCEPTED`, flavor 0, verifier length 0, status 0).
/// Session `ca_maxresponsesize` and `ca_maxresponsesize_cached` include these
/// RPC header bytes, though they exclude the ONC-RPC record marker.
pub(crate) const ACCEPTED_REPLY_HEADER_BYTES: usize = 24;

/// Largest machine name accepted inside `AUTH_SYS`.
const AUTH_SYS_MAX_MACHINE: usize = 255;
/// Largest group list accepted inside `AUTH_SYS`.
const AUTH_SYS_MAX_GROUPS: usize = 16;
/// Largest `opaque_auth` body accepted. `AUTH_SYS` needs 340 bytes at most:
/// stamp, machine-name length, 256 padded machine-name bytes, `uid`, `gid`,
/// group count, and 64 bytes of group ids.
const AUTH_BODY_MAX: usize = 400;

/// Everything that can go wrong while reading or validating RPC framing.
#[derive(Debug)]
pub enum Error {
    /// The payload of a message did not decode as XDR.
    Xdr(xdr::Error),
    /// The stream failed.
    Io(io::Error),
    /// A record exceeded [`MAX_RECORD_SIZE`].
    RecordTooLarge {
        /// Size the record would have had.
        size: usize,
        /// The limit that was exceeded.
        limit: usize,
    },
    /// The call carries an RPC version other than [`RPC_VERSION`].
    RpcVersion {
        /// The transaction id, so that the reply can echo it.
        xid: u32,
        /// The version the call named.
        version: u32,
    },
    /// The message is not a call; it carries this message type instead.
    ///
    /// A server drops these records silently. RFC 5531 defines no reply to a
    /// message with an unexpected `msg_type`: sending one back to a peer's
    /// `REPLY` would start a loop of replies to replies. The `xid` is carried
    /// for logging only.
    NotACall {
        /// The transaction id, for logging only — do not reply to it.
        xid: u32,
        /// The message type the peer sent.
        message_type: u32,
    },
    /// The credentials are not `AUTH_SYS`; they carry this flavour instead.
    NotAuthSys(u32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Xdr(error) => write!(f, "xdr: {error}"),
            Self::Io(error) => write!(f, "io: {error}"),
            Self::RecordTooLarge { size, limit } => {
                write!(f, "record of {size} bytes exceeds the {limit} byte limit")
            }
            Self::RpcVersion { version, .. } => write!(f, "unsupported rpc version {version}"),
            Self::NotACall { message_type, .. } => {
                write!(f, "message type {message_type} is not a call")
            }
            Self::NotAuthSys(flavor) => write!(f, "auth flavour {flavor} is not auth_sys"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Xdr(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<xdr::Error> for Error {
    fn from(error: xdr::Error) -> Self {
        Self::Xdr(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// An `opaque_auth`: a flavour word plus its opaque body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpaqueAuth {
    /// One of the `AUTH_*` constants, or a flavour this server does not know.
    pub flavor: u32,
    /// The body exactly as it appeared on the wire, padding removed.
    pub body: Vec<u8>,
}

impl OpaqueAuth {
    /// `AUTH_NONE`: no credentials, an empty body.
    #[must_use]
    pub fn none() -> Self {
        Self {
            flavor: AUTH_NONE,
            body: Vec::new(),
        }
    }

    /// Builds an `AUTH_SYS` credential from its fields.
    ///
    /// # Panics
    ///
    /// Panics if `groups` has more than 16 entries or `machine` is longer
    /// than 255 bytes. Those are the limits the decoder enforces; a credential
    /// the server would refuse to parse must not be built here either.
    #[must_use]
    pub fn auth_sys(uid: u32, gid: u32, groups: &[u32], machine: &str) -> Self {
        assert!(
            groups.len() <= AUTH_SYS_MAX_GROUPS,
            "AUTH_SYS carries at most {AUTH_SYS_MAX_GROUPS} groups"
        );
        assert!(
            machine.len() <= AUTH_SYS_MAX_MACHINE,
            "AUTH_SYS carries at most {AUTH_SYS_MAX_MACHINE} machine-name bytes"
        );
        let mut body = Encoder::new();
        body.u32(0); // stamp
        body.string(machine);
        body.u32(uid);
        body.u32(gid);
        body.array_len(groups.len());
        for group in groups {
            body.u32(*group);
        }
        let body = body.into_bytes();
        assert!(
            body.len() <= AUTH_BODY_MAX,
            "an opaque_auth body carries at most {AUTH_BODY_MAX} bytes"
        );
        Self {
            flavor: AUTH_SYS,
            body,
        }
    }

    /// Decodes an `opaque_auth` from `decoder`.
    ///
    /// The body is bounded by 400 bytes: a longer one is [`xdr::Error::TooLong`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Xdr`] if the flavour word or the opaque body does not
    /// decode. On error the decoder's cursor is left where it was, so the
    /// caller can decode another way.
    pub fn decode(decoder: &mut Decoder) -> Result<Self, Error> {
        let checkpoint = decoder.clone();
        let flavor = decoder.u32()?;
        let body = match decoder.bytes_max(AUTH_BODY_MAX) {
            Ok(body) => body.to_vec(),
            Err(error) => {
                *decoder = checkpoint;
                return Err(Error::Xdr(error));
            }
        };
        Ok(Self { flavor, body })
    }

    /// Encodes this `opaque_auth` into `encoder`.
    ///
    /// # Panics
    ///
    /// Panics if the body is longer than 400 bytes, which RFC 5531 makes the
    /// largest `opaque_auth` body a peer can send.
    pub fn encode(&self, encoder: &mut Encoder) {
        assert!(
            self.body.len() <= AUTH_BODY_MAX,
            "an opaque_auth body carries at most {AUTH_BODY_MAX} bytes"
        );
        encoder.u32(self.flavor);
        encoder.bytes(&self.body);
    }
}

/// Decoded `AUTH_SYS` credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    /// The stamp word, which carries no meaning on the wire.
    pub stamp: u32,
    /// The sender's machine name.
    pub machine: String,
    /// The sender's user id.
    pub uid: u32,
    /// The sender's group id.
    pub gid: u32,
    /// The sender's supplementary groups.
    pub groups: Vec<u32>,
}

impl Credentials {
    /// Decodes the body of an `AUTH_SYS` credential.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotAuthSys`] if `auth` is not `AUTH_SYS`, and
    /// [`Error::Xdr`] if the body does not decode or carries trailing bytes.
    pub fn decode(auth: &OpaqueAuth) -> Result<Self, Error> {
        if auth.flavor != AUTH_SYS {
            return Err(Error::NotAuthSys(auth.flavor));
        }
        let mut decoder = Decoder::new(&auth.body);
        let stamp = decoder.u32()?;
        // The machine name is advisory and this server never looks at it, so a
        // peer sending non-UTF-8 bytes is decoded instead of failed.
        let machine =
            String::from_utf8_lossy(decoder.bytes_max(AUTH_SYS_MAX_MACHINE)?).into_owned();
        let uid = decoder.u32()?;
        let gid = decoder.u32()?;
        let count = decoder.array_len(AUTH_SYS_MAX_GROUPS)?;
        let mut groups = Vec::with_capacity(count);
        for _ in 0..count {
            groups.push(decoder.u32()?);
        }
        decoder.finish()?;
        Ok(Self {
            stamp,
            machine,
            uid,
            gid,
            groups,
        })
    }
}

/// The header of an RPC call, with the arguments still in the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallHeader {
    /// The transaction id, echoed back in the reply.
    pub xid: u32,
    /// The program number, 100003 for NFS.
    pub program: u32,
    /// The program version, 4 for NFSv4.
    pub version: u32,
    /// The procedure number, 1 for `COMPOUND`.
    pub procedure: u32,
    /// The caller's credentials.
    pub credentials: OpaqueAuth,
    /// The caller's verifier.
    pub verifier: OpaqueAuth,
}

/// Decodes the header of an RPC call; the arguments stay in `decoder`.
///
/// # Errors
///
/// Returns [`Error::NotACall`] if the message type is not `CALL` — a record
/// the caller must drop without replying to — [`Error::RpcVersion`] if the RPC
/// version is not [`RPC_VERSION`] (answerable with [`rpc_mismatch`] for the
/// `xid` it carries), and [`Error::Xdr`] if the input ends before the header
/// does. On error the decoder's cursor is left where it was.
pub fn decode_call(decoder: &mut Decoder) -> Result<CallHeader, Error> {
    let checkpoint = decoder.clone();
    match decode_call_inner(decoder) {
        Ok(header) => Ok(header),
        Err(error) => {
            *decoder = checkpoint;
            Err(error)
        }
    }
}

fn decode_call_inner(decoder: &mut Decoder) -> Result<CallHeader, Error> {
    let xid = decoder.u32()?;
    let message_type = decoder.u32()?;
    if message_type != MSG_CALL {
        return Err(Error::NotACall { xid, message_type });
    }
    let rpc_version = decoder.u32()?;
    if rpc_version != RPC_VERSION {
        return Err(Error::RpcVersion {
            xid,
            version: rpc_version,
        });
    }
    let program = decoder.u32()?;
    let version = decoder.u32()?;
    let procedure = decoder.u32()?;
    let credentials = OpaqueAuth::decode(decoder)?;
    let verifier = OpaqueAuth::decode(decoder)?;
    Ok(CallHeader {
        xid,
        program,
        version,
        procedure,
        credentials,
        verifier,
    })
}

/// Reads one complete record — all of its fragments — from `reader`.
///
/// Returns `Ok(None)` when the stream ends cleanly before the first byte of a
/// record, which is how a peer's orderly close looks. A stream that ends
/// inside a fragment header or inside a fragment body is
/// [`Error::Io`] with [`io::ErrorKind::UnexpectedEof`].
///
/// # Errors
///
/// Returns [`Error::RecordTooLarge`] as soon as a fragment would push the
/// record past [`MAX_RECORD_SIZE`], before allocating for it, and
/// [`Error::Io`] if the stream fails.
///
/// [`Error::RecordTooLarge`] and [`Error::Io`] both leave the stream in the
/// middle of a record, at a position the peer chose; the caller must close
/// the connection rather than read on. A zero-length fragment that is not
/// the last one is [`io::ErrorKind::InvalidData`]: RFC 5531 §11 allows it,
/// but this server deliberately deviates because no real client sends one
/// and an endless run of them would otherwise never end the record.
pub fn read_record(reader: &mut impl Read) -> Result<Option<Vec<u8>>, Error> {
    let mut record = Vec::new();
    loop {
        let Some(header) = read_word(reader)? else {
            if record.is_empty() {
                return Ok(None);
            }
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "stream ended between fragments of a record",
            )));
        };
        let is_last = header & 0x8000_0000 != 0;
        let length = (header & 0x7fff_ffff) as usize;
        if length == 0 && !is_last {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty fragment that is not the last one",
            )));
        }
        let size = record
            .len()
            .checked_add(length)
            .ok_or(Error::RecordTooLarge {
                size: usize::MAX,
                limit: MAX_RECORD_SIZE,
            })?;
        if size > MAX_RECORD_SIZE {
            return Err(Error::RecordTooLarge {
                size,
                limit: MAX_RECORD_SIZE,
            });
        }
        let start = record.len();
        record.resize(size, 0);
        read_exact(reader, &mut record[start..])?;
        if is_last {
            return Ok(Some(record));
        }
    }
}

/// Writes `payload` as a single-fragment record and flushes `writer`.
///
/// # Errors
///
/// Returns [`Error::RecordTooLarge`] if `payload` exceeds
/// [`MAX_RECORD_SIZE`], and [`Error::Io`] if the write or the flush fails. A
/// failed write may have written part of the record; as with
/// [`read_record`], the caller must close the connection rather than write
/// another record on it.
pub fn write_record(writer: &mut impl Write, payload: &[u8]) -> Result<(), Error> {
    if payload.len() > MAX_RECORD_SIZE {
        return Err(Error::RecordTooLarge {
            size: payload.len(),
            limit: MAX_RECORD_SIZE,
        });
    }
    let length = u32::try_from(payload.len()).expect("length is bounded by MAX_RECORD_SIZE");
    let header = 0x8000_0000 | length;
    writer.write_all(&header.to_be_bytes())?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

/// An accepted reply that carries procedure results: `reply_stat` is
/// `MSG_ACCEPTED`, `accept_stat` is `ACCEPT_SUCCESS`, the verifier is
/// `AUTH_NONE`, and `results` follows verbatim.
///
/// # Panics
///
/// Panics if `results` is not a multiple of four bytes: XDR results always
/// are, and an unaligned tail would corrupt the record.
#[must_use]
pub fn accepted_success(xid: u32, results: &[u8]) -> Vec<u8> {
    let mut encoder = Encoder::new();
    reply_header(&mut encoder, xid, MSG_ACCEPTED);
    OpaqueAuth::none().encode(&mut encoder);
    encoder.u32(ACCEPT_SUCCESS);
    encoder.raw(results);
    encoder.into_bytes()
}

/// An accepted reply with no results and a non-success `accept_stat`.
///
/// # Panics
///
/// Panics unless `accept_stat` is one of `ACCEPT_PROG_UNAVAIL`,
/// `ACCEPT_PROC_UNAVAIL`, `ACCEPT_GARBAGE_ARGS` or `ACCEPT_SYSTEM_ERR`.
/// `ACCEPT_PROG_MISMATCH` is excluded because it carries two trailing
/// version words and has [`prog_mismatch`] of its own; `ACCEPT_SUCCESS`
/// belongs to [`accepted_success`], and unknown values have no defined wire
/// layout.
#[must_use]
pub fn accepted_error(xid: u32, accept_stat: u32) -> Vec<u8> {
    assert!(
        matches!(
            accept_stat,
            ACCEPT_PROG_UNAVAIL | ACCEPT_PROC_UNAVAIL | ACCEPT_GARBAGE_ARGS | ACCEPT_SYSTEM_ERR
        ),
        "accepted_error takes a failure accept_stat with no extra body, got {accept_stat}"
    );
    let mut encoder = Encoder::new();
    reply_header(&mut encoder, xid, MSG_ACCEPTED);
    OpaqueAuth::none().encode(&mut encoder);
    encoder.u32(accept_stat);
    encoder.into_bytes()
}

/// An accepted reply with `ACCEPT_PROG_MISMATCH` naming the version range.
///
/// # Panics
///
/// Panics if `low > high`: an inverted range is not a valid `mismatch_info`.
#[must_use]
pub fn prog_mismatch(xid: u32, low: u32, high: u32) -> Vec<u8> {
    assert!(low <= high, "prog_mismatch requires low <= high");
    let mut encoder = Encoder::new();
    reply_header(&mut encoder, xid, MSG_ACCEPTED);
    OpaqueAuth::none().encode(&mut encoder);
    encoder.u32(ACCEPT_PROG_MISMATCH);
    encoder.u32(low);
    encoder.u32(high);
    encoder.into_bytes()
}

/// A denied reply with `REJECT_RPC_MISMATCH` naming the supported RPC version.
///
/// # Panics
///
/// Panics if `low > high`: an inverted range is not a valid `mismatch_info`.
#[must_use]
pub fn rpc_mismatch(xid: u32, low: u32, high: u32) -> Vec<u8> {
    assert!(low <= high, "rpc_mismatch requires low <= high");
    let mut encoder = Encoder::new();
    reply_header(&mut encoder, xid, MSG_DENIED);
    encoder.u32(REJECT_RPC_MISMATCH);
    encoder.u32(low);
    encoder.u32(high);
    encoder.into_bytes()
}

/// A denied reply with `REJECT_AUTH_ERROR` and the given `auth_stat`.
#[must_use]
pub fn auth_error(xid: u32, auth_stat: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    reply_header(&mut encoder, xid, MSG_DENIED);
    encoder.u32(REJECT_AUTH_ERROR);
    encoder.u32(auth_stat);
    encoder.into_bytes()
}

fn reply_header(encoder: &mut Encoder, xid: u32, reply_stat: u32) {
    encoder.u32(xid);
    encoder.u32(MSG_REPLY);
    encoder.u32(reply_stat);
}

/// Reads one big-endian word, distinguishing a clean end of stream.
fn read_word(reader: &mut impl Read) -> Result<Option<u32>, Error> {
    let mut bytes = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut bytes[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream ended inside a fragment header",
                )));
            }
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::Io(error)),
        }
    }
    Ok(Some(u32::from_be_bytes(bytes)))
}

/// Fills `buffer` completely, retrying on `EINTR`.
fn read_exact(reader: &mut impl Read, buffer: &mut [u8]) -> Result<(), Error> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream ended inside a fragment body",
                )));
            }
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::Io(error)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_of_the_auth_body_is_accepted() {
        // AUTH_SYS with a machine name of three bytes: the body has padding.
        let mut body = Encoder::new();
        body.u32(0);
        body.string("abc");
        body.u32(1);
        body.u32(2);
        body.array_len(0);
        let auth = OpaqueAuth {
            flavor: AUTH_SYS,
            body: body.into_bytes(),
        };

        let credentials = Credentials::decode(&auth).expect("valid auth_sys");
        assert_eq!(credentials.machine, "abc");
        assert_eq!(credentials.uid, 1);
        assert_eq!(credentials.gid, 2);
        assert!(credentials.groups.is_empty());
    }

    #[test]
    fn a_credentials_body_with_trailing_bytes_is_rejected() {
        let mut body = Encoder::new();
        body.u32(0);
        body.string("host");
        body.u32(1);
        body.u32(2);
        body.array_len(0);
        body.u32(7);
        let auth = OpaqueAuth {
            flavor: AUTH_SYS,
            body: body.into_bytes(),
        };

        assert!(matches!(
            Credentials::decode(&auth),
            Err(Error::Xdr(xdr::Error::Trailing))
        ));
    }

    #[test]
    fn more_than_sixteen_groups_are_too_long() {
        let mut body = Encoder::new();
        body.u32(0);
        body.string("host");
        body.u32(1);
        body.u32(2);
        body.array_len(17);
        for group in 0..17 {
            body.u32(group);
        }
        let auth = OpaqueAuth {
            flavor: AUTH_SYS,
            body: body.into_bytes(),
        };

        assert!(matches!(
            Credentials::decode(&auth),
            Err(Error::Xdr(xdr::Error::TooLong))
        ));
    }

    #[test]
    fn a_foreign_flavour_is_not_auth_sys() {
        let auth = OpaqueAuth {
            flavor: 6,
            body: Vec::new(),
        };
        assert!(matches!(
            Credentials::decode(&auth),
            Err(Error::NotAuthSys(6))
        ));
    }

    #[test]
    fn an_overlong_auth_body_is_too_long() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&AUTH_SYS.to_be_bytes());
        bytes.extend_from_slice(&((AUTH_BODY_MAX as u32) + 4).to_be_bytes());
        bytes.resize(bytes.len() + AUTH_BODY_MAX + 4, 0);
        let mut decoder = Decoder::new(&bytes);

        assert!(matches!(
            OpaqueAuth::decode(&mut decoder),
            Err(Error::Xdr(xdr::Error::TooLong))
        ));
    }

    #[test]
    fn a_multifragment_record_is_assembled() {
        // Two fragments: four bytes then two.
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x0000_0004u32.to_be_bytes());
        wire.extend_from_slice(&[1, 2, 3, 4]);
        wire.extend_from_slice(&0x8000_0002u32.to_be_bytes());
        wire.extend_from_slice(&[5, 6]);

        let record = read_record(&mut wire.as_slice())
            .expect("read")
            .expect("a record");
        assert_eq!(record, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn an_empty_stream_is_a_clean_end() {
        let mut stream: &[u8] = &[];
        assert!(read_record(&mut stream).expect("read").is_none());
    }

    #[test]
    fn a_stream_ending_inside_a_header_is_an_error() {
        let mut stream: &[u8] = &[0x80, 0x00];
        assert!(matches!(read_record(&mut stream), Err(Error::Io(_))));
    }

    #[test]
    fn a_stream_ending_inside_a_body_is_an_error() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x8000_0008u32.to_be_bytes());
        wire.extend_from_slice(&[1, 2, 3, 4]);
        let mut stream = wire.as_slice();
        assert!(matches!(read_record(&mut stream), Err(Error::Io(_))));
    }

    #[test]
    fn a_record_between_fragments_that_ends_is_an_error() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x0000_0004u32.to_be_bytes());
        wire.extend_from_slice(&[1, 2, 3, 4]);
        let mut stream = wire.as_slice();

        assert!(matches!(read_record(&mut stream), Err(Error::Io(_))));
    }

    #[test]
    fn a_fragment_over_the_limit_is_refused_before_allocating() {
        // Only the header arrives; the claimed body is never read.
        let claimed = 0x8000_0000u32 | (MAX_RECORD_SIZE as u32 + 1);
        let mut wire = Vec::new();
        wire.extend_from_slice(&claimed.to_be_bytes());
        let mut stream = wire.as_slice();

        assert!(matches!(
            read_record(&mut stream),
            Err(Error::RecordTooLarge { .. })
        ));
    }

    #[test]
    fn fragments_that_add_up_over_the_limit_are_refused() {
        let mut wire = Vec::new();
        // A small first fragment, then a second that would overflow the limit.
        wire.extend_from_slice(&0x0000_0004u32.to_be_bytes());
        wire.extend_from_slice(&[1, 2, 3, 4]);
        wire.extend_from_slice(&(MAX_RECORD_SIZE as u32).to_be_bytes());
        let mut stream = wire.as_slice();

        let error = read_record(&mut stream).unwrap_err();
        assert!(matches!(error, Error::RecordTooLarge { .. }));
    }

    #[test]
    fn writing_a_large_payload_is_refused() {
        let payload = vec![0u8; MAX_RECORD_SIZE + 1];
        let mut sink = Vec::new();
        assert!(matches!(
            write_record(&mut sink, &payload),
            Err(Error::RecordTooLarge { .. })
        ));
        assert!(sink.is_empty());
    }

    #[test]
    #[should_panic(expected = "word-aligned")]
    fn an_unaligned_result_body_is_a_caller_bug() {
        let _ = accepted_success(1, &[0, 0, 0]);
    }

    #[test]
    fn record_round_trips_through_a_writer_and_a_reader() {
        let payload: Vec<u8> = (0..64u32).flat_map(u32::to_be_bytes).collect();
        let mut wire = Vec::new();
        write_record(&mut wire, &payload).expect("write");

        assert_eq!(&wire[..4], &[0x80, 0x00, 0x01, 0x00]);
        let record = read_record(&mut wire.as_slice())
            .expect("read")
            .expect("a record");
        assert_eq!(record, payload);
    }

    fn auth_sys_body(groups: usize, machine: &str) -> OpaqueAuth {
        OpaqueAuth {
            flavor: AUTH_SYS,
            body: {
                let mut body = Encoder::new();
                body.u32(0);
                body.string(machine);
                body.u32(1);
                body.u32(2);
                body.array_len(groups);
                for group in 0..groups {
                    body.u32(group as u32);
                }
                body.into_bytes()
            },
        }
    }

    #[test]
    fn auth_sys_boundaries_are_accepted() {
        let sixteen_groups = auth_sys_body(16, "h");
        assert_eq!(
            Credentials::decode(&sixteen_groups)
                .expect("decode")
                .groups
                .len(),
            16
        );

        let machine = "m".repeat(255);
        let max_machine = auth_sys_body(0, &machine);
        assert_eq!(
            Credentials::decode(&max_machine)
                .expect("decode")
                .machine
                .len(),
            255
        );
    }

    #[test]
    fn overlong_auth_sys_machine_is_refused() {
        let auth = auth_sys_body(0, &"m".repeat(256));
        assert!(matches!(
            Credentials::decode(&auth),
            Err(Error::Xdr(xdr::Error::TooLong))
        ));
    }

    #[test]
    #[should_panic(expected = "groups")]
    fn building_credentials_with_seventeen_groups_panics() {
        let _ = OpaqueAuth::auth_sys(1, 2, &[0; 17], "host");
    }

    #[test]
    #[should_panic(expected = "machine-name")]
    fn building_credentials_with_a_256_byte_machine_panics() {
        let _ = OpaqueAuth::auth_sys(1, 2, &[], &"m".repeat(256));
    }

    #[test]
    #[should_panic(expected = "accept_stat")]
    fn accepted_error_with_success_panics() {
        let _ = accepted_error(1, ACCEPT_SUCCESS);
    }

    #[test]
    #[should_panic(expected = "accept_stat")]
    fn accepted_error_with_prog_mismatch_panics() {
        let _ = accepted_error(1, ACCEPT_PROG_MISMATCH);
    }

    #[test]
    fn accepted_error_for_prog_unavail_has_no_extra_words() {
        let bytes = accepted_error(1, ACCEPT_PROG_UNAVAIL);
        assert_eq!(bytes.len(), 24);
        assert_eq!(&bytes[20..24], &ACCEPT_PROG_UNAVAIL.to_be_bytes());
    }

    #[test]
    fn a_zero_length_non_last_fragment_is_refused() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x0000_0000u32.to_be_bytes());
        let mut stream = wire.as_slice();
        assert!(matches!(read_record(&mut stream), Err(Error::Io(_))));
    }

    #[test]
    fn a_record_of_exactly_the_maximum_size_is_accepted() {
        let payload = vec![0x5au8; MAX_RECORD_SIZE];
        let mut wire = Vec::new();
        write_record(&mut wire, &payload).expect("write");
        let record = read_record(&mut wire.as_slice())
            .expect("read")
            .expect("record");
        assert_eq!(record.len(), MAX_RECORD_SIZE);
    }

    #[test]
    fn two_consecutive_records_leave_the_reader_at_the_second() {
        let mut wire = Vec::new();
        write_record(&mut wire, &[1, 2, 3, 4]).expect("first");
        write_record(&mut wire, &[5, 6]).expect("second");

        let mut stream = wire.as_slice();
        assert_eq!(
            read_record(&mut stream).expect("first").unwrap(),
            [1, 2, 3, 4]
        );
        assert_eq!(read_record(&mut stream).expect("second").unwrap(), [5, 6]);
        assert!(read_record(&mut stream).expect("eof").is_none());
    }

    #[test]
    fn failed_composite_decoders_leave_the_cursor_where_it_was() {
        // OpaqueAuth: flavour word decodes, body is over the limit.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&AUTH_SYS.to_be_bytes());
        bytes.extend_from_slice(&401u32.to_be_bytes());
        bytes.resize(bytes.len() + 404, 0);
        let mut decoder = Decoder::new(&bytes);
        assert!(OpaqueAuth::decode(&mut decoder).is_err());
        assert_eq!(decoder.pos(), 0);

        // Call header: xid, mtype, rpcvers decode, then a truncated cred.
        let mut call = Vec::new();
        for word in [7u32, MSG_CALL, RPC_VERSION, PROG_NFS] {
            call.extend_from_slice(&word.to_be_bytes());
        }
        let mut decoder = Decoder::new(&call);
        assert!(decode_call(&mut decoder).is_err());
        assert_eq!(decoder.pos(), 0);

        // Everything up to and including credentials decodes, then the
        // verifier's body length is over the limit.
        let mut call = Vec::new();
        for word in [7u32, MSG_CALL, RPC_VERSION, PROG_NFS, 4, 1] {
            call.extend_from_slice(&word.to_be_bytes());
        }
        call.extend_from_slice(&1000u32.to_be_bytes()); // cred flavor
        call.extend_from_slice(&0u32.to_be_bytes()); // cred length
        call.extend_from_slice(&0u32.to_be_bytes()); // verf flavor
        call.extend_from_slice(&401u32.to_be_bytes()); // verf length, too long
        let mut decoder = Decoder::new(&call);
        assert!(decode_call(&mut decoder).is_err());
        assert_eq!(decoder.pos(), 0);
    }

    #[test]
    #[should_panic(expected = "low <= high")]
    fn prog_mismatch_with_an_inverted_range_panics() {
        let _ = prog_mismatch(1, 4, 1);
    }

    #[test]
    #[should_panic(expected = "low <= high")]
    fn rpc_mismatch_with_an_inverted_range_panics() {
        let _ = rpc_mismatch(1, 3, 2);
    }
}
