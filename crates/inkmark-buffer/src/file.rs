use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ropey::{Rope, RopeBuilder};

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// Maximum file size `Document::open` will read into memory (64 MiB).
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Line-ending style written on save. The buffer itself always holds `\n`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineEnding {
    #[default]
    Lf,
    CrLf,
}

impl LineEnding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
        }
    }
}

/// On-disk encoding details we preserve across a load/save round trip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoding {
    pub line_ending: LineEnding,
    pub bom: bool,
}

#[derive(Debug)]
pub enum OpenError {
    Io(io::Error),
    /// The file isn't UTF-8; `offset` is the first bad byte (after any BOM).
    InvalidUtf8 {
        offset: usize,
    },
    /// The file contains a NUL byte (`0x00`), so it looks like binary data.
    Binary {
        offset: usize,
    },
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::InvalidUtf8 { offset } => {
                write!(f, "not valid UTF-8 (first bad byte at offset {offset})")
            }
            Self::Binary { offset } => {
                write!(
                    f,
                    "appears to be a binary file (NUL byte at offset {offset})"
                )
            }
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::InvalidUtf8 { .. } | Self::Binary { .. } => None,
        }
    }
}

impl From<io::Error> for OpenError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn count_lf(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b == b'\n').count()
}

/// Checks `raw` for NUL bytes and counts CRLF vs bare LF line endings,
/// returning `(crlf, lf, first_crlf_offset)`.
fn scan_content(raw: &[u8]) -> Result<(usize, usize, Option<usize>), OpenError> {
    if let Some(offset) = raw.iter().position(|&b| b == 0) {
        return Err(OpenError::Binary { offset });
    }
    let total_lf = count_lf(raw);
    let mut crlf = 0usize;
    let mut first_crlf = None;
    let mut pos = 0usize;
    while let Some(rel) = raw[pos..].iter().position(|&b| b == b'\r') {
        let idx = pos + rel;
        if idx + 1 < raw.len() && raw[idx + 1] == b'\n' {
            if first_crlf.is_none() {
                first_crlf = Some(idx);
            }
            crlf += 1;
            pos = idx + 2;
        } else {
            pos = idx + 1;
        }
    }
    Ok((crlf, total_lf - crlf, first_crlf))
}

/// Strips any leading BOM (`start == 3`) and collapses every `\r\n` to `\n` in
/// place in a single forward pass without allocating a second buffer.
fn compact_bom_and_crlf(bytes: &mut Vec<u8>, start: usize, first_crlf: Option<usize>) {
    let len = bytes.len();
    let Some(first_rel) = first_crlf else {
        if start > 0 {
            bytes.copy_within(start.., 0);
            bytes.truncate(len - start);
        }
        return;
    };

    let (mut write, mut read) = if start == 0 {
        (first_rel, first_rel + 1)
    } else {
        bytes.copy_within(start..start + first_rel, 0);
        (first_rel, start + first_rel + 1)
    };

    while read < len {
        let mut scan = read;
        let run_end = loop {
            match bytes[scan..].iter().position(|&b| b == b'\r') {
                Some(rel) => {
                    let idx = scan + rel;
                    if idx + 1 < len && bytes[idx + 1] == b'\n' {
                        break idx;
                    }
                    scan = idx + 1;
                }
                None => break len,
            }
        };
        if run_end > read {
            bytes.copy_within(read..run_end, write);
            write += run_end - read;
        }
        if run_end < len {
            read = run_end + 1;
        } else {
            break;
        }
    }
    bytes.truncate(write);
}

/// Splits file bytes into LF-normalized text plus the encoding to write back.
///
/// The line ending is the majority style; a mixed file is saved with that
/// style throughout. Lone `\r` is left as text. Normalization happens in place
/// inside `bytes` without allocating a second full-file copy.
pub fn decode(mut bytes: Vec<u8>) -> Result<(String, Encoding), OpenError> {
    let bom = bytes.starts_with(BOM);
    if !bom {
        let text = String::from_utf8(bytes).map_err(|e| OpenError::InvalidUtf8 {
            offset: e.utf8_error().valid_up_to(),
        })?;
        let (crlf, lf, first_crlf) = scan_content(text.as_bytes())?;
        let line_ending = if crlf > lf {
            LineEnding::CrLf
        } else {
            LineEnding::Lf
        };
        if crlf == 0 {
            return Ok((text, Encoding { line_ending, bom }));
        }
        let mut bytes = text.into_bytes();
        compact_bom_and_crlf(&mut bytes, 0, first_crlf);
        let text = String::from_utf8(bytes).expect("stripping CR before LF preserves valid UTF-8");
        return Ok((text, Encoding { line_ending, bom }));
    }

    let start = BOM.len();
    let content = std::str::from_utf8(&bytes[start..]).map_err(|e| OpenError::InvalidUtf8 {
        offset: e.valid_up_to(),
    })?;
    let (crlf, lf, first_crlf) = scan_content(content.as_bytes())?;
    let line_ending = if crlf > lf {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };
    compact_bom_and_crlf(&mut bytes, start, first_crlf);
    let text = String::from_utf8(bytes)
        .expect("stripping UTF-8 BOM and CR before LF preserves valid UTF-8");
    Ok((text, Encoding { line_ending, bom }))
}

