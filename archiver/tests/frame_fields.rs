//! Text styles, mentions, link previews with their pictures, and quote details, against a real MariaDB: written
//! live by the ingester, and backfilled from `signal_frames`. The frames are
//! real ones with ids replaced.
//!
//! Skips when `SIGNAL_TEST_DATABASE_URL` is unset, and refuses to skip in CI.

use serde_json::{Value, json};
use signal_archiver::db::{
    BACKFILL_EVENTS, BACKFILL_GROUP_CALLS, BACKFILL_LINK_PREVIEWS, BACKFILL_MENTIONS,
    BACKFILL_PREVIEW_IMAGES, BACKFILL_QUOTES, BACKFILL_TEXT_STYLES, Db,
};
use signal_archiver::parse::{Action, parse_frame};
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

async fn connect() -> Option<(Db, MySqlPool)> {
    let Ok(url) = std::env::var("SIGNAL_TEST_DATABASE_URL") else {
        // A skip passes, so CI must not skip.
        assert!(
            std::env::var("CI").is_err(),
            "SIGNAL_TEST_DATABASE_URL is unset in CI: the frame-field writes would \
             skip and would ship unverified"
        );
        eprintln!("SIGNAL_TEST_DATABASE_URL unset — skipping");
        return None;
    };
    let db = Db::connect(&url).await.expect("migrations apply");
    let pool = MySqlPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect to SIGNAL_TEST_DATABASE_URL");
    Some((db, pool))
}

/// A sender and timestamps nothing else in the database can be using.
fn ids(slot: i64) -> (String, i64) {
    let pid = i64::from(std::process::id());
    (
        format!("frame-fields-{pid}-{slot}"),
        1_700_000_000_000 + pid * 1_000 + slot * 10,
    )
}

fn sent(me: &str, ts: i64, extra: Value) -> Value {
    let mut sent = json!({"destinationUuid": me, "timestamp": ts, "expiresInSeconds": 0});
    for (k, v) in extra.as_object().unwrap() {
        sent[k] = v.clone();
    }
    json!({"envelope": {"sourceUuid": me, "timestamp": ts,
                        "syncMessage": {"sentMessage": sent}}})
}

fn styled(me: &str, ts: i64) -> Value {
    sent(
        me,
        ts,
        json!({"message": "Hello bold italic strike-through mono-space, spoiler, mono strike",
               "textStyles": [
                   {"length": 4, "start": 6, "style": "BOLD"},
                   {"length": 11, "start": 54, "style": "MONOSPACE"},
                   {"length": 11, "start": 54, "style": "STRIKETHROUGH"}]}),
    )
}

fn linked(me: &str, ts: i64) -> Value {
    sent(
        me,
        ts,
        json!({"message": "https://xinutec.org",
               "previews": [{"description": "", "image": null,
                             "title": "Welcome to nginx!", "url": "https://xinutec.org"}]}),
    )
}

fn pictured(me: &str, ts: i64) -> Value {
    sent(
        me,
        ts,
        json!({"message": "https://example.org/article",
               "previews": [{"description": "", "title": "An article",
                             "url": "https://example.org/article",
                             "image": {"caption": null, "contentType": "image/jpeg",
                                       "height": 280, "id": "preview-image.jpg",
                                       "isVoiceNote": false, "size": 5702,
                                       "uploadTimestamp": ts, "width": 280}}]}),
    )
}

fn mentioning(me: &str, ts: i64) -> Value {
    sent(
        me,
        ts,
        json!({"message": "\u{FFFC} \u{FFFC} are you coming?",
               "groupInfo": {"groupId": "GID==", "type": "DELIVER"},
               "mentions": [
                   {"length": 1, "name": "+440000000001", "number": "+440000000001",
                    "start": 0, "uuid": "u-alice"},
                   {"length": 1, "name": "+440000000002", "number": "+440000000002",
                    "start": 2, "uuid": "u-bob"}]}),
    )
}

