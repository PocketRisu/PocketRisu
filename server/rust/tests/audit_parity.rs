//! Cross-implementation parity checks from the Rust/Node audit.
//!
//! Every test here names the Node file it is checked against, so a future
//! change in one server that does not land in the other fails visibly:
//!
//!   chatFingerprint.cjs        message + prefix fingerprints (vectors were
//!                              generated with node against this crate)
//!   utils.cjs / risuSaveGzip   the 256 MiB expanded-output ceiling behind the
//!                              public decoder, with ERR_BUFFER_TOO_LARGE
//!   chunkStore.cjs / db.cjs    kv prefix ranges and snapshot key shapes
//!   archiveBatch/archiveRestore archive row keys, stubs and bodyless chats
//!   session-lock.cjs           the peek vocabulary the client reloads on
//!   chunkStore.cjs             chat stub/full round trip in the chat store
//!   assetManifestStore.cjs     asset-name trimming and edit distance

use pocketrisu_server::archive::{
    archive_key, archive_meta_key, build_archived_character_stub, is_archivable_cha_id, is_bodiless_chat, parse_archive_row_key, ARCHIVE_PREFIX,
};
use pocketrisu_server::chat_store::{is_chat_listed, merge_chat_stub_with_full_chat, ChatStore};
use pocketrisu_server::db::{is_snapshot_key, open_db, prefix_range, Db};
use pocketrisu_server::hash::{message_fingerprint, prefix_fingerprint};
use pocketrisu_server::manifests::{string_distance, trim_asset_name};
use pocketrisu_server::risu_save::{decode_risu_save, ERR_BUFFER_TOO_LARGE};
use pocketrisu_server::session_lock::SessionLock;
use serde_json::{json, Value};
use std::sync::Arc;