fn append_normalized_chunk(
    builder: &mut RopeBuilder,
    mut chunk: &str,
    pending_cr: &mut bool,
    crlf: &mut usize,
    lf: &mut usize,
) {
    if *pending_cr {
        *pending_cr = false;
        if let Some(rest) = chunk.strip_prefix('\n') {
            *crlf += 1;
            builder.append("\n");
            chunk = rest;
        } else {
            builder.append("\r");
        }
    }
    if chunk.is_empty() {
        return;
    }
    if let Some(without_cr) = chunk.strip_suffix('\r') {
        *pending_cr = true;
        chunk = without_cr;
    }
    if chunk.is_empty() {
        return;
    }

    let bytes = chunk.as_bytes();
    let total_lf = count_lf(bytes);
    let Some(first_cr) = bytes.iter().position(|&b| b == b'\r') else {
        *lf += total_lf;
        builder.append(chunk);
        return;
    };

    let mut chunk_crlf = 0usize;
    let mut seg_start = 0usize;
    let mut scan = first_cr;
    loop {
        if scan + 1 < bytes.len() && bytes[scan + 1] == b'\n' {
            if scan > seg_start {
                builder.append(&chunk[seg_start..scan]);
            }
            chunk_crlf += 1;
            seg_start = scan + 1;
            scan += 2;
        } else {
            scan += 1;
        }
        match bytes[scan..].iter().position(|&b| b == b'\r') {
            Some(rel) => scan += rel,
            None => break,
        }
    }
    if seg_start < bytes.len() {
        builder.append(&chunk[seg_start..]);
    }
    *crlf += chunk_crlf;
    *lf += total_lf - chunk_crlf;
}

/// Streams `reader` (at most `max_bytes`) into a [`Rope`] in fixed chunks,
/// avoiding full-file intermediate buffers, BOM memmoves, and CRLF copies.
fn decode_reader_to_rope(
    mut reader: impl Read,
    max_bytes: u64,
) -> Result<(Rope, Encoding), OpenError> {
    const CHUNK_BYTES: usize = 64 * 1024;
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut filled = 0usize;
    let mut total_read = 0u64;
    let mut checked_bom = false;
    let mut bom = false;
    let mut bom_pending = false;

    let mut builder = Some(RopeBuilder::new());
    let mut content_offset = 0usize;
    let mut first_nul: Option<usize> = None;
    let mut crlf = 0usize;
    let mut lf = 0usize;
    let mut pending_cr = false;
    let mut eof = false;

    loop {
        if !eof {
            let remaining = max_bytes.saturating_add(1).saturating_sub(total_read);
            let max_step = usize::try_from(remaining).unwrap_or(usize::MAX);
            let to_read = (buf.len() - filled).min(max_step);
            if to_read > 0 {
                let n = match reader.read(&mut buf[filled..filled + to_read]) {
                    Ok(0) => {
                        eof = true;
                        0
                    }
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(OpenError::Io(e)),
                };
                total_read += n as u64;
                if total_read > max_bytes {
                    return Err(OpenError::Io(too_large_error(max_bytes)));
                }
                filled += n;
            }
        }

        if !checked_bom {
            if filled < BOM.len() && !eof {
                continue;
            }
            checked_bom = true;
            bom = buf[..filled].starts_with(BOM);
            bom_pending = bom;
        }

        let start = if bom_pending {
            bom_pending = false;
            BOM.len()
        } else {
            0
        };

        let slice = &buf[start..filled];
        if slice.is_empty() {
            if eof {
                break;
            }
            filled = 0;
            continue;
        }

        let (chunk, valid_len) = match std::str::from_utf8(slice) {
            Ok(s) => (s, s.len()),
            Err(e) => {
                let valid = e.valid_up_to();
                if e.error_len().is_some() || eof {
                    return Err(OpenError::InvalidUtf8 {
                        offset: content_offset + valid,
                    });
                }
                let s = std::str::from_utf8(&slice[..valid]).expect("prefix validated above");
                (s, valid)
            }
        };

        if valid_len > 0 {
            if first_nul.is_none()
                && let Some(pos) = chunk.as_bytes().iter().position(|&b| b == 0)
            {
                first_nul = Some(content_offset + pos);
                // Drop the builder so a binary file does not keep rope memory
                // while we finish UTF-8 validation to preserve error precedence.
                builder = None;
            }
            content_offset += valid_len;

            if let Some(b) = builder.as_mut() {
                append_normalized_chunk(b, chunk, &mut pending_cr, &mut crlf, &mut lf);
            }
        }

        let consumed = start + valid_len;
        let leftover = filled - consumed;
        if leftover > 0 {
            buf.copy_within(consumed..filled, 0);
        }
        filled = leftover;

        if eof && filled == 0 {
            break;
        }
    }

    if let Some(offset) = first_nul {
        return Err(OpenError::Binary { offset });
    }

    let mut builder = builder.expect("builder only cleared when first_nul is Some");
    if pending_cr {
        builder.append("\r");
    }
    let line_ending = if crlf > lf {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };
    Ok((builder.finish(), Encoding { line_ending, bom }))
}

