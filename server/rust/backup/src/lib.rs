//! Offline validator, inspector, and lossless streaming roundtrip library for
//! unencrypted PocketRisu `.bin` backup containers.
//!
//! Wire format per entry (concatenated until EOF, no outer header or footer):
//! `[name_len: u32 LE][name: UTF-8][data_len: u32 LE][data: raw bytes]`
//!
//! This crate operates strictly offline on the container framing without
//! rewriting inner save payloads (`database.risudat`), touching SQLite, or
//! constructing filesystem paths from entry names.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum UTF-8 byte length of a single entry name, matching
/// `BACKUP_ENTRY_NAME_MAX_BYTES = 1024` in `server/node/server.cjs` and
/// `test/compat/helpers/decode.ts`.
pub const MAX_ENTRY_NAME_BYTES: usize = 1024;

/// Maximum byte length of a single entry payload (wire format `u32` LE limit).
pub const MAX_ENTRY_DATA_BYTES: u64 = u32::MAX as u64;

/// Default upper bound on total entries to keep duplicate tracking bounded.
pub const MAX_ENTRY_COUNT: usize = 1_000_000;

/// Default upper bound on cumulative UTF-8 entry name bytes retained for
/// duplicate detection (64 MiB).
pub const MAX_TOTAL_NAME_BYTES: usize = 64 * 1024 * 1024;

/// Fixed streaming I/O buffer size (64 KiB).
pub const STREAM_BUFFER_BYTES: usize = 64 * 1024;

const DATABASE_ENTRY_NAME: &str = "database.risudat";
const ENCRYPTION_MARKER_NAME: &str = "encryption.risudat";

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Documented operational limits enforced before allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_entry_name_bytes: usize,
    pub max_entry_data_bytes: u64,
    pub max_entry_count: usize,
    pub max_total_name_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entry_name_bytes: MAX_ENTRY_NAME_BYTES,
            max_entry_data_bytes: MAX_ENTRY_DATA_BYTES,
            max_entry_count: MAX_ENTRY_COUNT,
            max_total_name_bytes: MAX_TOTAL_NAME_BYTES,
        }
    }
}

/// Privacy-safe aggregate summary of a validated unencrypted `.bin` backup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupSummary {
    pub entries: u64,
    pub total_bytes: u64,
    pub name_bytes: u64,
    pub payload_bytes: u64,
    pub database_entries: u64,
    pub database_bytes: u64,
    pub asset_entries: u64,
    pub asset_bytes: u64,
    pub coldstorage_entries: u64,
    pub coldstorage_bytes: u64,
    pub inlay_entries: u64,
    pub inlay_bytes: u64,
    pub inlay_metadata_entries: u64,
    pub inlay_metadata_bytes: u64,
    pub unknown_entries: u64,
    pub unknown_bytes: u64,
}

impl BackupSummary {
    /// Writes aggregate counts and byte totals only (no keys, names, contents, or paths).
    pub fn write_report<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        writeln!(writer, "format: pocketrisu-bin-unencrypted")?;
        writeln!(writer, "entries: {}", self.entries)?;
        writeln!(writer, "total_bytes: {}", self.total_bytes)?;
        writeln!(writer, "name_bytes: {}", self.name_bytes)?;
        writeln!(writer, "payload_bytes: {}", self.payload_bytes)?;
        writeln!(writer, "database_entries: {}", self.database_entries)?;
        writeln!(writer, "database_bytes: {}", self.database_bytes)?;
        writeln!(writer, "asset_entries: {}", self.asset_entries)?;
        writeln!(writer, "asset_bytes: {}", self.asset_bytes)?;
        writeln!(writer, "coldstorage_entries: {}", self.coldstorage_entries)?;
        writeln!(writer, "coldstorage_bytes: {}", self.coldstorage_bytes)?;
        writeln!(writer, "inlay_entries: {}", self.inlay_entries)?;
        writeln!(writer, "inlay_bytes: {}", self.inlay_bytes)?;
        writeln!(
            writer,
            "inlay_metadata_entries: {}",
            self.inlay_metadata_entries
        )?;
        writeln!(
            writer,
            "inlay_metadata_bytes: {}",
            self.inlay_metadata_bytes
        )?;
        writeln!(writer, "unknown_entries: {}", self.unknown_entries)?;
        writeln!(writer, "unknown_bytes: {}", self.unknown_bytes)
    }
}

