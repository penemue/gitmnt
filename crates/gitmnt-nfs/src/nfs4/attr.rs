//! NFSv4.1 attribute bitmaps (`bitmap4`) and `fattr4` encoding.
//!
//! `bitmap4` is `uint32_t bitmap<>` (a length word followed by 32-bit words).
//! Per RFC 5661 §3.3.7, attribute number `b` is bit `b % 32` of word `b / 32`.
//!
//! Supported attributes and their encoding:
//! * `0 supported_attrs`: bitmap4 of this set;
//! * `1 type`: `nfs_ftype4` (`NF4REG=1`, `NF4DIR=2`, `NF4LNK=5`);
//! * `3 change`: `uint64` from `Attr::change`;
//! * `4 size`: `uint64` from `Attr::size`;
//! * `8 fsid`: `fsid4` `{ major = statfs.fsid, minor = 0 }`;
//! * `19 filehandle`: `nfs_fh4` opaque bytes (macOS mounts the root from GETATTR);
//! * `20 fileid`: `uint64` node id;
//! * `29 maxname`: `uint32` `statfs.name_max`;
//! * `33 mode`: `mode4` = `Attr::mode & 0o7777` (type bits excluded per RFC);
//! * `35 numlinks`: `uint32` `Attr::nlink`;
//! * `45 space_used`: `uint64` `Attr::size`;
//! * `47 time_access`: `nfstime4` from `mtime` (snapshot is immutable);
//! * `52 time_metadata`: `nfstime4` from `mtime` (immutable snapshot has no
//!   separate ctime);
//! * `53 time_modify`: `nfstime4` from `mtime`.

use gitmnt_core::Error as VfsError;
use gitmnt_core::{Attr, NodeId, NodeKind, StatFs};

use crate::xdr::{Decoder, Encoder, Error as XdrError};

use super::{
    FATTR_CHANGE, FATTR_FILEHANDLE, FATTR_FILEID, FATTR_FSID, FATTR_MAXNAME, FATTR_MODE,
    FATTR_NUMLINKS, FATTR_SIZE, FATTR_SPACE_USED, FATTR_SUPPORTED_ATTRS, FATTR_TIME_ACCESS,
    FATTR_TIME_METADATA, FATTR_TIME_MODIFY, FATTR_TYPE, NFS4ERR_IO, NFS4ERR_ISDIR,
    NFS4ERR_NAMETOOLONG, NFS4ERR_NOENT, NFS4ERR_NOTDIR, NFS4ERR_NOTSUPP, NFS4ERR_ROFS,
    NFS4ERR_STALE, NFS4ERR_WRONG_TYPE,
};

const NF4REG: u32 = 1;
const NF4DIR: u32 = 2;
const NF4LNK: u32 = 5;

/// Maximum number of words accepted in an incoming `bitmap4` (256 bits).
const MAX_BITMAP_WORDS: usize = 8;

/// Maps a `gitmnt_core::Error` to its `nfsstat4` status code (exhaustive).
pub(crate) fn vfs_status(err: VfsError) -> u32 {
    match err {
        VfsError::NotFound => NFS4ERR_NOENT,
        VfsError::NotDir => NFS4ERR_NOTDIR,
        VfsError::IsDir => NFS4ERR_ISDIR,
        VfsError::NotSymlink => NFS4ERR_WRONG_TYPE,
        VfsError::NameTooLong => NFS4ERR_NAMETOOLONG,
        VfsError::ReadOnly => NFS4ERR_ROFS,
        VfsError::Stale => NFS4ERR_STALE,
        VfsError::NotSupported => NFS4ERR_NOTSUPP,
        VfsError::Io => NFS4ERR_IO,
    }
}

/// Decodes a `bitmap4`, keeping the first 8 words (256 bits) and consuming
/// and discarding higher words without allocating for them. Restores cursor
/// on failure.
pub(crate) fn decode_bitmap(dec: &mut Decoder<'_>) -> Result<Vec<u32>, XdrError> {
    let checkpoint = dec.clone();
    let result = (|| {
        let count = dec.u32()?;
        // Count exceeding the remaining bytes is malformed XDR: fail before looping.
        if u64::from(count) > (dec.remaining() / 4) as u64 {
            return Err(XdrError::TooLong);
        }
        let keep = usize::try_from(count)
            .unwrap_or(MAX_BITMAP_WORDS)
            .min(MAX_BITMAP_WORDS);
        let mut words = Vec::with_capacity(keep);
        for i in 0..count {
            let w = dec.u32()?;
            if (i as usize) < MAX_BITMAP_WORDS {
                words.push(w);
            }
        }
        Ok(words)
    })();
    if result.is_err() {
        *dec = checkpoint;
    }
    result
}

/// Writes a `bitmap4` with trailing zero words removed.
pub(crate) fn encode_bitmap(enc: &mut Encoder, words: &[u32]) {
    let len = trimmed_len(words);
    enc.array_len(len);
    for word in &words[..len] {
        enc.u32(*word);
    }
}