/// Writes `rope` with `encoding` applied.
pub fn encode(rope: &Rope, encoding: Encoding, out: &mut impl Write) -> io::Result<()> {
    if encoding.bom {
        out.write_all(BOM)?;
    }
    let newline = encoding.line_ending.as_str();
    for chunk in rope.chunks() {
        if encoding.line_ending == LineEnding::Lf {
            out.write_all(chunk.as_bytes())?;
            continue;
        }
        let mut lines = chunk.split('\n');
        if let Some(first) = lines.next() {
            out.write_all(first.as_bytes())?;
        }
        for line in lines {
            out.write_all(newline.as_bytes())?;
            out.write_all(line.as_bytes())?;
        }
    }
    Ok(())
}

/// What we last saw on disk, to notice changes made by other programs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskStamp {
    pub modified: SystemTime,
    pub len: u64,
    /// Which file this is (device, inode): replacing it, as an atomic save
    /// by another program does, gives a new inode.
    pub file_id: (u64, u64),
    /// Status-change time. Every write sets it, and unlike mtime it can't
    /// be set back, so a same-length rewrite that restores mtime still
    /// shows up.
    pub changed: (i64, i64),
}

impl DiskStamp {
    pub fn of(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        Self::from_metadata(&meta)
    }

    pub(crate) fn from_metadata(meta: &fs::Metadata) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;

