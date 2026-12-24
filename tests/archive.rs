//! Tests for the archive query/normalisation layer.
//!
//! Pure units always run. The database tests seed a fixture into
//! `MESSAGES_TEST_DATABASE_URL`, which must be a throwaway database: every table
//! in it is dropped, and the archiver's migrations rebuild it. Skipped when it is
//! unset, except in CI; CI and the gate supply one. Never point it at the real
//! signal database.

use messages::archive::{
    self, ConversationKind, DeliveryState, EXCERPT_CHARS, MessageKind, Origin, PageDir, call_text,
    encode_cursor, escape_like, excerpt, parse_cursor,
};

// ---- pure units (no DB) -----------------------------------------------------

/// An `Action` renders as `* nick <body>`, so the body is a verb phrase. An
/// unanswered call has no duration.
#[test]
fn a_call_reads_as_something_its_sender_did() {
    assert_eq!(
        call_text(Some(3273), Some("hangup"), true).as_deref(),
        Some("made a 55-minute video call")
    );
    assert_eq!(
        call_text(Some(42), Some("hangup"), false).as_deref(),
        Some("made a 42-second call")
    );
    assert_eq!(
        call_text(Some(7_200), Some("hangup"), false).as_deref(),
        Some("made a 2-hour call")
    );
    assert_eq!(
        call_text(None, Some("missed"), false).as_deref(),
        Some("made a call that went unanswered"),
        "no duration is the record of nobody answering, not a call of no length"
    );
    assert_eq!(
        call_text(None, Some("elsewhere"), false).as_deref(),
        Some("made a call (elsewhere)")
    );
    assert_eq!(call_text(None, None, false), None);
}

#[test]
fn escape_like_neutralises_wildcards() {
    assert_eq!(escape_like("hi"), "%hi%");
    assert_eq!(escape_like("a%b_c"), "%a\\%b\\_c%");
    assert_eq!(escape_like("back\\slash"), "%back\\\\slash%");
}

#[test]
fn cursor_round_trips_and_rejects_garbage() {
    assert_eq!(
        parse_cursor(&encode_cursor(1_717_000_000_000, 42)),
        Some((1_717_000_000_000, 42))
    );
    // Malformed: `None`, and the API starts from the newest page.
    assert_eq!(parse_cursor("nope"), None);
    assert_eq!(parse_cursor("123_"), None);
    assert_eq!(parse_cursor("_9"), None);
    assert_eq!(parse_cursor(""), None);
}

#[test]
fn an_excerpt_is_one_line_and_never_splits_a_character() {
    assert_eq!(excerpt(None), None);
    assert_eq!(excerpt(Some("")), None);
    assert_eq!(excerpt(Some("   \n  ")), None);
    assert_eq!(excerpt(Some("hoi")), Some("hoi".to_string()));

    // One line: the body's own breaks are folded.
    assert_eq!(
        excerpt(Some("two\nlines\there")),
        Some("two lines here".to_string())
    );

    // Exactly at the bound: no ellipsis.
    let exact = "a".repeat(EXCERPT_CHARS);
    assert_eq!(excerpt(Some(&exact)), Some(exact.clone()));
    let over = "a".repeat(EXCERPT_CHARS + 1);
    assert_eq!(excerpt(Some(&over)), Some(format!("{exact}…")));

    // By character: each of these is multi-byte, so a byte cut would panic.
    let emoji = "🐉".repeat(EXCERPT_CHARS + 10);
    let cut = excerpt(Some(&emoji)).unwrap();
    assert_eq!(cut.chars().count(), EXCERPT_CHARS + 1, "120 + the ellipsis");
    assert!(cut.starts_with("🐉🐉"));
    let cyrillic = "я".repeat(EXCERPT_CHARS + 10);
    assert_eq!(
        excerpt(Some(&cyrillic)).unwrap().chars().count(),
        EXCERPT_CHARS + 1
    );
}

// ---- end-to-end against a real MariaDB --------------------------------------

use sqlx::mysql::MySqlPoolOptions;
use sqlx::{AssertSqlSafe, MySqlPool};

use messages::config::Config;
use messages::ids::{
    ApiId, SignalAttachmentId, SignalPreviewId, SignalRowId, SignalSendId, TgRowId, TgSendId,
    TranscriptId,
};
use messages::irc_send::IrcSender;
use messages::state::AppState;

#[path = "support/database.rs"]
mod database;
#[path = "support/config.rs"]
mod support;

async fn test_pool() -> Option<MySqlPool> {
    let url = database::database_url()?;
    let pool = MySqlPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect to MESSAGES_TEST_DATABASE_URL");
    Some(pool)
}

/// The fixture is seeded once per process: `seed` drops and recreates the
/// tables, so per-test seeding races under parallel tests.
///
/// A test that writes must touch only rows no other test asserts on, and leaves
/// them: `irc_messages` is append-only, as in production, and the archiver's
/// triggers keep `irc_conversation_stats` in step with it.
static FIXTURE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

/// A pool onto the seeded fixture, or None when the DB tests are being skipped.
async fn seeded_pool() -> Option<MySqlPool> {
    let pool = test_pool().await?;
    FIXTURE.get_or_init(|| seed(&pool)).await;
    Some(pool)
}

/// The Google Chat tables, from the one-off importer that owns them: the `"""`
/// strings of `import_gchat.py`'s `DDL` list, run as it runs them.
fn gchat_ddl() -> Vec<&'static str> {
    let src = include_str!("../archiver/tools/import_gchat.py");
    let (_, rest) = src
        .split_once("DDL = [")
        .expect("import_gchat.py declares DDL");
    let (list, _) = rest.split_once("\n]").expect("DDL is a closed list");
    list.split("\"\"\"").skip(1).step_by(2).collect()
}

async fn seed(pool: &MySqlPool) {
    // A throwaway database: everything in it goes.
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = DATABASE()",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    for t in tables {
        sqlx::query(AssertSqlSafe(format!("DROP TABLE `{t}`")))
            .execute(pool)
            .await
            .unwrap();
    }
    // The archiver owns these tables, so its own migrations make them, not a copy.
    let url = database::database_url().expect("seeded only when the tests run");
    signal_archiver::db::Db::connect_with(url.parse().expect("a database URL"))
        .await
        .expect("the archiver's schema");
    for stmt in gchat_ddl() {
        sqlx::query(AssertSqlSafe(stmt))
            .execute(pool)
            .await
            .expect("the Google Chat importer's schema");
    }
    // The app's own tables: a page with a link in it reads `link_images`.
    messages::db::ensure_schema(pool)
        .await
        .expect("the app's own tables");

    // Signal: a DM (Alice) with 4 messages + reactions, and a group with 1.
    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES ('dm:alice','dm','Alice'),('group:g1','group','Grp')").execute(pool).await.unwrap();
    sqlx::query("INSERT INTO contacts (uuid, display_name) VALUES ('alice','Alice'),('me','Me')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited) VALUES
         ('dm:alice','alice',1000,'hi',0,0,0),
         ('dm:alice','me',2000,'yo',1,0,0),
         ('dm:alice','alice',3000,'edited one',0,0,1),
         ('dm:alice','me',4000,'gone',1,1,0),
         ('group:g1','alice',5000,'grp findme msg',0,0,0)",
    ).execute(pool).await.unwrap();
    // ts=3000's edit: a revision row, which is a version, not a fifth message.
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited, edit_of_ts)
         VALUES ('dm:alice','alice',3500,'edited once more',0,0,0,3000)",
    )
    .execute(pool)
    .await
    .unwrap();
    // Quotes, by UPDATE so the thread keeps its four messages: one resolves, one
    // targets a deleted message, one a timestamp the archive does not hold.
    sqlx::query(
        "UPDATE messages SET quote_target_ts = CASE server_ts
             WHEN 2000 THEN 1000
             WHEN 3000 THEN 4000
             WHEN 1000 THEN 999
         END
         WHERE thread_id = 'dm:alice' AND server_ts IN (1000, 2000, 3000)",
    )
    .execute(pool)
    .await
    .unwrap();

    // On the ts=2000 message: 👍 from two authors (count 2), 😂 removed (excluded).
    sqlx::query(
        "INSERT INTO reactions (thread_id, target_ts, author_uuid, emoji, reaction_ts, removed) VALUES
         ('dm:alice',2000,'alice','👍',2100,0),
         ('dm:alice',2000,'bob','👍',2200,0),
         ('dm:alice',2000,'carol','😂',2300,1)",
    ).execute(pool).await.unwrap();

    // A thread whose 4 messages share server_ts 1500; the id orders them. Four
    // senders, since Signal's timestamps are unique per sender (`uniq_sender_ts`).
    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES ('dm:tie','dm','Tie')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited) VALUES
         ('dm:tie','alice',1500,'tie a',0,0,0),
         ('dm:tie','bob',1500,'tie b',0,0,0),
         ('dm:tie','carol',1500,'tie c',0,0,0),
         ('dm:tie','dave',1500,'tie d',0,0,0)",
    ).execute(pool).await.unwrap();

    // A thread for receipts. `observed_at` is 1970-01-01 00:00:01, so capture
    // began at 1000ms, and the message at 900 predates it.
    sqlx::query(
        "INSERT INTO conversations (thread_id, type, name) VALUES ('dm:receipts','dm','Receipts')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited) VALUES
         ('dm:receipts','me',900,'before we listened',1,0,0),
         ('dm:receipts','me',1200,'read by her',1,0,0),
         ('dm:receipts','alice',1250,'her words',0,0,0),
         ('dm:receipts','me',1300,'delivered only',1,0,0),
         ('dm:receipts','me',1400,'nothing back',1,0,0)",
    ).execute(pool).await.unwrap();
    // Two traps: `(1200,'me','read')` is my linked device reading my own
    // message, and `(1250,'me','read')` a read of a message Alice sent.
    sqlx::query(
        "INSERT INTO signal_receipts (target_ts, author_uuid, kind, when_ts, observed_at) VALUES
         (1200,'alice','delivery',1210,FROM_UNIXTIME(1)),
         (1200,'alice','read',1220,FROM_UNIXTIME(1)),
         (1200,'me','read',1230,FROM_UNIXTIME(1)),
         (1250,'me','read',1260,FROM_UNIXTIME(1)),
         (1300,'alice','delivery',1310,FROM_UNIXTIME(1))",
    )
    .execute(pool)
    .await
    .unwrap();

    // Google Chat: a DM (Bob) with messages and a reaction, and an empty group.
    sqlx::query("INSERT INTO gchat_conversations (group_id, name, is_dm) VALUES ('gc1','Bob',1),('gc2','Team',0)").execute(pool).await.unwrap();
    sqlx::query(
        // `sender_id` lets a reactor resolve to a name; `g-carol` has never
        // spoken, so falls back to the id. `m2` quote-replies `m1`; `m3` replies
        // to a message the archive does not hold.
        "INSERT INTO gchat_messages (group_id, msg_id, reply_to_msg_id, sender_id, sender_name, is_self, ts_us, text) VALUES
         ('gc1','m1',NULL,'g-bob','Bob',0,6000000,'hello findme'),
         ('gc1','m2','m1','g-me','Me',1,7000000,'hey'),
         ('gc1','m3','gone','g-bob','Bob',0,8000000,'answering something missing')",
    )
    .execute(pool)
    .await
    .unwrap();
    let m2: i64 =
        sqlx::query_scalar("SELECT id FROM gchat_messages WHERE group_id='gc1' AND msg_id='m2'")
            .fetch_one(pool)
            .await
            .unwrap();
    // One picture whose bytes we hold and one we only know about.
    sqlx::query(
        "INSERT INTO gchat_attachments (message_id, name, mime, width, height, uuid, stored_path)
         VALUES (?, 'holiday.jpg', 'image/jpeg', 800, 600, 'u-1', 'abc123'),
                (?, 'lost.webp', 'image/webp', 1080, 745, 'u-2', NULL)",
    )
    .bind(m2)
    .bind(m2)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO gchat_reactions (message_id, emoji, cnt) VALUES (?, '❤️', 3)")
        .bind(m2)
        .execute(pool)
        .await
        .unwrap();
    // Two of three reactors are named, as when the second capture is partial.
    sqlx::query(
        "INSERT INTO gchat_reaction_authors (message_id, emoji, reactor_id) VALUES
         (?, '❤️', 'g-bob'), (?, '❤️', 'g-carol')",
    )
    .bind(m2)
    .bind(m2)
    .execute(pool)
    .await
    .unwrap();

    // Two attachments on the ts=1000 message: an image with bytes, and a
    // metadata-only PDF.
    let hi: i64 =
        sqlx::query_scalar("SELECT id FROM messages WHERE thread_id='dm:alice' AND server_ts=1000")
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO attachments (message_id, content_type, file_name, size_bytes, stored_path) VALUES
         (?, 'image/jpeg', 'pic.jpg', 1234, '/attachments/pic_jpg'),
         (?, 'application/pdf', 'doc.pdf', 5678, NULL)",
    ).bind(hi).bind(hi).execute(pool).await.unwrap();

    // IRC: a channel, a query, and irssi's status window. Each carries
    // non-speech rows (a join, a notice) the queries must exclude.
    sqlx::query(
        // The last two are one target on two networks.
        "INSERT INTO irc_conversations (network, target, is_channel, is_status) VALUES
         ('net','#chan',1,0),('net','carol',0,0),('net','me',0,1),
         ('xinutec','s_20',0,0),('euirc','s_20',0,0)",
    )
    .execute(pool)
    .await
    .unwrap();
    let chan: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='#chan'")
        .fetch_one(pool)
        .await
        .unwrap();
    let carol: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='carol'")
        .fetch_one(pool)
        .await
        .unwrap();
    let status: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='me'")
        .fetch_one(pool)
        .await
        .unwrap();
    // 2020-01-01 00:00:00Z is 1577836800. Three of the channel's lines share
    // 00:01, and line 3 is written before line 2: the tail stored it, and the
    // import filled line 2 later. The log's line order is theirs.
    sqlx::query(
        "INSERT INTO irc_messages (conversation_id, source_tag, file_date, line_no, sent_at, nick, is_self, kind, text) VALUES
         (?,'net','2020-01-01',1,'2020-01-01 00:00:00','alice',0,'event','alice has joined #chan'),
         (?,'net','2020-01-01',3,'2020-01-01 00:01:00','me',1,'message','second'),
         (?,'net','2020-01-01',2,'2020-01-01 00:01:00','alice',0,'message','first findme'),
         (?,'net','2020-01-01',4,'2020-01-01 00:01:00','alice',0,'action','waves'),
         (?,'net','2020-01-01',5,'2020-01-01 00:02:00','irc.example.invalid',0,'notice','findme in a notice')",
    )
    .bind(chan).bind(chan).bind(chan).bind(chan).bind(chan)
    .execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO irc_messages (conversation_id, source_tag, file_date, line_no, sent_at, nick, is_self, kind, text) VALUES
         (?,'net','2020-01-01',1,'2020-01-01 00:03:00','carol',0,'message','hello there')",
    )
    .bind(carol)
    .execute(pool).await.unwrap();
    // The `s_20` pair, in 2019, at distinct times.
    for (net, day) in [("xinutec", "2019-01-02"), ("euirc", "2019-01-01")] {
        let id: i32 = sqlx::query_scalar(
            "SELECT id FROM irc_conversations WHERE network=? AND target='s_20'",
        )
        .bind(net)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO irc_messages (conversation_id, source_tag, file_date, line_no, sent_at, nick, is_self, kind, text)
             VALUES (?,?,?,1,?,'s_20',0,'message','same target, other network')",
        )
        .bind(id).bind(net).bind(day).bind(format!("{day} 12:00:00"))
        .execute(pool).await.unwrap();
    }
    // The newest IRC rows, which must never surface. The second is a message:
    // `is_status` excludes the window whatever it holds, separately from the
    // `kind` filter.
    sqlx::query(
        "INSERT INTO irc_messages (conversation_id, source_tag, file_date, line_no, sent_at, nick, is_self, kind, text) VALUES
         (?,'net','2020-01-01',1,'2020-01-01 00:09:00','irc.example.invalid',0,'notice','findme motd'),
         (?,'net','2020-01-01',2,'2020-01-01 00:10:00','me',1,'message','findme note to self')",
    )
    .bind(status).bind(status)
    .execute(pool).await.unwrap();

    // Telegram: a DM and a channel, with a service event, a message edited
    // twice, a retracted one, and two sharing a second. Ids are written in their
    // folded form rather than computed.
    sqlx::query(
        "INSERT INTO telegram_conversations (id, kind, name, username) VALUES
            (4242, 'dm', 'Tessa', 'tessa'),
            (-1000000000055, 'channel', 'Announcements', NULL),
            (-77, 'group', 'Klaverjas', NULL)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO telegram_messages
            (conversation_id, msg_id, sent_at, sender_id, sender_name, is_outgoing,
             kind, text, edited_at, deleted) VALUES
            (4242, 10, 1700000000, 4242, 'Tessa', 0, 'message', 'hoi', NULL, 0),
            (4242, 11, 1700000060, 777, 'Me', 1, 'message', 'ook hoi', NULL, 0),
            (4242, 12, 1700000060, 4242, 'Tessa', 0, 'message', 'same second', NULL, 0),
            (4242, 13, 1700000120, 4242, 'Tessa', 0, 'message', 'third go', 1700000500, 0),
            (4242, 14, 1700000180, 4242, 'Tessa', 0, 'message', 'forget it', NULL, 1),
            (4242, 15, 1700000240, 4242, 'Tessa', 0, 'service', 'changed the photo', NULL, 0),
            (4242, 16, 1700000260, 777, 'Me', 1, 'message', 'telegram touched this', 1700000600, 0),
            (-1000000000055, 3, 1700000300, NULL, NULL, 0, 'message', 'an announcement', NULL, 0)",
    )
    .execute(pool)
    .await
    .unwrap();
    // An album: msgs 12 and 13 were sent as one set. The id is above 2^53.
    sqlx::query(
        "UPDATE telegram_messages SET grouped_id = 7777777777777777777
          WHERE conversation_id = 4242 AND msg_id IN (12, 13)",
    )
    .execute(pool)
    .await
    .unwrap();
    // Formatting on msg 11, one run retracted.
    sqlx::query(
        "INSERT INTO telegram_message_entities
            (conversation_id, msg_id, kind, offset_utf16, length_utf16, url, removed_at) VALUES
            (4242, 11, 'bold', 0, 3, NULL, NULL),
            (4242, 11, 'textUrl', 4, 3, 'https://example.invalid/a', NULL),
            (4242, 11, 'italic', 0, 3, NULL, CURRENT_TIMESTAMP)",
    )
    .execute(pool)
    .await
    .unwrap();
    // Read marks: they have read up to msg 11. The inbox mark is further along
    // and must not be mistaken for the outbox one.
    sqlx::query(
        "INSERT INTO telegram_read_marks (conversation_id, direction, max_id) VALUES
            (4242, 'outbox', 11),
            (4242, 'inbox', 16)",
    )
    .execute(pool)
    .await
    .unwrap();

    // Replies, by UPDATE: one resolves, one targets a deleted message, one a
    // service event, one an id the archive does not hold.
    sqlx::query(
        "UPDATE telegram_messages SET reply_to_msg_id = CASE msg_id
             WHEN 11 THEN 10
             WHEN 12 THEN 14
             WHEN 13 THEN 15
             WHEN 16 THEN 999
         END
         WHERE conversation_id = 4242 AND msg_id IN (11, 12, 13, 16)",
    )
    .execute(pool)
    .await
    .unwrap();

    // The size lives on the message, as in the archive.
    sqlx::query(
        "UPDATE telegram_messages SET media_kind = 'photo', media_size = 204800, media_mime = 'image/jpeg'
          WHERE conversation_id = 4242 AND msg_id = 14",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE telegram_messages SET media_kind = 'video', media_size = 1610612736, media_mime = 'video/mp4'
          WHERE conversation_id = 4242 AND msg_id = 13",
    )
    .execute(pool)
    .await
    .unwrap();

    // Media: a held photo and an offered video.
    sqlx::query(
        "INSERT INTO telegram_media (conversation_id, msg_id, state, stored_name, content_type) VALUES
            (4242, 14, 'stored', '4242_14', 'image/jpeg'),
            (4242, 13, 'offered', NULL, 'video/mp4')",
    )
    .execute(pool)
    .await
    .unwrap();

    // msg 16 has an edit date and `edit_hide`.
    sqlx::query(
        "UPDATE telegram_messages SET edit_hidden = 1 WHERE conversation_id = 4242 AND msg_id = 16",
    )
    .execute(pool)
    .await
    .unwrap();

    // Two superseded versions of msg 13; the original has no edit date.
    sqlx::query(
        "INSERT INTO telegram_message_edits (conversation_id, msg_id, was_edited_at, text) VALUES
            (4242, 13, NULL, 'first go'),
            (4242, 13, 1700000400, 'second go')",
    )
    .execute(pool)
    .await
    .unwrap();
    // A drawable reaction and a custom emoji.
    sqlx::query(
        "INSERT INTO telegram_reactions (conversation_id, msg_id, emoji, custom_emoji_id, cnt, chosen, removed_at) VALUES
            (4242, 10, '👍', NULL, 3, 0, NULL),
            (4242, 10, NULL, 55555, 1, 0, NULL),
            -- Taken back. The archive keeps the row and dates it; the thread must
            -- not draw it. Without the filter this is an extra chip on msg 10.
            (4242, 10, '❤️', NULL, 1, 0, '2026-01-01 00:00:00')",
    )
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn conversations_normalise_and_sort_across_origins() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let convs = archive::list_conversations(&pool).await.unwrap();
    // Newest activity first: Telegram (2023 seconds), then IRC (2020 datetimes),
    // then Signal and Google Chat (1970 milliseconds). IRC ids are looked up.
    // Keyed on (network, target), since `s_20` names two rows. The two empty
    // conversations tie at the end in collection order (`sort_by_key` is stable).
    let irc_id = |network: &str, name: &str| {
        convs
            .iter()
            .find(|c| {
                c.origin == Origin::Irc
                    && c.name.as_deref() == Some(name)
                    && c.network.as_deref() == Some(network)
            })
            .unwrap_or_else(|| panic!("no IRC conversation {network}/{name}"))
            .id
            .clone()
    };
    let seeded = [
        "-1000000000055".to_string(),
        "4242".to_string(),
        irc_id("net", "carol"),
        irc_id("net", "#chan"),
        irc_id("xinutec", "s_20"),
        irc_id("euirc", "s_20"),
        "gc1".to_string(),
        "group:g1".to_string(),
        "dm:alice".to_string(),
        "dm:tie".to_string(),
        "dm:receipts".to_string(),
        "gc2".to_string(),
        "-77".to_string(),
    ];
    // The seed's conversations, in the list's order: other tests add their own
    // to the shared database, whenever they happen to run.
    let ids: Vec<_> = convs
        .iter()
        .map(|c| c.id.clone())
        .filter(|id| seeded.contains(id))
        .collect();
    assert_eq!(ids, seeded, "sort by last_ts desc");

    // Two rows differing only by network.
    let s20: Vec<_> = convs
        .iter()
        .filter(|c| c.name.as_deref() == Some("s_20"))
        .collect();
    assert_eq!(s20.len(), 2, "the fixture holds one s_20 per network");
    let mut nets: Vec<_> = s20.iter().filter_map(|c| c.network.as_deref()).collect();
    nets.sort_unstable();
    assert_eq!(nets, ["euirc", "xinutec"], "each carries its own network");

    for c in convs.iter().filter(|c| c.origin != Origin::Irc) {
        assert_eq!(c.network, None, "{} has no network", c.id);
    }

    let by = |id: &str| convs.iter().find(|c| c.id == id).unwrap();
    assert_eq!(
        (
            by("dm:alice").origin,
            by("dm:alice").kind,
            by("dm:alice").message_count,
            by("dm:alice").last_ts
        ),
        (Origin::Signal, ConversationKind::Dm, 4, Some(4000))
    );
    assert_eq!(
        (by("group:g1").kind, by("group:g1").message_count),
        (ConversationKind::Group, 1)
    );
    assert_eq!(
        (
            by("gc1").origin,
            by("gc1").kind,
            by("gc1").message_count,
            by("gc1").last_ts
        ),
        (Origin::Gchat, ConversationKind::Dm, 3, Some(8000))
    );
    assert_eq!(
        (by("gc2").message_count, by("gc2").last_ts),
        (0, None),
        "empty conv: 0 msgs, no last_ts"
    );

    // The newest message, as the list shows it; a deleted one keeps no text.
    let last = |id: &str| {
        by(id)
            .last
            .as_ref()
            .map(|l| (l.sender.as_str(), l.is_outgoing, l.text.as_deref()))
    };
    assert_eq!(last("dm:alice"), Some(("Me", true, None)));
    assert!(by("dm:alice").last.as_ref().is_some_and(|l| l.deleted));
    assert!(by("group:g1").last.as_ref().is_some_and(|l| !l.deleted));
    assert_eq!(
        last("group:g1"),
        Some(("Alice", false, Some("grp findme msg")))
    );
    assert_eq!(
        last("gc1"),
        Some(("Bob", false, Some("answering something missing")))
    );
    assert_eq!(last("gc2"), None);
}