/// Parse, validation, and file-handling errors. Messages never include entry
/// names, keys, payloads, or filesystem paths.
#[derive(Debug, PartialEq, Eq)]
pub enum BackupError {
    EmptyInput,
    EncryptedContainer,
    EncryptedBackup {
        entry_index: u64,
    },
    UnsupportedOuterContainer(&'static str),
    Truncated {
        entry_index: u64,
    },
    EmptyEntryName {
        entry_index: u64,
    },
    EntryNameTooLong {
        entry_index: u64,
        max: usize,
    },
    InvalidEntryNameUtf8 {
        entry_index: u64,
    },
    InvalidEntryNameNul {
        entry_index: u64,
    },
    EntryDataTooLarge {
        entry_index: u64,
        max: u64,
    },
    TooManyEntries {
        max: usize,
    },
    TotalNameBytesExceeded {
        max: usize,
    },
    DuplicateDatabaseEntry {
        entry_index: u64,
    },
    DuplicateEntry {
        entry_index: u64,
    },
    MissingDatabaseEntry,
    EmptyDatabaseEntry {
        entry_index: u64,
    },
    ArithmeticOverflow,
    DestinationExists,
    InvalidDestination,
    Io {
        operation: &'static str,
        kind: io::ErrorKind,
    },
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInput => write!(f, "backup input is empty"),
            Self::EncryptedContainer => {
                write!(f, "encrypted outer container is not supported")
            }
            Self::EncryptedBackup { entry_index } => write!(
                f,
                "encrypted backup marker detected at entry {entry_index}; only unencrypted backups are supported"
            ),
            Self::UnsupportedOuterContainer(kind) => write!(
                f,
                "unsupported outer container format ({kind}); expected unencrypted PocketRisu .bin backup"
            ),
            Self::Truncated { entry_index } => {
                write!(f, "truncated backup stream at entry {entry_index}")
            }
            Self::EmptyEntryName { entry_index } => {
                write!(f, "empty entry name at entry {entry_index}")
            }
            Self::EntryNameTooLong { entry_index, max } => write!(
                f,
                "entry name exceeds maximum length ({max} bytes) at entry {entry_index}"
            ),
            Self::InvalidEntryNameUtf8 { entry_index } => {
                write!(f, "invalid UTF-8 in entry name at entry {entry_index}")
            }
            Self::InvalidEntryNameNul { entry_index } => {
                write!(f, "NUL byte in entry name at entry {entry_index}")
            }
            Self::EntryDataTooLarge { entry_index, max } => write!(
                f,
                "entry payload exceeds maximum length ({max} bytes) at entry {entry_index}"
            ),
            Self::TooManyEntries { max } => {
                write!(f, "backup exceeds maximum entry count ({max})")
            }
            Self::TotalNameBytesExceeded { max } => write!(
                f,
                "cumulative entry name bytes exceed maximum ({max} bytes)"
            ),
            Self::DuplicateDatabaseEntry { entry_index } => write!(
                f,
                "duplicate required database entry at entry {entry_index}"
            ),
            Self::DuplicateEntry { entry_index } => {
                write!(f, "duplicate backup entry name at entry {entry_index}")
            }
            Self::MissingDatabaseEntry => {
                write!(f, "backup is missing the required database entry")
            }
            Self::EmptyDatabaseEntry { entry_index } => {
                write!(f, "required database entry is empty at entry {entry_index}")
            }
            Self::ArithmeticOverflow => write!(f, "backup size accounting overflow"),
            Self::DestinationExists => {
                write!(f, "destination path already exists; refusing to overwrite")
            }
            Self::InvalidDestination => write!(f, "destination path is not a valid file path"),
            Self::Io { operation, kind } => {
                write!(f, "I/O error while {operation} ({kind})")
            }
        }
    }
}