        Ok(Self {
            modified: meta.modified()?,
            len: meta.len(),
            file_id: (meta.dev(), meta.ino()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

fn open_regular_file(path: &Path, max_bytes: u64) -> io::Result<(File, DiskStamp, u64)> {
    use std::os::unix::fs::OpenOptionsExt;

    // Pre-check avoids open(2) side effects on device nodes while the post-open
    // `fstat` below closes any TOCTOU path swap.
    check_regular_metadata(&fs::metadata(path)?, max_bytes)?;

    let flags = (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY).bits() as i32;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    let meta = file.metadata()?;
    check_regular_metadata(&meta, max_bytes)?;

    // Clear O_NONBLOCK once we know the fd is a regular file so FUSE mounts
    // that honor O_NONBLOCK on reads don't surface EAGAIN to `read_to_end`.
    if let Ok(cur) = rustix::fs::fcntl_getfl(&file) {
        let _ = rustix::fs::fcntl_setfl(&file, cur.difference(rustix::fs::OFlags::NONBLOCK));
    }

    let stamp = DiskStamp::from_metadata(&meta)?;
    Ok((file, stamp, meta.len()))
}

/// Pre-checks `path`, opens it once with `O_NONBLOCK | O_NOCTTY`, re-verifies
/// on the open fd that it is a regular file within `max_bytes`, clears
/// `O_NONBLOCK`, reads through a bounded reader, and returns the bytes together
/// with the `DiskStamp` from that same fd.
pub fn read_regular_bounded(path: &Path, max_bytes: u64) -> io::Result<(Vec<u8>, DiskStamp)> {
    let (file, stamp, len) = open_regular_file(path, max_bytes)?;
    let cap = usize::try_from(len.min(max_bytes)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(too_large_error(max_bytes));
    }
    Ok((bytes, stamp))
}

/// Opens `path` with the same regular-file and size checks as
/// [`read_regular_bounded`] and streams its decoded contents directly into a
/// [`Rope`] without buffering the entire file in memory.
pub(crate) fn read_regular_to_rope(
    path: &Path,
    max_bytes: u64,
) -> Result<(Rope, Encoding, DiskStamp), OpenError> {
    let (file, stamp, _) = open_regular_file(path, max_bytes)?;
    let (rope, encoding) = decode_reader_to_rope(file, max_bytes)?;
    Ok((rope, encoding, stamp))
}

fn check_regular_metadata(meta: &fs::Metadata, max_bytes: u64) -> io::Result<()> {
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "path is a directory",
        ));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(too_large_error(max_bytes));
    }
    Ok(())
}

fn too_large_error(max_bytes: u64) -> io::Error {
    const MIB: u64 = 1024 * 1024;
    let msg = if max_bytes >= MIB && max_bytes.is_multiple_of(MIB) {
        format!("file is larger than {} MiB", max_bytes / MIB)
    } else {
        format!("file is larger than {max_bytes} bytes")
    };
    io::Error::new(io::ErrorKind::FileTooLarge, msg)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskStatus {
    Unchanged,
    Modified,
    Missing,
}

pub fn disk_status(path: &Path, last_seen: DiskStamp) -> io::Result<DiskStatus> {
    match DiskStamp::of(path) {
        Ok(now) if now == last_seen => Ok(DiskStatus::Unchanged),
        Ok(_) => Ok(DiskStatus::Modified),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(DiskStatus::Missing),
        Err(e) => Err(e),
    }
}

/// The file a save to `path` should replace: `path` itself, or what its
/// symlinks point to (followed even when the final target doesn't exist
/// yet, so saving through a dangling link creates the target, not a file
/// in place of the link).
fn resolve_target(path: &Path) -> io::Result<PathBuf> {
    let mut at = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&at)?;
                at = match at.parent() {
                    Some(parent) if link.is_relative() => parent.join(link),
                    _ => link,
                };
            }
            Ok(_) => return fs::canonicalize(&at),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(at),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

/// `.{name}.inkmark-{pid}-{rand}.tmp`, with `name` shortened on a UTF-8 char
/// boundary (when UTF-8) so the whole stays within the 255-byte file name limit.
fn temp_name(name: &OsStr, pid: u32, rand_hex: &str) -> OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    const NAME_MAX: usize = 255;
    let suffix = format!(".inkmark-{pid}-{rand_hex}.tmp");
    let room = NAME_MAX.saturating_sub(1 + suffix.len());
    let prefix: &[u8] = match name.to_str() {
        Some(s) => {
            let mut cut = s.len().min(room);
            while cut > 0 && !s.is_char_boundary(cut) {
                cut -= 1;
            }
            &s.as_bytes()[..cut]
        }
        None => {
            let raw = name.as_bytes();
            &raw[..raw.len().min(room)]
        }
    };
    let mut bytes = Vec::with_capacity(1 + prefix.len() + suffix.len());
    bytes.push(b'.');
    bytes.extend_from_slice(prefix);
    bytes.extend_from_slice(suffix.as_bytes());
    OsString::from_vec(bytes)
}