#[tokio::test]
async fn signal_messages_flags_reactions_and_pagination() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let page = archive::messages_page(&pool, Origin::Signal, "dm:alice", None, 100, PageDir::Older)
        .await
        .unwrap();
    let ts: Vec<_> = page.messages.iter().map(|m| m.ts).collect();
    assert_eq!(ts, [1000, 2000, 3000, 4000], "ascending");
    assert!(!page.has_more);

    let m2 = &page.messages[1];
    assert!(
        m2.is_outgoing && m2.sender == "Me",
        "contact name + outgoing"
    );
    assert_eq!(m2.reactions.len(), 1, "👍 only (😂 was removed)");
    assert_eq!(
        (m2.reactions[0].emoji.as_str(), m2.reactions[0].count),
        ("👍", 2)
    );
    assert!(page.messages[2].edited, "ts=3000 edited");
    assert!(page.messages[3].deleted, "ts=4000 deleted");

    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let p =
            archive::messages_page(&pool, Origin::Signal, "dm:alice", cursor, 2, PageDir::Older)
                .await
                .unwrap();
        if p.messages.is_empty() {
            break;
        }
        seen.splice(0..0, p.messages.iter().map(|m| m.ts));
        cursor = p.next_cursor.as_deref().and_then(parse_cursor);
        if !p.has_more {
            break;
        }
    }
    assert_eq!(
        seen,
        [1000, 2000, 3000, 4000],
        "paginated walk covers all in order"
    );
}

#[tokio::test]
async fn pagination_never_skips_messages_sharing_a_timestamp() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    // dm:tie's four messages share server_ts 1500; a timestamp-only cursor would
    // lose two of them.
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let p = archive::messages_page(&pool, Origin::Signal, "dm:tie", cursor, 2, PageDir::Older)
            .await
            .unwrap();
        if p.messages.is_empty() {
            break;
        }
        let bodies = p.messages.iter().map(|m| m.body.clone().unwrap());
        seen.splice(0..0, bodies);
        cursor = p.next_cursor.as_deref().and_then(parse_cursor);
        if !p.has_more {
            break;
        }
    }
    assert_eq!(seen, ["tie a", "tie b", "tie c", "tie d"], "no row skipped");
}

#[tokio::test]
async fn signal_attachments_available_flag_and_blob_lookup() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let page = archive::messages_page(&pool, Origin::Signal, "dm:alice", None, 100, PageDir::Older)
        .await
        .unwrap();
    let m0 = &page.messages[0]; // ts=1000 'hi'
    assert_eq!(m0.attachments.len(), 2);
    let img = m0
        .attachments
        .iter()
        .find(|a| a.content_type.as_deref() == Some("image/jpeg"))
        .expect("image attachment");
    assert!(
        img.available
            && img.content_type.as_deref() == Some("image/jpeg")
            && img.file_name.as_deref() == Some("pic.jpg")
    );
    let pdf = m0
        .attachments
        .iter()
        .find(|a| a.content_type.as_deref() == Some("application/pdf"))
        .expect("pdf attachment");
    assert!(!pdf.available, "metadata-only attachment is not available");

    assert!(page.messages[1].attachments.is_empty());

    let (img_id, pdf_id) = (img.id, pdf.id);
    assert_eq!(
        archive::signal::attachment_blob(&pool, SignalAttachmentId(img_id.0))
            .await
            .unwrap(),
        Some((
            Some("image/jpeg".to_string()),
            "/attachments/pic_jpg".to_string()
        )),
    );
    assert_eq!(
        archive::signal::attachment_blob(&pool, SignalAttachmentId(pdf_id.0))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn gchat_messages_convert_us_and_self() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let page = archive::messages_page(&pool, Origin::Gchat, "gc1", None, 100, PageDir::Older)
        .await
        .unwrap();
    let ts: Vec<_> = page.messages.iter().map(|m| m.ts).collect();
    assert_eq!(ts, [6000, 7000, 8000], "µs→ms, ascending");
    assert!(!page.messages[0].is_outgoing && page.messages[0].sender == "Bob");
    let hey = &page.messages[1];
    assert!(hey.is_outgoing, "is_self → is_outgoing");
    assert_eq!(
        (hey.reactions[0].emoji.as_str(), hey.reactions[0].count),
        ("❤️", 3)
    );
    // Three reacted, two are named: the count stays three.
    assert_eq!(
        hey.reactions[0].who,
        vec!["Bob".to_owned(), "g-carol".to_owned()],
        "named or not, ordered by what the READER sees — ordering by the nullable \
         name column would sort every unnameable reactor to the front"
    );
}

#[tokio::test]
async fn search_spans_origins_finds_deleted_newest_first() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let hits = archive::search(&pool, "findme", 50, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    // Three of the six 'findme' rows. The IRC three must not surface: a server
    // notice, and a notice and a message in the status window.
    assert_eq!(
        hits.len(),
        3,
        "irc 'first findme' + gchat 'hello findme' + signal 'grp findme msg'"
    );
    assert_eq!(
        hits[0].origin,
        Origin::Irc,
        "newest first — the IRC fixture is 2020, the others are epoch-1970"
    );
    assert_eq!(hits[0].snippet, "first findme");
    assert_eq!(hits[0].conversation_name.as_deref(), Some("#chan"));
    assert_eq!(
        hits[1].origin,
        Origin::Gchat,
        "then gc1 m1 @6000 > group @5000"
    );
    assert_eq!(hits[2].conversation_id, "group:g1");

    // A retracted message is found, and flagged.
    let gone = archive::search(&pool, "gone", 50, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    assert_eq!(gone.len(), 1, "the deleted Signal message is findable");
    assert_eq!(gone[0].snippet, "gone");
    assert!(gone[0].deleted, "and the hit says it was retracted");

    // And only that one.
    assert!(
        hits.iter().all(|h| !h.deleted),
        "the live 'findme' hits are not marked deleted"
    );
}

/// A match in an edit's revision is the edited message: one hit, where the
/// thread shows it, whichever of its versions matched.
#[tokio::test]
async fn a_signal_edit_is_found_as_the_message_it_edits() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Signal, "dm:alice", None, 100, PageDir::Older)
        .await
        .unwrap();
    let edited = page
        .messages
        .iter()
        .find(|m| m.ts == 3000)
        .expect("the edited message");

    // Only the revision says this.
    let hits = archive::search(&pool, "once more", 50, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        parse_cursor(&hits[0].cursor),
        Some((3000, edited.id.0)),
        "the hit lands on the message as the thread shows it"
    );
    assert_eq!(hits[0].ts, 3000);

    // Both versions say this; it is still one message.
    let hits = archive::search(&pool, "edited on", 50, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1, "one message, however many versions match");
}

