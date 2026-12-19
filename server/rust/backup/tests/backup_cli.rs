use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use pocketrisu_backup::{
    inspect_file, inspect_reader, roundtrip_file, roundtrip_stream, BackupError, Limits,
    MAX_ENTRY_NAME_BYTES,
};

const MAGIC_RISUSAVE_RAW: &[u8] = &[0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7];
const MAGIC_RISUSAVE_COMPRESSED: &[u8] = &[0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 8];
const MAGIC_RISUSAVE_STREAM: &[u8] = &[0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 9];
const MAGIC_RISUSAVE_V2: &[u8] = b"RISUSAVE\0";

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pocketrisu-backup-test-{}-{}-{}",
            std::process::id(),
            id,
            label
        ));
        fs::create_dir_all(&path).expect("create test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn encode_entry_raw(name: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + name.len() + data.len());
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn encode_backup(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in entries {
        out.extend_from_slice(&encode_entry_raw(name.as_bytes(), data));
    }
    out
}

fn synthetic_db(magic: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(magic.len() + body.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(body);
    out
}

fn run_cli(args: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pocketrisu-backup"))
        .args(args)
        .output()
        .expect("run pocketrisu-backup binary")
}

fn run_cli_strs(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pocketrisu-backup"))
        .args(args)
        .output()
        .expect("run pocketrisu-backup binary")
}

fn list_dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read test dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

struct OneByteReader<R> {
    inner: R,
}

impl<R: Read> Read for OneByteReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.inner.read(&mut buf[..1])
    }
}

