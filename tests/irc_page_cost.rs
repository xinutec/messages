//! What a page of a long IRC channel costs: the rows it shows, not the channel.
//!
//! Its own binary, on its own conversation. Skipped without
//! `MESSAGES_TEST_DATABASE_URL`, except in CI.

use irclog::{IrcLine, Kind};
use messages::archive::{self, Origin, PageDir};
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

#[path = "support/database.rs"]
mod database;

const LINES: u32 = 5_000;
const PAGE: i64 = 50;

/// Rows the server has read on this connection so far.
async fn rows_read(pool: &MySqlPool) -> i64 {
    sqlx::query_scalar(
        "SELECT CAST(SUM(variable_value) AS SIGNED) FROM information_schema.session_status
          WHERE variable_name LIKE 'HANDLER_READ%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The newest page, and one from the middle, are read off the index in order.
/// Sorting the channel instead took over a second on a real one.
#[tokio::test]
async fn a_page_reads_its_own_lines_and_not_the_channel() {
    let Some(url) = database::database_url() else {
        return;
    };
    let archiver = signal_archiver::db::Db::connect_with(url.parse().expect("a database URL"))
        .await
        .expect("the archiver's schema");
    let conversation = archiver
        .upsert_irc_conversation(&format!("cost{}", std::process::id()), "#busy", true, false)
        .await
        .unwrap();
    // Several lines to a minute, as a busy channel has.
    let lines: Vec<IrcLine> = (1..=LINES)
        .map(|n| IrcLine {
            line_no: n,
            sent_at: format!("2020-01-01 {:02}:{:02}:00", n / 7 / 60, n / 7 % 60),
            nick: Some("alice".to_owned()),
            is_self: false,
            kind: Kind::Message,
            text: "hello".to_owned(),
        })
        .collect();
    archiver
        .insert_irc_lines(conversation, "net", "2020-01-01", &lines)
        .await
        .unwrap();
    // One connection: the counters are the session's.
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    messages::db::ensure_schema(&pool).await.unwrap();
    let id = conversation.to_string();

    let mut cursor = None;
    for place in ["the newest page", "the page before it"] {
        let before = rows_read(&pool).await;
        let page = archive::messages_page(&pool, Origin::Irc, &id, cursor, PAGE, PageDir::Older)
            .await
            .unwrap();
        let read = rows_read(&pool).await - before;
        assert_eq!(page.messages.len() as i64, PAGE, "{place}");
        assert!(
            read < i64::from(LINES) / 5,
            "{place} read {read} rows of a {LINES}-line channel"
        );
        cursor = page.next_cursor.as_deref().and_then(archive::parse_cursor);
    }

    let middle = archive::cursor_for_day(Origin::Irc, 1_577_836_800_000 + 6 * 3_600_000);
    let before = rows_read(&pool).await;
    let page = archive::messages_page(
        &pool,
        Origin::Irc,
        &id,
        archive::parse_cursor(&middle),
        PAGE,
        PageDir::Older,
    )
    .await
    .unwrap();
    let read = rows_read(&pool).await - before;
    assert_eq!(page.messages.len() as i64, PAGE);
    assert!(
        read < i64::from(LINES) / 5,
        "a page in the middle read {read} rows"
    );
}