fn reply(me: &str, ts: i64, target: i64) -> Value {
    sent(
        me,
        ts,
        json!({"message": "This is many styles.",
               "quote": {"attachments": [], "author": "+440000000000", "authorUuid": me,
                         "id": target, "text": "Hello bold italic"}}),
    )
}

async fn styles_of(pool: &MySqlPool, me: &str, ts: i64) -> Vec<(String, i32, i32)> {
    sqlx::query_as(
        "SELECT s.style, s.start_utf16, s.length_utf16
           FROM signal_text_styles s JOIN messages m ON m.id = s.message_id
          WHERE m.sender_uuid = ? AND m.server_ts = ?
          ORDER BY s.start_utf16, s.style",
    )
    .bind(me)
    .bind(ts)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn previews_of(
    pool: &MySqlPool,
    me: &str,
    ts: i64,
) -> Vec<(i32, String, Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT p.position, p.url, p.title, p.description
           FROM signal_link_previews p JOIN messages m ON m.id = p.message_id
          WHERE m.sender_uuid = ? AND m.server_ts = ?
          ORDER BY p.position",
    )
    .bind(me)
    .bind(ts)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn preview_images_of(
    pool: &MySqlPool,
    me: &str,
    ts: i64,
) -> Vec<(Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT p.image_id, p.image_content_type
           FROM signal_link_previews p JOIN messages m ON m.id = p.message_id
          WHERE m.sender_uuid = ? AND m.server_ts = ?
          ORDER BY p.position",
    )
    .bind(me)
    .bind(ts)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn mentions_of(pool: &MySqlPool, me: &str, ts: i64) -> Vec<(i32, i32, String)> {
    sqlx::query_as(
        "SELECT x.start_utf16, x.length_utf16, x.uuid
           FROM signal_mentions x JOIN messages m ON m.id = x.message_id
          WHERE m.sender_uuid = ? AND m.server_ts = ?
          ORDER BY x.start_utf16",
    )
    .bind(me)
    .bind(ts)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn expected_mentions() -> Vec<(i32, i32, String)> {
    vec![(0, 1, "u-alice".into()), (2, 1, "u-bob".into())]
}

fn expected_preview_image() -> Vec<(Option<String>, Option<String>)> {
    vec![(Some("preview-image.jpg".into()), Some("image/jpeg".into()))]
}

async fn quote_of(pool: &MySqlPool, me: &str, ts: i64) -> (Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT quote_author_uuid, quote_text FROM messages
          WHERE sender_uuid = ? AND server_ts = ?",
    )
    .bind(me)
    .bind(ts)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn expected_styles() -> Vec<(String, i32, i32)> {
    vec![
        ("BOLD".into(), 6, 4),
        ("MONOSPACE".into(), 54, 11),
        ("STRIKETHROUGH".into(), 54, 11),
    ]
}

fn expected_previews() -> Vec<(i32, String, Option<String>, Option<String>)> {
    vec![(
        0,
        "https://xinutec.org".into(),
        Some("Welcome to nginx!".into()),
        None,
    )]
}

async fn ingest(db: &Db, frame: &Value) {
    let Action::Message(m) = parse_frame(frame).action else {
        panic!("not a message");
    };
    db.upsert_conversation(&m.thread_id).await.unwrap();
    let id = db.insert_message(&m).await.unwrap().expect("a new row");
    db.insert_text_styles(id, &m.styles).await.unwrap();
    db.insert_mentions(id, &m.mentions).await.unwrap();
    for (position, p) in m.previews.iter().enumerate() {
        db.insert_link_preview(id, position, p, None).await.unwrap();
    }
}

#[tokio::test]
async fn the_ingester_keeps_styles_previews_and_the_quote() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let (me, ts) = ids(1);
    ingest(&db, &styled(&me, ts)).await;
    ingest(&db, &linked(&me, ts + 1)).await;
    ingest(&db, &reply(&me, ts + 2, ts)).await;
    ingest(&db, &pictured(&me, ts + 3)).await;
    ingest(&db, &mentioning(&me, ts + 4)).await;

    assert_eq!(styles_of(&pool, &me, ts).await, expected_styles());
    assert_eq!(previews_of(&pool, &me, ts + 1).await, expected_previews());
    assert_eq!(
        preview_images_of(&pool, &me, ts + 1).await,
        vec![(None, None)]
    );
    assert_eq!(
        preview_images_of(&pool, &me, ts + 3).await,
        expected_preview_image()
    );
    assert_eq!(mentions_of(&pool, &me, ts + 4).await, expected_mentions());
    assert_eq!(
        quote_of(&pool, &me, ts + 2).await,
        (Some(me.clone()), Some("Hello bold italic".into()))
    );
}

/// Rows written before these columns existed learn them from their kept
/// frames, and running the backfill again adds nothing.
#[tokio::test]
async fn the_backfill_reads_them_from_the_kept_frames() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let (me, ts) = ids(2);
    let thread = format!("dm:{me}");
    for (frame, t, body) in [
        (
            styled(&me, ts),
            ts,
            "Hello bold italic strike-through mono-space, spoiler, mono strike",
        ),
        (linked(&me, ts + 1), ts + 1, "https://xinutec.org"),
        (reply(&me, ts + 2, ts), ts + 2, "This is many styles."),
        (pictured(&me, ts + 3), ts + 3, "https://example.org/article"),
        (
            mentioning(&me, ts + 4),
            ts + 4,
            "\u{FFFC} \u{FFFC} are you coming?",
        ),
    ] {
        assert!(db.record_signal_frame(&frame).await.unwrap());
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing)
             VALUES (?, ?, ?, ?, 1)",
        )
        .bind(&thread)
        .bind(&me)
        .bind(t)
        .bind(body)
        .execute(&pool)
        .await
        .unwrap();
    }

    for _ in 0..2 {
        for stmt in [
            BACKFILL_QUOTES,
            BACKFILL_TEXT_STYLES,
            BACKFILL_LINK_PREVIEWS,
            BACKFILL_PREVIEW_IMAGES,
            BACKFILL_MENTIONS,
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
    }

    assert_eq!(styles_of(&pool, &me, ts).await, expected_styles());
    assert_eq!(previews_of(&pool, &me, ts + 1).await, expected_previews());
    assert_eq!(
        preview_images_of(&pool, &me, ts + 1).await,
        vec![(None, None)]
    );
    assert_eq!(
        preview_images_of(&pool, &me, ts + 3).await,
        expected_preview_image()
    );
    assert_eq!(
        quote_of(&pool, &me, ts + 2).await,
        (Some(me.clone()), Some("Hello bold italic".into()))
    );
    assert_eq!(mentions_of(&pool, &me, ts + 4).await, expected_mentions());
    // The other rows gained nothing they did not carry.
    assert!(mentions_of(&pool, &me, ts).await.is_empty());
    assert!(styles_of(&pool, &me, ts + 1).await.is_empty());
    assert!(previews_of(&pool, &me, ts).await.is_empty());
    assert_eq!(quote_of(&pool, &me, ts).await, (None, None));
}