impl std::error::Error for BackupError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryCategory {
    Database,
    Asset,
    ColdStorage,
    Inlay,
    InlayMetadata,
    Unknown,
}

fn is_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_flat_coldstorage_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("coldstorage_") else {
        return false;
    };
    let candidate = rest.strip_suffix(".json").unwrap_or(rest);
    is_uuid(candidate)
}

fn classify_entry(name: &str) -> EntryCategory {
    if name == DATABASE_ENTRY_NAME {
        EntryCategory::Database
    } else if name.starts_with("coldstorage/") || is_flat_coldstorage_name(name) {
        EntryCategory::ColdStorage
    } else if name.starts_with("inlay/") {
        EntryCategory::Inlay
    } else if name.starts_with("inlay_sidecar/")
        || name.starts_with("inlay_meta/")
        || name.starts_with("inlay_info/")
        || name.starts_with("inlay_thumb/")
    {
        EntryCategory::InlayMetadata
    } else if !name.contains('/')
        && !name.contains('\\')
        && name != "."
        && name != ".."
        && !name.ends_with(".risudat")
    {
        EntryCategory::Asset
    } else {
        EntryCategory::Unknown
    }
}

fn classify_outer_prefix(prefix: &[u8]) -> Option<BackupError> {
    if prefix.starts_with(b"Salted__")
        || prefix.starts_with(b"age-encryption.org/")
        || prefix.starts_with(b"-----BEGIN PGP ")
        || prefix.starts_with(b"RISUENC")
    {
        return Some(BackupError::EncryptedContainer);
    }
    if prefix.starts_with(b"PK\x03\x04")
        || prefix.starts_with(b"PK\x05\x06")
        || prefix.starts_with(b"PK\x07\x08")
    {
        return Some(BackupError::UnsupportedOuterContainer("zip archive"));
    }
    if prefix.starts_with(b"\x1f\x8b\x08") {
        return Some(BackupError::UnsupportedOuterContainer("gzip stream"));
    }
    if prefix.starts_with(b"\x28\xb5\x2f\xfd") {
        return Some(BackupError::UnsupportedOuterContainer("zstd stream"));
    }
    if prefix.starts_with(b"SQLite format 3\0") {
        return Some(BackupError::UnsupportedOuterContainer("sqlite database"));
    }
    if prefix.starts_with(b"\x00RISUSAVE\x00")
        || prefix.starts_with(b"RISUSAVE\x00")
        || prefix.starts_with(b"\x00\x00RISU")
    {
        return Some(BackupError::UnsupportedOuterContainer("raw risusave file"));
    }
    if prefix.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(BackupError::UnsupportedOuterContainer("png image"));
    }
    None
}

fn read_u32_or_eof<R: Read>(
    reader: &mut R,
    entry_index: u64,
) -> Result<Option<[u8; 4]>, BackupError> {
    let mut buf = [0u8; 4];
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(BackupError::Truncated { entry_index });
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(BackupError::Io {
                    operation: "read input",
                    kind: e.kind(),
                });
            }
        }
    }
    Ok(Some(buf))
}

fn read_exact_checked<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    entry_index: u64,
) -> Result<(), BackupError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Err(BackupError::Truncated { entry_index }),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(BackupError::Io {
                    operation: "read input",
                    kind: e.kind(),
                });
            }
        }
    }
    Ok(())
}

