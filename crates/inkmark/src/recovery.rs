//! Crash-recovery swap copies for dirty buffers, stored under
//! `$XDG_STATE_HOME/inkmark/recovery/` (default `~/.local/state`).

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use inkmark_buffer::Document;
use inkmark_buffer::file::{self, LineEnding, MAX_FILE_BYTES};

/// How long after the last edit to write a swap copy.
pub(crate) const RECOVERY_DEBOUNCE: Duration = Duration::from_secs(3);
/// Maximum interval between dirtying a buffer and writing a swap copy during continuous typing.
pub(crate) const RECOVERY_MAX_INTERVAL: Duration = Duration::from_secs(30);
/// Retry interval after a failed swap write.
pub(crate) const RECOVERY_RETRY_INTERVAL: Duration = Duration::from_secs(10);

const HEADER_V1: &[u8] = b"inkmark-recovery-1\n";
const PATH_PREFIX: &[u8] = b"path ";
const MAX_PATH_BYTES: usize = 32 * 1024;
/// Cap swap reads so a corrupt or huge file cannot OOM on startup.
const MAX_SWAP_BYTES: u64 = MAX_FILE_BYTES + 65_536;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SwapTarget {
    File(PathBuf),
    Untitled { id: String },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SwapEntry {
    pub(crate) swap_path: PathBuf,
    pub(crate) target: SwapTarget,
    pub(crate) body: Vec<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanResult {
    pub(crate) entries: Vec<SwapEntry>,
    pub(crate) corrupt: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiskComparison {
    Matches,
    Differs,
    Missing,
}

/// Deterministic swap file path for a path-backed document.
pub(crate) fn file_swap_path(dir: &Path, path: &Path) -> PathBuf {
    let canon = crate::normalized_path(path);
    let hash = fnv1a_128(canon.as_os_str().as_bytes());
    dir.join(format!("file-{hash:032x}.swp"))
}

/// Swap file path for an untitled document with a stable random `id`.
pub(crate) fn untitled_swap_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("untitled-{id}.swp"))
}

/// Writes an atomic swap copy for a path-backed document.
/// Returns `Ok(None)` without writing if the encoded document exceeds `MAX_FILE_BYTES`.
pub(crate) fn write_file_swap(
    dir: &Path,
    path: &Path,
    doc: &Document,
) -> io::Result<Option<PathBuf>> {
    if encoded_len(doc) > MAX_FILE_BYTES {
        return Ok(None);
    }
    let canon = crate::normalized_path(path);
    let target = file_swap_path(dir, &canon);
    let path_bytes = canon.as_os_str().as_bytes();
    write_swap_atomic(dir, &target, |out| {
        write_header(out, path_bytes)?;
        file::encode(doc.rope(), doc.encoding(), out)
    })?;
    Ok(Some(target))
}

/// Writes an atomic swap copy for a path-backed document using pre-encoded `body` bytes.
/// Returns `Ok(None)` without writing if `body` exceeds `MAX_FILE_BYTES`.
pub(crate) fn write_file_swap_bytes(
    dir: &Path,
    path: &Path,
    body: &[u8],
) -> io::Result<Option<PathBuf>> {
    if body.len() as u64 > MAX_FILE_BYTES {
        return Ok(None);
    }
    let canon = crate::normalized_path(path);
    let target = file_swap_path(dir, &canon);
    let path_bytes = canon.as_os_str().as_bytes();
    write_swap_atomic(dir, &target, |out| {
        write_header(out, path_bytes)?;
        out.write_all(body)
    })?;
    Ok(Some(target))
}

/// Writes an atomic swap copy for an untitled document.
/// Returns `Ok(None)` without writing if the encoded document exceeds `MAX_FILE_BYTES`.
pub(crate) fn write_untitled_swap(
    dir: &Path,
    id: &str,
    doc: &Document,
) -> io::Result<Option<PathBuf>> {
    if encoded_len(doc) > MAX_FILE_BYTES {
        return Ok(None);
    }
    let target = untitled_swap_path(dir, id);
    write_swap_atomic(dir, &target, |out| {
        write_header(out, &[])?;
        file::encode(doc.rope(), doc.encoding(), out)
    })?;
    Ok(Some(target))
}

/// Removes a swap file if it exists. Missing files and I/O errors are ignored.
pub(crate) fn remove_swap(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Reads and parses a single swap file. Returns `None` if unreadable, oversized,
/// not a regular file, or malformed.
pub(crate) fn read_swap(swap_path: &Path) -> Option<SwapEntry> {
    let meta = fs::symlink_metadata(swap_path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_SWAP_BYTES {
        return None;
    }
    let file = File::open(swap_path).ok()?;
    let mut bytes =
        Vec::with_capacity(usize::try_from(meta.len().min(MAX_SWAP_BYTES)).unwrap_or(0));
    file.take(MAX_SWAP_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_SWAP_BYTES {
        return None;
    }
    parse_swap(swap_path.to_path_buf(), &bytes)
}

/// Looks up the swap file for `path` in `dir`, verifying that the header path
/// matches `path` so hash collisions cannot cross-contaminate files.
pub(crate) fn find_file_swap(dir: &Path, path: &Path) -> Option<SwapEntry> {
    let canon = crate::normalized_path(path);
    let swap_path = file_swap_path(dir, &canon);
    let entry = read_swap(&swap_path)?;
    match &entry.target {
        SwapTarget::File(stored) if crate::same_file(stored, &canon) => Some(entry),
        _ => None,
    }
}

/// Scans `dir` for `.swp` files, ignoring hidden temp files (`.` prefix) and
/// non-regular entries such as symlinks. Valid entries are returned in `entries`
/// and malformed regular `.swp` files in `corrupt`, both sorted by filename.
pub(crate) fn scan_recovery_dir(dir: &Path) -> ScanResult {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return ScanResult::default();
    };
    let mut paths = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let raw = name.as_bytes();
        if raw.starts_with(b".") || !raw.ends_with(b".swp") {
            continue;
        }
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        paths.push(entry.path());
    }
    paths.sort();
    let mut result = ScanResult::default();
    for path in paths {
        if let Some(entry) = read_swap(&path) {
            result.entries.push(entry);
        } else {
            result.corrupt.push(path);
        }
    }
    result
}

/// Compares `swap_body` byte-for-byte against the file at `path`.
/// Never compares modification times alone: if the file on disk was modified
/// after the swap and its bytes differ, this returns `DiskComparison::Differs`.
pub(crate) fn disk_matches_swap(path: &Path, swap_body: &[u8]) -> DiskComparison {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return DiskComparison::Missing,
        Err(_) => return DiskComparison::Differs,
    };
    if !meta.is_file() || meta.len() != swap_body.len() as u64 {
        return DiskComparison::Differs;
    }
    let Ok(file) = File::open(path) else {
        return DiskComparison::Differs;
    };
    let limit = (swap_body.len() as u64).saturating_add(1);
    let mut disk_bytes = Vec::with_capacity(swap_body.len());
    if file.take(limit).read_to_end(&mut disk_bytes).is_err() {
        return DiskComparison::Differs;
    }
    if disk_bytes == swap_body {
        DiskComparison::Matches
    } else {
        DiskComparison::Differs
    }
}

/// 128 bits of OS randomness encoded as 32 lowercase hex characters.
pub(crate) fn random_hex_128() -> String {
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

fn encoded_len(doc: &Document) -> u64 {
    let encoding = doc.encoding();
    let bom = if encoding.bom { 3 } else { 0 };
    let crlf_extra = if encoding.line_ending == LineEnding::CrLf {
        doc.line_count().saturating_sub(1)
    } else {
        0
    };
    (doc.len() as u64)
        .saturating_add(bom)
        .saturating_add(crlf_extra as u64)
}

fn write_header(out: &mut impl Write, path_bytes: &[u8]) -> io::Result<()> {
    out.write_all(HEADER_V1)?;
    writeln!(out, "path {}", path_bytes.len())?;
    if !path_bytes.is_empty() {
        out.write_all(path_bytes)?;
    }
    out.write_all(b"\n")
}

fn parse_swap(swap_path: PathBuf, bytes: &[u8]) -> Option<SwapEntry> {
    let rest = bytes.strip_prefix(HEADER_V1)?;
    let rest = rest.strip_prefix(PATH_PREFIX)?;
    let nl = rest.iter().position(|&b| b == b'\n')?;
    let len_str = std::str::from_utf8(&rest[..nl]).ok()?;
    let path_len: usize = len_str.parse().ok()?;
    if path_len > MAX_PATH_BYTES {
        return None;
    }
    let after_len = &rest[nl + 1..];
    if after_len.len() < path_len + 1 || after_len[path_len] != b'\n' {
        return None;
    }
    let raw_path = &after_len[..path_len];
    let body = after_len[path_len + 1..].to_vec();
    let target = if path_len == 0 {
        let id = swap_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("untitled-"))
            .and_then(|n| n.strip_suffix(".swp"))
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned)?;
        SwapTarget::Untitled { id }
    } else {
        SwapTarget::File(PathBuf::from(OsString::from_vec(raw_path.to_vec())))
    };
    Some(SwapEntry {
        swap_path,
        target,
        body,
    })
}