#[test]
fn inspect_and_roundtrip_supported_synthetic_fixture() {
    let dir = TempDir::new("SECRET_PATH_CANARY_valid");
    let input_path = dir.path().join("SECRET_FILE_CANARY.bin");
    let output_path = dir.path().join("roundtrip-out.bin");

    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"SECRET_DB_CONTENT_CANARY");
    let asset_a = b"SECRET_ASSET_BYTES_A";
    let asset_b = b""; // empty non-db entry is allowed
    let cold_nested = br#"{"character":{"name":"SECRET_CHAR_NAME"}}"#;
    let cold_flat = br#"{"character":{"name":"SECRET_FLAT_COLD"}}"#;
    let inlay_img = b"\x89PNG\r\n\x1a\nfake-inlay";
    let inlay_sidecar = br#"{"ext":"png","name":"SECRET_INLAY_NAME","type":"image"}"#;
    let inlay_meta = br#"{"charId":"SECRET_CHAR_ID"}"#;
    let inlay_legacy_info = br#"{"ext":"png"}"#;
    let inlay_legacy_thumb = b"thumb-bytes";

    let fixture = encode_backup(&[
        ("7365637265745f6173736574", asset_a),
        ("SECRET_KEY_CANARY.png", asset_b),
        (
            "coldstorage/3e9fad85-8041-4f4e-ad51-6a7f8e9fa0b4.json",
            cold_nested,
        ),
        (
            "coldstorage_11111111-2222-3333-4444-555555555555.json",
            cold_flat,
        ),
        ("inlay/SECRET_INLAY_ID.png", inlay_img),
        ("inlay_sidecar/SECRET_INLAY_ID", inlay_sidecar),
        ("inlay_meta/SECRET_INLAY_ID", inlay_meta),
        ("inlay_info/legacy-id", inlay_legacy_info),
        ("inlay_thumb/legacy-id", inlay_legacy_thumb),
        ("database.risudat", &db),
    ]);
    fs::write(&input_path, &fixture).expect("write fixture");

    let inspect_out = run_cli(&[Path::new("inspect"), &input_path]);
    assert!(
        inspect_out.status.success(),
        "inspect should succeed, stderr: {}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let stdout = String::from_utf8(inspect_out.stdout).expect("utf8 stdout");
    let stderr = String::from_utf8(inspect_out.stderr).expect("utf8 stderr");
    assert!(stderr.is_empty(), "expected empty stderr, got: {stderr}");

    assert!(stdout.contains("entries: 10\n"), "stdout was:\n{stdout}");
    assert!(
        stdout.contains(&format!("total_bytes: {}\n", fixture.len())),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("database_entries: 1\n"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("database_bytes: {}\n", db.len())),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("asset_entries: 2\n"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("coldstorage_entries: 2\n"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("inlay_entries: 1\n"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("inlay_metadata_entries: 4\n"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("unknown_entries: 0\n"),
        "stdout was:\n{stdout}"
    );

    // Privacy check: no keys, names, contents, or paths in inspect output.
    for canary in [
        "SECRET_PATH_CANARY",
        "SECRET_FILE_CANARY",
        "SECRET_DB_CONTENT_CANARY",
        "SECRET_ASSET_BYTES_A",
        "SECRET_KEY_CANARY",
        "SECRET_CHAR_NAME",
        "SECRET_FLAT_COLD",
        "SECRET_INLAY_ID",
        "SECRET_INLAY_NAME",
        "SECRET_CHAR_ID",
        "7365637265745f6173736574",
        "database.risudat",
        "3e9fad85-8041-4f4e-ad51-6a7f8e9fa0b4",
    ] {
        assert!(
            !stdout.contains(canary),
            "inspect stdout leaked private data `{canary}`:\n{stdout}"
        );
    }

    let rt_out = run_cli(&[Path::new("roundtrip"), &input_path, &output_path]);
    assert!(
        rt_out.status.success(),
        "roundtrip should succeed, stderr: {}",
        String::from_utf8_lossy(&rt_out.stderr)
    );
    assert_eq!(
        fs::read(&output_path).expect("read roundtrip output"),
        fixture,
        "roundtrip output must be byte-for-byte identical to input"
    );
    assert_eq!(
        fs::read(&input_path).expect("read input after roundtrip"),
        fixture,
        "input must never be modified"
    );
    assert_eq!(
        list_dir_entries(dir.path()),
        vec!["SECRET_FILE_CANARY.bin", "roundtrip-out.bin"],
        "no temporary sibling files may remain after roundtrip"
    );
}

#[test]
fn preserves_all_inner_save_variants_without_rewriting_framing() {
    for (label, magic) in [
        ("raw", MAGIC_RISUSAVE_RAW),
        ("compressed", MAGIC_RISUSAVE_COMPRESSED),
        ("stream", MAGIC_RISUSAVE_STREAM),
        ("v2", MAGIC_RISUSAVE_V2),
    ] {
        let db = synthetic_db(magic, &[0xde, 0xad, 0xbe, 0xef, 0x00, 0xff, 0x42]);
        let input = encode_backup(&[("database.risudat", &db)]);
        let mut out = Vec::new();
        let summary = roundtrip_stream(
            OneByteReader {
                inner: input.as_slice(),
            },
            &mut out,
            Limits::default(),
        )
        .unwrap_or_else(|e| panic!("variant {label} should succeed: {e}"));
        assert_eq!(summary.database_entries, 1);
        assert_eq!(summary.database_bytes, db.len() as u64);
        assert_eq!(
            out, input,
            "inner save framing must be preserved byte-for-byte"
        );
    }
}

#[test]
fn preserves_unknown_entry_types_losslessly() {
    let dir = TempDir::new("unknown_entries");
    let input_path = dir.path().join("in.bin");
    let output_path = dir.path().join("out.bin");

    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"db-body");
    let unknown_a = &[0x00, 0xff, 0x10, 0x20, 0xfe, 0xed];
    let unknown_b = br#"{"archived":true,"version":99}"#;
    let unknown_c = b"";
    let unknown_risudat = b"future-side-table";

    let fixture = encode_backup(&[
        ("database.risudat", &db),
        ("future_ns/nested/item.bin", unknown_a),
        ("archive/char-001.json", unknown_b),
        ("remotes/block-0.local.bin", unknown_c),
        ("future_meta.risudat", unknown_risudat),
    ]);
    fs::write(&input_path, &fixture).expect("write fixture");

    let inspect_out = run_cli(&[Path::new("inspect"), &input_path]);
    assert!(inspect_out.status.success());
    let stdout = String::from_utf8(inspect_out.stdout).expect("utf8 stdout");
    assert!(
        stdout.contains("entries: 5\n"),
        "expected 5 entries:\n{stdout}"
    );
    assert!(
        stdout.contains("unknown_entries: 4\n"),
        "expected 4 unknown entries:\n{stdout}"
    );
    let expected_unknown_bytes =
        unknown_a.len() + unknown_b.len() + unknown_c.len() + unknown_risudat.len();
    assert!(
        stdout.contains(&format!("unknown_bytes: {expected_unknown_bytes}\n")),
        "expected unknown_bytes={expected_unknown_bytes}:\n{stdout}"
    );

    let rt_out = run_cli(&[Path::new("roundtrip"), &input_path, &output_path]);
    assert!(rt_out.status.success());
    assert_eq!(fs::read(&output_path).expect("read output"), fixture);
}

#[test]
fn rejects_malformed_tails_and_truncations_without_leaving_artifacts() {
    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"valid-db-payload");
    let valid = encode_backup(&[("database.risudat", &db)]);
    let two_entries = encode_backup(&[
        ("database.risudat", &db),
        ("asset-1.png", b"asset-payload-bytes"),
    ]);

    let mut tail_bad_name_len = valid.clone();
    tail_bad_name_len.extend_from_slice(&((MAX_ENTRY_NAME_BYTES as u32) + 1).to_le_bytes());
    tail_bad_name_len.extend_from_slice(b"junk");

    let mut tail_mid_name = valid.clone();
    tail_mid_name.extend_from_slice(&10u32.to_le_bytes());
    tail_mid_name.extend_from_slice(b"short");

    let mut tail_mid_data_len = valid.clone();
    tail_mid_data_len.extend_from_slice(&3u32.to_le_bytes());
    tail_mid_data_len.extend_from_slice(b"abc");
    tail_mid_data_len.extend_from_slice(&[0x01, 0x02]);

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("partial_first_len", vec![0x01, 0x00]),
        ("tail_1_byte", [valid.as_slice(), &[0x01]].concat()),
        (
            "tail_3_bytes",
            [valid.as_slice(), &[0x01, 0x00, 0x00]].concat(),
        ),
        ("tail_mid_name", tail_mid_name),
        ("tail_mid_data_len", tail_mid_data_len),
        (
            "tail_mid_payload",
            two_entries[..two_entries.len() - 1].to_vec(),
        ),
        ("tail_oversize_name_len", tail_bad_name_len),
    ];

    for (label, bytes) in cases {
        let dir = TempDir::new(&format!("malformed_{label}"));
        let input_path = dir.path().join("bad.bin");
        let output_path = dir.path().join("out.bin");
        fs::write(&input_path, &bytes).expect("write bad fixture");

        let inspect_out = run_cli(&[Path::new("inspect"), &input_path]);
        assert!(
            !inspect_out.status.success(),
            "inspect should reject {label}"
        );

        let rt_out = run_cli(&[Path::new("roundtrip"), &input_path, &output_path]);
        assert!(!rt_out.status.success(), "roundtrip should reject {label}");
        assert!(
            !output_path.exists(),
            "output must not be created for {label}"
        );
        assert_eq!(
            list_dir_entries(dir.path()),
            vec!["bad.bin"],
            "no temp file may remain after rejecting {label}"
        );
    }
}

#[test]
fn rejects_output_collision_without_clobbering_destination_or_input() {
    let dir = TempDir::new("SECRET_COLLISION_PATH");
    let input_path = dir.path().join("input.bin");
    let output_path = dir.path().join("existing.bin");
    let dir_target = dir.path().join("existing_dir");
    fs::create_dir(&dir_target).expect("create dir target");

    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"db-data");
    let fixture = encode_backup(&[("database.risudat", &db)]);
    let sentinel = b"DO_NOT_OVERWRITE_SENTINEL";
    fs::write(&input_path, &fixture).expect("write input");
    fs::write(&output_path, sentinel).expect("write existing output");

    // Collision with existing regular file
    let res = run_cli(&[Path::new("roundtrip"), &input_path, &output_path]);
    assert!(!res.status.success(), "must reject existing output file");
    assert_eq!(
        fs::read(&output_path).expect("read existing output"),
        sentinel,
        "existing destination must remain untouched"
    );
    assert_eq!(
        fs::read(&input_path).expect("read input"),
        fixture,
        "input must remain untouched"
    );
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(
        !stderr.contains("SECRET_COLLISION_PATH"),
        "error must not leak paths: {stderr}"
    );

    // Collision where output == input
    let same_res = run_cli(&[Path::new("roundtrip"), &input_path, &input_path]);
    assert!(!same_res.status.success(), "must reject output == input");
    assert_eq!(fs::read(&input_path).expect("read input"), fixture);

    // Collision with existing directory
    let dir_res = run_cli(&[Path::new("roundtrip"), &input_path, &dir_target]);
    assert!(!dir_res.status.success(), "must reject existing directory");

    assert_eq!(
        list_dir_entries(dir.path()),
        vec!["existing.bin", "existing_dir", "input.bin"],
        "no temporary sibling files may remain after collision"
    );
}