fn read_sniff_tail<R: Read>(reader: &mut R, initial: [u8; 4]) -> ([u8; 20], usize) {
    let mut prefix = [0u8; 20];
    prefix[..4].copy_from_slice(&initial);
    let mut filled = 4usize;
    while filled < prefix.len() {
        match reader.read(&mut prefix[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (prefix, filled)
}

fn checked_add_assign(target: &mut u64, delta: u64) -> Result<(), BackupError> {
    *target = target
        .checked_add(delta)
        .ok_or(BackupError::ArithmeticOverflow)?;
    Ok(())
}

fn process_stream<R: Read, W: Write>(
    mut reader: R,
    mut writer: Option<&mut W>,
    limits: Limits,
) -> Result<BackupSummary, BackupError> {
    let mut summary = BackupSummary::default();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut total_name_bytes: usize = 0;
    let mut name_stack = [0u8; MAX_ENTRY_NAME_BYTES];
    let mut name_heap: Vec<u8> = Vec::new();
    let mut stream_buf = vec![0u8; STREAM_BUFFER_BYTES];

    loop {
        let entry_index = summary.entries;
        let Some(name_len_bytes) = read_u32_or_eof(&mut reader, entry_index)? else {
            break;
        };

        let name_len_u32 = u32::from_le_bytes(name_len_bytes);
        let name_len =
            usize::try_from(name_len_u32).map_err(|_| BackupError::EntryNameTooLong {
                entry_index,
                max: limits.max_entry_name_bytes,
            })?;

        if name_len == 0 || name_len > limits.max_entry_name_bytes {
            if entry_index == 0 {
                let (prefix, len) = read_sniff_tail(&mut reader, name_len_bytes);
                if let Some(outer_err) = classify_outer_prefix(&prefix[..len]) {
                    return Err(outer_err);
                }
            }
            if name_len == 0 {
                return Err(BackupError::EmptyEntryName { entry_index });
            }
            return Err(BackupError::EntryNameTooLong {
                entry_index,
                max: limits.max_entry_name_bytes,
            });
        }

        if seen_names.len() >= limits.max_entry_count {
            return Err(BackupError::TooManyEntries {
                max: limits.max_entry_count,
            });
        }

        let next_total_name_bytes = total_name_bytes
            .checked_add(name_len)
            .ok_or(BackupError::ArithmeticOverflow)?;
        if next_total_name_bytes > limits.max_total_name_bytes {
            return Err(BackupError::TotalNameBytesExceeded {
                max: limits.max_total_name_bytes,
            });
        }

        let name_bytes: &mut [u8] = if name_len <= name_stack.len() {
            &mut name_stack[..name_len]
        } else {
            name_heap.resize(name_len, 0);
            &mut name_heap[..name_len]
        };
        read_exact_checked(&mut reader, name_bytes, entry_index)?;

        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| BackupError::InvalidEntryNameUtf8 { entry_index })?;
        if name.contains('\0') {
            return Err(BackupError::InvalidEntryNameNul { entry_index });
        }
        if name == ENCRYPTION_MARKER_NAME {
            return Err(BackupError::EncryptedBackup { entry_index });
        }

        if !seen_names.insert(name.to_owned()) {
            if name == DATABASE_ENTRY_NAME {
                return Err(BackupError::DuplicateDatabaseEntry { entry_index });
            }
            return Err(BackupError::DuplicateEntry { entry_index });
        }
        total_name_bytes = next_total_name_bytes;

        let mut data_len_bytes = [0u8; 4];
        read_exact_checked(&mut reader, &mut data_len_bytes, entry_index)?;
        let data_len = u64::from(u32::from_le_bytes(data_len_bytes));

        if data_len > limits.max_entry_data_bytes {
            return Err(BackupError::EntryDataTooLarge {
                entry_index,
                max: limits.max_entry_data_bytes,
            });
        }
        if name == DATABASE_ENTRY_NAME && data_len == 0 {
            return Err(BackupError::EmptyDatabaseEntry { entry_index });
        }

        if let Some(ref mut out) = writer {
            out.write_all(&name_len_bytes)
                .and_then(|()| out.write_all(name.as_bytes()))
                .and_then(|()| out.write_all(&data_len_bytes))
                .map_err(|e| BackupError::Io {
                    operation: "write output",
                    kind: e.kind(),
                })?;
        }

        let mut remaining = data_len;
        while remaining > 0 {
            let chunk_cap =
                usize::try_from(remaining.min(stream_buf.len() as u64)).unwrap_or(stream_buf.len());
            let read_len = loop {
                match reader.read(&mut stream_buf[..chunk_cap]) {
                    Ok(0) => return Err(BackupError::Truncated { entry_index }),
                    Ok(n) => break n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        return Err(BackupError::Io {
                            operation: "read input",
                            kind: e.kind(),
                        });
                    }
                }
            };
            if let Some(ref mut out) = writer {
                out.write_all(&stream_buf[..read_len])
                    .map_err(|e| BackupError::Io {
                        operation: "write output",
                        kind: e.kind(),
                    })?;
            }
            remaining -= read_len as u64;
        }

        let name_len_u64 = u64::from(name_len_u32);
        checked_add_assign(&mut summary.entries, 1)?;
        checked_add_assign(&mut summary.name_bytes, name_len_u64)?;
        checked_add_assign(&mut summary.payload_bytes, data_len)?;
        let entry_wire_bytes = 8u64
            .checked_add(name_len_u64)
            .and_then(|v| v.checked_add(data_len))
            .ok_or(BackupError::ArithmeticOverflow)?;
        checked_add_assign(&mut summary.total_bytes, entry_wire_bytes)?;

        match classify_entry(name) {
            EntryCategory::Database => {
                checked_add_assign(&mut summary.database_entries, 1)?;
                checked_add_assign(&mut summary.database_bytes, data_len)?;
            }
            EntryCategory::Asset => {
                checked_add_assign(&mut summary.asset_entries, 1)?;
                checked_add_assign(&mut summary.asset_bytes, data_len)?;
            }
            EntryCategory::ColdStorage => {
                checked_add_assign(&mut summary.coldstorage_entries, 1)?;
                checked_add_assign(&mut summary.coldstorage_bytes, data_len)?;
            }
            EntryCategory::Inlay => {
                checked_add_assign(&mut summary.inlay_entries, 1)?;
                checked_add_assign(&mut summary.inlay_bytes, data_len)?;
            }
            EntryCategory::InlayMetadata => {
                checked_add_assign(&mut summary.inlay_metadata_entries, 1)?;
                checked_add_assign(&mut summary.inlay_metadata_bytes, data_len)?;
            }
            EntryCategory::Unknown => {
                checked_add_assign(&mut summary.unknown_entries, 1)?;
                checked_add_assign(&mut summary.unknown_bytes, data_len)?;
            }
        }
    }

    if summary.entries == 0 {
        return Err(BackupError::EmptyInput);
    }
    if summary.database_entries == 0 {
        return Err(BackupError::MissingDatabaseEntry);
    }

    Ok(summary)
}

/// Validates a PocketRisu `.bin` backup stream and returns aggregate counts and sizes.
pub fn inspect_reader<R: Read>(reader: R, limits: Limits) -> Result<BackupSummary, BackupError> {
    process_stream::<R, io::Sink>(reader, None, limits)
}

/// Validates and copies all backup entries byte-for-byte from `reader` to `writer`.
pub fn roundtrip_stream<R: Read, W: Write>(
    reader: R,
    mut writer: W,
    limits: Limits,
) -> Result<BackupSummary, BackupError> {
    process_stream(reader, Some(&mut writer), limits)
}

fn open_input_file(input: &Path) -> Result<File, BackupError> {
    let file = match File::open(input) {
        Ok(file) => file,
        Err(e) => {
            if e.kind() == io::ErrorKind::PermissionDenied
                && fs::metadata(input).is_ok_and(|m| m.is_dir())
            {
                return Err(BackupError::Io {
                    operation: "open input",
                    kind: io::ErrorKind::IsADirectory,
                });
            }
            return Err(BackupError::Io {
                operation: "open input",
                kind: e.kind(),
            });
        }
    };
    if file
        .metadata()
        .map_err(|e| BackupError::Io {
            operation: "inspect input",
            kind: e.kind(),
        })?
        .is_dir()
    {
        return Err(BackupError::Io {
            operation: "open input",
            kind: io::ErrorKind::IsADirectory,
        });
    }
    Ok(file)
}

/// Validates a PocketRisu `.bin` backup file read-only and returns aggregate stats.
pub fn inspect_file(input: &Path, limits: Limits) -> Result<BackupSummary, BackupError> {
    let file = open_input_file(input)?;
    let reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, file);
    inspect_reader(reader, limits)
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn create_sibling_temp_file(parent_dir: &Path) -> Result<(File, TempFileGuard), BackupError> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    for _ in 0..64 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent_dir.join(format!(".pocketrisu-backup-{pid}-{seq}-{nanos}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => return Ok((file, TempFileGuard(candidate))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(BackupError::Io {
                    operation: "create temporary output",
                    kind: e.kind(),
                });
            }
        }
    }

    Err(BackupError::Io {
        operation: "create temporary output",
        kind: io::ErrorKind::AlreadyExists,
    })
}

