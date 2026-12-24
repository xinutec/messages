//! Telegram writes, against a real MariaDB.
//!
//! Nothing is cleaned up: each test uses its own conversation ids and message-id
//! range, so its rows start absent. The ranges must not overlap, because
//! `mark_telegram_deleted` reaches across conversations.
//!
//! Skips when `SIGNAL_TEST_DATABASE_URL` is unset, and refuses to skip in CI.

use signal_archiver::db::{
    Db, TelegramBackfill, TelegramDeleteScope, TelegramReadDirection, TelegramStored,
};
use signal_archiver::ids::{SignalCallId, SignalDeviceId, TgCallId, TgMsgId, TgPeerId, TgSendId};
use signal_archiver::parse::{CallEvent, CallEventKind, Receipt, ReceiptKind};
use signal_archiver::telegram::ConvKind;
use signal_archiver::telegram::map::{
    Call, Entity, MsgKind, PeerSpace, Reaction, ReactionAuthor, Reactions, Row,
};
use signal_archiver::telegram::session::DbSession;
use sqlx::Row as _;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

/// Distinct ids per test: the pid separates test binaries, `slot` tests within
/// one. The modulo keeps `msg_id` inside an INT.
struct Ids {
    conversation: TgPeerId,
    channel: TgPeerId,
    msg_base: i32,
}

fn ids(slot: i32) -> Ids {
    let pid = (std::process::id() % 20_000) as i32;
    Ids {
        conversation: TgPeerId(700_000_000_000 + i64::from(pid) * 1_000 + i64::from(slot)),
        channel: TgPeerId(-1_000_000_000_000 - i64::from(pid) * 1_000 - i64::from(slot)),
        msg_base: pid * 100_000 + slot * 1_000,
    }
}

async fn connect() -> Option<(Db, MySqlPool)> {
    let Ok(url) = std::env::var("SIGNAL_TEST_DATABASE_URL") else {
        // A skip passes, so CI must not skip.
        assert!(
            std::env::var("CI").is_err(),
            "SIGNAL_TEST_DATABASE_URL is unset in CI: the Telegram writes would \
             skip and would ship unverified"
        );
        eprintln!("SIGNAL_TEST_DATABASE_URL unset — skipping");
        return None;
    };
    let db = Db::connect_with(url.parse().expect("a database URL"))
        .await
        .expect("migrations apply");
    let pool = MySqlPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect to SIGNAL_TEST_DATABASE_URL");
    Some((db, pool))
}

fn row(conversation: TgPeerId, space: PeerSpace, msg_id: i32, text: &str) -> Row {
    Row {
        conversation_id: conversation,
        peer_space: space,
        msg_id: TgMsgId(msg_id),
        sent_at: 1_700_000_000,
        sender_id: Some(TgPeerId(4242)),
        is_outgoing: false,
        kind: MsgKind::Message,
        text: Some(text.to_owned()),
        media_kind: None,
        media_size: None,
        media_mime: None,
        edited_at: None,
        edit_hidden: false,
        reply_to_msg_id: None,
        fwd_from_id: None,
        fwd_from_name: None,
        fwd_date: None,
        fwd_channel_post: None,
        grouped_id: None,
        via_bot_id: None,
        ttl_period: None,
        reply_quote: None,
        reply_to_peer_id: None,
        service_action: None,
        call: None,
        entities: Vec::new(),
        reactions: Reactions::default(),
    }
}

/// A message carrying these reaction counts.
fn reacted(conversation: TgPeerId, msg_id: i32, counts: &[Reaction]) -> Row {
    Row {
        reactions: Reactions {
            counts: counts.to_vec(),
            ..Reactions::default()
        },
        ..row(conversation, PeerSpace::User, msg_id, "hello")
    }
}