#[test]
fn rejects_unsupported_and_encrypted_outer_containers_and_markers() {
    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"db-data");

    let zip_bytes = b"PK\x03\x04\x14\x00\x00\x00fake-zip-archive".to_vec();
    let gzip_bytes = b"\x1f\x8b\x08\x00\x00\x00\x00\x00fake-gzip".to_vec();
    let sqlite_bytes = b"SQLite format 3\0extra-sqlite-bytes".to_vec();
    let raw_risusave = synthetic_db(MAGIC_RISUSAVE_RAW, b"raw-save-not-backup-container");
    let v2_risusave = synthetic_db(MAGIC_RISUSAVE_V2, b"v2-save-not-backup-container");
    let openssl_enc = b"Salted__01234567ciphertext-bytes".to_vec();
    let age_enc = b"age-encryption.org/v1\n-> scrypt\n".to_vec();
    let random_ciphertext: Vec<u8> = (0..128u8)
        .map(|i| i.wrapping_mul(73).wrapping_add(199))
        .collect();

    let encrypted_marker_backup = encode_backup(&[
        ("some-asset.png", b"asset"),
        (
            "encryption.risudat",
            br#"{"time":1700000000000,"type":"account"}"#,
        ),
        ("database.risudat", &db),
    ]);

    assert!(matches!(
        inspect_reader(zip_bytes.as_slice(), Limits::default()),
        Err(BackupError::UnsupportedOuterContainer(_))
    ));
    assert!(matches!(
        inspect_reader(gzip_bytes.as_slice(), Limits::default()),
        Err(BackupError::UnsupportedOuterContainer(_))
    ));
    assert!(matches!(
        inspect_reader(sqlite_bytes.as_slice(), Limits::default()),
        Err(BackupError::UnsupportedOuterContainer(_))
    ));
    assert!(matches!(
        inspect_reader(raw_risusave.as_slice(), Limits::default()),
        Err(BackupError::UnsupportedOuterContainer(_))
    ));
    assert!(matches!(
        inspect_reader(v2_risusave.as_slice(), Limits::default()),
        Err(BackupError::UnsupportedOuterContainer(_))
    ));
    assert!(matches!(
        inspect_reader(openssl_enc.as_slice(), Limits::default()),
        Err(BackupError::EncryptedContainer)
    ));
    assert!(matches!(
        inspect_reader(age_enc.as_slice(), Limits::default()),
        Err(BackupError::EncryptedContainer)
    ));
    assert!(inspect_reader(random_ciphertext.as_slice(), Limits::default()).is_err());
    assert!(matches!(
        inspect_reader(encrypted_marker_backup.as_slice(), Limits::default()),
        Err(BackupError::EncryptedBackup { entry_index: 1 })
    ));

    // Verify CLI exit codes too
    let dir = TempDir::new("unsupported_cli");
    for (name, data) in [
        ("zip.bin", zip_bytes),
        ("encrypted_outer.bin", openssl_enc),
        ("encrypted_marker.bin", encrypted_marker_backup),
    ] {
        let p = dir.path().join(name);
        let out = dir.path().join(format!("out-{name}"));
        fs::write(&p, &data).expect("write unsupported fixture");
        assert!(!run_cli(&[Path::new("inspect"), &p]).status.success());
        assert!(!run_cli(&[Path::new("roundtrip"), &p, &out])
            .status
            .success());
        assert!(!out.exists());
    }
}

