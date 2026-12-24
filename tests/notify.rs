//! What the phone is told about: new messages a rule asks for, since the cursor
//! it was last given.
//!
//! The database tests seed `MESSAGES_TEST_DATABASE_URL`, a throwaway database,
//! and take turns: a cursor spans every conversation, so one test's rows are in
//! another's window.

use messages::archive::Origin;
use messages::ids::{SignalRowId, TgRowId};
use messages::notify::{self, Cursor, NotifyKind, NotifyRule, mentions};

// ---- pure units (no DB) -----------------------------------------------------

#[test]
fn a_mention_is_the_nick_as_a_word() {
    assert!(mentions("mynick: look at this", "mynick"));
    assert!(mentions("hey Mynick, you there?", "mynick"));
    assert!(mentions("ask @mynick", "mynick"));
    assert!(mentions("mynick", "mynick"));
    // Inside another nick, or a word: not a mention.
    assert!(!mentions("mynick_ said so", "mynick"));
    assert!(!mentions("xmynick", "mynick"));
    assert!(!mentions("mynicks", "mynick"));
    assert!(!mentions("nothing here", "mynick"));
    assert!(!mentions("anything", ""));
}

#[test]
fn a_cursor_round_trips_and_rejects_garbage() {
    let c = Cursor {
        irc: 1_234_567,
        signal: SignalRowId(62_194),
        telegram: TgRowId(1),
        gchat: 0,
    };
    assert_eq!(Cursor::parse(&c.to_string()), Some(c));
    assert_eq!(Cursor::parse(""), None);
    assert_eq!(Cursor::parse("1.2.3"), None);
    assert_eq!(Cursor::parse("1.2.3.x"), None);
    assert_eq!(Cursor::parse("1.2.3.4.5"), None);
}

// ---- end-to-end against a real MariaDB --------------------------------------

use sqlx::mysql::MySqlPoolOptions;
use sqlx::{AssertSqlSafe, MySqlPool};

#[path = "support/database.rs"]
mod database;

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static FIXTURE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

async fn pool() -> Option<MySqlPool> {
    let url = database::database_url()?;
    let pool = MySqlPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect to MESSAGES_TEST_DATABASE_URL");
    FIXTURE.get_or_init(|| schema(&pool, &url)).await;
    Some(pool)
}

/// Every table goes, then the archiver's migrations and the app's own make them.
async fn schema(pool: &MySqlPool, url: &str) {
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
    signal_archiver::db::Db::connect_with(url.parse().expect("a database URL"))
        .await
        .expect("the archiver's schema");
    let src = include_str!("../archiver/tools/import_gchat.py");
    let (_, rest) = src.split_once("DDL = [").unwrap();
    let (list, _) = rest.split_once("\n]").unwrap();
    for stmt in list.split("\"\"\"").skip(1).step_by(2) {
        sqlx::query(AssertSqlSafe(stmt))
            .execute(pool)
            .await
            .unwrap();
    }
    messages::db::ensure_schema(pool).await.unwrap();
}

/// Rows written a minute ago, as the ones a poll may take: a newer row may yet
/// be joined by one whose id is lower.
async fn settle(pool: &MySqlPool) {
    for t in [
        "irc_messages",
        "messages",
        "telegram_messages",
        "gchat_messages",
    ] {
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE {t} SET created_at = NOW() - INTERVAL 1 MINUTE"
        )))
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn irc_conversation(pool: &MySqlPool, network: &str, target: &str, channel: bool) -> i64 {
    sqlx::query(
        "INSERT INTO irc_conversations (network, target, is_channel) VALUES (?, ?, ?)
         ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)",
    )
    .bind(network)
    .bind(target)
    .bind(channel)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_id() as i64
}

/// Each line its own place in the log, as irssi's are.
static LINE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