async fn text_of(pool: &MySqlPool, conversation: TgPeerId, msg_id: i32) -> Option<String> {
    sqlx::query_scalar(
        "SELECT text FROM telegram_messages WHERE conversation_id = ? AND msg_id = ?",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_optional(pool)
    .await
    .expect("read the message")
    .flatten()
}

async fn history(
    pool: &MySqlPool,
    conversation: TgPeerId,
    msg_id: i32,
) -> Vec<(Option<i64>, String)> {
    sqlx::query(
        "SELECT was_edited_at, COALESCE(text, '') AS text FROM telegram_message_edits
          WHERE conversation_id = ? AND msg_id = ? ORDER BY id",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_all(pool)
    .await
    .expect("read the edit history")
    .iter()
    .map(|r| (r.get("was_edited_at"), r.get("text")))
    .collect()
}

#[tokio::test]
async fn an_edit_keeps_the_text_it_replaces_and_a_replay_adds_nothing() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(1);
    let msg = id.msg_base + 1;

    assert_eq!(
        db.store_telegram(
            &row(id.conversation, PeerSpace::User, msg, "first"),
            ConvKind::Dm,
            None
        )
        .await
        .expect("insert"),
        TelegramStored::Inserted
    );
    assert!(
        history(&pool, id.conversation, msg).await.is_empty(),
        "a message nobody has edited has no history"
    );

    let edited = Row {
        edited_at: Some(1_700_000_500),
        text: Some("second".to_owned()),
        ..row(id.conversation, PeerSpace::User, msg, "second")
    };
    assert_eq!(
        db.store_telegram(&edited, ConvKind::Dm, None)
            .await
            .expect("edit"),
        TelegramStored::Edited
    );
    assert_eq!(
        text_of(&pool, id.conversation, msg).await.as_deref(),
        Some("second")
    );
    assert_eq!(
        history(&pool, id.conversation, msg).await,
        vec![(None, "first".to_owned())],
        "the pre-edit text is filed with no edit date, because it had none"
    );

    // `catch_up` replays updates.
    assert_eq!(
        db.store_telegram(&edited, ConvKind::Dm, None)
            .await
            .expect("replay"),
        TelegramStored::Unchanged
    );
    assert_eq!(
        history(&pool, id.conversation, msg).await.len(),
        1,
        "a replayed edit must not append a second copy of the same text"
    );

    // A second edit files the first edit's text under that version's date.
    let again = Row {
        edited_at: Some(1_700_000_900),
        text: Some("third".to_owned()),
        ..row(id.conversation, PeerSpace::User, msg, "third")
    };
    assert_eq!(
        db.store_telegram(&again, ConvKind::Dm, None)
            .await
            .expect("second edit"),
        TelegramStored::Edited
    );
    assert_eq!(
        history(&pool, id.conversation, msg).await,
        vec![
            (None, "first".to_owned()),
            (Some(1_700_000_500), "second".to_owned())
        ]
    );
    assert_eq!(
        text_of(&pool, id.conversation, msg).await.as_deref(),
        Some("third")
    );
}

#[tokio::test]
async fn a_peerless_deletion_does_not_reach_a_channel() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(2);
    let msg = id.msg_base + 1;

    db.upsert_telegram_conversation(id.conversation, ConvKind::Dm, Some("a person"), None)
        .await
        .expect("dm conversation");
    db.upsert_telegram_conversation(id.channel, ConvKind::Channel, Some("a channel"), None)
        .await
        .expect("channel conversation");
    db.store_telegram(
        &row(id.conversation, PeerSpace::User, msg, "in the dm"),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("dm message");
    db.store_telegram(
        &row(id.channel, PeerSpace::Channel, msg, "in the channel"),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("channel message");

    let hit = db
        .mark_telegram_deleted(&[TgMsgId(msg)], TelegramDeleteScope::SharedSequence)
        .await
        .expect("delete");
    assert_eq!(hit, 1, "exactly the non-channel row, and nothing else");
    assert!(deleted(&pool, id.conversation, msg).await);
    assert!(
        !deleted(&pool, id.channel, msg).await,
        "a channel post sharing the number must survive"
    );

    // A channel deletion names its channel.
    let hit = db
        .mark_telegram_deleted(&[TgMsgId(msg)], TelegramDeleteScope::Channel(id.channel))
        .await
        .expect("channel delete");
    assert_eq!(hit, 1);
    assert!(deleted(&pool, id.channel, msg).await);
}

/// A supergroup is a channel underneath, with its own message numbers, though
/// the archive files it as a group: a peerless deletion is not about it.
#[tokio::test]
async fn a_peerless_deletion_does_not_reach_a_supergroup() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(40);
    let msg = id.msg_base + 1;
    db.upsert_telegram_conversation(id.conversation, ConvKind::Dm, Some("a person"), None)
        .await
        .expect("dm conversation");
    db.upsert_telegram_conversation(id.channel, ConvKind::Group, Some("a supergroup"), None)
        .await
        .expect("supergroup conversation");
    db.store_telegram(
        &row(id.conversation, PeerSpace::User, msg, "in the dm"),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("dm message");
    db.store_telegram(
        &row(id.channel, PeerSpace::Channel, msg, "in the supergroup"),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("supergroup message");

    let hit = db
        .mark_telegram_deleted(&[TgMsgId(msg)], TelegramDeleteScope::SharedSequence)
        .await
        .expect("delete");
    assert_eq!(hit, 1, "the dm's message alone");
    assert!(
        !deleted(&pool, id.channel, msg).await,
        "a supergroup message sharing the number must survive"
    );
}

/// A message's arrival makes sure its conversation exists, guessing the kind
/// from the id's space; it must not overwrite what the sweep knows, which can
/// tell a supergroup (filed as a group) from a broadcast.
#[tokio::test]
async fn a_message_does_not_turn_a_supergroup_into_a_channel() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(41);
    db.upsert_telegram_conversation(id.channel, ConvKind::Group, Some("a supergroup"), None)
        .await
        .expect("the sweep's row");
    db.store_telegram(
        &row(id.channel, PeerSpace::Channel, id.msg_base + 1, "hello"),
        ConvKind::Channel,
        None,
    )
    .await
    .expect("a message's guess");
    let kind: String = sqlx::query_scalar("SELECT kind FROM telegram_conversations WHERE id = ?")
        .bind(id.channel)
        .fetch_one(&pool)
        .await
        .expect("read the kind");
    assert_eq!(kind, "group");

    // A conversation the sweep has not listed yet gets the guess.
    let fresh = TgPeerId(id.channel.0 - 500);
    db.store_telegram(
        &row(fresh, PeerSpace::Channel, id.msg_base + 1, "hello"),
        ConvKind::Channel,
        None,
    )
    .await
    .expect("a first message");
    let kind: String = sqlx::query_scalar("SELECT kind FROM telegram_conversations WHERE id = ?")
        .bind(fresh)
        .fetch_one(&pool)
        .await
        .expect("read the kind");
    assert_eq!(kind, "channel");
}

async fn deleted(pool: &MySqlPool, conversation: TgPeerId, msg_id: i32) -> bool {
    let flag: i8 = sqlx::query_scalar(
        "SELECT deleted FROM telegram_messages WHERE conversation_id = ? AND msg_id = ?",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_one(pool)
    .await
    .expect("read the flag");
    flag != 0
}

#[tokio::test]
async fn a_deletion_keeps_the_words() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(3);
    let msg = id.msg_base + 1;
    db.upsert_telegram_conversation(id.conversation, ConvKind::Dm, None, None)
        .await
        .expect("conversation");
    db.store_telegram(
        &row(id.conversation, PeerSpace::User, msg, "said and unsaid"),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("insert");
    db.mark_telegram_deleted(&[TgMsgId(msg)], TelegramDeleteScope::SharedSequence)
        .await
        .expect("delete");
    assert_eq!(
        text_of(&pool, id.conversation, msg).await.as_deref(),
        Some("said and unsaid")
    );
}

#[tokio::test]
async fn a_withdrawn_reaction_stops_being_current_without_being_forgotten() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(4);
    let msg = id.msg_base + 1;

    let thumb = Reaction {
        emoji: Some("👍".to_owned()),
        custom_emoji_id: None,
        cnt: 2,
        chosen: false,
    };
    let heart = Reaction {
        emoji: Some("❤".to_owned()),
        custom_emoji_id: None,
        cnt: 1,
        chosen: true,
    };
    db.store_telegram(
        &reacted(id.conversation, msg, &[thumb.clone(), heart.clone()]),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("two reactions");
    assert_eq!(reactions(&pool, id.conversation, msg).await.len(), 2);

    db.store_telegram(
        &reacted(id.conversation, msg, std::slice::from_ref(&thumb)),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("one reaction");
    assert_eq!(
        reactions(&pool, id.conversation, msg).await,
        vec![("👍".to_owned(), 2)],
        "the heart is no longer on the message"
    );

    // Dated, not deleted.
    let held = all_reactions(&pool, id.conversation, msg).await;
    assert_eq!(held.len(), 2, "both rows are still here");
    assert_eq!(
        held.iter()
            .find(|(e, _)| e == "❤")
            .map(|(_, removed)| *removed),
        Some(true),
        "the heart is dated, not gone"
    );

    db.store_telegram(
        &reacted(id.conversation, msg, &[thumb.clone(), heart.clone()]),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("the heart returns");
    assert_eq!(reactions(&pool, id.conversation, msg).await.len(), 2);
    assert_eq!(
        all_reactions(&pool, id.conversation, msg).await.len(),
        2,
        "restored in place — a reaction that comes back is the same reaction"
    );

    db.store_telegram(&reacted(id.conversation, msg, &[thumb]), ConvKind::Dm, None)
        .await
        .expect("withdrawn again");

    // An empty list is indistinguishable from an absent field.
    db.store_telegram(&reacted(id.conversation, msg, &[]), ConvKind::Dm, None)
        .await
        .expect("no news");
    assert_eq!(
        reactions(&pool, id.conversation, msg).await.len(),
        1,
        "an empty list is no news, not a clearance"
    );
}

/// Every reaction row, current or not, with whether it was withdrawn.
async fn all_reactions(
    pool: &MySqlPool,
    conversation: TgPeerId,
    msg_id: i32,
) -> Vec<(String, bool)> {
    sqlx::query(
        "SELECT COALESCE(emoji, '') AS emoji, removed_at IS NOT NULL AS removed
           FROM telegram_reactions
          WHERE conversation_id = ? AND msg_id = ? ORDER BY emoji",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_all(pool)
    .await
    .expect("read reactions")
    .iter()
    .map(|r| (r.get("emoji"), r.get::<i8, _>("removed") != 0))
    .collect()
}

/// The current reactions.
async fn reactions(pool: &MySqlPool, conversation: TgPeerId, msg_id: i32) -> Vec<(String, i32)> {
    sqlx::query(
        "SELECT COALESCE(emoji, '') AS emoji, cnt FROM telegram_reactions
          WHERE conversation_id = ? AND msg_id = ? AND removed_at IS NULL
          ORDER BY emoji",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_all(pool)
    .await
    .expect("read reactions")
    .iter()
    .map(|r| (r.get("emoji"), r.get("cnt")))
    .collect()
}

#[tokio::test]
async fn the_backfill_frontier_only_moves_older() {
    let Some((db, _pool)) = connect().await else {
        return;
    };
    let id = ids(5);

    db.record_telegram_backfill(id.conversation, Some(500), false, 10)
        .await
        .expect("first page");
    db.record_telegram_backfill(id.conversation, Some(200), false, 10)
        .await
        .expect("older page");
    db.record_telegram_backfill(id.conversation, Some(9_000), false, 1)
        .await
        .expect("a live message with a high id");

    assert_eq!(
        db.telegram_backfill_state(id.conversation)
            .await
            .expect("read state"),
        Some(TelegramBackfill {
            oldest_seen: Some(200),
            complete: false,
            messages_stored: 21,
        })
    );

    // `complete` latches.
    db.record_telegram_backfill(id.conversation, None, true, 0)
        .await
        .expect("empty page");
    db.record_telegram_backfill(id.conversation, Some(150), false, 1)
        .await
        .expect("a stray older message");
    assert!(
        db.telegram_backfill_state(id.conversation)
            .await
            .expect("read state")
            .expect("a state")
            .complete
    );
}

#[tokio::test]
async fn a_session_survives_a_round_trip_with_its_auth_key() {
    let Some((db, _pool)) = connect().await else {
        return;
    };
    use grammers_session::Session;
    use grammers_session::types::{DcOption, PeerId, PeerInfo, UpdateState};

    let session = DbSession::load(db.pool()).await.expect("load");
    let key = [7u8; 256];
    let dc = DcOption {
        id: 2,
        ipv4: "149.154.167.50:443".parse().expect("ipv4"),
        ipv6: "[2001:67c:4e8:f002::a]:443".parse().expect("ipv6"),
        auth_key: Some(key),
    };
    session.set_dc_option(&dc).await.expect("dc");
    session.set_home_dc_id(2).await.expect("home");
    session
        .cache_peer(&PeerInfo::User {
            id: 777,
            auth: None,
            bot: Some(false),
            is_self: Some(true),
        })
        .await
        .expect("self");
    session
        .set_update_state(UpdateState::Primary {
            pts: 4242,
            date: 1_700_000_000,
            seq: 9,
        })
        .await
        .expect("state");
    assert!(session.flush(db.pool()).await.expect("flush"));
    assert!(
        !session.flush(db.pool()).await.expect("second flush"),
        "an unchanged session writes nothing"
    );

    let reloaded = DbSession::load(db.pool()).await.expect("reload");
    assert_eq!(reloaded.home_dc_id().expect("home dc"), 2);
    assert_eq!(
        reloaded
            .dc_option(2)
            .expect("dc option")
            .and_then(|o| o.auth_key),
        Some(key),
        "the auth key is the one thing a fresh login cannot cheaply replace"
    );
    assert_eq!(reloaded.self_id().expect("self id"), Some(TgPeerId(777)));
    assert!(reloaded.is_authorized().expect("authorized"));
    assert!(
        reloaded
            .peer(PeerId::self_user())
            .await
            .expect("self peer")
            .is_some(),
        "the sentinel still resolves after a round trip"
    );
    assert_eq!(reloaded.updates_state().await.expect("updates").pts, 4242);
}

#[tokio::test]
async fn a_stored_message_is_enriched_with_facts_it_did_not_have() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(6);
    let msg = id.msg_base + 1;

    let bare = Row {
        media_kind: Some(signal_archiver::telegram::map::MediaKind::Photo),
        ..row(id.conversation, PeerSpace::User, msg, "look at this")
    };
    assert_eq!(
        db.store_telegram(&bare, ConvKind::Dm, None)
            .await
            .expect("insert"),
        TelegramStored::Inserted
    );
    assert_eq!(media_facts(&pool, id.conversation, msg).await, (None, None));

    let known = Row {
        media_size: Some(204_800),
        media_mime: Some("image/jpeg".to_owned()),
        ..bare.clone()
    };
    assert_eq!(
        db.store_telegram(&known, ConvKind::Dm, None)
            .await
            .expect("enrich"),
        TelegramStored::Enriched
    );
    assert_eq!(
        media_facts(&pool, id.conversation, msg).await,
        (Some(204_800), Some("image/jpeg".to_owned()))
    );

    assert_eq!(
        db.store_telegram(&known, ConvKind::Dm, None)
            .await
            .expect("replay"),
        TelegramStored::Unchanged
    );

    let disagrees = Row {
        media_size: Some(999_999),
        ..known.clone()
    };
    assert_eq!(
        db.store_telegram(&disagrees, ConvKind::Dm, None)
            .await
            .expect("disagreement"),
        TelegramStored::Unchanged
    );
    assert_eq!(
        media_facts(&pool, id.conversation, msg).await.0,
        Some(204_800),
        "the first reading stands"
    );
}

async fn media_facts(
    pool: &MySqlPool,
    conversation: TgPeerId,
    msg_id: i32,
) -> (Option<i64>, Option<String>) {
    let row: (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT media_size, media_mime FROM telegram_messages
          WHERE conversation_id = ? AND msg_id = ?",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_one(pool)
    .await
    .expect("read the media facts");
    row
}

async fn sender_name_of(pool: &MySqlPool, conversation: TgPeerId, msg_id: i32) -> Option<String> {
    sqlx::query_scalar(
        "SELECT sender_name FROM telegram_messages WHERE conversation_id = ? AND msg_id = ?",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_one(pool)
    .await
    .expect("the row is there")
}

/// `sender_name` comes from the caller's peer lookup, which can fail for reasons
/// The furthest `outbox` mark held for a conversation, and when it was first seen.
async fn read_mark(pool: &MySqlPool, conversation: TgPeerId) -> Option<(i32, i64)> {
    sqlx::query_as(
        "SELECT max_id, UNIX_TIMESTAMP(observed_at) FROM telegram_read_marks
          WHERE conversation_id = ? AND direction = 'outbox' ORDER BY max_id DESC LIMIT 1",
    )
    .bind(conversation)
    .fetch_optional(pool)
    .await
    .expect("read the mark")
}

/// unrelated to the message.
#[tokio::test]
async fn a_name_the_first_delivery_could_not_resolve_is_filled_by_a_later_one() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(11);
    let msg = id.msg_base + 1;
    let r = row(id.conversation, PeerSpace::User, msg, "who said this?");

    assert_eq!(
        db.store_telegram(&r, ConvKind::Dm, None)
            .await
            .expect("insert"),
        TelegramStored::Inserted
    );
    assert_eq!(sender_name_of(&pool, id.conversation, msg).await, None);

    assert_eq!(
        db.store_telegram(&r, ConvKind::Dm, Some("Tessa"))
            .await
            .expect("enrich"),
        TelegramStored::Enriched
    );
    assert_eq!(
        sender_name_of(&pool, id.conversation, msg).await.as_deref(),
        Some("Tessa")
    );

    assert_eq!(
        db.store_telegram(&r, ConvKind::Dm, None)
            .await
            .expect("replay"),
        TelegramStored::Unchanged
    );
    assert_eq!(
        sender_name_of(&pool, id.conversation, msg).await.as_deref(),
        Some("Tessa")
    );
}

#[tokio::test]
async fn a_read_mark_is_kept_per_advance_and_never_re_dated() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(12);

    assert_eq!(read_mark(&pool, id.conversation).await, None);

    assert!(
        !db.record_telegram_read_mark(id.conversation, TelegramReadDirection::Outbox, TgMsgId(0))
            .await
            .expect("zero"),
        "0 is not a mark"
    );

    assert!(
        db.record_telegram_read_mark(id.conversation, TelegramReadDirection::Outbox, TgMsgId(100))
            .await
            .expect("first")
    );
    let (max_id, first_seen) = read_mark(&pool, id.conversation).await.expect("a mark");
    assert_eq!(max_id, 100);

    // The hourly sweep restates marks.
    assert!(
        !db.record_telegram_read_mark(id.conversation, TelegramReadDirection::Outbox, TgMsgId(100))
            .await
            .expect("again"),
        "a mark already held writes nothing"
    );
    assert_eq!(
        read_mark(&pool, id.conversation).await,
        Some((100, first_seen)),
        "the first sighting keeps its time"
    );

    assert!(
        db.record_telegram_read_mark(id.conversation, TelegramReadDirection::Outbox, TgMsgId(140))
            .await
            .expect("advance")
    );
    assert_eq!(
        read_mark(&pool, id.conversation).await.map(|(m, _)| m),
        Some(140)
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM telegram_read_marks WHERE conversation_id = ? AND direction = 'outbox'",
    )
    .bind(id.conversation)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(rows, 2, "both advances are kept, not one row moved");

    assert!(
        db.record_telegram_read_mark(id.conversation, TelegramReadDirection::Inbox, TgMsgId(7))
            .await
            .expect("inbox")
    );
    assert_eq!(
        read_mark(&pool, id.conversation).await.map(|(m, _)| m),
        Some(140),
        "the outbox mark is untouched by an inbox one"
    );
}

async fn reaction_authors(
    pool: &MySqlPool,
    conversation: TgPeerId,
    msg_id: i32,
) -> Vec<(i64, String, bool)> {
    sqlx::query(
        "SELECT peer_id, COALESCE(emoji, '') AS emoji, removed_at IS NOT NULL AS removed
           FROM telegram_reaction_authors
          WHERE conversation_id = ? AND msg_id = ? ORDER BY peer_id, emoji",
    )
    .bind(conversation)
    .bind(msg_id)
    .fetch_all(pool)
    .await
    .expect("read reaction authors")
    .iter()
    .map(|r| {
        (
            r.get("peer_id"),
            r.get("emoji"),
            r.get::<i8, _>("removed") != 0,
        )
    })
    .collect()
}

fn author(peer_id: i64, emoji: &str, reacted_at: i64) -> ReactionAuthor {
    ReactionAuthor {
        peer_id: TgPeerId(peer_id),
        emoji: Some(emoji.to_owned()),
        custom_emoji_id: None,
        reacted_at,
    }
}

/// The complete case is asserted too, or a writer that never retracts would pass.
#[tokio::test]
async fn a_sampled_list_of_reactors_retracts_nobody() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(16);
    let msg = id.msg_base + 1;

    db.store_telegram(
        &Row {
            reactions: Reactions {
                counts: Vec::new(),
                authors: vec![
                    author(101, "👍", 1_700_000_100),
                    author(102, "❤", 1_700_000_200),
                ],
                complete: true,
            },
            ..row(id.conversation, PeerSpace::User, msg, "hello")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("two reactors");
    assert_eq!(reaction_authors(&pool, id.conversation, msg).await.len(), 2);

    // Only 101 named, but truncated.
    db.store_telegram(
        &Row {
            reactions: Reactions {
                counts: Vec::new(),
                authors: vec![author(101, "👍", 1_700_000_100)],
                complete: false,
            },
            ..row(id.conversation, PeerSpace::User, msg, "hello")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("a sample");
    assert_eq!(
        reaction_authors(&pool, id.conversation, msg).await,
        vec![(101, "👍".to_owned(), false), (102, "❤".to_owned(), false),],
        "a truncated list may not date anybody"
    );

    db.store_telegram(
        &Row {
            reactions: Reactions {
                counts: Vec::new(),
                authors: vec![author(101, "👍", 1_700_000_100)],
                complete: true,
            },
            ..row(id.conversation, PeerSpace::User, msg, "hello")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("a complete list");
    assert_eq!(
        reaction_authors(&pool, id.conversation, msg).await,
        vec![(101, "👍".to_owned(), false), (102, "❤".to_owned(), true)],
        "a complete list dates who is missing — and keeps the row"
    );
}

#[tokio::test]
async fn re_reading_a_reaction_keeps_the_moment_it_happened() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(17);
    let msg = id.msg_base + 1;

    let first = Reactions {
        counts: Vec::new(),
        authors: vec![author(303, "👍", 1_700_000_100)],
        complete: true,
    };
    db.store_telegram(
        &Row {
            reactions: first,
            ..row(id.conversation, PeerSpace::User, msg, "hello")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("first read");

    let later = Reactions {
        counts: Vec::new(),
        authors: vec![author(303, "👍", 1_888_888_888)],
        complete: true,
    };
    db.store_telegram(
        &Row {
            reactions: later,
            ..row(id.conversation, PeerSpace::User, msg, "hello")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("second read");

    let when: i64 = sqlx::query_scalar(
        "SELECT reacted_at FROM telegram_reaction_authors
          WHERE conversation_id = ? AND msg_id = ? AND peer_id = 303",
    )
    .bind(id.conversation)
    .bind(msg)
    .fetch_one(&pool)
    .await
    .expect("read the date");
    assert_eq!(when, 1_700_000_100, "the first observation stands");
}

/// An edit carries its whole message: when the words changed and no formatting
/// came with them, the old formatting no longer applies to anything.
#[tokio::test]
async fn an_edit_without_formatting_takes_the_old_formatting_away() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(42);
    let msg = id.msg_base + 1;
    let bold = Entity {
        kind: "bold",
        offset_utf16: 0,
        length_utf16: 4,
        url: None,
        user_id: None,
        language: None,
        document_id: None,
    };
    db.store_telegram(
        &Row {
            entities: vec![bold],
            ..row(id.conversation, PeerSpace::User, msg, "bold link")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("bold words");
    // A delivery without the field says nothing about formatting.
    db.store_telegram(
        &Row {
            entities: vec![],
            ..row(id.conversation, PeerSpace::User, msg, "bold link")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("a bare delivery");
    let live = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM telegram_message_entities
              WHERE conversation_id = ? AND msg_id = ? AND removed_at IS NULL",
        )
        .bind(id.conversation)
        .bind(msg)
        .fetch_one(&pool)
        .await
        .expect("count entities")
    };
    assert_eq!(
        live().await,
        1,
        "kept through a delivery that did not carry it"
    );
    db.store_telegram(
        &Row {
            edited_at: Some(1_700_000_500),
            ..row(id.conversation, PeerSpace::User, msg, "plain new words")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("plain new words");
    assert_eq!(live().await, 0, "gone with the words it styled");
}

#[tokio::test]
async fn an_entity_that_only_moved_is_not_an_entity_that_went_away() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(13);
    let msg = id.msg_base + 1;

    let link = Entity {
        kind: "textUrl",
        offset_utf16: 4,
        length_utf16: 4,
        url: Some("https://example.org/somewhere".to_owned()),
        user_id: None,
        language: None,
        document_id: None,
    };
    db.store_telegram(
        &Row {
            entities: vec![link.clone()],
            ..row(id.conversation, PeerSpace::User, msg, "bold link")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("one link");

    // A bold run in front makes the link second in the list, same span.
    let bold = Entity {
        kind: "bold",
        offset_utf16: 0,
        length_utf16: 3,
        url: None,
        user_id: None,
        language: None,
        document_id: None,
    };
    db.store_telegram(
        &Row {
            entities: vec![bold, link.clone()],
            ..row(id.conversation, PeerSpace::User, msg, "bold link")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("two entities");

    let live: Vec<(String, i32)> = sqlx::query(
        "SELECT kind, offset_utf16 FROM telegram_message_entities
          WHERE conversation_id = ? AND msg_id = ? AND removed_at IS NULL
          ORDER BY offset_utf16",
    )
    .bind(id.conversation)
    .bind(msg)
    .fetch_all(&pool)
    .await
    .expect("read entities")
    .iter()
    .map(|r| (r.get("kind"), r.get("offset_utf16")))
    .collect();
    assert_eq!(
        live,
        vec![("bold".to_owned(), 0), ("textUrl".to_owned(), 4)],
        "both are current; the link did not move and was not retracted"
    );
}

#[tokio::test]
async fn a_call_learns_its_duration_without_losing_it_again() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(14);
    let msg = id.msg_base + 1;

    db.store_telegram(
        &Row {
            call: Some(Call {
                call_id: TgCallId(5150),
                duration_s: Some(2_820),
                reason: Some("hangup"),
                video: true,
            }),
            ..row(id.conversation, PeerSpace::User, msg, "a call")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("a finished call");

    db.store_telegram(
        &Row {
            call: Some(Call {
                call_id: TgCallId(5150),
                duration_s: None,
                reason: None,
                video: true,
            }),
            ..row(id.conversation, PeerSpace::User, msg, "a call")
        },
        ConvKind::Dm,
        None,
    )
    .await
    .expect("a thinner report");

    let (duration, reason): (Option<i32>, Option<String>) = sqlx::query_as(
        "SELECT duration_s, reason FROM telegram_calls
          WHERE conversation_id = ? AND msg_id = ?",
    )
    .bind(id.conversation)
    .bind(msg)
    .fetch_one(&pool)
    .await
    .expect("read the call");
    assert_eq!(duration, Some(2_820), "the duration is kept");
    assert_eq!(reason.as_deref(), Some("hangup"));
}

#[tokio::test]
async fn the_recapture_frontier_only_moves_forward() {
    let Some((db, _pool)) = connect().await else {
        return;
    };
    let id = ids(15);

    for offset in 0..3 {
        db.store_telegram(
            &row(
                id.conversation,
                PeerSpace::User,
                id.msg_base + offset,
                "held",
            ),
            ConvKind::Dm,
            None,
        )
        .await
        .expect("store");
    }

    let first = db
        .telegram_recapture_batch(id.conversation, 2)
        .await
        .expect("a batch");
    assert_eq!(first, vec![TgMsgId(id.msg_base), TgMsgId(id.msg_base + 1)]);

    db.record_telegram_recapture(id.conversation, TgMsgId(id.msg_base + 1))
        .await
        .expect("advance");
    assert_eq!(
        db.telegram_recapture_batch(id.conversation, 2)
            .await
            .expect("a batch"),
        vec![TgMsgId(id.msg_base + 2)],
        "the batch resumes past the frontier rather than repeating it"
    );

    db.record_telegram_recapture(id.conversation, TgMsgId(id.msg_base))
        .await
        .expect("a late, lower report");
    assert_eq!(
        db.telegram_recapture_batch(id.conversation, 2)
            .await
            .expect("a batch"),
        vec![TgMsgId(id.msg_base + 2)],
        "the frontier did not walk backwards"
    );

    db.record_telegram_recapture(id.conversation, TgMsgId(id.msg_base + 2))
        .await
        .expect("finish");
    assert!(
        db.telegram_recapture_batch(id.conversation, 2)
            .await
            .expect("a batch")
            .is_empty(),
        "an exhausted conversation stops the loop"
    );
}

#[tokio::test]
async fn a_signal_receipt_is_kept_once_and_never_re_dated() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    // `signal_receipts` is keyed on send time, which is global.
    let base = 1_900_000_000_000 + i64::from(std::process::id() % 20_000) * 100;

    let first = Receipt {
        author: "alice".to_owned(),
        kind: ReceiptKind::Read,
        when_ts: base + 10,
        targets: vec![base + 1, base + 2],
    };
    assert_eq!(
        db.record_signal_receipt(&first).await.expect("first"),
        2,
        "one receipt, two messages, two rows"
    );

    let replay = Receipt {
        when_ts: base + 999,
        ..first.clone()
    };
    assert_eq!(
        db.record_signal_receipt(&replay).await.expect("replay"),
        0,
        "a replayed receipt teaches nothing"
    );

    let when: i64 = sqlx::query_scalar(
        "SELECT when_ts FROM signal_receipts
          WHERE target_ts = ? AND author_uuid = 'alice' AND kind = 'read'",
    )
    .bind(base + 1)
    .fetch_one(&pool)
    .await
    .expect("read it back");
    assert_eq!(when, base + 10, "the first observation stands");

    let delivered = Receipt {
        author: "alice".to_owned(),
        kind: ReceiptKind::Delivery,
        when_ts: base + 5,
        targets: vec![base + 1],
    };
    assert_eq!(
        db.record_signal_receipt(&delivered)
            .await
            .expect("delivery"),
        1,
        "delivered and read coexist on one message"
    );
}

#[tokio::test]
async fn a_call_keeps_every_frame_that_arrived() {
    let Some((db, _pool)) = connect().await else {
        return;
    };
    let call_id = 8_000_000 + i64::from(std::process::id() % 20_000);

    let offer = CallEvent {
        call_id: SignalCallId(call_id),
        peer: "bob".to_owned(),
        event: CallEventKind::Offer,
        detail: Some("audio_call".to_owned()),
        device_id: None,
        event_ts: 1_900_000_000_000,
    };
    assert_eq!(db.record_signal_call_event(&offer).await.expect("offer"), 1);
    assert_eq!(
        db.record_signal_call_event(&offer).await.expect("replay"),
        0,
        "the same frame twice is one frame"
    );

    let hangup_a = CallEvent {
        event: CallEventKind::Hangup,
        detail: Some("normal".to_owned()),
        device_id: Some(SignalDeviceId(1)),
        event_ts: 1_900_000_060_000,
        ..offer.clone()
    };
    let hangup_b = CallEvent {
        device_id: Some(SignalDeviceId(2)),
        event_ts: 1_900_000_060_500,
        ..hangup_a.clone()
    };
    assert_eq!(db.record_signal_call_event(&hangup_a).await.expect("a"), 1);
    assert_eq!(
        db.record_signal_call_event(&hangup_b).await.expect("b"),
        1,
        "a second device hanging up is a second frame, not a duplicate"
    );
}

/// The outbox: the oldest fresh send is claimed first and only once; a stale or
/// withdrawn one is never sent; and a send left `sending` by a stopped feed is
/// failed as unknown, never retried.
#[tokio::test]
async fn the_outbox_sends_each_fresh_row_at_most_once() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let conversation = ids(18).conversation;
    let queue = |text: &'static str, age_minutes: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO telegram_outbox (conversation_id, text, queued_at)
                 VALUES (?, ?, CURRENT_TIMESTAMP - INTERVAL ? MINUTE)",
            )
            .bind(conversation)
            .bind(text)
            .bind(age_minutes)
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_id() as i64
        }
    };
    let state = |id: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, Option<i32>, Option<String>)>(
                "SELECT CAST(state AS CHAR), msg_id, note FROM telegram_outbox WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    let stale = queue("stale", 10).await;
    let first = queue("first", 0).await;
    let second = queue("second", 0).await;
    let withdrawn = queue("withdrawn", 0).await;
    // A reply names the message it answers.
    sqlx::query("UPDATE telegram_outbox SET reply_to_msg_id = 41 WHERE id = ?")
        .bind(second)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE telegram_outbox SET state = 'failed' WHERE id = ?")
        .bind(withdrawn)
        .execute(&pool)
        .await
        .unwrap();

    // Drained, since earlier runs' rows share the table; ours in queue order.
    let mut claimed = Vec::new();
    while let Some(send) = db.claim_telegram_send(60).await.unwrap() {
        if send.conversation_id == conversation {
            claimed.push((send.id, send.text, send.reply_to));
        }
    }
    assert_eq!(
        claimed,
        vec![
            (TgSendId(first), "first".to_owned(), None),
            (TgSendId(second), "second".to_owned(), Some(TgMsgId(41)))
        ]
    );
    assert_eq!(state(first).await.0, "sending", "claimed before the call");
    let (s, _, note) = state(stale).await;
    assert_eq!(s, "failed");
    assert!(note.unwrap().contains("expired"));

    db.record_telegram_sent(TgSendId(first), TgMsgId(77), None)
        .await
        .unwrap();
    db.record_telegram_send_failed(TgSendId(first), "late")
        .await
        .unwrap();
    assert_eq!(
        state(first).await,
        ("sent".to_owned(), Some(77), None),
        "a failure cannot overwrite a send"
    );

    assert!(db.abandon_interrupted_telegram_sends().await.unwrap() >= 1);
    let (s, msg_id, note) = state(second).await;
    assert_eq!((s.as_str(), msg_id), ("failed", None));
    assert!(note.unwrap().contains("may or may not"));
    assert!(
        db.claim_telegram_send(60).await.unwrap().is_none(),
        "nothing is retried"
    );
}

/// A reaction moves Telegram's `edit_date` with the words unchanged: the date is
/// kept, nothing is filed as a version, and the message does not read as edited.
#[tokio::test]
async fn a_reaction_moving_the_edit_date_files_no_version() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let id = ids(19);
    let msg = id.msg_base + 1;
    let edited_at = |pool: &MySqlPool| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT edited_at FROM telegram_messages WHERE conversation_id = ? AND msg_id = ?",
            )
            .bind(id.conversation)
            .bind(msg)
            .fetch_one(&pool)
            .await
            .expect("read edited_at")
        }
    };

    db.store_telegram(
        &row(id.conversation, PeerSpace::User, msg, "hello"),
        ConvKind::Dm,
        None,
    )
    .await
    .expect("insert");
    let reacted = Row {
        edited_at: Some(1_700_000_300),
        ..row(id.conversation, PeerSpace::User, msg, "hello")
    };
    assert_eq!(
        db.store_telegram(&reacted, ConvKind::Dm, None)
            .await
            .expect("reaction"),
        TelegramStored::Unchanged
    );
    assert!(history(&pool, id.conversation, msg).await.is_empty());
    assert_eq!(
        edited_at(&pool).await,
        Some(1_700_000_300),
        "Telegram's date, as it has it"
    );

    // A real edit after it files the words it replaces, under that date.
    let edited = Row {
        edited_at: Some(1_700_000_600),
        text: Some("hello there".to_owned()),
        ..row(id.conversation, PeerSpace::User, msg, "hello there")
    };
    assert_eq!(
        db.store_telegram(&edited, ConvKind::Dm, None)
            .await
            .expect("edit"),
        TelegramStored::Edited
    );
    assert_eq!(
        history(&pool, id.conversation, msg).await,
        vec![(Some(1_700_000_300), "hello".to_owned())]
    );
}

/// The backfill and the live stream store the same messages at once. A message
/// and its parts are one transaction, so the two conflict (a deadlock, or under
/// snapshot isolation a row changed since it was read); the store retries, and
/// every message lands with its reactions and formatting.
#[tokio::test]
async fn two_writers_storing_the_same_messages_both_land() {
    let Some((db, pool)) = connect().await else {
        return;
    };
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let id = ids(43);
    let writer = |db: Db, seed: i32| async move {
        for round in 0..30 {
            for k in 0..10 {
                let mut r = row(id.conversation, PeerSpace::User, id.msg_base + k, "hello");
                if round % 3 == 2 {
                    r.text = Some(format!("hello again {round}"));
                    r.edited_at = Some(1_700_000_000 + i64::from(round));
                }
                r.reactions.counts = vec![Reaction {
                    emoji: Some("👍".to_owned()),
                    custom_emoji_id: None,
                    cnt: round + seed,
                    chosen: false,
                }];
                r.entities = vec![Entity {
                    kind: "bold",
                    offset_utf16: 0,
                    length_utf16: 5,
                    url: None,
                    user_id: None,
                    language: None,
                    document_id: None,
                }];
                db.store_telegram(&r, ConvKind::Dm, None)
                    .await
                    .expect("a store lands, retried past a conflict");
            }
        }
    };
    let (a, b) = tokio::join!(writer(db.clone(), 0), writer(db.clone(), 100));
    let ((), ()) = (a, b);

    let parts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM telegram_messages m
           JOIN telegram_reactions r
             ON r.conversation_id = m.conversation_id AND r.msg_id = m.msg_id
           JOIN telegram_message_entities e
             ON e.conversation_id = m.conversation_id AND e.msg_id = m.msg_id
          WHERE m.conversation_id = ?",
    )
    .bind(id.conversation)
    .fetch_one(&pool)
    .await
    .expect("count the parts");
    assert_eq!(parts, 10, "each message with its reaction and its entity");
}