#[test]
fn rejects_missing_duplicate_and_empty_database_and_duplicate_entries_without_leaking_names() {
    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"db-data");

    // Missing database.risudat
    let missing_db = encode_backup(&[("only-asset.png", b"bytes")]);
    assert_eq!(
        inspect_reader(missing_db.as_slice(), Limits::default()),
        Err(BackupError::MissingDatabaseEntry)
    );

    // Duplicate database.risudat
    let dup_db = encode_backup(&[("database.risudat", &db), ("database.risudat", &db)]);
    assert_eq!(
        inspect_reader(dup_db.as_slice(), Limits::default()),
        Err(BackupError::DuplicateDatabaseEntry { entry_index: 1 })
    );

    // Empty database.risudat
    let empty_db = encode_backup(&[("database.risudat", b"")]);
    assert_eq!(
        inspect_reader(empty_db.as_slice(), Limits::default()),
        Err(BackupError::EmptyDatabaseEntry { entry_index: 0 })
    );

    // Duplicate non-database entry — ensure error message does not leak entry name
    let dup_asset = encode_backup(&[
        ("database.risudat", &db),
        ("SECRET_DUP_CANARY.png", b"a"),
        ("SECRET_DUP_CANARY.png", b"b"),
    ]);
    let err = inspect_reader(dup_asset.as_slice(), Limits::default()).unwrap_err();
    assert_eq!(err, BackupError::DuplicateEntry { entry_index: 2 });
    assert!(
        !err.to_string().contains("SECRET_DUP_CANARY"),
        "error leaked duplicate entry name: {err}"
    );

    // Invalid UTF-8 entry name and NUL in entry name — ensure no leakage
    let bad_utf8 = encode_entry_raw(b"SECRET_BAD_\xff_NAME", b"data");
    let err = inspect_reader(bad_utf8.as_slice(), Limits::default()).unwrap_err();
    assert_eq!(err, BackupError::InvalidEntryNameUtf8 { entry_index: 0 });
    assert!(!err.to_string().contains("SECRET_BAD"));

    let nul_name = encode_entry_raw(b"SECRET_NUL\0NAME", b"data");
    let err = inspect_reader(nul_name.as_slice(), Limits::default()).unwrap_err();
    assert_eq!(err, BackupError::InvalidEntryNameNul { entry_index: 0 });
    assert!(!err.to_string().contains("SECRET_NUL"));

    let empty_name = encode_entry_raw(b"", b"data");
    assert_eq!(
        inspect_reader(empty_name.as_slice(), Limits::default()),
        Err(BackupError::EmptyEntryName { entry_index: 0 })
    );
}