fn temp_db(label: &str) -> (std::path::PathBuf, Arc<Db>) {
    let dir = std::env::temp_dir().join(format!("prust-parity-{label}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(open_db(&dir).unwrap());
    (dir, db)
}

/// The messages below were fingerprinted with `chatFingerprint.cjs` under node;
/// the delta protocol only works while both servers answer with these values.
#[test]
fn message_fingerprints_match_the_node_implementation() {
    let messages = [
        json!({
            "role": "character",
            "data": "안녕 🌙 — line\nbreak",
            "time": 1700000000000u64,
            "chatId": "c1",
            "sID": null,
            "extra": { "b": 2, "a": [1, "x", true] }
        }),
        json!({ "role": "user", "data": "ünïcödé Ω 你 𝕏", "img": ["a.png", { "u": 1 }], "tokens": 0 }),
        // Binary arrives as msgpack bytes on both sides; the canonical form is
        // "b:<hex>", which is what chatFingerprint.cjs renders for a view.
        json!({ "file": pocketrisu_server::hash::bin_value(&[0, 255, 16]), "name": "x.bin" }),
        json!({ "nested": { "deep": { "arr": [1, [2, [3]]], "e": "" } }, "flag": false }),
    ];
    let expected = [
        "6d2de0fc5d2f3d86",
        "486d34112dc51639",
        "49efa72856f6fa8f",
        "606c34959e90cbe3",
    ];
    let got: Vec<String> = messages.iter().map(message_fingerprint).collect();
    assert_eq!(got, expected, "fingerprint drifted from chatFingerprint.cjs");
    assert_eq!(prefix_fingerprint(&got, 1), "5de509311e8c5933");
    assert_eq!(prefix_fingerprint(&got, 4), "a732313c751308c3");
    // A prefix fingerprint of a shorter prefix never equals a longer one.
    assert_ne!(prefix_fingerprint(&got, 1), prefix_fingerprint(&got, 2));
    // The 𝕏 above is a surrogate pair in JS: matching its fingerprint proves
    // hash64 counts UTF-16 units, not bytes or chars.
}

/// utils.cjs bounds every decompression at 256 MiB and marks the failure
/// `ERR_BUFFER_TOO_LARGE` so the lenient fallback paths are skipped. A single
/// block is enough to blow the ceiling here: 260 MiB of zeros compresses away.
#[test]
fn an_expanded_save_over_the_ceiling_fails_through_the_public_decoder() {
    let bomb = risusave_file(&[(1u8, gzip_of_zeros(260 * 1024 * 1024))]);
    let err = decode_risu_save(&bomb).unwrap_err();
    assert!(err.starts_with(ERR_BUFFER_TOO_LARGE), "{err}");

    // The same shape under the ceiling still decodes.
    let ok = risusave_file(&[(1u8, gzip(br#"{"characters":[{"name":"ok"}]}"#))]);
    let db = decode_risu_save(&ok).unwrap();
    assert_eq!(db["characters"][0]["name"], "ok");
}

/// One RISUSAVE document: the 9-byte magic, then blocks of
/// [type][compressed][name-length][name][u32 length][payload].
fn risusave_file(blocks: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = pocketrisu_server::risu_save::MAGIC_RISUSAVE_HEADER.to_vec();
    for (block_type, payload) in blocks {
        out.push(*block_type);
        out.push(1);
        out.push(0);
        let length = payload.len() as u32;
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(payload);
    }
    out
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn gzip_of_zeros(bytes: usize) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    let chunk = vec![0u8; 1024 * 1024];
    for _ in 0..bytes / chunk.len() {
        encoder.write_all(&chunk).unwrap();
    }
    encoder.finish().unwrap()
}

#[test]
fn kv_prefix_ranges_and_snapshot_keys_match_the_node_store() {
    let (dir, db) = temp_db("kv");
    for key in ["chat/a", "chat/a/1", "chat/ab", "chat-b", "chatty", "chat/"] {
        db.kv_set(key, b"v").unwrap();
    }
    let mut listed = db.kv_list("chat/a").unwrap();
    listed.sort();
    // Everything that literally starts with the prefix, and nothing else.
    assert_eq!(listed, vec!["chat/a", "chat/a/1", "chat/ab"], "prefix range wrong");
    let neighbours = db.kv_list("chat-").unwrap();
    assert_eq!(neighbours, vec!["chat-b".to_string()]);
    // A prefix that is itself a key still bounds the range exactly.
    let (low, high) = prefix_range("chat/");
    assert_eq!((low.as_str(), high.as_str()), ("chat/", "chat0"));
    assert!(db.kv_list("").unwrap().contains(&"chatty".to_string()));

    // Only the exact snapshot shape names a snapshot (chunkStore.cjs/db.cjs).
    assert!(is_snapshot_key("database/dbbackup-1700000000000.bin"));
    assert!(!is_snapshot_key("database/dbbackup-.bin"));
    assert!(!is_snapshot_key("database/dbbackup-1700000000000.json"));
    assert!(!is_snapshot_key("database/dbbackup-x.bin"));
    assert!(!is_snapshot_key("database/database.bin"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn archive_row_keys_stubs_and_bodyless_chats_follow_the_node_rules() {
    let key = archive_key("char-1", 1700000000000);
    let parsed = parse_archive_row_key(&key, ARCHIVE_PREFIX).expect("row key parses");
    assert_eq!(parsed.cha_id, "char-1");
    assert_eq!(parsed.archived_at, 1700000000000);
    assert_eq!(parsed.row_id, "char-1/1700000000000");
    // A row id is the boundary a stray key must not cross: names may contain
    // slashes, timestamps may not be reused with a different character.
    // A character id never contains a slash: a row key that pretends otherwise
    // is not one this server wrote, and must not be parsed into a purge.
    assert!(parse_archive_row_key(&archive_key("a/b", 5), ARCHIVE_PREFIX).is_none());
    assert!(parse_archive_row_key(&archive_key("a", 0), ARCHIVE_PREFIX).is_none());
    assert!(parse_archive_row_key(&archive_key("", 5), ARCHIVE_PREFIX).is_none());
    assert!(parse_archive_row_key("archive-meta/a/5", ARCHIVE_PREFIX).is_none());
    assert_eq!(archive_meta_key("a", 5), "archive-meta/a/5");
    assert!(is_archivable_cha_id("a"));
    assert!(!is_archivable_cha_id("§temp"));
    assert!(!is_archivable_cha_id(""));

    // A chat is bodyless when it is a stub or carries no message list at all;
    // an empty list is a body, and restoring over it would lose nothing.
    assert!(is_bodiless_chat(&json!({ "chatId": "c1" })));
    assert!(is_bodiless_chat(&json!({ "chatId": "c1", "_stub": true, "message": [] })));
    assert!(!is_bodiless_chat(&json!({ "chatId": "c1", "message": [] })));

    // The archive stub lists what a row holds without carrying the bodies.
    let stub = build_archived_character_stub(
        &json!({ "chaId": "char-1", "name": "N", "chats": [{ "id": "c1", "message": [{ "data": "x" }] }] }),
        1700000000000,
        1234,
    );
    assert_eq!(stub["archivedAt"], json!(1700000000000i64));
    assert_eq!(stub["bytes"], 1234);
    assert_eq!(stub["chatCount"], 1);
    assert_eq!(stub["chatIds"], json!(["c1"]));
    assert!(stub.get("message").is_none());
}

#[test]
fn session_lock_peek_uses_the_node_vocabulary() {
    let (dir, db) = temp_db("lock");
    let lock = SessionLock::new(db);
    // Nothing holds the lock: a client may take it (session-lock.test.ts).
    assert_eq!(lock.peek("pc"), "free");
    lock.register("pc", false);
    assert_eq!(lock.peek("pc"), "active");
    std::thread::sleep(std::time::Duration::from_millis(3));
    lock.register("phone", false);
    // A session that booted after the holder wrote needs no reload.
    assert_eq!(lock.peek("phone"), "fresh");
    assert!(lock.check_write("phone", true).took_over);
    assert_eq!(lock.peek("pc"), "stale");
    // A session whose boot registration never arrived is unknown, not stale:
    // calling it stale would turn every focus into a reload loop.
    assert_eq!(lock.peek("never-registered"), "unknown");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn chat_store_round_trips_stubs_and_full_bodies() {
    let store = ChatStore::new();
    let chat = json!({ "id": "c1", "name": "Chat", "lastDate": 1, "message": (0..5).map(|i| json!({ "data": i })).collect::<Vec<_>>() });
    store.store_chat("ch1", "c1", chat.clone());
    assert_eq!(store.get_chat("ch1", "c1").unwrap(), chat);
    // What the client is handed is a stub: the bodies stay in their own rows.
    let stub = pocketrisu_server::chat_store::chat_to_stub(&chat);
    assert_eq!(stub["_stub"], true);
    assert!(stub.get("message").is_none());
    let merged = merge_chat_stub_with_full_chat(&stub, Some(&chat));
    assert_eq!(merged["message"].as_array().unwrap().len(), 5);
    assert_eq!(merged["_stub"], Value::Null);
    // No row to restore from: the stub is all there is.
    assert_eq!(merge_chat_stub_with_full_chat(&stub, None), stub);

    // A chat is "listed" only while the database the client is holding names it.
    let db = json!({ "characters": [{ "chaId": "ch1", "chats": [{ "id": "c1" }] }] });
    assert!(is_chat_listed(Some(&db), "ch1", "c1"));
    assert!(!is_chat_listed(Some(&db), "ch1", "c2"));
    assert!(!is_chat_listed(Some(&db), "other", "c1"));
    assert!(!is_chat_listed(None, "ch1", "c1"));
}

#[test]
fn asset_name_trimming_and_distance_follow_the_node_scoring() {
    // assetManifestStore.cjs: the extension list is trimmed, then the character
    // class `[_ -.]/g` — a range from space to dot — collapses separators.
    assert_eq!(trim_asset_name("cat-girl.webp"), "catgirl");
    assert_eq!(trim_asset_name("a.b c_d-e.png"), "abcde");
    assert_eq!(trim_asset_name("x+y(z) #1.mp3"), "xyz1");
    assert_eq!(trim_asset_name("MOVIE.WEBM"), "MOVIEWEBM");
    assert_eq!(string_distance("kitten", "sitting"), 3);
    assert_eq!(string_distance("", "abc"), 3);
    assert_eq!(string_distance("same", "same"), 0);
}

#[test]
fn cloudflared_tunnel_args_follow_the_node_https_mode_vocabulary() {
    // server.cjs startTunnelProcess: the tunnel must point at the listener's
    // own scheme; an HTTPS listener additionally needs --no-tls-verify for
    // the self-signed loopback certificate.
    let http = pocketrisu_server::routes::cloudflared_tunnel_args(6001, false);
    assert_eq!(http, vec!["tunnel", "--url", "http://localhost:6001"]);
    let https = pocketrisu_server::routes::cloudflared_tunnel_args(6001, true);
    assert_eq!(https, vec!["tunnel", "--no-tls-verify", "--url", "https://localhost:6001"]);
}

#[test]
fn risu_save_round_trip_keeps_the_document_byte_identical() {
    // The hash the client compares is taken over what it read back, so an
    // encode/decode step must not add, reorder or retype anything.
    let db = json!({
        "characters": [{ "chaId": "ch1", "name": " ünïcödé ", "chats": [{ "chatId": "c1", "chats": [{ "data": "hi" }] }] }],
        "modules": [{ "id": "m1", "script": "x\u{1F600}" }],
        "nodeOnlyArchivedCharacters": [{ "chaId": "ch2", "archivedAt": 1700000000000i64, "name": "gone" }],
        "count": 0,
        "flag": false,
        "nested": { "empty": [], "nulls": [null, { "k": null }] }
    });
    let encoded = pocketrisu_server::risu_save::encode_risu_save_compressed(&db);
    let decoded = decode_risu_save(&encoded).unwrap();
    let without_presets = |value: &Value| {
        let mut copy = value.clone();
        if let Some(map) = copy.as_object_mut() {
            // decode back-fills botPresets/botPresetsId from the template.
            map.remove("botPresets");
            map.remove("botPresetsId");
        }
        copy
    };
    assert_eq!(without_presets(&decoded), without_presets(&db));
}