async fn irc_line(pool: &MySqlPool, conv: i64, nick: &str, me: bool, text: &str, ago_hours: i64) {
    sqlx::query(
        "INSERT INTO irc_messages (conversation_id, source_tag, file_date, line_no, sent_at, nick, is_self, kind, text)
         VALUES (?, 'net', CURRENT_DATE, ?, UTC_TIMESTAMP() - INTERVAL ? HOUR, ?, ?, 'message', ?)",
    )
    .bind(conv)
    .bind(LINE.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    .bind(ago_hours)
    .bind(nick)
    .bind(me)
    .bind(text)
    .execute(pool)
    .await
    .unwrap();
}

async fn set(pool: &MySqlPool, origin: Origin, kind: NotifyKind, enabled: bool) {
    notify::set_rules(
        pool,
        &[NotifyRule {
            origin,
            kind,
            enabled,
        }],
    )
    .await
    .unwrap();
}

/// What a poll from `cursor` reports, as (conversation, sender, kind).
async fn told(pool: &MySqlPool, cursor: &str) -> (Vec<(String, String, NotifyKind)>, String) {
    let page = notify::since(pool, Cursor::parse(cursor)).await.unwrap();
    let got = page
        .notifications
        .iter()
        .map(|n| {
            (
                n.conversation.clone().unwrap_or_default(),
                n.sender.clone().unwrap_or_default(),
                n.kind,
            )
        })
        .collect();
    (got, page.cursor)
}

#[tokio::test]
async fn irc_private_messages_and_mentions_are_on_by_default() {
    let Some(pool) = pool().await else { return };
    let _turn = TURN.lock().await;
    let query = irc_conversation(&pool, "examplenet", "alice", false).await;
    let chan = irc_conversation(&pool, "examplenet", "#lounge", true).await;
    irc_line(&pool, chan, "mynick", true, "morning", 2).await;
    settle(&pool).await;

    // A first poll is a starting point: it reports nothing, however much is new.
    let first = notify::since(&pool, None).await.unwrap();
    assert!(first.notifications.is_empty());

    irc_line(&pool, query, "alice", false, "are you around?", 0).await;
    irc_line(&pool, chan, "bob", false, "mynick: have a look", 0).await;
    irc_line(&pool, chan, "carol", false, "nothing for you", 0).await;
    irc_line(&pool, chan, "mynick", true, "mynick talks to himself", 0).await;
    irc_line(&pool, chan, "dave", false, "an old mention of mynick", 30).await;
    settle(&pool).await;

    let (got, next) = told(&pool, &first.cursor).await;
    assert_eq!(
        got,
        vec![
            ("alice".to_owned(), "alice".to_owned(), NotifyKind::Direct),
            ("#lounge".to_owned(), "bob".to_owned(), NotifyKind::Mention),
        ],
        "not a line that names nobody, not my own, not one sent a day ago"
    );
    let (again, _) = told(&pool, &next).await;
    assert!(again.is_empty(), "each message is told once");
}

#[tokio::test]
async fn a_line_still_being_written_waits_for_the_next_poll() {
    let Some(pool) = pool().await else { return };
    let _turn = TURN.lock().await;
    let query = irc_conversation(&pool, "examplenet", "fresh", false).await;
    settle(&pool).await;
    let start = notify::since(&pool, None).await.unwrap().cursor;

    irc_line(&pool, query, "fresh", false, "just now", 0).await;
    let (got, cursor) = told(&pool, &start).await;
    assert!(got.is_empty(), "a row seconds old is not taken yet");
    assert_eq!(cursor, start, "nor passed over");

    settle(&pool).await;
    let (got, _) = told(&pool, &cursor).await;
    assert_eq!(got.len(), 1);
}

#[tokio::test]
async fn a_switch_turns_its_kind_off_and_on() {
    let Some(pool) = pool().await else { return };
    let _turn = TURN.lock().await;
    let chan = irc_conversation(&pool, "examplenet", "#switch", true).await;
    irc_line(&pool, chan, "mynick", true, "hello", 1).await;
    settle(&pool).await;
    let start = notify::since(&pool, None).await.unwrap().cursor;
    irc_line(&pool, chan, "erin", false, "mynick?", 0).await;
    settle(&pool).await;

    set(&pool, Origin::Irc, NotifyKind::Mention, false).await;
    assert!(told(&pool, &start).await.0.is_empty());
    set(&pool, Origin::Irc, NotifyKind::Mention, true).await;
    assert_eq!(told(&pool, &start).await.0.len(), 1);
}

#[tokio::test]
async fn other_sources_are_off_until_switched_on() {
    let Some(pool) = pool().await else { return };
    let _turn = TURN.lock().await;
    settle(&pool).await;
    let start = notify::since(&pool, None).await.unwrap().cursor;

    sqlx::query("INSERT INTO conversations (thread_id, type, name) VALUES ('dm:ann','dm','Ann'), ('group:club','group','Club')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO contacts (uuid, display_name) VALUES ('ann','Ann'), ('ben','Ben')")
        .execute(&pool)
        .await
        .unwrap();
    let now_ms = "UNIX_TIMESTAMP() * 1000";
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited) VALUES
         ('dm:ann', 'me', {now_ms} - 9, 'mine', 1, 0, 0),
         ('dm:ann', 'ann', {now_ms} - 8, 'hello', 0, 0, 0),
         ('group:club', 'ben', {now_ms} - 7, 'for \u{fffc}', 0, 0, 0),
         ('group:club', 'ben', {now_ms} - 6, 'for all', 0, 0, 0)"
    )))
    .execute(&pool)
    .await
    .unwrap();
    // Her app handing over her profile key: nothing the chat shows, so nothing to tell.
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO messages (thread_id, sender_uuid, server_ts, body, is_outgoing, deleted, edited, event) VALUES
         ('dm:ann', 'ann', {now_ms} - 5, NULL, 0, 0, 0, 'profile_key')"
    )))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO signal_mentions (message_id, start_utf16, length_utf16, uuid)
         SELECT id, 4, 1, 'me' FROM messages WHERE body = 'for \u{fffc}'",
    )
    .execute(&pool)
    .await
    .unwrap();
    settle(&pool).await;

    assert!(told(&pool, &start).await.0.is_empty(), "off by default");
    set(&pool, Origin::Signal, NotifyKind::Direct, true).await;
    set(&pool, Origin::Signal, NotifyKind::Mention, true).await;
    let (got, _) = told(&pool, &start).await;
    set(&pool, Origin::Signal, NotifyKind::Direct, false).await;
    set(&pool, Origin::Signal, NotifyKind::Mention, false).await;
    assert_eq!(
        got,
        vec![
            ("Ann".to_owned(), "Ann".to_owned(), NotifyKind::Direct),
            ("Club".to_owned(), "Ben".to_owned(), NotifyKind::Mention),
        ]
    );
}