#[test]
fn enforces_limits_before_allocation_and_streams_multi_megabyte_payloads() {
    // Bogus huge name_len must be rejected immediately without allocating 4 GiB.
    let mut bogus_name_len = Vec::new();
    bogus_name_len.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        inspect_reader(bogus_name_len.as_slice(), Limits::default()),
        Err(BackupError::EntryNameTooLong { entry_index: 0, .. })
    ));

    // Tight custom limits
    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"0123456789");
    let three = encode_backup(&[("a.png", b"1"), ("b.png", b"2"), ("database.risudat", &db)]);
    assert_eq!(
        inspect_reader(
            three.as_slice(),
            Limits {
                max_entry_count: 2,
                ..Limits::default()
            }
        ),
        Err(BackupError::TooManyEntries { max: 2 })
    );
    assert_eq!(
        inspect_reader(
            three.as_slice(),
            Limits {
                max_total_name_bytes: 12,
                ..Limits::default()
            }
        ),
        Err(BackupError::TotalNameBytesExceeded { max: 12 })
    );
    assert_eq!(
        inspect_reader(
            three.as_slice(),
            Limits {
                max_entry_data_bytes: 8,
                ..Limits::default()
            }
        ),
        Err(BackupError::EntryDataTooLarge {
            entry_index: 2,
            max: 8
        })
    );

    // Multi-megabyte streaming fixture (2 MiB payload, > 32x the 64 KiB stream buffer)
    let large_payload = vec![0x5au8; 2 * 1024 * 1024];
    let large_backup = encode_backup(&[
        ("large-asset.bin", &large_payload),
        ("database.risudat", &db),
    ]);
    let mut out = Vec::new();
    let summary = roundtrip_stream(large_backup.as_slice(), &mut out, Limits::default())
        .expect("stream 2 MiB backup");
    assert_eq!(summary.entries, 2);
    assert_eq!(summary.asset_bytes, large_payload.len() as u64);
    assert_eq!(out, large_backup);
}

#[test]
fn cli_usage_errors_return_non_zero_and_help_succeeds() {
    assert!(run_cli_strs(&["--help"]).status.success());
    assert!(!run_cli_strs(&[]).status.success());
    assert!(!run_cli_strs(&["inspect"]).status.success());
    assert!(!run_cli_strs(&["roundtrip", "only-one-arg"])
        .status
        .success());
    assert!(!run_cli_strs(&["unknown-cmd", "a"]).status.success());
}