/// `is_status` must filter inside the IRC scan, before `LIMIT`: the newest
/// `findme` is the status window's, so filtering after the join would return a
/// page one short.
#[tokio::test]
async fn search_applies_the_status_exclusion_before_the_limit() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let hits = archive::search(&pool, "findme", 1, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        (hits[0].origin, hits[0].snippet.as_str()),
        (Origin::Irc, "first findme"),
        "the status log's newer 'findme' must not consume the one slot"
    );
}

/// The status window is left out, and only speech is counted.
#[tokio::test]
async fn irc_conversations_leave_out_the_status_log_and_count_only_speech() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let convs = archive::list_conversations(&pool).await.unwrap();
    let irc: Vec<_> = convs.iter().filter(|c| c.origin == Origin::Irc).collect();
    let named: Vec<_> = irc
        .iter()
        .map(|c| (c.network.as_deref(), c.name.as_deref()))
        .collect();
    assert_eq!(
        named,
        [
            (Some("net"), Some("carol")),
            (Some("net"), Some("#chan")),
            (Some("xinutec"), Some("s_20")),
            (Some("euirc"), Some("s_20")),
        ],
        "the status log is not a conversation"
    );

    let chan = irc
        .iter()
        .find(|c| c.name.as_deref() == Some("#chan"))
        .unwrap();
    assert_eq!(chan.kind, ConversationKind::Group, "a channel is a group");
    assert_eq!(
        chan.message_count, 3,
        "2 messages + 1 action; the join and the notice are not conversation"
    );
    // Three lines share the last second; the newest row is the last.
    let last = chan.last.as_ref().expect("a last line");
    assert_eq!(
        (last.sender.as_str(), last.is_outgoing, last.text.as_deref()),
        ("alice", false, Some("waves"))
    );
    assert_eq!(
        chan.last_ts,
        Some(1_577_836_860_000),
        "last activity is the action at 00:01, not the notice at 00:02"
    );

    let carol = irc
        .iter()
        .find(|c| c.name.as_deref() == Some("carol"))
        .unwrap();
    assert_eq!(carol.kind, ConversationKind::Dm, "a query is a DM");
}

/// A page carries only speech; an action is marked in `kind`, its body the words
/// alone.
#[tokio::test]
async fn irc_page_shows_speech_only_and_marks_actions() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let convs = archive::list_conversations(&pool).await.unwrap();
    let chan = convs
        .iter()
        .find(|c| c.origin == Origin::Irc && c.name.as_deref() == Some("#chan"))
        .unwrap();
    let page = archive::messages_page(&pool, Origin::Irc, &chan.id, None, 50, PageDir::Older)
        .await
        .unwrap();

    let bodies: Vec<_> = page
        .messages
        .iter()
        .map(|m| m.body.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(
        bodies,
        ["first findme", "second", "waves"],
        "join and notice excluded; the action's body is the words, no star"
    );
    assert_eq!(
        page.messages.iter().map(|m| m.kind).collect::<Vec<_>>(),
        [
            MessageKind::Message,
            MessageKind::Message,
            MessageKind::Action
        ],
        "the kind column reaches the API instead of being folded into the text"
    );
    assert_eq!(
        page.messages
            .iter()
            .map(|m| m.is_outgoing)
            .collect::<Vec<_>>(),
        [false, true, false],
        "is_self becomes is_outgoing"
    );
    assert_eq!(page.messages[0].sender, "alice");
    assert_eq!(
        page.messages.len() as i64,
        chan.message_count,
        "the list must not promise more messages than the page will show"
    );
}

/// Three of the channel's lines share a minute, so their place in the log orders
/// them, whichever was archived first.
#[tokio::test]
async fn irc_page_orders_lines_that_share_a_minute() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let convs = archive::list_conversations(&pool).await.unwrap();
    let chan = convs
        .iter()
        .find(|c| c.origin == Origin::Irc && c.name.as_deref() == Some("#chan"))
        .unwrap();

    // One at a time through a shared timestamp.
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = archive::messages_page(&pool, Origin::Irc, &chan.id, cursor, 1, PageDir::Older)
            .await
            .unwrap();
        let Some(m) = page.messages.first() else {
            break;
        };
        seen.push(m.body.clone().unwrap_or_default());
        assert_eq!(m.ts, 1_577_836_860_000, "all three share 00:01");
        match page.next_cursor.as_deref().and_then(parse_cursor) {
            Some(c) if page.has_more => cursor = Some(c),
            _ => break,
        }
    }
    seen.reverse(); // paged newest→oldest
    assert_eq!(seen, ["first findme", "second", "waves"], "file order");
}

/// A hit inside a shared minute lands on itself, not on the minute's first
/// line: the hit's cursor carries its place in the log.
#[tokio::test]
async fn an_irc_hit_mid_minute_lands_on_itself() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let convs = archive::list_conversations(&pool).await.unwrap();
    let chan = convs
        .iter()
        .find(|c| c.origin == Origin::Irc && c.name.as_deref() == Some("#chan"))
        .unwrap();
    let scope = archive::SearchScope::Conversation {
        origin: Origin::Irc,
        id: &chan.id,
    };
    let hits = archive::search(&pool, "second", 5, scope).await.unwrap();
    let [hit] = hits.as_slice() else {
        panic!("one hit, not {}", hits.len());
    };
    let newer = archive::messages_page(
        &pool,
        Origin::Irc,
        &chan.id,
        parse_cursor(&hit.cursor),
        5,
        PageDir::AtAndNewer,
    )
    .await
    .unwrap();
    let bodies: Vec<_> = newer
        .messages
        .iter()
        .map(|m| m.body.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(bodies, ["second", "waves"]);
}

#[tokio::test]
async fn irc_target_names_the_network_and_flags_the_status_log() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let convs = archive::list_conversations(&pool).await.unwrap();
    let carol = convs
        .iter()
        .find(|c| c.origin == Origin::Irc && c.name.as_deref() == Some("carol"))
        .unwrap();

    let t = archive::irc::target(&pool, &carol.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(t.network, "net");
    assert_eq!(t.target, "carol");
    assert!(!t.is_status);

    // The status window is not listed, so it is looked up by the fixture's id.
    let status: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='me'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let t = archive::irc::target(&pool, &status.to_string())
        .await
        .unwrap()
        .unwrap();
    assert!(
        t.is_status,
        "irssi files server notices under your own nick"
    );

    assert!(
        archive::irc::target(&pool, "99999")
            .await
            .unwrap()
            .is_none(),
        "a conversation that does not exist is None, not an error"
    );
    assert!(
        archive::irc::target(&pool, &format!("{}abc", carol.id))
            .await
            .unwrap()
            .is_none(),
        "an id with more after the number names no conversation"
    );
}

/// The row the send path writes and the row the importer later writes for the
/// same log line are one row, by the unique key.
#[tokio::test]
async fn a_sent_message_and_its_later_import_are_one_row() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let carol: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='carol'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let id = carol.to_string();

    let sent = messages::irc_send::Sent {
        // The tag irssi reported, as the importer takes it from the path.
        tag: "net".to_string(),
        nick: "me".to_string(),
        logged: Some(messages::irc_send::Logged {
            file_date: "2020-01-02".to_string(),
            line_no: 7,
            line: "00:04 <me> sent from the phone".to_string(),
        }),
    };

    let wrote = messages::irc_send::record_echo(&pool, &id, &sent)
        .await
        .unwrap();
    assert!(wrote, "the echo is written so it can be shown at once");

    // The importer's calls for the same logged line, as `import_irclogs` and
    // `irc_tail` make them: it must find the echo already present.
    let line = sent.logged.as_ref().unwrap();
    let date = irclog::Date::parse_iso(&line.file_date).unwrap();
    let entry = irclog::parse_line(date, &line.line).unwrap();
    let importer =
        signal_archiver::db::Db::connect_with(database::database_url().unwrap().parse().unwrap())
            .await
            .unwrap();
    let added = importer
        .insert_irc_lines(
            signal_archiver::ids::IrcConversationId(u64::try_from(carol).unwrap()),
            &sent.tag,
            &line.file_date,
            &[irclog::IrcLine::from_entry(
                &entry,
                line.line_no,
                &["me".to_string()],
            )],
        )
        .await
        .unwrap();
    assert_eq!(
        added, 0,
        "the import must find it already present, not add a second copy"
    );

    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM irc_messages WHERE conversation_id = ? AND file_date = '2020-01-02'",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "one message, however many times it is written");

    // The row, as the log line says it.
    let stored: (String, Option<String>, i8, String, Option<String>) = sqlx::query_as(
        "SELECT DATE_FORMAT(sent_at, '%Y-%m-%d %H:%i:%s'), nick, is_self, kind, text
           FROM irc_messages WHERE conversation_id = ? AND file_date = '2020-01-02'",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (
            "2020-01-02 00:04:00".to_string(),
            Some("me".to_string()),
            1,
            "message".to_string(),
            Some("sent from the phone".to_string())
        )
    );
}

/// A send irssi could not find in the log records nothing; the importer will.
#[tokio::test]
async fn an_unlogged_send_records_nothing_and_is_not_an_error() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let carol: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='carol'")
        .fetch_one(&pool)
        .await
        .unwrap();

    let sent = messages::irc_send::Sent {
        tag: "net".to_string(),
        nick: "me".to_string(),
        logged: None,
    };
    assert!(
        !messages::irc_send::record_echo(&pool, &carol.to_string(), &sent)
            .await
            .unwrap()
    );
}

/// `sent_at` is read off the log line, as the importer reads it.
#[tokio::test]
async fn the_echo_takes_its_timestamp_from_the_log_line() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let carol: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='carol'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let id = carol.to_string();

    // `< nick>`: the space is the channel mode column.
    let sent = messages::irc_send::Sent {
        tag: "net".to_string(),
        nick: "me".to_string(),
        logged: Some(messages::irc_send::Logged {
            file_date: "2020-01-03".to_string(),
            line_no: 2,
            line: "09:05 < me> from a channel".to_string(),
        }),
    };
    assert!(
        messages::irc_send::record_echo(&pool, &id, &sent)
            .await
            .unwrap()
    );
    let at: String = sqlx::query_scalar(
        "SELECT DATE_FORMAT(sent_at, '%Y-%m-%d %H:%i:%s') FROM irc_messages
         WHERE conversation_id = ? AND file_date = '2020-01-03'",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(at, "2020-01-03 09:05:00");

    // Not a log line: record nothing rather than guess a time.
    for line in ["--- Log opened", "", "1:01 x", "aa:bb x"] {
        let odd = messages::irc_send::Sent {
            tag: "net".to_string(),
            nick: "me".to_string(),
            logged: Some(messages::irc_send::Logged {
                file_date: "2020-01-04".to_string(),
                line_no: 1,
                line: line.to_string(),
            }),
        };
        assert!(
            !messages::irc_send::record_echo(&pool, &id, &odd)
                .await
                .unwrap(),
            "no row for a line with no timestamp: {line:?}"
        );
    }
}

// ---- the send guard, through the real router --------------------------------

/// Here rather than in `tests/api_routes.rs`, which touches no archive table:
/// the two binaries share one database and `seed` drops tables.
///
/// `send` checks for a configured sender before looking the conversation up, so
/// this needs one. It never connects.
async fn sending_state(pool: &MySqlPool) -> AppState {
    // TMPDIR can be unreadable under `nix develop`.
    let root = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("send-guard");
    let (keys, work) = (root.join("secret"), root.join("run"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(keys.join("id_ed25519"), b"not a real key, and never used\n").unwrap();
    std::fs::write(
        keys.join("known_hosts"),
        b"[127.0.0.1]:1 ssh-ed25519 AAAA\n",
    )
    .unwrap();

    let send = messages::config::IrcSend {
        // Port 1: the ordinary half fails fast, after the guard.
        host: "127.0.0.1".to_string(),
        port: 1,
        key_dir: keys.display().to_string(),
        work_dir: work.display().to_string(),
    };
    let sender = IrcSender::prepare(&send).await.unwrap();
    assert!(sender.is_some(), "the fixture key should stage");

    let cfg = Config {
        session_secret: SEND_SECRET.to_string(),
        ..support::config()
    };
    AppState::new(pool.clone(), cfg, reqwest::Client::new(), sender)
}

const SEND_SECRET: &str = "test session secret";

async fn send_to(pool: &MySqlPool, conversation_id: i32) -> axum::http::StatusCode {
    use tower::ServiceExt;

    let cookie = messages::session::create_session(
        pool,
        SEND_SECRET,
        &messages::session::UserSession {
            user_id: "user".to_string(),
            display_name: "User".to_string(),
        },
    )
    .await
    .expect("create session");

    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/conversations/irc/{conversation_id}/send"))
        .header(
            "cookie",
            format!("{}={cookie}", messages::session::COOKIE_NAME),
        )
        .header("content-type", "application/json")
        .body(axum::body::Body::from(r#"{"text":"hello"}"#))
        .unwrap();

    messages::routes::router(sending_state(pool).await)
        .oneshot(req)
        .await
        .unwrap()
        .status()
}

/// The status window is refused and an ordinary conversation is not; the
/// second half asserts only "not 404", since the send then fails at ssh.
#[tokio::test]
async fn sending_to_the_status_log_is_refused_and_to_a_conversation_is_not() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let status: i32 =
        sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='me' AND is_status=1")
            .fetch_one(&pool)
            .await
            .unwrap();
    let ordinary: i32 = sqlx::query_scalar("SELECT id FROM irc_conversations WHERE target='carol'")
        .fetch_one(&pool)
        .await
        .unwrap();

    assert_eq!(
        send_to(&pool, status).await,
        axum::http::StatusCode::NOT_FOUND,
        "the pseudo-conversation irssi files server notices into must not be sendable"
    );
    assert_ne!(
        send_to(&pool, ordinary).await,
        axum::http::StatusCode::NOT_FOUND,
        "an ordinary conversation must get PAST the guard"
    );
}

// ---- what a leading slash means (no DB) -------------------------------------

/// The send path gives irssi data, never commands, so `/me` is translated here.
#[test]
fn a_leading_slash_means_an_action_an_escape_or_nothing() {
    use messages::irc_send::parse_slash;

    assert_eq!(parse_slash("/me waves"), ("waves", true));
    assert_eq!(parse_slash("/me  padded "), (" padded ", true));

    // IRC's escape for a literal leading slash.
    assert_eq!(parse_slash("//me waves"), ("/me waves", false));
    assert_eq!(parse_slash("//quit"), ("/quit", false));

    // A message starting with a path is ordinary text.
    assert_eq!(
        parse_slash("/usr/bin/foo is broken"),
        ("/usr/bin/foo is broken", false)
    );
    assert_eq!(parse_slash("/quit"), ("/quit", false));

    // A bare `/me` is not an action with an empty body.
    assert_eq!(parse_slash("/me"), ("/me", false));
    assert_eq!(parse_slash("/me   "), ("/me   ", false));

    assert_eq!(parse_slash("ordinary words"), ("ordinary words", false));
}

/// A search hit's cursor, passed to `messages_page`, lands on the hit, for each
/// origin.
#[tokio::test]
async fn a_search_hit_carries_a_cursor_the_pager_accepts() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    for hit in archive::search(&pool, "findme", 50, archive::SearchScope::Everywhere)
        .await
        .unwrap()
    {
        let cursor = archive::parse_cursor(&hit.cursor)
            .unwrap_or_else(|| panic!("{:?} hit minted an unparseable cursor", hit.origin));

        // Strictly older than the hit excludes it.
        let older = archive::messages_page(
            &pool,
            hit.origin,
            &hit.conversation_id,
            Some(cursor),
            50,
            PageDir::Older,
        )
        .await
        .unwrap();
        assert!(
            !older.messages.iter().any(|m| m.ts == hit.ts),
            "{:?}: paging older than the hit returned the hit",
            hit.origin
        );
    }
}

/// Walking forward returns the same messages as walking back, and no others.
#[tokio::test]
async fn paging_forward_mirrors_reading_the_whole_conversation() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    // `gc1` is the Google Chat id; `group:g1` is Signal's. `dm:tie` is what
    // makes this bite: only the id orders its four messages.
    for (origin, cid) in [
        (Origin::Signal, "dm:alice"),
        (Origin::Signal, "dm:tie"),
        (Origin::Gchat, "gc1"),
        (Origin::Irc, "1"),
    ] {
        let whole = archive::messages_page(&pool, origin, cid, None, 1000, PageDir::Older)
            .await
            .unwrap();
        // By id: `dm:tie`'s timestamps are all equal.
        let all: Vec<ApiId> = whole.messages.iter().map(|m| m.id).collect();
        assert!(all.len() >= 2, "{origin:?}: fixture too small to page");

        // The oldest row starts the walk, so it is seeded by hand.
        let mut fwd = vec![all[0]];
        let mut cursor = whole.next_cursor.as_deref().and_then(parse_cursor);
        while let Some(c) = cursor {
            // One at a time, so every step is a page boundary.
            let p = archive::messages_page(&pool, origin, cid, Some(c), 1, PageDir::Newer)
                .await
                .unwrap();
            if p.messages.is_empty() {
                break;
            }
            fwd.extend(p.messages.iter().map(|m| m.id));
            if !p.has_more {
                break;
            }
            cursor = p.prev_cursor.as_deref().and_then(parse_cursor);
        }

        assert_eq!(fwd, all, "{origin:?}: forward walk differs from the whole");
    }
}

/// `next_cursor` addresses the oldest row and `prev_cursor` the newest,
/// whichever way the page was fetched.
#[tokio::test]
async fn a_page_addresses_both_of_its_ends() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let whole = archive::messages_page(
        &pool,
        Origin::Signal,
        "dm:alice",
        None,
        1000,
        PageDir::Older,
    )
    .await
    .unwrap();
    let oldest = parse_cursor(whole.next_cursor.as_deref().unwrap()).unwrap();
    let newest = parse_cursor(whole.prev_cursor.as_deref().unwrap()).unwrap();
    assert!(oldest.0 < newest.0, "the two ends are not the same row");

    let before = archive::messages_page(
        &pool,
        Origin::Signal,
        "dm:alice",
        Some(oldest),
        10,
        PageDir::Older,
    )
    .await
    .unwrap();
    assert!(
        before.messages.is_empty(),
        "nothing precedes the first message"
    );

    let after = archive::messages_page(
        &pool,
        Origin::Signal,
        "dm:alice",
        Some(newest),
        10,
        PageDir::Newer,
    )
    .await
    .unwrap();
    assert!(
        after.messages.is_empty(),
        "nothing follows the last message"
    );
}