fn publish_no_clobber(
    tmp_path: &Path,
    output: &Path,
    parent_dir: &Path,
) -> Result<(), BackupError> {
    // Never expose partially copied data at the final path. If hard links are
    // unavailable, fail rather than fall back to copying directly to output.
    match fs::hard_link(tmp_path, output) {
        Ok(()) => {
            #[cfg(unix)]
            if let Ok(dir) = File::open(parent_dir) {
                let _ = dir.sync_all();
            }
            #[cfg(not(unix))]
            let _ = parent_dir;
            Ok(()) // The guard removes the temporary name, not the destination.
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(BackupError::DestinationExists),
        Err(e) => Err(BackupError::Io {
            operation: "publish destination via hard link",
            kind: e.kind(),
        }),
    }
}

/// Validates `input` and writes a lossless byte-for-byte copy to `output` using
/// a temporary sibling file persisted atomically with no-clobber semantics.
pub fn roundtrip_file(
    input: &Path,
    output: &Path,
    limits: Limits,
) -> Result<BackupSummary, BackupError> {
    let raw_bytes = output.as_os_str().as_encoded_bytes();
    if output.file_name().is_none()
        || raw_bytes.ends_with(b"/")
        || raw_bytes.ends_with(b"\\")
        || raw_bytes.ends_with(b"/.")
        || raw_bytes.ends_with(b"\\.")
    {
        return Err(BackupError::InvalidDestination);
    }

    match fs::symlink_metadata(output) {
        Ok(_) => return Err(BackupError::DestinationExists),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(BackupError::Io {
                operation: "inspect destination",
                kind: e.kind(),
            });
        }
    }

    let parent_dir = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    let input_file = open_input_file(input)?;

    let (tmp_file, tmp_guard) = create_sibling_temp_file(parent_dir)?;
    let reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, input_file);
    let mut writer = BufWriter::with_capacity(STREAM_BUFFER_BYTES, tmp_file);

    let summary = roundtrip_stream(reader, &mut writer, limits)?;

    let tmp_file = writer.into_inner().map_err(|e| BackupError::Io {
        operation: "flush temporary output",
        kind: e.error().kind(),
    })?;
    tmp_file.sync_all().map_err(|e| BackupError::Io {
        operation: "sync temporary output",
        kind: e.kind(),
    })?;
    drop(tmp_file);

    publish_no_clobber(&tmp_guard.0, output, parent_dir)?;
    Ok(summary)
}