/// 128 bits of OS randomness encoded as 32 lowercase hex characters.
fn random_hex_128() -> String {
    let mut buf = [0u8; 16];
    let ok = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !ok {
        use std::hash::{BuildHasher, RandomState};
        let a = RandomState::new()
            .hash_one(std::process::id())
            .to_le_bytes();
        let b = RandomState::new().hash_one(SystemTime::now()).to_le_bytes();
        buf[..8].copy_from_slice(&a);
        buf[8..].copy_from_slice(&b);
    }
    let mut out = String::with_capacity(32);
    for byte in buf {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Unlinks a temp file we created if the save fails before rename succeeds.
/// Constructed only *after* `create_new(true)` succeeds so a pre-existing file
/// is never deleted on collision.
struct TempGuard {
    path: Option<PathBuf>,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("guard still armed")
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Replaces `path` with whatever `write` produces, all or nothing.
///
/// Writes a temp file with a random name in the same directory, fsyncs it,
/// renames it over the target and fsyncs the directory. Existing targets use
/// mode `0o600` during the write and then copy the target's `0o777` permission
/// bits via `fchmod`; new files use `0o666` so the process umask applies.
/// Symlinks are followed so the link itself survives.
pub fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&File>) -> io::Result<()>,
) -> io::Result<DiskStamp> {
    write_atomic_with_suffix(path, write, random_hex_128)
}

fn write_atomic_with_suffix(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&File>) -> io::Result<()>,
    mut make_suffix: impl FnMut() -> String,
) -> io::Result<DiskStamp> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    const MAX_ATTEMPTS: usize = 16;

    let target = resolve_target(path)?;
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let pid = std::process::id();
    let existing_mode = fs::metadata(&target)
        .ok()
        .map(|meta| meta.permissions().mode() & 0o777);
    let create_mode = if existing_mode.is_some() {
        0o600
    } else {
        0o666
    };

    let (file, mut guard) = {
        let mut created = None;
        let mut last_err = None;
        for _ in 0..MAX_ATTEMPTS {
            let tmp = dir.join(temp_name(name, pid, &make_suffix()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(create_mode)
                .open(&tmp)
            {
                Ok(file) => {
                    created = Some((file, TempGuard::new(tmp)));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        match created {
            Some(pair) => pair,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::AlreadyExists, "temp file already exists")
                }));
            }
        }
    };

    let mut out = BufWriter::new(&file);
    write(&mut out)?;
    out.flush()?;
    drop(out);
    if let Some(mode) = existing_mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    file.sync_all()?;
    fs::rename(guard.path(), &target)?;
    guard.disarm();
    // The new bytes are in place once the rename succeeds. Syncing the
    // directory makes the rename itself durable; if that can't be done (a
    // directory without read permission can't be opened), the save still
    // happened, so it isn't reported as failed.
    let _ = File::open(&dir).and_then(|d| d.sync_all());
    DiskStamp::from_metadata(&file.metadata()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(bytes: &[u8]) -> Vec<u8> {
        let (text, encoding) = decode(bytes.to_vec()).unwrap();
        let mut out = Vec::new();
        encode(&Rope::from_str(&text), encoding, &mut out).unwrap();
        out
    }

    #[test]
    fn lf_and_crlf_round_trip() {
        assert_eq!(round_trip(b"a\nb\n"), b"a\nb\n");
        assert_eq!(round_trip(b"a\r\nb\r\n"), b"a\r\nb\r\n");
        assert_eq!(round_trip(b"\xEF\xBB\xBF# hi\r\n"), b"\xEF\xBB\xBF# hi\r\n");
        assert_eq!(round_trip(b""), b"");
    }

    #[test]
    fn crlf_is_normalized_in_the_buffer() {
        let (text, encoding) = decode(b"a\r\nb\r\nc".to_vec()).unwrap();
        assert_eq!(text, "a\nb\nc");
        assert_eq!(
            encoding,
            Encoding {
                line_ending: LineEnding::CrLf,
                bom: false
            }
        );
    }

    #[test]
    fn mixed_endings_use_the_majority() {
        assert_eq!(round_trip(b"a\r\nb\r\nc\n"), b"a\r\nb\r\nc\r\n");
        assert_eq!(round_trip(b"a\nb\nc\r\n"), b"a\nb\nc\n");
        // Lone CR is not a line ending we touch.
        assert_eq!(round_trip(b"a\rb\n"), b"a\rb\n");
    }

    #[test]
    fn crlf_split_across_rope_chunks() {
        let text = "line\n".repeat(10_000);
        let mut out = Vec::new();
        let encoding = Encoding {
            line_ending: LineEnding::CrLf,
            bom: false,
        };
        encode(&Rope::from_str(&text), encoding, &mut out).unwrap();
        assert_eq!(out, "line\r\n".repeat(10_000).as_bytes());
    }

    #[test]
    fn invalid_utf8_reports_offset() {
        let err = decode(b"\xEF\xBB\xBFok \xFF".to_vec()).unwrap_err();
        assert!(matches!(err, OpenError::InvalidUtf8 { offset: 3 }));
    }

    #[test]
    fn binary_nul_byte_reports_offset() {
        let err = decode(b"\xEF\xBB\xBFok\0rest".to_vec()).unwrap_err();
        assert!(matches!(err, OpenError::Binary { offset: 2 }));
    }

    #[test]
    fn decode_normalizes_in_place_without_reallocating() {
        let cases: &[&[u8]] = &[
            b"plain lf\nline two\n",
            b"\xEF\xBB\xBFbom only\nline two\n",
            b"crlf\r\nline two\r\nline three\r\n",
            b"\xEF\xBB\xBFbom and crlf\r\n\r\nline three\r\n",
            b"\xEF\xBB\xBF",
            b"a\r\r\nb\r",
        ];
        for raw in cases {
            let bytes = raw.to_vec();
            let orig_ptr = bytes.as_ptr();
            let orig_cap = bytes.capacity();
            let (text, encoding) = decode(bytes).unwrap();
            assert_eq!(text.as_ptr(), orig_ptr, "decode reallocated for {raw:?}");
            assert_eq!(text.capacity(), orig_cap);
            let mut out = Vec::new();
            encode(&Rope::from_str(&text), encoding, &mut out).unwrap();
            if *raw != b"a\r\r\nb\r" {
                assert_eq!(out.as_slice(), *raw);
            } else {
                assert_eq!(text, "a\r\nb\r");
            }
        }
    }

    struct ChunkedReader<'a> {
        data: &'a [u8],
        chunk: usize,
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.data.len().min(self.chunk).min(buf.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn streaming_rope_decoder_matches_decode_across_chunk_sizes() {
        let big_crlf: Vec<u8> = {
            let mut v = b"\xEF\xBB\xBF".to_vec();
            for i in 0..3_000 {
                v.extend_from_slice(format!("row {i} héllo 🦀\r\n").as_bytes());
            }
            v
        };
        let valid_cases: &[&[u8]] = &[
            b"",
            b"\xEF\xBB\xBF",
            b"a",
            b"ab",
            b"abc",
            b"\r",
            b"\r\n",
            b"\r\n\r\n",
            b"\xEF\xBB\xBF\r\n",
            b"\xEF\xBB\xBF\r",
            b"\xEF\xBB\xBF\xF0\x9F\xA6\x80\r\n",
            b"a\r\r\nb\r",
            b"a\r\nb\nc\r\n",
            b"a\nb\nc\r\n",
            b"a\rb\n",
            b"caf\xC3\xA9 \xE6\x97\xA5 \xF0\x9F\xA6\x80\r\nnext\r\n",
            &big_crlf,
        ];

        for raw in valid_cases {
            let (expected_text, expected_enc) = decode(raw.to_vec()).unwrap();
            let chunk_sizes: &[usize] = if raw.len() > 1024 {
                &[13, 64, 4096, 65_536]
            } else {
                &[1, 2, 3, 4, 7, 16, 65_536]
            };
            for &chunk in chunk_sizes {
                let reader = ChunkedReader { data: raw, chunk };
                let (rope, enc) = decode_reader_to_rope(reader, raw.len() as u64).unwrap();
                assert_eq!(rope.to_string(), expected_text, "chunk={chunk} raw={raw:?}");
                assert_eq!(enc, expected_enc, "chunk={chunk} raw={raw:?}");
            }
        }

        let error_cases: &[&[u8]] = &[
            b"\xEF",
            b"\xEF\xBB",
            b"\xFF",
            b"\xEF\xBB\xBF\xFF",
            b"\xEF\xBB\xBF\xF0",
            b"\xEF\xBB\xBFok \xFF",
            b"a\r\n\xFF",
            b"\0",
            b"\xEF\xBB\xBFok\0rest",
            b"a\r\n\0",
            // Invalid UTF-8 after a NUL byte must still report InvalidUtf8.
            b"ok\0still valid\r\n\xFF",
            b"\xEF\xBB\xBFok\0\r\n\xFF",
        ];
        for raw in error_cases {
            let expected = decode(raw.to_vec()).unwrap_err();
            for &chunk in &[1usize, 2, 3, 4, 7, 65_536] {
                let reader = ChunkedReader { data: raw, chunk };
                let actual = decode_reader_to_rope(reader, raw.len() as u64).unwrap_err();
                match (&expected, &actual) {
                    (
                        OpenError::InvalidUtf8 { offset: a },
                        OpenError::InvalidUtf8 { offset: b },
                    )
                    | (OpenError::Binary { offset: a }, OpenError::Binary { offset: b }) => {
                        assert_eq!(a, b, "chunk={chunk} raw={raw:?}");
                    }
                    _ => panic!(
                        "mismatch for chunk={chunk} raw={raw:?}: expected {expected:?}, got {actual:?}"
                    ),
                }
            }
        }

        // Size limit enforcement: exact cap succeeds, cap + 1 returns FileTooLarge.
        let sample = b"\xEF\xBB\xBFhello\r\n";
        let (rope, enc) = decode_reader_to_rope(
            ChunkedReader {
                data: sample,
                chunk: 2,
            },
            sample.len() as u64,
        )
        .unwrap();
        assert_eq!(rope.to_string(), "hello\n");
        assert!(enc.bom);
        assert_eq!(enc.line_ending, LineEnding::CrLf);

        let err = decode_reader_to_rope(
            ChunkedReader {
                data: sample,
                chunk: 2,
            },
            (sample.len() - 1) as u64,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            OpenError::Io(e) if e.kind() == io::ErrorKind::FileTooLarge
        ));
    }

    #[test]
    fn atomic_write_replaces_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        let stamp = write_atomic(&path, |w| w.write_all(b"new")).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(stamp.len, 3);
        // Only the target is left behind, no temp files.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.md");
        let link = dir.path().join("link.md");
        fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_atomic(&link, |w| w.write_all(b"new")).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
    }

    #[test]
    fn saving_through_a_dangling_symlink_keeps_the_link() {
        // Regression for #19.
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.md");
        std::os::unix::fs::symlink("real.md", &link).unwrap();
        write_atomic(&link, |w| w.write_all(b"new")).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("real.md")).unwrap(),
            "new"
        );
        // A target in a missing folder fails and leaves the link alone.
        let broken = dir.path().join("broken.md");
        std::os::unix::fs::symlink("nowhere/real.md", &broken).unwrap();
        assert!(write_atomic(&broken, |w| w.write_all(b"x")).is_err());
        assert!(
            fs::symlink_metadata(&broken)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn long_file_names_save() {
        // Regression for #20: the temp name must fit NAME_MAX too.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{}.md", "n".repeat(252)));
        assert_eq!(path.file_name().unwrap().len(), 255);
        write_atomic(&path, |w| w.write_all(b"new")).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_write_leaves_original_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "old").unwrap();

        let err = write_atomic(&path, |_| Err(io::Error::other("boom"))).unwrap_err();
        assert_eq!(err.to_string(), "boom");
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn detects_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        let stamp = write_atomic(&path, |w| w.write_all(b"v1")).unwrap();
        assert_eq!(disk_status(&path, stamp).unwrap(), DiskStatus::Unchanged);
        fs::write(&path, "version two").unwrap();
        assert_eq!(disk_status(&path, stamp).unwrap(), DiskStatus::Modified);
        fs::remove_file(&path).unwrap();
        assert_eq!(disk_status(&path, stamp).unwrap(), DiskStatus::Missing);
    }

    #[test]
    fn a_rewrite_that_keeps_length_and_mtime_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "one\n").unwrap();
        let seen = DiskStamp::of(&path).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        // Same length, same mtime, different bytes, written in place.
        fs::write(&path, "two\n").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 4);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        assert_eq!(disk_status(&path, seen).unwrap(), DiskStatus::Modified);
    }

    #[test]
    fn a_replaced_file_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.md");
        fs::write(&path, "one\n").unwrap();
        let seen = DiskStamp::of(&path).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let other = dir.path().join("b.md");
        fs::write(&other, "two\n").unwrap();
        File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        fs::rename(&other, &path).unwrap();
        assert_eq!(disk_status(&path, seen).unwrap(), DiskStatus::Modified);
    }

    #[test]
    fn a_save_counts_even_when_the_folder_cant_be_synced() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("locked");
        fs::create_dir(&sub).unwrap();
        let path = sub.join("a.md");
        fs::write(&path, "old\n").unwrap();
        // Writable and searchable, but not readable: the folder can't be
        // opened to fsync it.
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o311)).unwrap();
        let result = write_atomic(&path, |out| out.write_all(b"new\n"));
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
        let stamp = result.expect("the bytes were saved");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(disk_status(&path, stamp).unwrap(), DiskStatus::Unchanged);
    }

    #[test]
    fn create_new_collision_does_not_delete_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");
        fs::write(&path, "old").unwrap();

        let sentinel_name = temp_name(OsStr::new("note.md"), std::process::id(), "fixed");
        let sentinel = dir.path().join(sentinel_name);
        fs::write(&sentinel, "do not delete").unwrap();

        // Exhausting retries returns AlreadyExists without deleting the pre-existing file.
        let err = write_atomic_with_suffix(&path, |w| w.write_all(b"new"), || "fixed".to_owned())
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "do not delete");
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");

        // Retrying with a fresh suffix succeeds and still preserves the colliding file.
        let mut attempt = 0;
        write_atomic_with_suffix(
            &path,
            |w| w.write_all(b"new"),
            || {
                attempt += 1;
                if attempt == 1 {
                    "fixed".to_owned()
                } else {
                    "fresh".to_owned()
                }
            },
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "do not delete");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");

        // A colliding dangling symlink is neither followed nor unlinked.
        let dangling_name = temp_name(OsStr::new("note.md"), std::process::id(), "symlink");
        let dangling = dir.path().join(dangling_name);
        std::os::unix::fs::symlink(dir.path().join("nonexistent_target"), &dangling).unwrap();
        let err = write_atomic_with_suffix(&path, |w| w.write_all(b"v2"), || "symlink".to_owned())
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!dir.path().join("nonexistent_target").exists());
    }

    #[test]
    fn temp_file_starts_0600_and_masks_special_bits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.md");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o1640)).unwrap();

        let mut observed_tmp_mode = None;
        write_atomic(&path, |w| {
            for entry in fs::read_dir(dir.path()).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() != OsStr::new("secret.md") {
                    observed_tmp_mode =
                        Some(entry.metadata().unwrap().permissions().mode() & 0o777);
                }
            }
            w.write_all(b"new")
        })
        .unwrap();

        assert_eq!(observed_tmp_mode, Some(0o600));
        // Sticky bit is masked off; only permission bits 0o777 are copied.
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o640
        );

        // Saving a brand-new file respects the process umask, matching File::create.
        let reference = dir.path().join("ref.md");
        File::create(&reference).unwrap();
        let expected_new_mode = fs::metadata(&reference).unwrap().permissions().mode() & 0o777;
        let fresh = dir.path().join("fresh.md");
        write_atomic(&fresh, |w| w.write_all(b"hello")).unwrap();
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            expected_new_mode
        );

        let a = random_hex_128();
        let b = random_hex_128();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert_ne!(a, b);
    }

    #[test]
    fn temp_name_truncates_multibyte_utf8_on_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let suffix = "a".repeat(32);
        for long_name in [
            format!("{}.md", "あ".repeat(84)),
            format!("{}.md", "🦀".repeat(62)),
        ] {
            // Test PIDs of every digit length 1..=7 so every cut offset mod 3 and mod 4 is hit.
            for pid in [1u32, 12, 123, 1_234, 12_345, 123_456, 1_234_567] {
                let tmp = temp_name(OsStr::new(&long_name), pid, &suffix);
                assert!(tmp.len() <= 255);
                assert!(
                    tmp.to_str().is_some(),
                    "temp_name produced invalid UTF-8 for pid {pid}: {tmp:?}"
                );
            }

            let path = dir.path().join(&long_name);
            write_atomic(&path, |w| w.write_all(b"ok")).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "ok");
        }
    }

    #[test]
    fn read_regular_bounded_rejects_fifo_device_dir_and_oversized() {
        let dir = tempfile::tempdir().unwrap();

        // Exact cap succeeds; one byte over fails with FileTooLarge.
        let ok_file = dir.path().join("exact.md");
        fs::write(&ok_file, "0123456789abcdef").unwrap();
        let (bytes, stamp) = read_regular_bounded(&ok_file, 16).unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(stamp.len, 16);

        let big_file = dir.path().join("big.md");
        fs::write(&big_file, "0123456789abcdefX").unwrap();
        let err = read_regular_bounded(&big_file, 16).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
        assert!(err.to_string().contains("larger than"), "{err}");

        // Directory is refused.
        let err = read_regular_bounded(dir.path(), 16).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::IsADirectory);

        // Character device (/dev/zero) is refused immediately.
        let err = read_regular_bounded(Path::new("/dev/zero"), 16).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // FIFO is refused immediately without hanging (bounded with a timeout so
        // a regression fails cleanly instead of blocking CI).
        let fifo = dir.path().join("pipe.md");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        let fifo_path = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_regular_bounded(&fifo_path, 16).map_err(|e| e.kind()));
        });
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("FIFO open should return immediately without blocking");
        assert_eq!(result.unwrap_err(), io::ErrorKind::InvalidInput);
    }
}