/// A landing contains the message it landed on. `Older` and `Newer` are both
/// strict, so this needs `AtAndNewer`.
#[tokio::test]
async fn a_landing_contains_the_message_it_landed_on() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    for hit in archive::search(&pool, "findme", 50, archive::SearchScope::Everywhere)
        .await
        .unwrap()
    {
        let cursor = parse_cursor(&hit.cursor).expect("a parseable cursor");
        let older = archive::messages_page(
            &pool,
            hit.origin,
            &hit.conversation_id,
            Some(cursor),
            25,
            PageDir::Older,
        )
        .await
        .unwrap();
        let newer = archive::messages_page(
            &pool,
            hit.origin,
            &hit.conversation_id,
            Some(cursor),
            25,
            PageDir::AtAndNewer,
        )
        .await
        .unwrap();

        // By what the reader sees: a cursor's second half is not always a row
        // id, and IRC rows share timestamps.
        let landed: Vec<(i64, &str)> = older
            .messages
            .iter()
            .chain(newer.messages.iter())
            .map(|m| (m.ts, m.body.as_deref().unwrap_or("")))
            .collect();
        let want = (hit.ts, hit.snippet.as_str());
        let first = newer
            .messages
            .first()
            .map(|m| (m.ts, m.body.as_deref().unwrap_or("")));
        assert_eq!(
            first,
            Some(want),
            "{:?}: the landing starts at the hit",
            hit.origin
        );
        // Exactly once.
        assert_eq!(
            landed.iter().filter(|&&m| m == want).count(),
            1,
            "{:?}: the landing should hold the hit {want:?} once — loaded {landed:?}",
            hit.origin
        );
    }
}

// ---- an edited message is one message --------------------------------------

/// A thread per test, since they run in parallel. No `conversations` row, so
/// the fixture's lists are untouched.
async fn seed_edits(pool: &MySqlPool, thread: &str) {
    // An original, two revisions, and a message after.
    for (ts, body, edit_of, edited) in [
        (1_000i64, "first thought", None::<i64>, 1i8),
        (2_000, "second thought", Some(1_000), 0),
        (3_000, "what it says now", Some(1_000), 0),
        (4_000, "a later message", None, 0),
    ] {
        // The thread's own sender: Signal's timestamps are unique per sender.
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited, edit_of_ts)
             VALUES (?, ?, ?, ?, 0, 0, ?, ?)",
        )
        .bind(thread)
        .bind(thread)
        .bind(ts)
        .bind(body)
        .bind(edited)
        .bind(edit_of)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// A revision row is not drawn as a second message.
#[tokio::test]
async fn an_edited_message_is_one_message_saying_what_it_says_now() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:edits-one";
    seed_edits(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();

    assert_eq!(
        page.messages.len(),
        2,
        "revisions are versions, not things said"
    );
    let edited = &page.messages[0];
    assert_eq!(edited.ts, 1_000, "it stays where it was said");
    assert_eq!(
        edited.body.as_deref(),
        Some("what it says now"),
        "and reads as it reads now"
    );
    assert!(edited.edited);
    assert_eq!(page.messages[1].body.as_deref(), Some("a later message"));
}

/// Each version is dated by the row before it: it was current until the next
/// arrived.
#[tokio::test]
async fn the_history_is_every_earlier_version_in_order() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:edits-history";
    seed_edits(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let history: Vec<(i64, &str)> = page.messages[0]
        .edits
        .iter()
        .map(|e| (e.ts, e.body.as_deref().unwrap_or("")))
        .collect();
    assert_eq!(
        history,
        [(1_000, "first thought"), (2_000, "second thought")]
    );
}

#[tokio::test]
async fn a_message_nobody_edited_has_no_history() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:edits-none";
    seed_edits(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    assert!(page.messages[1].edits.is_empty());
}

/// The list shows an edited last message as the thread does, what it says now,
/// at the time it was said: an edit moves neither its words nor its place.
#[tokio::test]
async fn the_list_shows_an_edited_last_message_as_it_reads_now() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:edits-last";
    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES (?, 'dm', 'Edith')")
        .bind(thread)
        .execute(&pool)
        .await
        .unwrap();
    for (ts, body, edit_of, edited) in [
        (1_000i64, "first thought", None::<i64>, 1i8),
        (2_000, "what it says now", Some(1_000), 0),
    ] {
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited, edit_of_ts)
             VALUES (?, ?, ?, ?, 0, 0, ?, ?)",
        )
        .bind(thread)
        .bind(thread)
        .bind(ts)
        .bind(body)
        .bind(edited)
        .bind(edit_of)
        .execute(&pool)
        .await
        .unwrap();
    }
    let convs = archive::list_conversations(&pool).await.unwrap();
    let c = convs
        .iter()
        .find(|c| c.origin == Origin::Signal && c.id == thread)
        .expect("the conversation is listed");
    assert_eq!(
        c.last.as_ref().and_then(|l| l.text.as_deref()),
        Some("what it says now")
    );
    assert_eq!(
        c.last_ts,
        Some(1_000),
        "the edit does not move it up the list"
    );
}

/// Signal keeps one reaction per person per message: a newer one replaces it,
/// and a removal leaves none. The archive keeps every event; only each
/// person's latest is shown.
#[tokio::test]
async fn a_changed_or_removed_signal_reaction_shows_as_it_is_now() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:reacts-now";
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited)
         VALUES (?, ?, 1000, 'react to me', 0, 0, 0)",
    )
    .bind(thread)
    .bind(thread)
    .execute(&pool)
    .await
    .unwrap();
    // Ann changes 👍 to ❤️; Bob adds 😂 and takes it back; Cy keeps 👍.
    sqlx::query(
        "INSERT INTO reactions (thread_id, target_ts, author_uuid, emoji, reaction_ts, removed) VALUES
         (?, 1000, 'ann', '👍', 2000, 0), (?, 1000, 'ann', '❤️', 3000, 0),
         (?, 1000, 'bob', '😂', 2100, 0), (?, 1000, 'bob', '😂', 3100, 1),
         (?, 1000, 'cy', '👍', 2200, 0)",
    )
    .bind(thread)
    .bind(thread)
    .bind(thread)
    .bind(thread)
    .bind(thread)
    .execute(&pool)
    .await
    .unwrap();
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let mut shown: Vec<(String, i64)> = page.messages[0]
        .reactions
        .iter()
        .map(|r| (r.emoji.clone(), r.count))
        .collect();
    shown.sort();
    assert_eq!(shown, [("❤️".to_owned(), 1), ("👍".to_owned(), 1)]);
}

/// A Telegram reply can answer a message in another chat; its number then means
/// nothing here, and must not quote this chat's message of the same number.
#[tokio::test]
async fn a_telegram_reply_into_another_chat_quotes_nothing_from_this_one() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    sqlx::query("INSERT INTO telegram_conversations (id, kind, name) VALUES (6363, 'dm', 'Rhea')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO telegram_messages
            (conversation_id, msg_id, sent_at, sender_id, sender_name, is_outgoing, kind, text, deleted,
             reply_to_msg_id, reply_to_peer_id) VALUES
            (6363, 7, 1700002000, 6363, 'Rhea', 0, 'message', 'an unrelated seven', 0, NULL, NULL),
            (6363, 8, 1700002010, 6363, 'Rhea', 0, 'message', 'about that, over there', 0, 7, 9191)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let page = archive::messages_page(&pool, Origin::Telegram, "6363", None, 50, PageDir::Older)
        .await
        .unwrap();
    let reply = page
        .messages
        .iter()
        .find(|m| m.body.as_deref() == Some("about that, over there"))
        .unwrap();
    let to = reply.reply_to.as_ref().expect("still a reply");
    assert_eq!(to.id, None, "not this chat's message 7");
    assert_eq!(to.excerpt, None);
}

/// Telegram conversations keep their stored kind, `channel` included, and the
/// count leaves out service events.
#[tokio::test]
async fn telegram_conversations_keep_their_kind_and_count_only_speech() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let convs = archive::list_conversations(&pool).await.unwrap();
    let tg = |id: &str| {
        convs
            .iter()
            .find(|c| c.origin == Origin::Telegram && c.id == id)
            .unwrap_or_else(|| panic!("no Telegram conversation {id}"))
    };

    let dm = tg("4242");
    assert_eq!(dm.kind, ConversationKind::Dm);
    assert_eq!(dm.name.as_deref(), Some("Tessa"));
    assert_eq!(dm.message_count, 6, "the service event must not be counted");
    // The newest speech, in milliseconds; msg 16 follows the service event.
    assert_eq!(dm.last_ts, Some(1_700_000_260_000));
    let last = dm.last.as_ref().expect("a last message");
    assert_eq!(
        (last.sender.as_str(), last.is_outgoing, last.text.as_deref()),
        ("Me", true, Some("telegram touched this"))
    );

    assert_eq!(tg("-1000000000055").kind, ConversationKind::Channel);
    assert_eq!(tg("-77").kind, ConversationKind::Group);
    assert_eq!(tg("-77").message_count, 0);
    assert_eq!(tg("-77").last_ts, None);
    assert!(tg("-77").last.is_none());
}

/// A Telegram page: oldest first, service events as events, and the two
/// messages sharing a second both present in a stable order.
#[tokio::test]
async fn a_telegram_page_is_speech_in_order_including_a_shared_second() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 3, PageDir::Older)
        .await
        .unwrap();
    let bodies: Vec<Option<&str>> = page.messages.iter().map(|m| m.body.as_deref()).collect();
    assert_eq!(
        bodies,
        vec![
            Some("forget it"),
            Some("changed the photo"),
            Some("telegram touched this")
        ]
    );
    assert_eq!(
        page.messages.iter().map(|m| m.kind).collect::<Vec<_>>(),
        [
            MessageKind::Message,
            MessageKind::Event,
            MessageKind::Message
        ],
        "a service notice happened; nobody said it"
    );
    assert!(page.has_more);

    let older = archive::messages_page(
        &pool,
        Origin::Telegram,
        "4242",
        archive::parse_cursor(page.next_cursor.as_deref().unwrap()),
        3,
        PageDir::Older,
    )
    .await
    .unwrap();
    let bodies: Vec<Option<&str>> = older.messages.iter().map(|m| m.body.as_deref()).collect();
    assert_eq!(
        bodies,
        vec![Some("ook hoi"), Some("same second"), Some("third go")],
        "both messages of the shared second, once each"
    );

    // This boundary sits on 1700000060 with another row in the same second.
    let oldest = archive::messages_page(
        &pool,
        Origin::Telegram,
        "4242",
        archive::parse_cursor(older.next_cursor.as_deref().unwrap()),
        3,
        PageDir::Older,
    )
    .await
    .unwrap();
    let bodies: Vec<Option<&str>> = oldest.messages.iter().map(|m| m.body.as_deref()).collect();
    assert_eq!(
        bodies,
        vec![Some("hoi")],
        "the row above the boundary shares its second and must not come back"
    );
    assert!(!oldest.has_more, "that is the start of the conversation");
}

/// Album members carry Telegram's `grouped_id`, as a string: it exceeds what a
/// JavaScript number holds exactly.
#[tokio::test]
async fn a_telegram_album_member_carries_its_album_id() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 50, PageDir::Older)
        .await
        .unwrap();
    let albums: Vec<(Option<&str>, Option<&str>)> = page
        .messages
        .iter()
        .map(|m| (m.body.as_deref(), m.album.as_deref()))
        .collect();
    assert_eq!(
        albums,
        vec![
            (Some("hoi"), None),
            (Some("ook hoi"), None),
            (Some("same second"), Some("7777777777777777777")),
            (Some("third go"), Some("7777777777777777777")),
            (Some("forget it"), None),
            (Some("changed the photo"), None),
            (Some("telegram touched this"), None),
        ]
    );

    let signal =
        archive::messages_page(&pool, Origin::Signal, "dm:alice", None, 50, PageDir::Older)
            .await
            .unwrap();
    assert!(signal.messages.iter().all(|m| m.album.is_none()));
}

/// Telegram's edit history, the original first: it carries no edit date.
#[tokio::test]
async fn a_telegram_edit_history_starts_with_what_was_said_first() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 50, PageDir::Older)
        .await
        .unwrap();
    let edited = page
        .messages
        .iter()
        .find(|m| m.body.as_deref() == Some("third go"))
        .expect("the edited message");
    assert!(edited.edited);
    assert_eq!(
        edited
            .edits
            .iter()
            .map(|e| e.body.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("first go"), Some("second go")]
    );
    // The original is dated by the message; the next by its edit date.
    assert_eq!(edited.edits[0].ts, 1_700_000_120_000);
    assert_eq!(edited.edits[1].ts, 1_700_000_400_000);

    let plain = page
        .messages
        .iter()
        .find(|m| m.body.as_deref() == Some("hoi"))
        .expect("an unedited message");
    assert!(!plain.edited);
    assert!(plain.edits.is_empty());
}

/// Only drawable, current reactions reach the reader, and a retracted message
/// keeps its words.
#[tokio::test]
async fn telegram_reactions_are_drawable_and_a_retraction_keeps_its_words() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 50, PageDir::Older)
        .await
        .unwrap();

    let reacted = page
        .messages
        .iter()
        .find(|m| m.body.as_deref() == Some("hoi"))
        .expect("the reacted message");
    // One of three stored: the custom emoji cannot be drawn, and the other was
    // taken back.
    assert_eq!(reacted.reactions.len(), 1);
    assert_eq!(reacted.reactions[0].emoji, "👍");
    assert_eq!(reacted.reactions[0].count, 3);

    let gone = page
        .messages
        .iter()
        .find(|m| m.deleted)
        .expect("the retracted message");
    assert_eq!(
        gone.body.as_deref(),
        Some("forget it"),
        "the server sends retracted text and the reader hides it — the archive-wide policy"
    );
}