fn trimmed_len(words: &[u32]) -> usize {
    let mut len = words.len();
    while len > 0 && words[len - 1] == 0 {
        len -= 1;
    }
    len
}

/// Normalises a bitmap by dropping trailing zero words.
pub(crate) fn trim_bitmap(words: &[u32]) -> Vec<u32> {
    words[..trimmed_len(words)].to_vec()
}

fn word_index(bit: u32) -> usize {
    (bit / 32) as usize
}

fn mask_for(bit: u32) -> u32 {
    // RFC 5661 bitmap4 is uint32_t[]; bit n sits at (n % 32) of that integer.
    1u32 << (bit % 32)
}

/// Sets attribute `bit` in `words`, growing `words` as needed.
pub(crate) fn bitmap_set(words: &mut Vec<u32>, bit: u32) {
    let idx = word_index(bit);
    if words.len() <= idx {
        words.resize(idx + 1, 0);
    }
    words[idx] |= mask_for(bit);
}

fn bitmap_get(words: &[u32], bit: u32) -> bool {
    words
        .get(word_index(bit))
        .is_some_and(|word| word & mask_for(bit) != 0)
}

/// Intersects two bitmaps (result trimmed of trailing zero words).
pub(crate) fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let n = a.len().min(b.len());
    let mut out: Vec<u32> = a[..n].iter().zip(&b[..n]).map(|(x, y)| x & y).collect();
    let len = trimmed_len(&out);
    out.truncate(len);
    out
}

fn supported_words() -> Vec<u32> {
    let mut words = Vec::new();
    for bit in [
        FATTR_SUPPORTED_ATTRS,
        FATTR_TYPE,
        FATTR_CHANGE,
        FATTR_SIZE,
        FATTR_FSID,
        FATTR_FILEHANDLE,
        FATTR_FILEID,
        FATTR_MAXNAME,
        FATTR_MODE,
        FATTR_NUMLINKS,
        FATTR_SPACE_USED,
        FATTR_TIME_ACCESS,
        FATTR_TIME_METADATA,
        FATTR_TIME_MODIFY,
    ] {
        bitmap_set(&mut words, bit);
    }
    words
}

/// Returns the bitmap of all attributes this server can encode.
pub(crate) fn supported_bitmap() -> Vec<u32> {
    supported_words()
}

/// Validates that `bytes` is a canonical-length XDR encoding of the attribute
/// values for `mask` (all bits must be in our supported set), with no leftover
/// bytes and no truncation.
pub(crate) fn validate_attr_values(mask: &[u32], bytes: &[u8]) -> bool {
    if intersect(mask, &supported_words()) != trim_bitmap(mask) {
        return false;
    }
    let mut dec = Decoder::new(bytes);
    let mut ok = true;
    for bit in 0..=FATTR_TIME_MODIFY {
        if !bitmap_get(mask, bit) {
            continue;
        }
        let res: Result<(), XdrError> = match bit {
            FATTR_SUPPORTED_ATTRS => decode_bitmap(&mut dec).map(|_| ()),
            FATTR_TYPE | FATTR_MAXNAME | FATTR_MODE | FATTR_NUMLINKS => dec.u32().map(|_| ()),
            FATTR_CHANGE | FATTR_SIZE | FATTR_FILEID | FATTR_SPACE_USED => dec.u64().map(|_| ()),
            FATTR_FSID => dec.u64().and_then(|_| dec.u64()).map(|_| ()),
            FATTR_FILEHANDLE => dec.bytes_max(128).map(|_| ()),
            FATTR_TIME_ACCESS | FATTR_TIME_METADATA | FATTR_TIME_MODIFY => {
                dec.i64().and_then(|_| dec.u32()).map(|_| ())
            }
            _ => Ok(()),
        };
        if res.is_err() {
            ok = false;
            break;
        }
    }
    ok && dec.finish().is_ok()
}

/// Encodes the attribute value bytes for `mask` (already intersected with
/// supported attributes), in ascending attribute-number order.
pub(crate) fn encode_attr_values(
    node: NodeId,
    attr: &Attr,
    statfs: &StatFs,
    mask: &[u32],
    filehandle: &[u8],
) -> Vec<u8> {
    let mut vals = Encoder::new();
    for bit in 0..=FATTR_TIME_MODIFY {
        if !bitmap_get(mask, bit) {
            continue;
        }
        match bit {
            FATTR_SUPPORTED_ATTRS => encode_bitmap(&mut vals, &supported_words()),
            FATTR_TYPE => vals.u32(match attr.kind {
                NodeKind::File => NF4REG,
                NodeKind::Dir => NF4DIR,
                NodeKind::Symlink => NF4LNK,
            }),
            FATTR_CHANGE => vals.u64(attr.change),
            FATTR_SIZE => vals.u64(attr.size),
            FATTR_FSID => {
                vals.u64(statfs.fsid);
                vals.u64(0);
            }
            FATTR_FILEHANDLE => vals.bytes(filehandle),
            FATTR_FILEID => vals.u64(node),
            FATTR_MAXNAME => vals.u32(statfs.name_max),
            FATTR_MODE => vals.u32(attr.mode & 0o7777),
            FATTR_NUMLINKS => vals.u32(attr.nlink),
            FATTR_SPACE_USED => vals.u64(attr.size),
            FATTR_TIME_ACCESS | FATTR_TIME_METADATA | FATTR_TIME_MODIFY => {
                vals.i64(attr.mtime.secs);
                vals.u32(attr.mtime.nanos);
            }
            _ => {}
        }
    }
    vals.into_bytes()
}