#[test]
fn enforces_exact_entry_name_boundary_and_never_uses_names_as_paths() {
    let dir = TempDir::new("name_boundary_and_path_safety");
    let input_path = dir.path().join("in.bin");
    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"db-body");

    let max_name = "a".repeat(MAX_ENTRY_NAME_BYTES);
    let over_max_name = "a".repeat(MAX_ENTRY_NAME_BYTES + 1);

    let at_limit = encode_backup(&[
        (&max_name, b"ok"),
        ("../escape-attempt.txt", b"stay-inside-container"),
        (r"nested\windows\path.bin", b"win-sep"),
        ("CON", b"device-name"),
        ("database.risudat", &db),
    ]);
    fs::write(&input_path, &at_limit).expect("write at_limit fixture");

    // Run roundtrip using a bare relative output filename in the temp directory.
    let rt_out = Command::new(env!("CARGO_BIN_EXE_pocketrisu-backup"))
        .current_dir(dir.path())
        .args(["roundtrip", "in.bin", "relative-out.bin"])
        .output()
        .expect("run roundtrip with relative output");
    assert!(
        rt_out.status.success(),
        "roundtrip at exact 1024-byte name limit should succeed: {}",
        String::from_utf8_lossy(&rt_out.stderr)
    );
    let rt_stdout = String::from_utf8(rt_out.stdout).expect("utf8 stdout");
    assert!(!rt_stdout.contains("escape-attempt"));
    assert!(!rt_stdout.contains("relative-out.bin"));
    assert_eq!(
        fs::read(dir.path().join("relative-out.bin")).expect("read relative out"),
        at_limit
    );
    assert_eq!(
        list_dir_entries(dir.path()),
        vec!["in.bin", "relative-out.bin"],
        "entry names must never create files on the filesystem"
    );

    let over_limit = encode_backup(&[(&over_max_name, b"too-long"), ("database.risudat", &db)]);
    assert_eq!(
        inspect_reader(over_limit.as_slice(), Limits::default()),
        Err(BackupError::EntryNameTooLong {
            entry_index: 0,
            max: MAX_ENTRY_NAME_BYTES
        })
    );

    // Missing input error must not leak the filesystem path.
    let missing_path = dir.path().join("SECRET_MISSING_FILE_CANARY.bin");
    let missing_out = run_cli(&[Path::new("inspect"), &missing_path]);
    assert!(!missing_out.status.success());
    let stderr = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        !stderr.contains("SECRET_MISSING_FILE_CANARY"),
        "missing input stderr leaked path: {stderr}"
    );
}

#[test]
fn rejects_directory_inspect_and_trailing_separator_output() {
    let dir = TempDir::new("SECRET_DIR_INSPECT_CANARY");
    let db = synthetic_db(MAGIC_RISUSAVE_RAW, b"db-body");
    let fixture = encode_backup(&[("database.risudat", &db)]);
    let input_path = dir.path().join("in.bin");
    fs::write(&input_path, &fixture).expect("write fixture");

    // Library + CLI inspect on a directory must fail cleanly without leaking the directory path.
    let err = inspect_file(dir.path(), Limits::default()).unwrap_err();
    assert!(matches!(err, BackupError::Io { operation: "open input", .. }));
    let cli_dir = run_cli(&[Path::new("inspect"), dir.path()]);
    assert!(!cli_dir.status.success());
    let stderr = String::from_utf8_lossy(&cli_dir.stderr);
    assert!(
        !stderr.contains("SECRET_DIR_INSPECT_CANARY"),
        "directory inspect stderr leaked path: {stderr}"
    );

    // Trailing separator / dot destinations must be rejected before creating any temp file.
    for suffix in ["out.bin/", r"out.bin\", "missing/."] {
        let bad_out = PathBuf::from(format!("{}{}{}", dir.path().display(), std::path::MAIN_SEPARATOR, suffix));
        let rt_err = roundtrip_file(&input_path, &bad_out, Limits::default()).unwrap_err();
        assert_eq!(rt_err, BackupError::InvalidDestination);
        let cli_rt = run_cli(&[Path::new("roundtrip"), &input_path, &bad_out]);
        assert!(!cli_rt.status.success());
    }
    assert_eq!(
        list_dir_entries(dir.path()),
        vec!["in.bin"],
        "trailing separator rejection must not leave temp files"
    );
}
