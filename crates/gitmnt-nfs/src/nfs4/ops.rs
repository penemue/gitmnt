//! XDR argument decoders for NFSv4.1 operations.
//!
//! Every composite decoder here restores `dec` to its starting cursor when
//! returning `Err`, preserving the `Decoder` contract.

use crate::xdr::{Decoder, Error as XdrError};

use super::attr::decode_bitmap;
use super::session::{ChannelAttrs, decode_channel_attrs};

/// Decoded `stateid4` (`seqid` + fixed 12-byte `other`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct StateId {
    pub(crate) seqid: u32,
    pub(crate) other: [u8; 12],
}

fn checkpointed<T>(
    dec: &mut Decoder<'_>,
    f: impl FnOnce(&mut Decoder<'_>) -> Result<T, XdrError>,
) -> Result<T, XdrError> {
    let checkpoint = dec.clone();
    let result = f(dec);
    if result.is_err() {
        *dec = checkpoint;
    }
    result
}

/// Decodes `stateid4` (16 fixed bytes, no length prefix).
pub(crate) fn decode_stateid(dec: &mut Decoder<'_>) -> Result<StateId, XdrError> {
    checkpointed(dec, |dec| {
        let seqid = dec.u32()?;
        let raw = dec.fixed(12)?;
        let mut other = [0u8; 12];
        other.copy_from_slice(raw);
        Ok(StateId { seqid, other })
    })
}

/// Reads a `component4` (`utf8str_cs`) bounded to 1024 bytes (RFC opaque limit).
pub(crate) fn decode_component<'a>(dec: &mut Decoder<'a>) -> Result<&'a [u8], XdrError> {
    dec.bytes_max(1024)
}

#[derive(Debug)]
pub(crate) struct ReadArgs {
    pub(crate) offset: u64,
    pub(crate) count: u32,
}

pub(crate) fn decode_read_args(dec: &mut Decoder<'_>) -> Result<ReadArgs, XdrError> {
    checkpointed(dec, |dec| {
        decode_stateid(dec)?;
        Ok(ReadArgs {
            offset: dec.u64()?,
            count: dec.u32()?,
        })
    })
}

#[derive(Debug)]
pub(crate) struct ReaddirArgs {
    pub(crate) cookie: u64,
    pub(crate) cookieverf: [u8; 8],
    pub(crate) dircount: u32,
    pub(crate) maxcount: u32,
    pub(crate) attr_request: Vec<u32>,
}

pub(crate) fn decode_readdir_args(dec: &mut Decoder<'_>) -> Result<ReaddirArgs, XdrError> {
    checkpointed(dec, |dec| {
        let cookie = dec.u64()?;
        let raw_v = dec.fixed(8)?;
        let mut cookieverf = [0u8; 8];
        cookieverf.copy_from_slice(raw_v);
        let dircount = dec.u32()?;
        let maxcount = dec.u32()?;
        let attr_request = decode_bitmap(dec)?;
        Ok(ReaddirArgs {
            cookie,
            cookieverf,
            dircount,
            maxcount,
            attr_request,
        })
    })
}

#[derive(Debug)]
pub(crate) enum OpenTarget {
    Name(Vec<u8>),
    CurrentFh,
}

#[derive(Debug)]
pub(crate) struct OpenArgs {
    pub(crate) share_access: u32,
    pub(crate) create: bool,
    pub(crate) target: OpenTarget,
}

#[derive(Debug)]
pub(crate) enum OpenDecodeError {
    Xdr,
    UnsupportedClaim,
}

fn decode_createhow(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    // createhow4: createmode4 mode; UNCHECKED4=0, GUARDED4=1, EXCLUSIVE4=2, EXCLUSIVE4_1=3.
    let mode = dec.u32()?;
    match mode {
        0 | 1 => {
            decode_fattr_raw(dec)?;
        }
        2 => {
            dec.fixed(8)?;
        }
        3 => {
            dec.fixed(8)?;
            decode_fattr_raw(dec)?;
        }
        _ => return Err(XdrError::InvalidBool),
    }
    Ok(())
}