/// Writes a complete `fattr4` (`attrmask` + `attr_vals` opaque) for `node`/`attr`.
///
/// Intentional GETATTR/READDIR attribute tolerance policy: `attrmask` returned
/// to the client is the intersection of `request` and `supported_words()`, and
/// `attr_vals` contains values **only** for the bits present in that returned
/// `attrmask` (in ascending attribute order). Unsupported bits requested by
/// the client (e.g. ACL or bits above bit 63) are silently omitted rather than
/// rejected with `NFS4ERR_ATTRNOTSUPP`. Real-world clients — notably the macOS
/// NFS client — routinely send broad attribute masks including attributes the
/// server does not implement; failing those masks breaks mount/`ls`, whereas
/// the client inspects the returned `attrmask` and uses only the attributes
/// actually returned (never reading values for bits outside it). Emitting
/// values for bits absent from `attrmask` is never allowed. Contrast with
/// VERIFY/NVERIFY, which explicitly fail with `NFS4ERR_ATTRNOTSUPP` because
/// they compare values for the exact mask requested by the client.
/// See also the "Attributes and client caching" section in
/// `docs/architecture.md`.
pub(crate) fn write_fattr(
    enc: &mut Encoder,
    node: NodeId,
    attr: &Attr,
    statfs: &StatFs,
    request: &[u32],
    filehandle: &[u8],
) {
    let mask = intersect(request, &supported_words());
    encode_bitmap(enc, &mask);
    let values = encode_attr_values(node, attr, statfs, &mask, filehandle);
    enc.bytes(&values);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_bitmap_rejects_count_exceeding_input_and_restores_cursor() {
        let mut enc = Encoder::new();
        enc.u32(5);
        enc.u32(0xaaaa);
        enc.u32(0xbbbb);
        let bytes = enc.into_bytes();
        let mut dec = Decoder::new(&bytes);

        assert_eq!(decode_bitmap(&mut dec), Err(XdrError::TooLong));
        assert_eq!(dec.pos(), 0);
        assert_eq!(dec.u32(), Ok(5));
    }

    #[test]
    fn decode_bitmap_truncates_to_max_words_and_consumes_all() {
        let mut enc = Encoder::new();
        enc.u32(10);
        for i in 0..10u32 {
            enc.u32(0x100 + i);
        }
        enc.u32(0xdead_beef);
        let bytes = enc.into_bytes();
        let mut dec = Decoder::new(&bytes);

        let words = decode_bitmap(&mut dec).unwrap();
        assert_eq!(words, (0..8u32).map(|i| 0x100 + i).collect::<Vec<_>>());
        assert_eq!(dec.u32(), Ok(0xdead_beef));
    }

    #[test]
    fn decode_bitmap_handles_empty_and_regular_bitmaps() {
        let mut enc = Encoder::new();
        enc.u32(0);
        enc.u32(2);
        enc.u32(0);
        enc.u32(0x8000_0001);
        let bytes = enc.into_bytes();
        let mut dec = Decoder::new(&bytes);

        assert_eq!(decode_bitmap(&mut dec).unwrap(), Vec::<u32>::new());
        assert_eq!(decode_bitmap(&mut dec).unwrap(), vec![0, 0x8000_0001]);
    }

    #[test]
    fn write_fattr_only_unsupported_bits_emits_empty_mask_and_values() {
        use gitmnt_core::Vfs;

        let vfs = gitmnt_core::testing::MemVfs::new();
        let attr = vfs.getattr(gitmnt_core::ROOT).unwrap();
        let statfs = vfs.statfs();
        // Bit 12 (ACL, unsupported in word 0) and bit 62 (word 1, above supported set).
        let request = vec![1u32 << 12, 1u32 << (62 - 32)];

        let mut enc = Encoder::new();
        write_fattr(&mut enc, gitmnt_core::ROOT, &attr, &statfs, &request, b"fh");
        let bytes = enc.into_bytes();
        let mut dec = Decoder::new(&bytes);
        let mask = decode_bitmap(&mut dec).unwrap();
        let vals = dec.bytes().unwrap();
        assert!(mask.is_empty(), "attrmask must have 0 words: {mask:?}");
        assert!(vals.is_empty(), "attr_vals must be empty");
        assert!(dec.is_empty());
    }
}