/// A group call's update, from someone else (`dataMessage`): a real frame's
/// fields, with the ids replaced.
fn their_group_call(them: &str, ts: i64, era: &str) -> Value {
    json!({"envelope": {"sourceUuid": them, "timestamp": ts,
        "dataMessage": {"expiresInSeconds": 0, "groupCallUpdate": {"eraId": era},
                        "groupInfo": {"groupId": "GID==", "groupName": "Family",
                                      "revision": 7, "type": "DELIVER"},
                        "message": null, "timestamp": ts, "viewOnce": false}}})
}

/// Our own update for the same call, synced from the phone.
fn our_group_call(me: &str, ts: i64, era: &str) -> Value {
    sent(
        me,
        ts,
        json!({"groupCallUpdate": {"eraId": era}, "message": null,
               "groupInfo": {"groupId": "GID==", "groupName": "Family",
                             "revision": 7, "type": "DELIVER"}}),
    )
}

async fn era_of(pool: &MySqlPool, sender: &str, ts: i64) -> Option<String> {
    sqlx::query_scalar(
        "SELECT group_call_era FROM messages WHERE sender_uuid = ? AND server_ts = ?",
    )
    .bind(sender)
    .bind(ts)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_ingester_keeps_a_group_calls_era() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let (me, ts) = ids(3);
    let them = format!("{me}-them");
    ingest(&db, &our_group_call(&me, ts, "e0a1b2c3d4e5f607")).await;
    ingest(&db, &their_group_call(&them, ts + 1, "e0a1b2c3d4e5f607")).await;
    ingest(&db, &styled(&me, ts + 2)).await;
    assert_eq!(
        era_of(&pool, &me, ts).await.as_deref(),
        Some("e0a1b2c3d4e5f607")
    );
    assert_eq!(
        era_of(&pool, &them, ts + 1).await.as_deref(),
        Some("e0a1b2c3d4e5f607")
    );
    assert_eq!(era_of(&pool, &me, ts + 2).await, None);
}