pub(crate) fn decode_open_args(dec: &mut Decoder<'_>) -> Result<OpenArgs, OpenDecodeError> {
    let checkpoint = dec.clone();
    let result = (|| {
        let _seqid = dec.u32().map_err(|_| OpenDecodeError::Xdr)?;
        let share_access = dec.u32().map_err(|_| OpenDecodeError::Xdr)?;
        let _share_deny = dec.u32().map_err(|_| OpenDecodeError::Xdr)?;
        // open_owner4: clientid4 + owner<1024> (clientid ignored per RFC 18.16.3).
        let _owner_clientid = dec.u64().map_err(|_| OpenDecodeError::Xdr)?;
        let _owner = dec.bytes_max(1024).map_err(|_| OpenDecodeError::Xdr)?;
        let opentype = dec.u32().map_err(|_| OpenDecodeError::Xdr)?;
        let create = match opentype {
            0 => false,
            1 => {
                decode_createhow(dec).map_err(|_| OpenDecodeError::Xdr)?;
                true
            }
            _ => return Err(OpenDecodeError::Xdr),
        };
        let claim = dec.u32().map_err(|_| OpenDecodeError::Xdr)?;
        let target = match claim {
            0 => {
                let raw = decode_component(dec).map_err(|_| OpenDecodeError::Xdr)?;
                OpenTarget::Name(raw.to_vec())
            }
            4 => OpenTarget::CurrentFh,
            _ => return Err(OpenDecodeError::UnsupportedClaim),
        };
        Ok(OpenArgs {
            share_access,
            create,
            target,
        })
    })();
    if result.is_err() {
        *dec = checkpoint;
    }
    result
}

pub(crate) struct ExchangeIdArgs {
    pub(crate) owner_id: Vec<u8>,
    pub(crate) verifier: [u8; 8],
    pub(crate) flags: u32,
}

pub(crate) enum ExchangeIdError {
    Xdr,
    UnsupportedProtect,
}

pub(crate) fn decode_exchange_id_args(
    dec: &mut Decoder<'_>,
) -> Result<ExchangeIdArgs, ExchangeIdError> {
    let checkpoint = dec.clone();
    let result = (|| {
        let v = dec.fixed(8).map_err(|_| ExchangeIdError::Xdr)?;
        let mut verifier = [0u8; 8];
        verifier.copy_from_slice(v);
        let owner_id = dec.bytes_max(1024).map_err(|_| ExchangeIdError::Xdr)?;
        let flags = dec.u32().map_err(|_| ExchangeIdError::Xdr)?;
        let how = dec.u32().map_err(|_| ExchangeIdError::Xdr)?;
        if how != 0 {
            return Err(ExchangeIdError::UnsupportedProtect);
        }
        let count = dec.array_len(1).map_err(|_| ExchangeIdError::Xdr)?;
        for _ in 0..count {
            let _domain = dec.bytes_max(1024).map_err(|_| ExchangeIdError::Xdr)?;
            let _name = dec.bytes_max(1024).map_err(|_| ExchangeIdError::Xdr)?;
            let _seconds = dec.i64().map_err(|_| ExchangeIdError::Xdr)?;
            let _nseconds = dec.u32().map_err(|_| ExchangeIdError::Xdr)?;
        }
        Ok(ExchangeIdArgs {
            owner_id: owner_id.to_vec(),
            verifier,
            flags,
        })
    })();
    if result.is_err() {
        *dec = checkpoint;
    }
    result
}

pub(crate) struct CreateSessionArgs {
    pub(crate) clientid: u64,
    pub(crate) sequence: u32,
    pub(crate) flags: u32,
    pub(crate) fore_attrs: ChannelAttrs,
    pub(crate) back_attrs: ChannelAttrs,
}

pub(crate) enum CreateSessionError {
    Xdr,
    UnsupportedCallbackAuth,
}

pub(crate) fn decode_create_session_args(
    dec: &mut Decoder<'_>,
) -> Result<CreateSessionArgs, CreateSessionError> {
    let checkpoint = dec.clone();
    let result = (|| {
        let clientid = dec.u64().map_err(|_| CreateSessionError::Xdr)?;
        let sequence = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
        let flags = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
        let fore_attrs = decode_channel_attrs(dec).map_err(|_| CreateSessionError::Xdr)?;
        let back_attrs = decode_channel_attrs(dec).map_err(|_| CreateSessionError::Xdr)?;
        let _cb_program = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
        let sec_count = dec.array_len(64).map_err(|_| CreateSessionError::Xdr)?;
        for _ in 0..sec_count {
            let flavor = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
            match flavor {
                0 => {}
                1 => {
                    let _stamp = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
                    let _machine = dec.bytes_max(255).map_err(|_| CreateSessionError::Xdr)?;
                    let _uid = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
                    let _gid = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
                    let gids = dec.array_len(16).map_err(|_| CreateSessionError::Xdr)?;
                    for _ in 0..gids {
                        let _g = dec.u32().map_err(|_| CreateSessionError::Xdr)?;
                    }
                }
                _ => return Err(CreateSessionError::UnsupportedCallbackAuth),
            }
        }
        Ok(CreateSessionArgs {
            clientid,
            sequence,
            flags,
            fore_attrs,
            back_attrs,
        })
    })();
    if result.is_err() {
        *dec = checkpoint;
    }
    result
}

