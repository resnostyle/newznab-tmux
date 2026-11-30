//! NZB creation against a real MariaDB: claims, the written NZB, deferred and retried
//! failures, and the cleanup of collections after a write.
//!
//! Run with the schema loaded:
//! `NNTMUX_TEST_DATABASE_URL=mysql://root:check@127.0.0.1:33118/check cargo test -p nntmux-releases --test nzb_store -- --ignored`

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use nntmux_releases::nzb::create::{NzbRunReport, NzbWriter, create_nzbs};
use nntmux_releases::nzb::store::NzbStore;
use sqlx::MySqlPool;

const CATEGORY_ID: u32 = 9002;
const ROOT_CATEGORY_ID: u32 = 9001;

async fn reset(pool: &MySqlPool) {
    for table in [
        "release_nzb_creation_failures",
        "parts",
        "binaries",
        "collection_groups",
        "collections",
        "releases",
        "usenet_groups",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO root_categories (id, title, status) VALUES (?, 'Movies', 1) \
         ON DUPLICATE KEY UPDATE title = VALUES(title)",
    )
    .bind(ROOT_CATEGORY_ID)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO categories (id, title, status, root_categories_id, minsizetoformrelease, maxsizetoformrelease) \
         VALUES (?, 'HD', 1, ?, 0, 0) ON DUPLICATE KEY UPDATE title = VALUES(title), root_categories_id = VALUES(root_categories_id)",
    )
    .bind(CATEGORY_ID)
    .bind(ROOT_CATEGORY_ID)
    .execute(pool)
    .await
    .unwrap();
}

async fn group(pool: &MySqlPool, name: &str) -> u32 {
    let result = sqlx::query(
        "INSERT INTO usenet_groups (name, active, backfill, minsizetoformrelease, minfilestoformrelease) \
         VALUES (?, 1, 1, 0, 0)",
    )
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    u32::try_from(result.last_insert_id()).unwrap()
}

/// A release whose guid is derived from `tag`, so every test release is distinct.
async fn release(pool: &MySqlPool, group_id: u32, tag: u32) -> (u32, String) {
    let guid = format!("{tag:08x}-0000-0000-0000-000000000000");
    let leftguid = guid[..1].to_owned();
    let name = format!("Some.Release.{tag}-GRP");
    let result = sqlx::query(
        "INSERT INTO releases (name, searchname, guid, leftguid, groups_id, categories_id, postdate, adddate) \
         VALUES (?, ?, ?, ?, ?, ?, NOW(), NOW())",
    )
    .bind(&name)
    .bind(&name)
    .bind(&guid)
    .bind(&leftguid)
    .bind(group_id)
    .bind(CATEGORY_ID)
    .execute(pool)
    .await
    .unwrap();
    (u32::try_from(result.last_insert_id()).unwrap(), guid)
}

async fn collection(pool: &MySqlPool, group_id: u32, release_id: u32, tag: u32) -> u32 {
    let mut hash = [0u8; 20];
    hash[..4].copy_from_slice(&tag.to_be_bytes());
    let result = sqlx::query(
        "INSERT INTO collections (subject, fromname, xref, totalfiles, groups_id, collectionhash, filecheck, filesize, releases_id, noise, dateadded) \
         VALUES (?, 'poster@example.com', 'srv alt.binaries.test:1', 1, ?, ?, 0, 0, ?, '', NOW())",
    )
    .bind(format!("subject {tag}"))
    .bind(group_id)
    .bind(hash.to_vec())
    .bind(release_id)
    .execute(pool)
    .await
    .unwrap();
    u32::try_from(result.last_insert_id()).unwrap()
}

/// A binary expecting `total_parts` parts, with its own hash from `tag`.
async fn binary(
    pool: &MySqlPool,
    collection_id: u32,
    name: &str,
    tag: u32,
    total_parts: u32,
) -> u64 {
    let mut hash = [0u8; 16];
    hash[..4].copy_from_slice(&tag.to_be_bytes());
    sqlx::query(
        "INSERT INTO binaries (binaryhash, name, collections_id, totalparts) VALUES (?, ?, ?, ?)",
    )
    .bind(hash.to_vec())
    .bind(name)
    .bind(collection_id)
    .bind(total_parts)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_id()
}