/// Group-call rows stored before the column existed learn their call from
/// the kept frames; a text message gains nothing.
#[tokio::test]
async fn the_backfill_reads_group_calls_from_the_kept_frames() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let (me, ts) = ids(4);
    let them = format!("{me}-them");
    for (frame, sender, t, body, out) in [
        (
            our_group_call(&me, ts, "f1e2d3c4b5a69788"),
            &me,
            ts,
            None,
            1,
        ),
        (
            their_group_call(&them, ts + 1, "f1e2d3c4b5a69788"),
            &them,
            ts + 1,
            None,
            0,
        ),
        (styled(&me, ts + 2), &me, ts + 2, Some("Hello"), 1),
    ] {
        assert!(db.record_signal_frame(&frame).await.unwrap());
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing)
             VALUES ('group:GID==', ?, ?, ?, ?)",
        )
        .bind(sender)
        .bind(t)
        .bind(body)
        .bind(out)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(BACKFILL_GROUP_CALLS)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        era_of(&pool, &me, ts).await.as_deref(),
        Some("f1e2d3c4b5a69788")
    );
    assert_eq!(
        era_of(&pool, &them, ts + 1).await.as_deref(),
        Some("f1e2d3c4b5a69788")
    );
    assert_eq!(era_of(&pool, &me, ts + 2).await, None);
}

/// Our pin of one of their messages, synced from the phone: a real frame's
/// fields, with the ids replaced.
fn our_pin(me: &str, ts: i64, them: &str, target: i64) -> Value {
    sent(
        me,
        ts,
        json!({"message": null, "pinMessage": {"pinDurationSeconds": 604800,
               "targetAuthor": them, "targetAuthorNumber": null,
               "targetAuthorUuid": them, "targetSentTimestamp": target}}),
    )
}

/// The same pin taken back.
fn our_unpin(me: &str, ts: i64, them: &str, target: i64) -> Value {
    sent(
        me,
        ts,
        json!({"message": null, "unpinMessage": {"targetAuthor": them,
               "targetAuthorNumber": null, "targetAuthorUuid": them,
               "targetSentTimestamp": target}}),
    )
}

/// Their app handing over the key to their name and picture: no words, and
/// nothing Signal shows in the chat.
fn their_profile_key(them: &str, ts: i64) -> Value {
    json!({"envelope": {"sourceUuid": them, "timestamp": ts,
        "dataMessage": {"expiresInSeconds": 0, "hasProfileKey": true,
                        "isEndSession": false, "isExpirationUpdate": false,
                        "isProfileKeyUpdate": true, "message": null,
                        "timestamp": ts, "viewOnce": false}}})
}