pub(crate) struct SequenceArgs {
    pub(crate) sessionid: [u8; 16],
    pub(crate) seqid: u32,
    pub(crate) slotid: u32,
    pub(crate) highest_slotid: u32,
    pub(crate) cachethis: bool,
}

pub(crate) fn decode_sequence_args(dec: &mut Decoder<'_>) -> Result<SequenceArgs, XdrError> {
    checkpointed(dec, |dec| {
        let raw = dec.fixed(16)?;
        let mut sessionid = [0u8; 16];
        sessionid.copy_from_slice(raw);
        let seqid = dec.u32()?;
        let slotid = dec.u32()?;
        let highest_slotid = dec.u32()?;
        let cachethis = dec.bool()?;
        Ok(SequenceArgs {
            sessionid,
            seqid,
            slotid,
            highest_slotid,
            cachethis,
        })
    })
}

pub(crate) fn decode_fattr_raw(dec: &mut Decoder<'_>) -> Result<(Vec<u32>, Vec<u8>), XdrError> {
    checkpointed(dec, |dec| {
        let mask = decode_bitmap(dec)?;
        let vals = dec.bytes_max(1 << 20)?;
        Ok((mask, vals.to_vec()))
    })
}

// Simple arg decoders for mutating ops (used to detect BADXDR before ROFS).
pub(crate) fn decode_commit_args(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    checkpointed(dec, |dec| {
        let _offset = dec.u64()?;
        let _count = dec.u32()?;
        Ok(())
    })
}

pub(crate) fn decode_create_args(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    checkpointed(dec, |dec| {
        let ftype = dec.u32()?;
        match ftype {
            5 => {
                let _linkdata = dec.bytes_max(1024)?;
            }
            3 | 4 => {
                let _specdata = dec.fixed(8)?;
            }
            _ => {}
        }
        let _objname = decode_component(dec)?;
        decode_fattr_raw(dec)?;
        Ok(())
    })
}

pub(crate) fn decode_link_args(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    checkpointed(dec, |dec| {
        let _newname = decode_component(dec)?;
        Ok(())
    })
}

pub(crate) fn decode_remove_args(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    checkpointed(dec, |dec| {
        let _target = decode_component(dec)?;
        Ok(())
    })
}

pub(crate) fn decode_rename_args(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    checkpointed(dec, |dec| {
        let _old = decode_component(dec)?;
        let _new = decode_component(dec)?;
        Ok(())
    })
}

pub(crate) fn decode_write_args(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    checkpointed(dec, |dec| {
        decode_stateid(dec)?;
        let _offset = dec.u64()?;
        let _stable = dec.u32()?;
        let _data = dec.bytes()?;
        Ok(())
    })
}

pub(crate) fn decode_layoutcommit_args(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    checkpointed(dec, |dec| {
        let _offset = dec.u64()?;
        let _length = dec.u64()?;
        let _reclaim = dec.bool()?;
        decode_stateid(dec)?;
        if dec.bool()? {
            let _off = dec.u64()?;
        }
        if dec.bool()? {
            let _sec = dec.i64()?;
            let _nsec = dec.u32()?;
        }
        let _lou_type = dec.u32()?;
        let _lou_body = dec.bytes()?;
        Ok(())
    })
}

#[cfg(test)]
mod cursor_tests {
    use super::*;
    use crate::xdr::Encoder;

    #[test]
    fn composite_decoders_restore_cursor_on_error() {
        let mut enc = Encoder::new();
        enc.u32(2);
        enc.u32(1);
        let bytes = enc.into_bytes();
        let mut dec = Decoder::new(&bytes);
        assert!(decode_bitmap(&mut dec).is_err());
        assert_eq!(dec.pos(), 0);

        let mut dec2 = Decoder::new(&bytes[..5]);
        assert!(decode_stateid(&mut dec2).is_err());
        assert_eq!(dec2.pos(), 0);

        let mut seq = Encoder::new();
        seq.fixed(&[1u8; 16]);
        seq.u32(1);
        seq.u32(0);
        seq.u32(0);
        seq.u32(2);
        let sb = seq.into_bytes();
        let mut sdec = Decoder::new(&sb);
        assert!(decode_sequence_args(&mut sdec).is_err());
        assert_eq!(sdec.pos(), 0);
    }
}