/// A Telegram search hit's cursor is in seconds and lands on the hit.
#[tokio::test]
async fn a_telegram_search_hit_lands_on_its_own_message() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let hits = archive::search(&pool, "third go", 20, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    let hit = hits
        .iter()
        .find(|h| h.origin == Origin::Telegram)
        .expect("a Telegram hit");
    assert_eq!(hit.conversation_id, "4242");
    assert_eq!(hit.conversation_name.as_deref(), Some("Tessa"));
    assert_eq!(hit.ts, 1_700_000_120_000);

    let landed = archive::messages_page(
        &pool,
        Origin::Telegram,
        &hit.conversation_id,
        archive::parse_cursor(&hit.cursor),
        5,
        PageDir::AtAndNewer,
    )
    .await
    .unwrap();
    assert_eq!(
        landed.messages.first().map(|m| m.body.as_deref()),
        Some(Some("third go")),
        "a landing must include the message it landed on, not its neighbour"
    );
}

/// A non-numeric conversation id pages as empty.
#[tokio::test]
async fn a_non_numeric_telegram_id_is_an_empty_page() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(
        &pool,
        Origin::Telegram,
        "nonsense",
        None,
        10,
        PageDir::Older,
    )
    .await
    .unwrap();
    assert!(page.messages.is_empty());
    assert!(!page.has_more);
}

/// `edit_hide` suppresses the edited mark; an ordinary edit keeps it.
#[tokio::test]
async fn a_hidden_telegram_edit_is_not_shown_as_edited() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 50, PageDir::Older)
        .await
        .unwrap();
    let by = |body: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(body))
            .unwrap_or_else(|| panic!("no message {body:?}"))
    };

    let hidden = by("telegram touched this");
    assert!(
        !hidden.edited,
        "Telegram asked for this one to read as unmodified"
    );
    assert!(
        hidden.edits.is_empty(),
        "and no history panel is offered for it either"
    );

    assert!(by("third go").edited);
}

/// Telegram media arrives as `attachments`: held files are `available`, files
/// still at Telegram are not.
#[tokio::test]
async fn telegram_media_arrives_as_attachments_with_availability() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 50, PageDir::Older)
        .await
        .unwrap();
    let by = |body: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(body))
            .unwrap_or_else(|| panic!("no message {body:?}"))
    };

    let held = by("forget it");
    assert_eq!(held.attachments.len(), 1);
    assert!(held.attachments[0].available);
    assert_eq!(
        held.attachments[0].content_type.as_deref(),
        Some("image/jpeg")
    );
    assert_eq!(held.attachments[0].size, Some(204_800));
    // The message's API id, which the media route takes.
    assert_eq!(held.attachments[0].id, held.id);

    // msg 13: offered, not held, and a video.
    let offered = by("third go");
    assert_eq!(offered.attachments.len(), 1);
    assert!(
        !offered.attachments[0].available,
        "1.5GB still at Telegram must not be drawn as a picture"
    );
    assert_eq!(
        offered.attachments[0].content_type.as_deref(),
        Some("video/mp4")
    );

    assert!(by("hoi").attachments.is_empty());
}

/// A request queues only what is not stored or already wanted, and reports
/// whether it did.
#[tokio::test]
async fn requesting_media_queues_only_what_is_not_held() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 50, PageDir::Older)
        .await
        .unwrap();
    let id_of = |body: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(body))
            .unwrap_or_else(|| panic!("no message {body:?}"))
            .id
    };

    let video = id_of("third go");
    assert!(
        archive::telegram::request_media(&pool, TgRowId(video.0))
            .await
            .unwrap()
    );
    assert!(
        !archive::telegram::request_media(&pool, TgRowId(video.0))
            .await
            .unwrap(),
        "a second tap must not re-queue it"
    );

    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 50, PageDir::Older)
        .await
        .unwrap();
    let after = page
        .messages
        .iter()
        .find(|m| m.body.as_deref() == Some("third go"))
        .expect("the message");
    assert_eq!(
        after.attachments[0].fetch,
        Some(archive::FetchState::Wanted)
    );
    assert!(!after.attachments[0].available);

    let photo = id_of("forget it");
    assert!(
        !archive::telegram::request_media(&pool, TgRowId(photo.0))
            .await
            .unwrap(),
        "a stored file must not be re-queued"
    );
}

// ---- what a message was a reply to ------------------------------------------

/// Signal's quote names a timestamp: resolved, deleted, or not held. An
/// unresolved quote is an ordinary result.
#[tokio::test]
async fn a_signal_quote_resolves_withholds_a_deletion_and_survives_a_miss() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let page = archive::messages_page(&pool, Origin::Signal, "dm:alice", None, 100, PageDir::Older)
        .await
        .unwrap();
    let by_ts = |ts: i64| {
        page.messages
            .iter()
            .find(|m| m.ts == ts)
            .unwrap_or_else(|| panic!("no message at {ts}"))
    };

    let r = by_ts(2000).reply_to.as_ref().expect("2000 quotes 1000");
    assert_eq!(r.ts, Some(1000));
    assert_eq!(r.sender.as_deref(), Some("Alice"));
    assert_eq!(r.excerpt.as_deref(), Some("hi"));
    assert!(!r.deleted);
    // The id and the cursor come together.
    let id = r.id.expect("held → an id to go to");
    let cursor = r.cursor.as_deref().expect("held → a cursor to land on");
    assert_eq!(parse_cursor(cursor), Some((1000, id.0)));

    // The target is deleted, so its words are withheld.
    let r = by_ts(3000).reply_to.as_ref().expect("3000 quotes 4000");
    assert!(r.deleted, "the quoted message was deleted");
    assert_eq!(r.excerpt, None, "a deleted message is not quoted verbatim");
    assert!(r.id.is_some(), "still somewhere to go");

    // Nothing at ts=999; the timestamp is still reported.
    let r = by_ts(1000).reply_to.as_ref().expect("1000 quotes 999");
    assert_eq!((r.id.as_ref(), r.cursor.as_ref()), (None, None));
    assert_eq!(r.ts, Some(999), "when, even with no what");
    assert_eq!(r.excerpt, None);

    assert!(by_ts(4000).reply_to.is_none());
}

/// Telegram's reply names an id, and can target a service event.
#[tokio::test]
async fn a_telegram_reply_resolves_and_refuses_to_point_at_a_service_event() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 100, PageDir::Older)
        .await
        .unwrap();
    let by_body = |body: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(body))
            .unwrap_or_else(|| panic!("no message {body:?}"))
            .reply_to
            .clone()
    };

    let r = by_body("ook hoi").expect("11 replies to 10");
    assert_eq!(r.sender.as_deref(), Some("Tessa"));
    assert_eq!(r.excerpt.as_deref(), Some("hoi"));
    // The cursor in Telegram's seconds; `ts` in milliseconds.
    let (cur_ts, _) = parse_cursor(r.cursor.as_deref().unwrap()).unwrap();
    assert_eq!(cur_ts, 1_700_000_000, "seconds, not milliseconds");
    assert_eq!(r.ts, Some(1_700_000_000_000), "milliseconds on the wire");

    let r = by_body("same second").expect("12 replies to 14");
    assert!(r.deleted && r.excerpt.is_none(), "deleted target, no words");

    // A reply to a service event resolves, since the page returns the event.
    let r = by_body("third go").expect("13 replies to the service event 15");
    assert!(
        r.id.is_some() && r.cursor.is_some() && r.ts.is_some(),
        "the event is on a page now, so it is a destination"
    );
    assert_eq!(r.excerpt.as_deref(), Some("changed the photo"));

    // No message 999, and a Telegram reply names no time.
    let r = by_body("telegram touched this").expect("16 replies to 999");
    assert_eq!((r.id.as_ref(), r.ts), (None, None));

    assert!(by_body("hoi").is_none(), "10 replied to nothing");
}

/// IRC records no reply association.
#[tokio::test]
async fn irc_carries_no_reply() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Irc, "1", None, 100, PageDir::Older)
        .await
        .unwrap();
    assert!(!page.messages.is_empty());
    assert!(
        page.messages.iter().all(|m| m.reply_to.is_none()),
        "a log line answers nothing, and the format has no way to say otherwise"
    );
}

// ---- who has read how far ---------------------------------------------------

/// Telegram read state: read, sent, or `None` when the archive cannot say.
#[tokio::test]
async fn telegram_read_state_is_mine_only_and_silent_without_a_mark() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 100, PageDir::Older)
        .await
        .unwrap();
    let state_of = |body: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(body))
            .unwrap_or_else(|| panic!("no message {body:?}"))
            .delivery
            .as_ref()
            .map(|d| d.state)
    };

    assert_eq!(state_of("ook hoi"), Some(DeliveryState::Read));

    // Mine, after the mark: sent. Would be read if the inbox mark (16) were used.
    assert_eq!(state_of("telegram touched this"), Some(DeliveryState::Sent));

    // Theirs: `None`.
    assert_eq!(state_of("hoi"), None);
    assert_eq!(state_of("same second"), None);

    // Telegram cannot report `Delivered`.
    assert!(
        page.messages
            .iter()
            .all(|m| m.delivery.as_ref().map(|d| d.state) != Some(DeliveryState::Delivered)),
        "Telegram cannot report delivery"
    );

    assert!(
        page.messages
            .iter()
            .all(|m| m.delivery.as_ref().is_none_or(|d| d.read_by.is_empty())),
        "a read mark carries a position, never a person"
    );
}

/// A conversation with no mark says nothing.
#[tokio::test]
async fn a_conversation_with_no_read_mark_reports_nothing() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(
        &pool,
        Origin::Telegram,
        "-1000000000055",
        None,
        100,
        PageDir::Older,
    )
    .await
    .unwrap();
    assert!(!page.messages.is_empty(), "the channel has a message");
    assert!(
        page.messages.iter().all(|m| m.delivery.is_none()),
        "no mark → no claim, in either direction"
    );
}

/// Google Chat and IRC carry no read state.
#[tokio::test]
async fn the_other_origins_report_no_read_state() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    for (origin, id) in [(Origin::Gchat, "gc1"), (Origin::Irc, "1")] {
        let page = archive::messages_page(&pool, origin, id, None, 100, PageDir::Older)
            .await
            .unwrap();
        assert!(!page.messages.is_empty(), "{origin:?} has messages");
        assert!(
            page.messages.iter().all(|m| m.delivery.is_none()),
            "{origin:?} records no read state"
        );
    }
}

// ---- Signal: who read it, and when ------------------------------------------

/// Signal's ladder: delivered and read are distinct, readers are named, and my
/// own linked device is not one of them.
#[tokio::test]
async fn signal_receipts_climb_the_ladder_and_name_the_reader() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(
        &pool,
        Origin::Signal,
        "dm:receipts",
        None,
        100,
        PageDir::Older,
    )
    .await
    .unwrap();
    let msg = |body: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(body))
            .unwrap_or_else(|| panic!("no message {body:?}"))
    };
    let state_of = |body: &str| msg(body).delivery.as_ref().map(|d| d.state);

    // Delivered and read: the higher wins.
    assert_eq!(state_of("read by her"), Some(DeliveryState::Read));

    // Delivered, not read.
    assert_eq!(state_of("delivered only"), Some(DeliveryState::Delivered));

    // No receipt, but we were listening.
    assert_eq!(state_of("nothing back"), Some(DeliveryState::Sent));

    // Before capture began (900 < 1000): nothing to say.
    assert_eq!(state_of("before we listened"), None);

    // Hers: `None`, despite my read sync targeting it.
    assert_eq!(state_of("her words"), None);

    // Named, without my own read sync.
    let read_by: Vec<_> = msg("read by her")
        .delivery
        .as_ref()
        .unwrap()
        .read_by
        .iter()
        .map(|r| (r.who.as_str(), r.at))
        .collect();
    assert_eq!(read_by, [("Alice", 1220)], "her read, at her timestamp");

    // A delivery names nobody.
    assert!(
        msg("delivered only")
            .delivery
            .as_ref()
            .unwrap()
            .read_by
            .is_empty()
    );
}

/// Google Chat quote-replies resolve, and an unresolvable one still renders as
/// a reply.
#[tokio::test]
async fn a_gchat_quote_reply_points_at_the_message_it_answers() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Gchat, "gc1", None, 100, PageDir::Older)
        .await
        .unwrap();
    let by_body = |b: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(b))
            .unwrap_or_else(|| panic!("no message {b:?}"))
    };

    let answered = by_body("hey");
    let r = answered.reply_to.clone().expect("m2 quote-replies m1");
    assert_eq!(r.sender.as_deref(), Some("Bob"));
    assert_eq!(r.excerpt.as_deref(), Some("hello findme"));
    assert!(r.id.is_some(), "the target is held, so it is a destination");
    // The cursor in Google Chat's microseconds; `ts` in milliseconds.
    let (cur_ts, _) = archive::parse_cursor(r.cursor.as_deref().unwrap()).unwrap();
    assert_eq!(cur_ts, 6_000_000, "µs, the page query's unit");
    assert_eq!(r.ts, Some(6000), "ms, the API's unit");

    let orphan = by_body("answering something missing");
    let r = orphan
        .reply_to
        .clone()
        .expect("a reply we cannot resolve is still a reply");
    assert_eq!(
        (r.id, r.cursor, r.excerpt),
        (None, None, None),
        "nothing to point at, but the message still shows it answered something"
    );
}

/// Google Chat attachments render whether or not their bytes are held.
#[tokio::test]
async fn a_gchat_picture_is_shown_even_when_its_bytes_are_not_held() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Gchat, "gc1", None, 100, PageDir::Older)
        .await
        .unwrap();
    let hey = page
        .messages
        .iter()
        .find(|m| m.body.as_deref() == Some("hey"))
        .expect("m2");
    assert_eq!(hey.attachments.len(), 2, "both, held or not");

    let held = &hey.attachments[0];
    assert_eq!(held.file_name.as_deref(), Some("holiday.jpg"));
    assert!(
        held.available,
        "stored_path is set, so the bytes are servable"
    );
    assert_eq!(held.content_type.as_deref(), Some("image/jpeg"));

    let known = &hey.attachments[1];
    assert_eq!(known.file_name.as_deref(), Some("lost.webp"));
    assert!(
        !known.available,
        "no bytes — but the archive still says a picture was here"
    );
    // Nothing a reader could ask for.
    assert!(known.fetch.is_none());
}

// ---- searching inside one conversation --------------------------------------

/// The scope is in the SQL. At `limit = 1`, a global search's hit is IRC's, so
/// filtering it afterwards for Google Chat would find nothing.
#[tokio::test]
async fn a_scoped_search_is_not_a_global_search_filtered_afterwards() {
    let Some(pool) = seeded_pool().await else {
        return;
    };

    let global = archive::search(&pool, "findme", 1, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    assert_eq!(global.len(), 1);
    assert_eq!(global[0].origin, Origin::Irc, "newest wins globally");

    let scoped = archive::search(
        &pool,
        "findme",
        1,
        archive::SearchScope::Conversation {
            origin: Origin::Gchat,
            id: "gc1",
        },
    )
    .await
    .unwrap();
    assert_eq!(
        scoped.len(),
        1,
        "the hit a client-side filter would have lost"
    );
    assert_eq!(scoped[0].origin, Origin::Gchat);
    assert_eq!(scoped[0].conversation_id, "gc1");
}

/// Origins outside the scope are not queried.
#[tokio::test]
async fn a_scope_admits_only_its_own_origin() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    for (origin, id, expect_any) in [
        (Origin::Gchat, "gc1", true),
        // An id that exists, in another origin.
        (Origin::Gchat, "dm:alice", false),
        (Origin::Signal, "group:g1", true),
    ] {
        let hits = archive::search(
            &pool,
            "findme",
            50,
            archive::SearchScope::Conversation { origin, id },
        )
        .await
        .unwrap();
        assert!(
            hits.iter()
                .all(|h| h.origin == origin && h.conversation_id == id),
            "{origin:?}/{id} leaked a hit from elsewhere"
        );
        assert_eq!(!hits.is_empty(), expect_any, "{origin:?}/{id}");
    }
}