async fn event_of(
    pool: &MySqlPool,
    sender: &str,
    ts: i64,
) -> (Option<String>, Option<i64>, Option<String>) {
    sqlx::query_as(
        "SELECT CAST(event AS CHAR), event_target_ts, event_target_author
           FROM messages WHERE sender_uuid = ? AND server_ts = ?",
    )
    .bind(sender)
    .bind(ts)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_ingester_keeps_what_a_pin_points_at_and_marks_a_profile_key_update() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let (me, ts) = ids(5);
    let them = format!("{me}-them");
    ingest(&db, &our_pin(&me, ts, &them, ts - 7)).await;
    ingest(&db, &our_unpin(&me, ts + 1, &them, ts - 7)).await;
    ingest(&db, &their_profile_key(&them, ts + 2)).await;
    ingest(&db, &styled(&me, ts + 3)).await;
    assert_eq!(
        event_of(&pool, &me, ts).await,
        (Some("pin".into()), Some(ts - 7), Some(them.clone()))
    );
    assert_eq!(
        event_of(&pool, &me, ts + 1).await,
        (Some("unpin".into()), Some(ts - 7), Some(them.clone()))
    );
    assert_eq!(
        event_of(&pool, &them, ts + 2).await,
        (Some("profile_key".into()), None, None)
    );
    assert_eq!(event_of(&pool, &me, ts + 3).await, (None, None, None));
}

/// Rows stored before the columns existed learn from the kept frames what
/// they were; a text message gains nothing.
#[tokio::test]
async fn the_backfill_reads_pins_and_profile_key_updates_from_the_kept_frames() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let (me, ts) = ids(6);
    let them = format!("{me}-them");
    for (frame, sender, t, body, out) in [
        (our_pin(&me, ts, &them, ts - 7), &me, ts, None, 1),
        (our_unpin(&me, ts + 1, &them, ts - 7), &me, ts + 1, None, 1),
        (their_profile_key(&them, ts + 2), &them, ts + 2, None, 0),
        (styled(&me, ts + 3), &me, ts + 3, Some("Hello"), 1),
    ] {
        assert!(db.record_signal_frame(&frame).await.unwrap());
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(format!("dm:{them}"))
        .bind(sender)
        .bind(t)
        .bind(body)
        .bind(out)
        .execute(&pool)
        .await
        .unwrap();
    }
    for _ in 0..2 {
        sqlx::query(BACKFILL_EVENTS).execute(&pool).await.unwrap();
    }
    assert_eq!(
        event_of(&pool, &me, ts).await,
        (Some("pin".into()), Some(ts - 7), Some(them.clone()))
    );
    assert_eq!(
        event_of(&pool, &me, ts + 1).await,
        (Some("unpin".into()), Some(ts - 7), Some(them.clone()))
    );
    assert_eq!(
        event_of(&pool, &them, ts + 2).await,
        (Some("profile_key".into()), None, None)
    );
    assert_eq!(event_of(&pool, &me, ts + 3).await, (None, None, None));
}

/// A message and its parts land together or not at all: a re-delivered frame
/// is a duplicate and adds no parts, so a message stored without them would
/// stay without them.
#[tokio::test]
async fn a_message_is_never_stored_without_its_parts() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let (me, ts) = ids(40);
    let frame = sent(
        &me,
        ts,
        json!({"message": "with a file",
               "attachments": [{"id": "a", "contentType": "x".repeat(300), "size": 1}]}),
    );
    let Action::Message(m) = parse_frame(&frame).action else {
        panic!("a message");
    };
    let stored = signal_archiver::db::StoredFiles {
        previews: vec![],
        attachments: vec![Some("/attachments/a".into())],
    };
    // The attachment row cannot be written: its type is too long.
    assert!(db.store_message(&m, &stored).await.is_err());
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE sender_uuid = ? AND server_ts = ?")
            .bind(&me)
            .bind(ts)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 0, "the message went in without its attachment");
    assert!(!db.has_message(&me, ts).await.unwrap());
}