fn ensure_recovery_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "recovery directory is not a regular directory",
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        Err(e) => return Err(e),
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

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

fn write_swap_atomic(
    dir: &Path,
    target: &Path,
    write: impl FnOnce(&mut BufWriter<&File>) -> io::Result<()>,
) -> io::Result<()> {
    const MAX_ATTEMPTS: usize = 16;

    ensure_recovery_dir(dir)?;
    let pid = std::process::id();
    let (file, mut guard) = {
        let mut created = None;
        let mut last_err = None;
        for _ in 0..MAX_ATTEMPTS {
            let tmp = dir.join(format!(".tmp-{pid}-{}", random_hex_128()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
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
    file.sync_all()?;
    fs::rename(guard.path(), target)?;
    guard.disarm();
    let _ = File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

/// Deterministic 128-bit FNV-1a hash for swap filenames.
fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for &b in bytes {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use inkmark_buffer::{Edit, EditKind, Selection};

    #[test]
    fn round_trip_lf_crlf_bom_special_paths_and_untitled() {
        let dir = tempfile::tempdir().unwrap();
        let rec = dir.path().join("recovery");

        // LF path with spaces, newlines, and backslashes.
        let weird_path = dir.path().join("space dir\nline\\back.md");
        fs::write(&weird_path, "initial\n").unwrap();
        let mut doc = Document::open(&weird_path).unwrap();
        doc.apply(
            vec![Edit::insert(doc.len(), "more\n")],
            Selection::caret(0),
            Selection::caret(0),
            EditKind::Other,
        )
        .unwrap();

        let swap = write_file_swap(&rec, &weird_path, &doc).unwrap().unwrap();
        let entry = read_swap(&swap).unwrap();
        assert_eq!(
            entry.target,
            SwapTarget::File(crate::normalized_path(&weird_path))
        );
        assert_eq!(entry.body, b"initial\nmore\n");
        assert_eq!(find_file_swap(&rec, &weird_path), Some(entry));

        // CRLF + BOM.
        let crlf_path = dir.path().join("crlf.md");
        fs::write(&crlf_path, b"\xEF\xBB\xBFone\r\n").unwrap();
        let mut crlf_doc = Document::open(&crlf_path).unwrap();
        crlf_doc
            .apply(
                vec![Edit::insert(crlf_doc.len(), "two\n")],
                Selection::caret(0),
                Selection::caret(0),
                EditKind::Other,
            )
            .unwrap();
        let crlf_swap = write_file_swap(&rec, &crlf_path, &crlf_doc)
            .unwrap()
            .unwrap();
        let crlf_entry = read_swap(&crlf_swap).unwrap();
        assert_eq!(crlf_entry.body, b"\xEF\xBB\xBFone\r\ntwo\r\n");

        // Untitled.
        let untitled = Document::from_text("draft body\n");
        let id = random_hex_128();
        let untitled_swap = write_untitled_swap(&rec, &id, &untitled).unwrap().unwrap();
        let untitled_entry = read_swap(&untitled_swap).unwrap();
        assert_eq!(untitled_entry.target, SwapTarget::Untitled { id });
        assert_eq!(untitled_entry.body, b"draft body\n");
    }

    #[test]
    fn permissions_are_0700_dir_and_0600_file_and_temp_files_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let rec = dir.path().join("recovery");
        let doc = Document::from_text("secret notes\n");
        let id = random_hex_128();
        let swap = write_untitled_swap(&rec, &id, &doc).unwrap().unwrap();

        let dir_mode = fs::metadata(&rec).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&swap).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        // No leftover temp files.
        assert_eq!(fs::read_dir(&rec).unwrap().count(), 1);

        // A stray hidden temp file is ignored by scan_recovery_dir.
        fs::write(
            rec.join(".tmp-123-abc"),
            b"inkmark-recovery-1\npath 0\n\nhi",
        )
        .unwrap();
        let scan = scan_recovery_dir(&rec);
        assert!(scan.corrupt.is_empty());
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].swap_path, swap);
    }

    #[test]
    fn preexisting_0755_recovery_dir_is_tightened_to_0700() {
        let dir = tempfile::tempdir().unwrap();
        let rec = dir.path().join("recovery");
        fs::create_dir(&rec).unwrap();
        fs::set_permissions(&rec, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            fs::metadata(&rec).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let doc = Document::from_text("private\n");
        let id = random_hex_128();
        let _swap = write_untitled_swap(&rec, &id, &doc).unwrap().unwrap();
        assert_eq!(
            fs::metadata(&rec).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn symlink_recovery_dir_is_rejected_and_symlink_swp_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let real_target = dir.path().join("real_target");
        fs::create_dir(&real_target).unwrap();
        fs::set_permissions(&real_target, fs::Permissions::from_mode(0o755)).unwrap();

        let rec_link = dir.path().join("recovery_link");
        std::os::unix::fs::symlink(&real_target, &rec_link).unwrap();

        let doc = Document::from_text("hello\n");
        let err = write_untitled_swap(&rec_link, "abc", &doc).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // Symlink target was not modified or populated.
        assert_eq!(
            fs::metadata(&real_target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read_dir(&real_target).unwrap().count(), 0);

        // Symlink .swp inside a real recovery dir is ignored by read_swap and scan_recovery_dir.
        let rec = dir.path().join("recovery");
        ensure_recovery_dir(&rec).unwrap();
        let external_file = dir.path().join("external.txt");
        fs::write(&external_file, b"inkmark-recovery-1\npath 0\n\nsecret").unwrap();
        let swp_link = rec.join("untitled-link.swp");
        std::os::unix::fs::symlink(&external_file, &swp_link).unwrap();

        assert!(read_swap(&swp_link).is_none());
        let scan = scan_recovery_dir(&rec);
        assert!(scan.entries.is_empty());
        assert!(scan.corrupt.is_empty());
    }

    #[test]
    fn corrupt_and_garbage_swaps_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let rec = dir.path().join("recovery");
        ensure_recovery_dir(&rec).unwrap();

        let bad_header = rec.join("bad-header.swp");
        let bad_len = rec.join("bad-len.swp");
        let truncated = rec.join("truncated-path.swp");
        let missing_nl = rec.join("missing-nl.swp");
        let bad_untitled_name = rec.join("stray.swp");
        fs::write(&bad_header, b"not-a-swap\n").unwrap();
        fs::write(&bad_len, b"inkmark-recovery-1\npath nope\n\nbody").unwrap();
        fs::write(&truncated, b"inkmark-recovery-1\npath 50\nshort").unwrap();
        fs::write(&missing_nl, b"inkmark-recovery-1\npath 3\nabcXbody").unwrap();
        fs::write(&bad_untitled_name, b"inkmark-recovery-1\npath 0\n\nbody").unwrap();
        fs::write(
            rec.join("not-a-swp.txt"),
            b"inkmark-recovery-1\npath 0\n\nhi",
        )
        .unwrap();

        let scan = scan_recovery_dir(&rec);
        assert!(scan.entries.is_empty());
        assert_eq!(
            scan.corrupt,
            vec![
                bad_header,
                bad_len,
                missing_nl,
                bad_untitled_name,
                truncated
            ]
        );
    }

    #[test]
    fn disk_matches_swap_compares_bytes_not_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.md");

        assert_eq!(
            disk_matches_swap(&path, b"hello\n"),
            DiskComparison::Missing
        );

        fs::write(&path, b"hello\n").unwrap();
        assert_eq!(
            disk_matches_swap(&path, b"hello\n"),
            DiskComparison::Matches
        );
        assert_eq!(
            disk_matches_swap(&path, b"world\n"),
            DiskComparison::Differs
        );
        assert_eq!(
            disk_matches_swap(&path, b"hello world\n"),
            DiskComparison::Differs
        );
    }
}