/// A Telegram id with more after the number names no conversation: MariaDB
/// would read `4242x` as 4242.
#[tokio::test]
async fn a_malformed_telegram_scope_finds_nothing() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let search = |id: &'static str| {
        let pool = pool.clone();
        async move {
            archive::search(
                &pool,
                "hoi",
                50,
                archive::SearchScope::Conversation {
                    origin: Origin::Telegram,
                    id,
                },
            )
            .await
            .unwrap()
        }
    };
    assert!(!search("4242").await.is_empty());
    assert!(search("4242x").await.is_empty());
}

/// A conversation without the term returns nothing, not the global result.
#[tokio::test]
async fn a_scope_with_no_match_is_empty_not_global() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let hits = archive::search(
        &pool,
        "findme",
        50,
        archive::SearchScope::Conversation {
            origin: Origin::Signal,
            id: "dm:alice",
        },
    )
    .await
    .unwrap();
    assert!(
        hits.is_empty(),
        "dm:alice has no 'findme'; got {} hit(s) from {:?}",
        hits.len(),
        hits.iter()
            .map(|h| h.conversation_id.as_str())
            .collect::<Vec<_>>()
    );
}

// ---- jumping to a date ------------------------------------------------------

/// Each origin's cursor for a day is in its own unit.
#[test]
fn a_day_cursor_is_minted_in_each_origins_own_unit() {
    // 2026-01-02T00:00:00Z in milliseconds.
    let ms = 1_767_312_000_000i64;
    assert_eq!(
        archive::cursor_for_day(Origin::Signal, ms),
        "1767312000000_0"
    );
    // The only one that multiplies.
    assert_eq!(
        archive::cursor_for_day(Origin::Gchat, ms),
        "1767312000000000_0"
    );
    assert_eq!(
        archive::cursor_for_day(Origin::Telegram, ms),
        "1767312000_0"
    );
    assert_eq!(archive::cursor_for_day(Origin::Irc, ms), "1767312000_0");
}

/// The id is 0, a floor, so no message in the landing second is skipped.
#[test]
fn a_day_cursor_admits_the_whole_first_second() {
    let (ts, id) = archive::parse_cursor(&archive::cursor_for_day(Origin::Irc, 1_767_312_000_000))
        .expect("round-trips");
    assert_eq!(ts, 1_767_312_000);
    assert_eq!(id, 0, "a floor under every real id");
}

/// Landing on a day returns that day's messages, reading forwards.
#[tokio::test]
async fn a_day_lands_on_that_day_and_reads_forwards() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    // IRC is the fixture with real dates.
    let day_ms = 1_577_836_800_000i64; // 2020-01-01T00:00:00Z
    let cursor = archive::parse_cursor(&archive::cursor_for_day(Origin::Irc, day_ms));
    let id = sqlx::query_scalar::<_, i32>(
        "SELECT id FROM irc_conversations WHERE target = '#chan' AND is_status = 0",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let page = archive::messages_page(
        &pool,
        Origin::Irc,
        &id.to_string(),
        cursor,
        100,
        PageDir::AtAndNewer,
    )
    .await
    .unwrap();
    assert!(!page.messages.is_empty(), "the day has messages");
    assert!(
        page.messages.iter().all(|m| m.ts >= day_ms),
        "nothing from BEFORE the day asked for"
    );
    let mut sorted = page.messages.iter().map(|m| m.ts).collect::<Vec<_>>();
    sorted.sort_unstable();
    assert_eq!(
        page.messages.iter().map(|m| m.ts).collect::<Vec<_>>(),
        sorted,
        "oldest first"
    );
}

/// A retracted formatting run is not drawn.
#[tokio::test]
async fn telegram_formatting_is_attached_and_a_retracted_run_is_not() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Telegram, "4242", None, 100, PageDir::Older)
        .await
        .unwrap();
    let m = page
        .messages
        .iter()
        .find(|m| m.body.as_deref() == Some("ook hoi"))
        .expect("msg 11 is on the page");

    let kinds: Vec<_> = m.entities.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["bold", "textUrl"], "the italic run was retracted");

    // Ordered by offset, for the reader's single pass.
    let offsets: Vec<_> = m.entities.iter().map(|e| e.offset).collect();
    let mut sorted = offsets.clone();
    sorted.sort_unstable();
    assert_eq!(offsets, sorted, "entities arrive in offset order");

    assert_eq!(
        m.entities[1].url.as_deref(),
        Some("https://example.invalid/a"),
        "a textUrl carries where it points; the text alone does not say"
    );

    // Google Chat and IRC record no formatting; Signal's styles are tested below.
    for (origin, id) in [(Origin::Gchat, "gc1"), (Origin::Irc, "1")] {
        let p = archive::messages_page(&pool, origin, id, None, 100, PageDir::Older)
            .await
            .unwrap();
        assert!(
            p.messages.iter().all(|m| m.entities.is_empty()),
            "{origin:?} records no formatting"
        );
    }
}

// ---- Signal text styles, link previews, quote details -----------------------

/// A thread of its own: a styled message, a link with a preview, a reply to a
/// message the archive does not hold, an edited message whose styles changed
/// with its text, two previews with pictures, one stored and one not yet, a
/// message naming two people, one the archive knows, and a reply to it.
async fn seed_signal_fields(pool: &MySqlPool, thread: &str) {
    for (ts, body, edit_of, edited) in [
        (10_000i64, "Hello bold mono strike", None::<i64>, 0i8),
        (11_000, "https://xinutec.org", None, 0),
        (12_000, "This is many styles.", None, 0),
        (13_000, "plain", None, 1),
        (14_000, "now italic", Some(13_000), 0),
        (15_000, "https://example.org/stored", None, 0),
        (16_000, "https://example.org/unstored", None, 0),
        (17_000, "\u{FFFC} \u{FFFC} are you coming?", None, 0),
        (18_000, "count me in", None, 0),
    ] {
        // The thread's own sender, as in `seed_edits`.
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited, edit_of_ts)
             VALUES (?, ?, ?, ?, 1, 0, ?, ?)",
        )
        .bind(thread)
        .bind(thread)
        .bind(ts)
        .bind(body)
        .bind(edited)
        .bind(edit_of)
        .execute(pool)
        .await
        .unwrap();
    }
    for (ts, style, start, length) in [
        (10_000i64, "BOLD", 6, 4),
        (10_000, "MONOSPACE", 11, 11),
        (10_000, "STRIKETHROUGH", 11, 11),
        (13_000, "BOLD", 0, 5),
        (14_000, "ITALIC", 4, 6),
        (17_000, "BOLD", 12, 6),
    ] {
        sqlx::query(
            "INSERT INTO signal_text_styles (message_id, style, start_utf16, length_utf16)
             SELECT id, ?, ?, ? FROM messages WHERE thread_id = ? AND server_ts = ?",
        )
        .bind(style)
        .bind(start)
        .bind(length)
        .bind(thread)
        .bind(ts)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO signal_link_previews (message_id, position, url, title, description)
         SELECT id, 0, 'https://xinutec.org', 'Welcome to nginx!', NULL
           FROM messages WHERE thread_id = ? AND server_ts = 11000",
    )
    .bind(thread)
    .execute(pool)
    .await
    .unwrap();
    for (start, uuid) in [(0, "alice"), (2, "u-unknown")] {
        sqlx::query(
            "INSERT INTO signal_mentions (message_id, start_utf16, length_utf16, uuid)
             SELECT id, ?, 1, ? FROM messages WHERE thread_id = ? AND server_ts = 17000",
        )
        .bind(start)
        .bind(uuid)
        .bind(thread)
        .execute(pool)
        .await
        .unwrap();
    }
    for (ts, url, path) in [
        (
            15_000i64,
            "https://example.org/stored",
            Some("/attachments/preview_jpg"),
        ),
        (16_000, "https://example.org/unstored", None),
    ] {
        sqlx::query(
            "INSERT INTO signal_link_previews
                (message_id, position, url, title, image_id, image_content_type, image_path)
             SELECT id, 0, ?, 'An article', 'preview.jpg', 'image/jpeg', ?
               FROM messages WHERE thread_id = ? AND server_ts = ?",
        )
        .bind(url)
        .bind(path)
        .bind(thread)
        .bind(ts)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "UPDATE messages SET quote_target_ts = 5, quote_author_uuid = 'alice',
                quote_text = 'something from before the archive'
          WHERE thread_id = ? AND server_ts = 12000",
    )
    .bind(thread)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE messages SET quote_target_ts = 17000, quote_author_uuid = ?
          WHERE thread_id = ? AND server_ts = 18000",
    )
    .bind(thread)
    .bind(thread)
    .execute(pool)
    .await
    .unwrap();
}

/// Signal's style names arrive as the viewer's kinds, overlapping runs kept; an
/// edited message carries its current revision's styles.
#[tokio::test]
async fn signal_styles_arrive_as_entities() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:fields-styles";
    seed_signal_fields(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let runs = |i: usize| -> Vec<(String, i64, i64)> {
        page.messages[i]
            .entities
            .iter()
            .map(|e| (e.kind.clone(), e.offset, e.length))
            .collect()
    };
    assert_eq!(
        runs(0),
        vec![
            ("bold".into(), 6, 4),
            ("code".into(), 11, 11),
            ("strike".into(), 11, 11),
        ]
    );
    assert!(runs(1).is_empty());
    let edited = &page.messages[3];
    assert_eq!(edited.body.as_deref(), Some("now italic"));
    assert_eq!(runs(3), vec![("italic".into(), 4, 6)]);
}

/// A preview comes with its message.
#[tokio::test]
async fn a_signal_link_preview_comes_with_its_message() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:fields-previews";
    seed_signal_fields(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let previews: Vec<(&str, Option<&str>)> = page.messages[1]
        .previews
        .iter()
        .map(|p| (p.url.as_str(), p.title.as_deref()))
        .collect();
    assert_eq!(
        previews,
        vec![("https://xinutec.org", Some("Welcome to nginx!"))]
    );
    assert!(page.messages[0].previews.is_empty());
}

/// A mention's placeholder becomes the person's name, as a `mention` run, and
/// the styles after it move with the text; someone the archive cannot name
/// keeps their uuid, as a sender would.
#[tokio::test]
async fn a_signal_mention_names_whom_it_mentions() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:fields-mentions";
    seed_signal_fields(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let m = &page.messages[6];
    assert_eq!(m.body.as_deref(), Some("@Alice @u-unknown are you coming?"));
    let mut runs: Vec<(String, i64, i64)> = m
        .entities
        .iter()
        .map(|e| (e.kind.clone(), e.offset, e.length))
        .collect();
    runs.sort();
    assert_eq!(
        runs,
        vec![
            ("bold".into(), 26, 6),
            ("mention".into(), 0, 6),
            ("mention".into(), 7, 10),
        ]
    );
}

/// Outside the thread a mention is named too: in a reply's quote, and in a
/// search hit.
#[tokio::test]
async fn a_signal_mention_is_named_in_quotes_and_search() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:fields-mentions-elsewhere";
    seed_signal_fields(&pool, thread).await;
    let named = "@Alice @u-unknown are you coming?";
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let quoted = page.messages[7].reply_to.as_ref().expect("a reply");
    assert_eq!(quoted.excerpt.as_deref(), Some(named));
    let scope = archive::SearchScope::Conversation {
        origin: Origin::Signal,
        id: thread,
    };
    let hits = archive::search(&pool, "are you coming", 50, scope)
        .await
        .unwrap();
    let snippets: Vec<&str> = hits.iter().map(|h| h.snippet.as_str()).collect();
    assert_eq!(snippets, vec![named]);
}

/// A preview's picture is offered once it is stored, and served from where it
/// was stored.
#[tokio::test]
async fn a_signal_preview_offers_its_picture_once_stored() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:fields-preview-pictures";
    seed_signal_fields(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let image = |i: usize| page.messages[i].previews[0].image.clone();
    assert_eq!(image(1), None, "no picture");
    assert_eq!(image(5), None, "named, not stored yet");
    let id: i64 = image(4).expect("stored").parse().unwrap();
    assert_eq!(
        archive::signal::preview_image_blob(&pool, SignalPreviewId(id))
            .await
            .unwrap(),
        Some((
            Some("image/jpeg".to_string()),
            "/attachments/preview_jpg".to_string()
        )),
    );
}

/// A reply to a message the archive does not hold shows who and what from the
/// quote itself.
#[tokio::test]
async fn an_unresolved_signal_quote_shows_what_it_quoted() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:fields-quote";
    seed_signal_fields(&pool, thread).await;
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let r = page.messages[2].reply_to.as_ref().expect("a reply");
    assert_eq!(r.id, None, "not held");
    assert_eq!(r.sender.as_deref(), Some("Alice"));
    assert_eq!(
        r.excerpt.as_deref(),
        Some("something from before the archive")
    );
}