/// A Google Chat DM is told under the name the list gives it, its people, not
/// the sync's "DM with" label.
#[tokio::test]
async fn a_google_chat_dm_is_told_by_its_people() {
    let Some(pool) = pool().await else { return };
    let _turn = TURN.lock().await;
    settle(&pool).await;
    let start = notify::since(&pool, None).await.unwrap().cursor;
    sqlx::query(
        "INSERT INTO gchat_conversations (group_id, name, is_dm)
         VALUES ('gc-told', 'DM with Gus Example', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO gchat_messages (group_id, msg_id, sender_name, is_self, ts_us, text)
         VALUES ('gc-told', 'm1', 'Gus Example', 0, UNIX_TIMESTAMP() * 1000000, 'hi')",
    )
    .execute(&pool)
    .await
    .unwrap();
    settle(&pool).await;
    set(&pool, Origin::Gchat, NotifyKind::Direct, true).await;
    let (got, _) = told(&pool, &start).await;
    set(&pool, Origin::Gchat, NotifyKind::Direct, false).await;
    assert_eq!(
        got,
        vec![(
            "Gus Example".to_owned(),
            "Gus Example".to_owned(),
            NotifyKind::Direct
        )]
    );
}

#[tokio::test]
async fn a_switch_that_does_not_exist_is_refused() {
    let Some(pool) = pool().await else { return };
    let _turn = TURN.lock().await;
    let refused = notify::set_rules(
        &pool,
        &[NotifyRule {
            origin: Origin::Telegram,
            kind: NotifyKind::Mention,
            enabled: true,
        }],
    )
    .await;
    assert!(refused.is_err(), "Telegram cannot tell a mention");
    let rules = notify::rules(&pool).await.unwrap();
    assert!(rules.iter().all(|r| r.enabled == (r.origin == Origin::Irc)));
}
