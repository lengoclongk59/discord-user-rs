use super::*;

fn fake_token() -> String {
    format!("{}.{}.{}", "A".repeat(26), "B".repeat(6), "C".repeat(38))
}

#[test]
fn reads_current_compressed_records_without_touching_source() {
    let source = tempfile::tempdir().unwrap();
    let key = b"_https://discord.com\0\x01token";
    let fake = fake_token();
    let value = format!("\x01\"{fake}\"");
    let mut db = DB::open(
        source.path(),
        Options {
            compressor: 1,
            ..Options::default()
        },
    )
    .unwrap();
    db.put(key, value.as_bytes()).unwrap();
    db.flush().unwrap();
    db.compact_range(b"", b"\xff").unwrap();
    // Keep the source locked: discovery must only open the copy.
    assert_eq!(read_tokens(source.path()).unwrap()[0].as_str(), fake);
    assert_eq!(db.get(key).unwrap().as_ref(), value.as_bytes());
    db.delete(key).unwrap();
    db.flush().unwrap();
    assert!(read_tokens(source.path()).unwrap().is_empty());
}

#[test]
fn restricts_origin_key_and_token_format() {
    let value = format!("\x01\"{}\"", fake_token());
    assert!(token_record(b"_https://evil.example\0\x01token", value.as_bytes()).is_none());
    assert!(token_record(b"_https://discord.com\0\x01other", value.as_bytes()).is_none());
    assert!(token_record(b"_https://discord.com\0\x01token", b"\x01\"garbage\"").is_none());
    let utf16 = std::iter::once(0)
        .chain(
            format!("\"{}\"", fake_token())
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        )
        .collect::<Vec<_>>();
    assert_eq!(
        token_record(b"_https://discord.com\0\x01token", &utf16)
            .unwrap()
            .as_str(),
        fake_token()
    );
    assert!(decode_string(b"\0x").is_none());
}

#[test]
fn keeps_encrypted_tokens_so_discovery_can_report_them() {
    let value = format!("\x01\"{ENCRYPTED_PREFIX}djEwAAAA\"");
    let token = token_record(b"_https://discord.com\0\x01token", value.as_bytes())
        .expect("an encrypted token must reach the caller to explain the failure");
    assert!(token.starts_with(ENCRYPTED_PREFIX));
}

#[test]
fn returns_only_the_current_token_value() {
    let source = tempfile::tempdir().unwrap();
    let key = b"_https://discord.com\0\x01token";
    let value = |blob: &str| format!("\x01\"{ENCRYPTED_PREFIX}{blob}\"");
    let mut db = DB::open(source.path(), Options::default()).unwrap();
    // The files keep an older value and another signed-in account's token,
    // and both sort before the current one.
    db.put(key, value("djEwBBBB").as_bytes()).unwrap();
    db.flush().unwrap();
    let other = format!("\x01{{\"1\":\"{ENCRYPTED_PREFIX}djEwAAAA\"}}");
    db.put(b"_https://discord.com\0\x01tokens", other.as_bytes())
        .unwrap();
    db.put(key, value("djEwCCCC").as_bytes()).unwrap();
    db.flush().unwrap();
    let tokens = read_tokens(source.path()).unwrap();
    let tokens: Vec<&str> = tokens.iter().map(|t| t.as_str()).collect();
    assert_eq!(tokens, [format!("{ENCRYPTED_PREFIX}djEwCCCC")]);
}