/// Unread is what came in after I last read, on the phone, where the archive
/// can tell: Signal from my linked devices' read syncs, Telegram from its inbox
/// mark, Google Chat from the read position its conversation list carries.
/// What it cannot tell counts as nothing, never as unread.
#[tokio::test]
async fn unread_counts_what_came_in_after_i_last_read() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    // A Telegram chat read up to msg 2, with two of theirs after it, one of mine,
    // and a service event, which is not a message.
    sqlx::query("INSERT INTO telegram_conversations (id, kind, name) VALUES (5151, 'dm', 'Uma')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO telegram_messages
            (conversation_id, msg_id, sent_at, sender_id, sender_name, is_outgoing, kind, text, deleted) VALUES
            (5151, 1, 1700001000, 5151, 'Uma', 0, 'message', 'read', 0),
            (5151, 2, 1700001010, 5151, 'Uma', 0, 'message', 'read too', 0),
            (5151, 3, 1700001020, 5151, 'Uma', 0, 'message', 'new', 0),
            (5151, 4, 1700001030, 777, 'Me', 1, 'message', 'mine', 0),
            (5151, 5, 1700001040, 5151, 'Uma', 0, 'service', 'joined', 0),
            (5151, 6, 1700001050, 5151, 'Uma', 0, 'message', 'newer', 0),
            (5151, 7, 1700001060, 5151, 'Uma', 0, 'message', 'taken back', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO telegram_read_marks (conversation_id, direction, max_id) VALUES (5151, 'inbox', 2)")
        .execute(&pool)
        .await
        .unwrap();

    // A Google Chat space read up to 2000: after it, two top-level messages of
    // theirs, a reply inside a thread (a space is not unread for one), and mine.
    sqlx::query("INSERT INTO gchat_conversations (group_id, name, is_dm, read_us) VALUES ('gc-read','Crew',0,2000)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO gchat_messages (group_id, msg_id, thread_id, sender_id, sender_name, is_self, ts_us, text) VALUES
         ('gc-read','r1','r1','g-ann','Ann',0,1000,'read'),
         ('gc-read','r2','r2','g-ann','Ann',0,2000,'read up to here'),
         ('gc-read','r3','r3','g-ann','Ann',0,3000,'new'),
         ('gc-read','r4','r2','g-ann','Ann',0,3500,'a reply in a thread'),
         ('gc-read','r5','r5','g-me','Me',1,4000,'mine'),
         ('gc-read','r6',NULL,'g-ann','Ann',0,5000,'newer')",
    )
    .execute(&pool)
    .await
    .unwrap();

    // A Signal chat with no read point yet: one of theirs, and one they deleted
    // for everyone, which the phone no longer counts either.
    sqlx::query(
        "INSERT INTO conversations (thread_id, type, name) VALUES ('dm:unread-gone','dm','Una')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited) VALUES
         ('dm:unread-gone','una',5000,'still here',0,0,0),
         ('dm:unread-gone','una',6000,'taken back',0,1,0)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let convs = archive::list_conversations(&pool).await.unwrap();
    let unread = |origin: Origin, id: &str| {
        convs
            .iter()
            .find(|c| c.origin == origin && c.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
            .unread
    };
    // Signal: read up to her 1250; my linked device reading my own 1200 is no
    // read point.
    assert_eq!(unread(Origin::Signal, "dm:receipts"), 0);
    // No read point: what came in after the syncs began, not before.
    assert_eq!(unread(Origin::Signal, "dm:alice"), 1);
    assert_eq!(unread(Origin::Signal, "group:g1"), 1);
    // Telegram: after the inbox mark, theirs and messages only, and not the
    // one deleted for everyone.
    assert_eq!(unread(Origin::Telegram, "5151"), 2);
    assert_eq!(
        unread(Origin::Signal, "dm:unread-gone"),
        1,
        "the deleted one is not unread"
    );
    assert_eq!(unread(Origin::Telegram, "4242"), 0, "read to the end");
    assert_eq!(
        unread(Origin::Telegram, "-1000000000055"),
        0,
        "no mark: unknown"
    );
    // Google Chat: after the read position, theirs and top-level only; no read
    // position (gc1, gc2) is unknown.
    assert_eq!(unread(Origin::Gchat, "gc-read"), 2);
    assert_eq!(unread(Origin::Gchat, "gc1"), 0, "no read position: unknown");
    // IRC cannot say.
    for c in convs.iter().filter(|c| c.origin == Origin::Irc) {
        assert_eq!(c.unread, 0, "{} cannot say", c.id);
    }
}

/// A newest message with no words says what it carried: the type of its first
/// attachment, so the list can say "Photo" where it said "No text".
#[tokio::test]
async fn the_last_message_says_what_it_carried() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO conversations (thread_id, type, name) VALUES ('dm:media-last','dm','Vera')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited) VALUES
         ('dm:media-last','vera',1000,'words first',0,0,0),
         ('dm:media-last','vera',2000,NULL,0,0,0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachments (message_id, content_type, file_name, size_bytes, stored_path)
         SELECT id, 'video/mp4', NULL, 1, NULL FROM messages
          WHERE thread_id = 'dm:media-last' AND server_ts = 2000",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO gchat_conversations (group_id, name, is_dm) VALUES ('gc-media','Wim',1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO gchat_messages (group_id, msg_id, sender_id, sender_name, is_self, ts_us, text)
         VALUES ('gc-media','w1','g-wim','Wim',0,9000000,NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO gchat_attachments (message_id, name, mime, uuid)
         SELECT id, 'x.jpg', 'image/jpeg', 'u-media' FROM gchat_messages
          WHERE group_id = 'gc-media' AND msg_id = 'w1'",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query("INSERT INTO telegram_conversations (id, kind, name) VALUES (6161, 'dm', 'Xena')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO telegram_messages
            (conversation_id, msg_id, sent_at, sender_id, sender_name, is_outgoing, kind, text, deleted,
             media_kind, media_mime) VALUES
            (6161, 1, 1700002000, 6161, 'Xena', 0, 'message', NULL, 0, 'photo', 'image/jpeg')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let convs = archive::list_conversations(&pool).await.unwrap();
    let media = |origin: Origin, id: &str| {
        let c = convs
            .iter()
            .find(|c| c.origin == origin && c.id == id)
            .unwrap_or_else(|| panic!("no conversation {id}"));
        let last = c.last.as_ref().expect("a last message");
        (last.text.clone(), last.media.clone())
    };
    assert_eq!(
        media(Origin::Signal, "dm:media-last"),
        (None, Some("video/mp4".to_string()))
    );
    assert_eq!(
        media(Origin::Gchat, "gc-media"),
        (None, Some("image/jpeg".to_string()))
    );
    assert_eq!(
        media(Origin::Telegram, "6161"),
        (None, Some("image/jpeg".to_string()))
    );
    // Words and nothing else carry no type.
    assert_eq!(media(Origin::Gchat, "gc1").1, None);
}

/// A sender is keyed by what outlasts a rename: Signal's uuid, Google Chat's and
/// Telegram's user id. IRC has only the nick, so the nick is the key.
#[tokio::test]
async fn a_sender_is_keyed_by_what_outlasts_a_rename() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let first = |origin: Origin, id: &'static str| {
        let pool = pool.clone();
        async move {
            let page = archive::messages_page(&pool, origin, id, None, 50, PageDir::Older)
                .await
                .unwrap();
            let m = page
                .messages
                .into_iter()
                .find(|m| !m.is_outgoing)
                .expect("a message from somebody else");
            (m.sender, m.sender_key)
        }
    };
    assert_eq!(
        first(Origin::Signal, "dm:alice").await,
        ("Alice".to_string(), "alice".to_string())
    );
    assert_eq!(
        first(Origin::Gchat, "gc1").await,
        ("Bob".to_string(), "g-bob".to_string())
    );
    assert_eq!(
        first(Origin::Telegram, "4242").await,
        ("Tessa".to_string(), "4242".to_string())
    );
    let irc: String = sqlx::query_scalar(
        "SELECT CAST(id AS CHAR) FROM irc_conversations WHERE network = 'net' AND target = '#chan'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let page = archive::messages_page(&pool, Origin::Irc, &irc, None, 50, PageDir::Older)
        .await
        .unwrap();
    let alice = page.messages.iter().find(|m| m.sender == "alice").unwrap();
    assert_eq!(alice.sender_key, "alice");
}

/// Recall's transcriber leases each held voice message once, and what it heard
/// shows under the audio; a refusal is recorded, not retried, and shows nothing.
#[tokio::test]
async fn a_voice_message_is_leased_once_and_its_words_shown() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES ('dm:voice','dm','Vic')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited) VALUES
         ('dm:voice','vic',5000,NULL,0,0,0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let msg: i64 = sqlx::query_scalar("SELECT id FROM messages WHERE thread_id = 'dm:voice'")
        .fetch_one(&pool)
        .await
        .unwrap();
    // Two held voice messages, and one never fetched, which is no job.
    sqlx::query(
        "INSERT INTO attachments (message_id, content_type, file_name, size_bytes, stored_path) VALUES
         (?, 'audio/aac', 'a.m4a', 1, 'voice_a'), (?, 'audio/aac', 'b.m4a', 1, 'voice_b'),
         (?, 'audio/aac', 'c.m4a', 1, NULL)",
    )
    .bind(msg)
    .bind(msg)
    .bind(msg)
    .execute(&pool)
    .await
    .unwrap();

    let first = messages::transcribe::lease(&pool)
        .await
        .unwrap()
        .expect("a job");
    let second = messages::transcribe::lease(&pool)
        .await
        .unwrap()
        .expect("another job");
    assert_ne!(first.filename, second.filename);
    assert_eq!(
        (first.source.as_str(), first.kind),
        ("signal", "transcribe-segment")
    );
    // Both leased, the third never fetched: nothing more to do.
    assert_eq!(messages::transcribe::lease(&pool).await.unwrap(), None);

    let heard: messages::transcribe::Finished = serde_json::from_value(serde_json::json!({
        "ok": true,
        "result": { "language": "nl", "segments": [{ "text": " hoi, ben je thuis?", "no_speech_prob": 0.02,
            "words": [{ "probability": 0.92 }, { "probability": 0.88 }, { "probability": 0.95 }] }] }
    }))
    .unwrap();
    assert!(
        messages::transcribe::finish(&pool, first.id, &heard)
            .await
            .unwrap()
    );
    let refused: messages::transcribe::Finished =
        serde_json::from_value(serde_json::json!({ "ok": false, "error": "no audio stream" }))
            .unwrap();
    assert!(
        messages::transcribe::finish(&pool, second.id, &refused)
            .await
            .unwrap()
    );
    // A job this queue never handed out.
    assert!(
        !messages::transcribe::finish(&pool, TranscriptId(999_999), &heard)
            .await
            .unwrap()
    );
    // Done and refused alike are not leased again.
    assert_eq!(messages::transcribe::lease(&pool).await.unwrap(), None);

    let page = archive::messages_page(&pool, Origin::Signal, "dm:voice", None, 50, PageDir::Older)
        .await
        .unwrap();
    let said = |id: &str| {
        page.messages[0]
            .attachments
            .iter()
            .find(|a| a.id.to_string() == id)
            .unwrap()
            .transcript
            .clone()
    };
    assert_eq!(said(&first.filename).as_deref(), Some("hoi, ben je thuis?"));
    assert_eq!(said(&second.filename), None);

    // A clip that never gets an answer (it kills the shim, say) is leased three
    // times and then retired, never handed out again.
    sqlx::query(
        "INSERT INTO attachments (message_id, content_type, file_name, size_bytes, stored_path)
         VALUES (?, 'audio/aac', 'd.m4a', 1, 'voice_d')",
    )
    .bind(msg)
    .execute(&pool)
    .await
    .unwrap();
    let expire = || {
        sqlx::query(
            "UPDATE transcripts SET leased_at = NOW() - INTERVAL 20 MINUTE WHERE done_at IS NULL",
        )
        .execute(&pool)
    };
    let mut leased = Vec::new();
    for _ in 0..3 {
        let job = messages::transcribe::lease(&pool)
            .await
            .unwrap()
            .expect("leased again");
        leased.push(job.id);
        expire().await.unwrap();
    }
    assert!(
        leased.windows(2).all(|w| w[0] == w[1]),
        "one job, leased three times"
    );
    assert_eq!(messages::transcribe::lease(&pool).await.unwrap(), None);
    let error: Option<String> = sqlx::query_scalar("SELECT error FROM transcripts WHERE id = ?")
        .bind(leased[0])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(error.is_some(), "retired with a reason");

    // Newest message first, whichever origin it came from: the origins' ids are
    // separate spaces, so here the oldest clip has the largest id.
    sqlx::query(
        "INSERT INTO telegram_messages (id, conversation_id, msg_id, sent_at, sender_id, sender_name,
             is_outgoing, kind, text, edited_at, deleted)
         VALUES (900000, 9191, 1, 7000, 9191, 'Tom', 0, 'message', NULL, NULL, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO telegram_media (conversation_id, msg_id, state, stored_name, content_type)
         VALUES (9191, 1, 'stored', 'tg_voice.ogg', 'audio/ogg')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO gchat_messages (group_id, msg_id, ts_us) VALUES ('gvoice', 'gv1', 8000000000)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO gchat_attachments (id, message_id, name, mime, stored_path)
         SELECT 800000, id, 'v.m4a', 'audio/mp4', 'gc_voice' FROM gchat_messages WHERE msg_id = 'gv1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited)
         VALUES ('dm:voice', 'vic', 9000000, NULL, 0, 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attachments (message_id, content_type, file_name, size_bytes, stored_path)
         SELECT id, 'audio/aac', 'e.m4a', 1, 'voice_e' FROM messages WHERE server_ts = 9000000",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut order = Vec::new();
    while let Some(job) = messages::transcribe::lease(&pool).await.unwrap() {
        order.push(job.source);
    }
    assert_eq!(order, ["signal", "gchat", "telegram"]);
}

/// A Telegram send is queued only for a DM or group the archive holds, never a
/// broadcast or an id it has not seen.
#[tokio::test]
async fn a_telegram_send_is_queued_only_for_a_held_dm_or_group() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    use messages::telegram_send::queue;
    assert!(
        queue(&pool, "4242", "hi", None).await.unwrap().is_some(),
        "the DM"
    );
    assert!(
        queue(&pool, "-77", "hi", None).await.unwrap().is_some(),
        "the group"
    );
    assert!(
        queue(&pool, "-1000000000055", "hi", None)
            .await
            .unwrap()
            .is_none(),
        "a broadcast"
    );
    assert!(
        queue(&pool, "999999", "hi", None).await.unwrap().is_none(),
        "unseen"
    );
    assert!(
        queue(&pool, "x", "hi", None).await.unwrap().is_none(),
        "not an id"
    );
}

/// A reply names a message by its archive row, and goes out answering that
/// message's `msg_id`; a row from another conversation is no reply here.
#[tokio::test]
async fn a_telegram_reply_answers_a_message_in_the_same_conversation() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    use messages::telegram_send::queue;
    let row_of = async |conversation: i64, msg_id: i32| -> i64 {
        sqlx::query_scalar(
            "SELECT id FROM telegram_messages WHERE conversation_id = ? AND msg_id = ?",
        )
        .bind(conversation)
        .bind(msg_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let hoi = row_of(4242, 10).await;
    let queued = queue(&pool, "4242", "yes", Some(TgRowId(hoi)))
        .await
        .unwrap()
        .unwrap();
    let answers: Option<i32> =
        sqlx::query_scalar("SELECT reply_to_msg_id FROM telegram_outbox WHERE id = ?")
            .bind(queued)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(answers, Some(10), "Telegram's msg_id, not the row");

    let elsewhere = row_of(-1_000_000_000_055, 3).await;
    assert!(
        queue(&pool, "4242", "yes", Some(TgRowId(elsewhere)))
            .await
            .unwrap()
            .is_none(),
        "a message in another conversation"
    );
    assert!(
        queue(&pool, "4242", "yes", Some(TgRowId(i64::MAX)))
            .await
            .unwrap()
            .is_none(),
        "no such message"
    );
}

/// A Signal send is queued only for a thread the archive holds; a reply names
/// the answered message by its Signal timestamp, and only within the thread.
#[tokio::test]
async fn a_signal_send_is_queued_for_a_held_thread_and_replies_within_it() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    use messages::signal_send::queue;
    let first_in = async |thread: &str| -> (i64, i64) {
        sqlx::query_as("SELECT id, server_ts FROM messages WHERE thread_id = ? ORDER BY id LIMIT 1")
            .bind(thread)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert!(
        queue(&pool, "dm:alice", "hi", None)
            .await
            .unwrap()
            .is_some(),
        "the DM"
    );
    assert!(
        queue(&pool, "group:g1", "hi", None)
            .await
            .unwrap()
            .is_some(),
        "the group"
    );
    assert!(
        queue(&pool, "dm:nobody", "hi", None)
            .await
            .unwrap()
            .is_none(),
        "unseen"
    );

    let (row, ts) = first_in("dm:alice").await;
    let queued = queue(&pool, "dm:alice", "yes", Some(SignalRowId(row)))
        .await
        .unwrap()
        .unwrap();
    let quote_ts: Option<i64> =
        sqlx::query_scalar("SELECT quote_ts FROM signal_outbox WHERE id = ?")
            .bind(queued)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(quote_ts, Some(ts), "Signal's timestamp, not the row");

    let (elsewhere, _) = first_in("group:g1").await;
    assert!(
        queue(&pool, "dm:alice", "yes", Some(SignalRowId(elsewhere)))
            .await
            .unwrap()
            .is_none(),
        "a message in another thread"
    );
}

/// The ingester's answer reaches the reader: who a group send missed, and
/// whether its row was written.
#[tokio::test]
async fn a_signal_send_reports_the_ingesters_answer() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    use messages::outbox::{Outcome, Queued, wait_for};
    use messages::signal_send::queue;
    let patience = std::time::Duration::from_millis(600);
    let answer = async |row: SignalSendId, archived: bool, note: Option<&str>| {
        sqlx::query("UPDATE signal_outbox SET state = 'sent', archived = ?, note = ? WHERE id = ?")
            .bind(archived)
            .bind(note)
            .bind(row)
            .execute(&pool)
            .await
            .unwrap();
    };

    let row = queue(&pool, "group:g1", "hi", None).await.unwrap().unwrap();
    answer(row, true, Some("not delivered to +3100 (IDENTITY_FAILURE)")).await;
    assert_eq!(
        wait_for(&pool, Queued::Signal(row), patience)
            .await
            .unwrap(),
        Outcome::Sent {
            archived: true,
            note: Some("not delivered to +3100 (IDENTITY_FAILURE)".to_owned())
        }
    );

    let row = queue(&pool, "dm:alice", "hi", None).await.unwrap().unwrap();
    answer(row, false, None).await;
    assert_eq!(
        wait_for(&pool, Queued::Signal(row), patience)
            .await
            .unwrap(),
        Outcome::Sent {
            archived: false,
            note: None
        }
    );

    // Never reached: withdrawn, and said so in Signal's words.
    let row = queue(&pool, "dm:alice", "hi", None).await.unwrap().unwrap();
    assert_eq!(
        wait_for(&pool, Queued::Signal(row), patience)
            .await
            .unwrap(),
        Outcome::Refused("The Signal ingester did not answer; not sent.".to_owned())
    );
}

/// A Signal message this app sent says so on the page; one from the phone does
/// not.
#[tokio::test]
async fn a_signal_message_sent_here_says_so() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:sent-here";
    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES (?, 'dm', 'Here')")
        .bind(thread)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, sent_here)
         VALUES (?, 'me', 41000, 'from the phone', 1, 0), (?, 'me', 42000, 'from the app', 1, 1)",
    )
    .bind(thread)
    .bind(thread)
    .execute(&pool)
    .await
    .unwrap();
    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 10, PageDir::Older)
        .await
        .unwrap();
    let marks: Vec<_> = page
        .messages
        .iter()
        .map(|m| (m.body.as_deref().unwrap_or(""), m.sent_here))
        .collect();
    assert_eq!(marks, [("from the phone", false), ("from the app", true)]);
}