async fn part(pool: &MySqlPool, binary_id: u64, part_number: u32, message_id: &str) {
    sqlx::query(
        "INSERT INTO parts (binaries_id, messageid, number, partnumber, size) VALUES (?, ?, ?, ?, 10)",
    )
    .bind(binary_id)
    .bind(message_id)
    .bind(part_number)
    .bind(part_number)
    .execute(pool)
    .await
    .unwrap();
}

/// One collection with one two-part binary, all under `release_id`.
async fn complete_release(pool: &MySqlPool, group_id: u32, release_id: u32, tag: u32) -> u32 {
    let collection_id = collection(pool, group_id, release_id, tag).await;
    let binary_id = binary(pool, collection_id, "file.rar", tag, 2).await;
    part(pool, binary_id, 1, "<p1@x>").await;
    part(pool, binary_id, 2, "<p2@x>").await;
    collection_id
}

async fn nzb_status(pool: &MySqlPool, release_id: u32) -> u64 {
    sqlx::query_scalar("SELECT CAST(nzbstatus AS UNSIGNED) FROM releases WHERE id = ?")
        .bind(release_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn claim_is_clear(pool: &MySqlPool, release_id: u32) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT nzb_creation_claimed_at IS NULL AND nzb_creation_claim_token IS NULL FROM releases WHERE id = ?",
    )
    .bind(release_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn failure_attempts(pool: &MySqlPool, release_id: u32) -> Option<u16> {
    sqlx::query_scalar("SELECT attempts FROM release_nzb_creation_failures WHERE releases_id = ?")
        .bind(release_id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

fn writer(base: &Path) -> NzbWriter {
    NzbWriter {
        store: NzbStore::new(base, 1),
        generated_comment: "NZB Generated by: NNTmux test".into(),
        site_comment: "NZB downloaded from NNTmux".into(),
        stream_rows: 1,
        sql_chunk: 500,
    }
}

fn gunzip(path: &Path) -> String {
    let mut text = String::new();
    GzDecoder::new(File::open(path).unwrap())
        .read_to_string(&mut text)
        .unwrap();
    text
}

async fn written_release_gets_an_nzb_and_loses_its_collections(pool: &MySqlPool, base: &Path) {
    let group_id = group(pool, "alt.binaries.test").await;
    let (release_id, guid) = release(pool, group_id, 1).await;
    let collection_id = complete_release(pool, group_id, release_id, 1).await;

    let report = create_nzbs(pool, &writer(base), Some(group_id), 10, "token-written")
        .await
        .unwrap();
    assert_eq!(
        report,
        NzbRunReport {
            written: 1,
            ..NzbRunReport::default()
        }
    );

    assert_eq!(nzb_status(pool, release_id).await, 1);
    assert!(claim_is_clear(pool, release_id).await);
    let path = NzbStore::new(base, 1).final_path(&guid);
    let text = gunzip(&path);
    assert!(
        text.contains("<meta type=\"category\">Movies &gt;HD</meta>"),
        "{text}"
    );
    assert!(
        text.contains("<file poster=\"poster@example.com\""),
        "{text}"
    );
    assert!(
        text.contains("<segment bytes=\"10\" number=\"1\">p1@x</segment>"),
        "{text}"
    );
    assert!(
        text.contains("<segment bytes=\"10\" number=\"2\">p2@x</segment>"),
        "{text}"
    );
    assert!(text.contains("<group>alt.binaries.test</group>"), "{text}");

    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM collections WHERE id = ?")
        .bind(collection_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

async fn a_release_with_an_empty_binary_is_left_for_php(pool: &MySqlPool, base: &Path) {
    let group_id = group(pool, "alt.binaries.test").await;
    let (release_id, guid) = release(pool, group_id, 2).await;
    let collection_id = collection(pool, group_id, release_id, 2).await;
    binary(pool, collection_id, "empty.rar", 2, 1).await;

    let report = create_nzbs(pool, &writer(base), Some(group_id), 10, "token-deferred")
        .await
        .unwrap();
    assert_eq!(report.deferred, 1);
    assert_eq!(report.written, 0);
    assert_eq!(nzb_status(pool, release_id).await, 0);
    assert!(claim_is_clear(pool, release_id).await);
    assert_eq!(failure_attempts(pool, release_id).await, None);
    assert!(!NzbStore::new(base, 1).final_path(&guid).exists());
}

async fn a_claim_held_by_another_run_is_skipped(pool: &MySqlPool, base: &Path) {
    let group_id = group(pool, "alt.binaries.test").await;
    let (release_id, _) = release(pool, group_id, 3).await;
    complete_release(pool, group_id, release_id, 3).await;
    sqlx::query("UPDATE releases SET nzb_creation_claimed_at = NOW(), nzb_creation_claim_token = 'other' WHERE id = ?")
        .bind(release_id)
        .execute(pool)
        .await
        .unwrap();

    let report = create_nzbs(pool, &writer(base), Some(group_id), 10, "token-skipped")
        .await
        .unwrap();
    assert_eq!(report, NzbRunReport::default());
    let token: Option<String> =
        sqlx::query_scalar("SELECT nzb_creation_claim_token FROM releases WHERE id = ?")
            .bind(release_id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(token.as_deref(), Some("other"));
}

async fn transient_failures_retry_until_php_takes_over(pool: &MySqlPool, scratch: &Path) {
    // A regular file where the NZB directory should be makes every write fail transiently.
    let blocked_base = scratch.join("not-a-directory");
    fs::write(&blocked_base, b"file").unwrap();

    let group_id = group(pool, "alt.binaries.test").await;
    let (release_id, _) = release(pool, group_id, 4).await;
    complete_release(pool, group_id, release_id, 4).await;
    let writer = writer(&blocked_base);

    let first = create_nzbs(pool, &writer, Some(group_id), 10, "token-retry-1")
        .await
        .unwrap();
    assert_eq!(first.retried, 1);
    assert_eq!(failure_attempts(pool, release_id).await, Some(1));

    let second = create_nzbs(pool, &writer, Some(group_id), 10, "token-retry-2")
        .await
        .unwrap();
    assert_eq!(second.retried, 1);
    assert_eq!(failure_attempts(pool, release_id).await, Some(2));

    let third = create_nzbs(pool, &writer, Some(group_id), 10, "token-retry-3")
        .await
        .unwrap();
    assert_eq!(third.deferred, 1);
    assert_eq!(failure_attempts(pool, release_id).await, Some(2));
    assert_eq!(nzb_status(pool, release_id).await, 0);
    assert!(claim_is_clear(pool, release_id).await);
}

#[tokio::test]
#[ignore = "needs NNTMUX_TEST_DATABASE_URL pointing at MariaDB with the schema loaded"]
async fn nzb_creation_round_trip_against_mariadb() {
    let url = std::env::var("NNTMUX_TEST_DATABASE_URL").expect("NNTMUX_TEST_DATABASE_URL");
    let pool = MySqlPool::connect(&url).await.expect("connect");
    let scratch: PathBuf =
        std::env::temp_dir().join(format!("nntmux-nzb-store-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).unwrap();

    reset(&pool).await;
    written_release_gets_an_nzb_and_loses_its_collections(&pool, &scratch.join("nzb")).await;
    reset(&pool).await;
    a_release_with_an_empty_binary_is_left_for_php(&pool, &scratch.join("nzb")).await;
    reset(&pool).await;
    a_claim_held_by_another_run_is_skipped(&pool, &scratch.join("nzb")).await;
    reset(&pool).await;
    transient_failures_retry_until_php_takes_over(&pool, &scratch).await;

    let _ = fs::remove_dir_all(&scratch);
}