/// The viewer reports what the feed answered; a send the feed never reached is
/// withdrawn, so it cannot go after the reader was told it did not; and one the
/// feed took but has not answered is reported as unknown, not as unsent.
#[tokio::test]
async fn a_telegram_send_reports_the_feeds_answer() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    use messages::outbox::{Outcome, Queued, wait_for};
    use messages::telegram_send::queue;
    let patience = std::time::Duration::from_millis(600);
    async fn answer(pool: &MySqlPool, row: TgSendId, state: &str, note: Option<&str>) {
        sqlx::query("UPDATE telegram_outbox SET state = ?, note = ? WHERE id = ?")
            .bind(state)
            .bind(note)
            .bind(row)
            .execute(pool)
            .await
            .unwrap();
    }

    let row = queue(&pool, "4242", "hi", None).await.unwrap().unwrap();
    answer(&pool, row, "sent", None).await;
    assert_eq!(
        wait_for(&pool, Queued::Telegram(row), patience)
            .await
            .unwrap(),
        Outcome::Sent {
            archived: true,
            note: None
        }
    );

    let row = queue(&pool, "4242", "hi", None).await.unwrap().unwrap();
    answer(&pool, row, "sent", Some("sent, but not stored")).await;
    assert_eq!(
        wait_for(&pool, Queued::Telegram(row), patience)
            .await
            .unwrap(),
        Outcome::Sent {
            archived: false,
            note: None
        }
    );

    let row = queue(&pool, "4242", "hi", None).await.unwrap().unwrap();
    answer(&pool, row, "failed", Some("telegram refused it")).await;
    assert_eq!(
        wait_for(&pool, Queued::Telegram(row), patience)
            .await
            .unwrap(),
        Outcome::Refused("telegram refused it".to_owned())
    );

    // An answer that arrives while the viewer waits.
    let row = queue(&pool, "4242", "hi", None).await.unwrap().unwrap();
    let later = {
        let pool = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            answer(&pool, row, "sent", None).await;
        })
    };
    assert_eq!(
        wait_for(
            &pool,
            Queued::Telegram(row),
            std::time::Duration::from_secs(5)
        )
        .await
        .unwrap(),
        Outcome::Sent {
            archived: true,
            note: None
        }
    );
    later.await.unwrap();

    let row = queue(&pool, "4242", "hi", None).await.unwrap().unwrap();
    assert!(matches!(
        wait_for(&pool, Queued::Telegram(row), patience)
            .await
            .unwrap(),
        Outcome::Refused(_)
    ));
    let state: String =
        sqlx::query_scalar("SELECT CAST(state AS CHAR) FROM telegram_outbox WHERE id = ?")
            .bind(row)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "failed", "withdrawn, so the feed will not send it");

    let row = queue(&pool, "4242", "hi", None).await.unwrap().unwrap();
    answer(&pool, row, "sending", None).await;
    assert_eq!(
        wait_for(&pool, Queued::Telegram(row), patience)
            .await
            .unwrap(),
        Outcome::Unanswered
    );
}

/// Telegram moves `edit_date` for a reaction, and for each move of a live
/// location. A history in which every version reads as the text is that, and not
/// an edit; a real edit's history leaves out the version a later reaction filed.
/// With no history, a reaction at the edit date or a live location explains the
/// date, and anything else was edited before the archive saw it.
#[tokio::test]
async fn a_telegram_reaction_is_not_an_edit() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    sqlx::query("INSERT INTO telegram_conversations (id, kind, name) VALUES (4343, 'dm', 'Rea')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO telegram_messages
            (conversation_id, msg_id, sent_at, sender_id, sender_name, is_outgoing, kind, text, edited_at, deleted)
         VALUES
            (4343, 1, 1700000000, 4343, 'Rea', 0, 'message', 'same', 1700000700, 0),
            (4343, 2, 1700000060, 4343, 'Rea', 0, 'message', 'now', 1700000800, 0),
            (4343, 3, 1700000120, 4343, 'Rea', 0, 'message', 'before capture', 1700000130, 0),
            (4343, 4, 1700000180, 4343, 'Rea', 0, 'message', 'reacted to', 1700000900, 0),
            (4343, 6, 1700000300, 4343, 'Rea', 0, 'message', 'reacted to later', 1700000310, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO telegram_messages
            (conversation_id, msg_id, sent_at, sender_id, sender_name, is_outgoing, kind, text, media_kind, edited_at, deleted)
         VALUES (4343, 5, 1700000240, 4343, 'Rea', 0, 'message', 'live here', 'geo', 1700000999, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    // The reaction to 4 lands a second after its edit date, as Telegram's do; the
    // one to 6 comes minutes after its real edit.
    sqlx::query(
        "INSERT INTO telegram_reaction_authors (conversation_id, msg_id, peer_id, emoji, reacted_at) VALUES
            (4343, 4, 77, '👍', 1700000901),
            (4343, 6, 77, '👍', 1700000600)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO telegram_message_edits (conversation_id, msg_id, was_edited_at, text) VALUES
            (4343, 1, NULL, 'same'),
            (4343, 2, NULL, 'then'),
            (4343, 2, 1700000650, 'now')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let page = archive::messages_page(&pool, Origin::Telegram, "4343", None, 50, PageDir::Older)
        .await
        .unwrap();
    let by = |n: &str| {
        page.messages
            .iter()
            .find(|m| m.body.as_deref() == Some(n))
            .unwrap()
    };
    assert!(!by("same").edited, "a reaction's move of the date");
    assert!(by("same").edits.is_empty());
    assert!(by("now").edited, "the words changed once");
    assert_eq!(
        by("now")
            .edits
            .iter()
            .map(|e| e.body.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("then")],
        "the version a reaction filed is left out"
    );
    assert!(
        by("before capture").edited,
        "no history and nothing else to explain the date: edited"
    );
    assert!(
        !by("reacted to").edited,
        "no history, a reaction at the edit date"
    );
    assert!(!by("live here").edited, "a live location moving");
    assert!(
        by("reacted to later").edited,
        "a reaction minutes away does not explain the date"
    );
}

/// Each participant's phone sends an update on joining a group call and on
/// leaving it, all sharing the call's era. The thread shows the call once, at
/// its first update, as something its sender did; the list counts it once.
#[tokio::test]
async fn a_signal_group_call_shows_once_as_its_first_update() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "group:gcall";
    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES (?, 'group', 'Calls')")
        .bind(thread)
        .execute(&pool)
        .await
        .unwrap();
    for (sender, ts, body, out, era) in [
        ("alice", 31_000i64, Some("shall we call?"), 0i8, None),
        ("me", 32_000, None, 1, Some("era-one")),
        ("alice", 32_005, None, 0, Some("era-one")),
        ("alice", 33_000, Some("bye"), 0, None),
        ("me", 34_000, None, 1, Some("era-one")),
        ("alice", 34_002, None, 0, Some("era-one")),
        ("alice", 35_000, None, 0, Some("era-two")),
    ] {
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, group_call_era)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(thread)
        .bind(sender)
        .bind(ts)
        .bind(body)
        .bind(out)
        .bind(era)
        .execute(&pool)
        .await
        .unwrap();
    }

    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let shown: Vec<_> = page
        .messages
        .iter()
        .map(|m| (m.ts, m.sender.as_str(), m.kind, m.body.as_deref()))
        .collect();
    assert_eq!(
        shown,
        [
            (
                31_000,
                "Alice",
                MessageKind::Message,
                Some("shall we call?")
            ),
            (
                32_000,
                "Me",
                MessageKind::Event,
                Some("started a group call")
            ),
            (33_000, "Alice", MessageKind::Message, Some("bye")),
            (
                35_000,
                "Alice",
                MessageKind::Event,
                Some("started a group call")
            ),
        ]
    );
    // Every direction leaves the later updates out, so a page is still full.
    let ts_of = |p: &archive::MessagesPage| p.messages.iter().map(|m| m.ts).collect::<Vec<_>>();
    let newest = archive::messages_page(&pool, Origin::Signal, thread, None, 2, PageDir::Older)
        .await
        .unwrap();
    assert_eq!(ts_of(&newest), [33_000, 35_000]);
    let back = parse_cursor(newest.next_cursor.as_deref().unwrap());
    let before = archive::messages_page(&pool, Origin::Signal, thread, back, 2, PageDir::Older)
        .await
        .unwrap();
    assert_eq!(ts_of(&before), [31_000, 32_000]);
    let first = Some((31_000, page.messages[0].id.0));
    for dir in [PageDir::Newer, PageDir::AtAndNewer] {
        let on = archive::messages_page(&pool, Origin::Signal, thread, first, 50, dir)
            .await
            .unwrap();
        let mut want = vec![32_000, 33_000, 35_000];
        if dir == PageDir::AtAndNewer {
            want.insert(0, 31_000);
        }
        assert_eq!(ts_of(&on), want, "{dir:?}");
    }

    let convs = archive::list_conversations(&pool).await.unwrap();
    let c = convs.iter().find(|c| c.id == thread).unwrap();
    assert_eq!(c.message_count, 4);
    assert_eq!(c.last_ts, Some(35_000));
    let last = c.last.as_ref().unwrap();
    assert_eq!(
        (last.sender.as_str(), last.text.as_deref(), last.event),
        ("Alice", Some("started a group call"), true)
    );
}

/// A pin and its unpin read as things their sender did, naming the message
/// they point at; a profile-key update, which Signal never shows, is not shown
/// and not counted.
#[tokio::test]
async fn a_signal_pin_reads_as_an_act_and_a_profile_key_update_is_not_shown() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let thread = "dm:pins";
    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES (?, 'dm', 'Pins')")
        .bind(thread)
        .execute(&pool)
        .await
        .unwrap();
    for (sender, ts, body, out, event, target_ts) in [
        (
            "alice",
            9_041_000i64,
            Some("bring a real stollen"),
            0i8,
            None,
            None,
        ),
        ("me", 9_042_000, None, 1, Some("pin"), Some(9_041_000i64)),
        ("me", 9_043_000, None, 1, Some("pin"), Some(9_040_000)),
        ("alice", 9_044_000, None, 0, Some("profile_key"), None),
        ("me", 9_045_000, None, 1, Some("unpin"), Some(9_041_000)),
        ("alice", 9_046_000, None, 0, Some("profile_key"), None),
    ] {
        sqlx::query(
            "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing,
                                   event, event_target_ts, event_target_author)
             VALUES (?, ?, ?, ?, ?, ?, ?, 'alice')",
        )
        .bind(thread)
        .bind(sender)
        .bind(ts)
        .bind(body)
        .bind(out)
        .bind(event)
        .bind(target_ts)
        .execute(&pool)
        .await
        .unwrap();
    }

    let page = archive::messages_page(&pool, Origin::Signal, thread, None, 50, PageDir::Older)
        .await
        .unwrap();
    let shown: Vec<_> = page
        .messages
        .iter()
        .map(|m| (m.ts, m.kind, m.body.as_deref()))
        .collect();
    assert_eq!(
        shown,
        [
            (
                9_041_000,
                MessageKind::Message,
                Some("bring a real stollen")
            ),
            (
                9_042_000,
                MessageKind::Event,
                Some("pinned \u{201c}bring a real stollen\u{201d}")
            ),
            // A pinned message the archive does not hold.
            (9_043_000, MessageKind::Event, Some("pinned a message")),
            (
                9_045_000,
                MessageKind::Event,
                Some("unpinned \u{201c}bring a real stollen\u{201d}")
            ),
        ]
    );

    let convs = archive::list_conversations(&pool).await.unwrap();
    let c = convs.iter().find(|c| c.id == thread).unwrap();
    assert_eq!(c.message_count, 4);
    assert_eq!(c.last_ts, Some(9_045_000));
    let last = c.last.as_ref().unwrap();
    assert_eq!(
        (last.text.as_deref(), last.event),
        (Some("unpinned a message"), true)
    );
}

/// The Google Chat sync names a direct chat "DM with A / B"; the list names
/// it by its people, as the other origins do. Its "Mentions" view is a
/// shortcut, not a conversation, and is not listed.
#[tokio::test]
async fn a_google_chat_dm_is_named_by_its_people_and_a_shortcut_is_not_listed() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO gchat_conversations (group_id, name, is_dm) VALUES
         ('gc-two','DM with Martin Example / Will Example',1),
         ('gc-one','DM with Herve Example',1),
         ('gc-short','Shortcut-MENTIONS',0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let convs = archive::list_conversations(&pool).await.unwrap();
    let name = |id: &str| {
        convs
            .iter()
            .find(|c| c.origin == Origin::Gchat && c.id == id)
            .map(|c| c.name.clone())
    };
    assert_eq!(
        name("gc-two"),
        Some(Some("Martin Example, Will Example".into()))
    );
    assert_eq!(name("gc-one"), Some(Some("Herve Example".into())));
    assert_eq!(
        name("gc2"),
        Some(Some("Team".into())),
        "a group keeps its name"
    );
    assert_eq!(name("gc-short"), None, "a shortcut is no conversation");

    // Search names a hit as the list does, and finds none in the shortcut,
    // which only repeats a conversation's messages.
    sqlx::query(
        "INSERT INTO gchat_messages (group_id, msg_id, sender_name, ts_us, text) VALUES
         ('gc-two', 'n1', 'Martin Example', 1700000000000000, 'a needle here'),
         ('gc-short', 'n1', 'Martin Example', 1700000000000000, 'a needle here')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let hits = archive::search(&pool, "needle here", 10, archive::SearchScope::Everywhere)
        .await
        .unwrap();
    assert_eq!(
        hits.iter()
            .map(|h| (h.conversation_id.as_str(), h.conversation_name.as_deref()))
            .collect::<Vec<_>>(),
        vec![("gc-two", Some("Martin Example, Will Example"))]
    );
}

/// Row ids are integers here and text on the wire: the frontend keys on them as
/// strings, and its generated types say `string`.
#[tokio::test]
async fn row_ids_reach_the_api_as_text() {
    let Some(pool) = seeded_pool().await else {
        return;
    };
    let page = archive::messages_page(&pool, Origin::Signal, "dm:alice", None, 100, PageDir::Older)
        .await
        .unwrap();
    let json = serde_json::to_value(&page).unwrap();
    let msgs = json["messages"].as_array().unwrap();
    let ids = |f: &dyn Fn(&serde_json::Value) -> Vec<serde_json::Value>| -> Vec<serde_json::Value> {
        msgs.iter().flat_map(f).collect()
    };
    let message_ids = ids(&|m| vec![m["id"].clone()]);
    let attachment_ids = ids(&|m| {
        m["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].clone())
            .collect()
    });
    let reply_ids = ids(&|m| {
        m["reply_to"]
            .get("id")
            .filter(|v| !v.is_null())
            .cloned()
            .into_iter()
            .collect()
    });
    for (what, found) in [
        ("message", &message_ids),
        ("attachment", &attachment_ids),
        ("reply", &reply_ids),
    ] {
        assert!(!found.is_empty(), "the fixture has no {what} id to check");
        assert!(
            found.iter().all(serde_json::Value::is_string),
            "{what} ids: {found:?}"
        );
    }
}
