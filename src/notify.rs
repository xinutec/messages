//! What the phone is told about: new messages a rule asks for. The phone asks
//! hourly with the cursor it was last given, and is answered with what arrived
//! since and the cursor to ask with next.
//!
//! Only IRC is on by default: the other sources have their own apps on the
//! phone, which notify already.

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use sqlx::{MySqlPool, Row};

use crate::archive::{Origin, excerpt, s_to_ms};
use crate::ids::{SignalRowId, TgRowId};

/// Which messages a switch is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub enum NotifyKind {
    /// A one-to-one conversation: an IRC query, a DM.
    Direct,
    /// A group message that names me.
    Mention,
}

impl NotifyKind {
    fn as_str(self) -> &'static str {
        match self {
            NotifyKind::Direct => "direct",
            NotifyKind::Mention => "mention",
        }
    }
}

/// One switch on the settings page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct NotifyRule {
    pub origin: Origin,
    pub kind: NotifyKind,
    pub enabled: bool,
}

// Telegram and Google Chat hold only one-to-one conversations here, so neither
// has mentions to find.
/// Every switch there is, with its default.
const RULES: [(Origin, NotifyKind, bool); 6] = [
    (Origin::Irc, NotifyKind::Direct, true),
    (Origin::Irc, NotifyKind::Mention, true),
    (Origin::Signal, NotifyKind::Direct, false),
    (Origin::Signal, NotifyKind::Mention, false),
    (Origin::Telegram, NotifyKind::Direct, false),
    (Origin::Gchat, NotifyKind::Direct, false),
];

/// One new message the phone should show.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Notification {
    pub origin: Origin,
    /// The conversation's id, as its URL has it.
    pub conversation_id: String,
    pub conversation: Option<String>,
    /// The IRC network; `None` elsewhere.
    pub network: Option<String>,
    pub kind: NotifyKind,
    pub sender: Option<String>,
    /// One line of it, cut short.
    pub text: Option<String>,
    /// Epoch milliseconds.
    pub ts: i64,
}

/// A poll's answer.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Notifications {
    /// What to ask with next.
    pub cursor: String,
    /// Oldest first.
    pub notifications: Vec<Notification>,
}

/// The newest message id each source had settled at the last poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub irc: i64,
    pub signal: SignalRowId,
    pub telegram: TgRowId,
    pub gchat: i64,
}

impl Cursor {
    pub fn parse(s: &str) -> Option<Self> {
        let mut ids = s.split('.').map(|p| p.parse::<i64>().ok());
        let cursor = Cursor {
            irc: ids.next()??,
            signal: SignalRowId(ids.next()??),
            telegram: TgRowId(ids.next()??),
            gchat: ids.next()??,
        };
        ids.next().is_none().then_some(cursor)
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}.{}.{}.{}",
            self.irc, self.signal, self.telegram, self.gchat
        )
    }
}

/// Whether `text` names `nick` as a word of its own. IRC nicks may hold
/// `-_[]\`^{}|`, so those join a word too.
pub fn mentions(text: &str, nick: &str) -> bool {
    if nick.is_empty() {
        return false;
    }
    let in_nick = |c: char| c.is_alphanumeric() || "-_[]\\`^{}|".contains(c);
    let (text, nick) = (text.to_lowercase(), nick.to_lowercase());
    text.match_indices(&nick).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + nick.len()..].chars().next();
        !before.is_some_and(in_nick) && !after.is_some_and(in_nick)
    })
}

/// Every switch, as set or by default.
pub async fn rules(pool: &MySqlPool) -> Result<Vec<NotifyRule>> {
    let set: Vec<(String, String, bool)> =
        sqlx::query_as("SELECT origin, kind, enabled FROM notify_rules")
            .fetch_all(pool)
            .await?;
    Ok(RULES
        .iter()
        .map(|&(origin, kind, default)| NotifyRule {
            origin,
            kind,
            enabled: set
                .iter()
                .find(|(o, k, _)| Origin::parse(o) == Some(origin) && k == kind.as_str())
                .map_or(default, |&(_, _, on)| on),
        })
        .collect())
}

/// Why `changed` names a switch that does not exist, if it does.
pub fn unknown(changed: &[NotifyRule]) -> Option<String> {
    changed
        .iter()
        .find(|r| !RULES.iter().any(|&(o, k, _)| (o, k) == (r.origin, r.kind)))
        .map(|r| format!("{} has no {} switch", r.origin.as_str(), r.kind.as_str()))
}

/// Set some switches; one that does not exist refuses the lot.
pub async fn set_rules(pool: &MySqlPool, changed: &[NotifyRule]) -> Result<()> {
    if let Some(why) = unknown(changed) {
        bail!(why);
    }
    let mut tx = pool.begin().await?;
    for r in changed {
        sqlx::query(
            "INSERT INTO notify_rules (origin, kind, enabled) VALUES (?, ?, ?)
             ON DUPLICATE KEY UPDATE enabled = VALUES(enabled)",
        )
        .bind(r.origin.as_str())
        .bind(r.kind.as_str())
        .bind(r.enabled)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

// A row's id is taken when it is written and becomes visible when its
// transaction commits, so a row seconds old may yet be joined by one with a
// lower id. A poll takes rows a while old, and the next one the rest.
/// The newest id in `table` past `from` that is old enough to be final.
async fn settled(pool: &MySqlPool, table: &'static str, from: Option<i64>) -> Result<i64> {
    let id = match from {
        Some(from) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COALESCE(MAX(id), ?) FROM {table}
                  WHERE id > ? AND created_at < NOW() - INTERVAL 30 SECOND"
            )))
            .bind(from)
            .bind(from)
            .fetch_one(pool)
            .await?
        }
        None => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COALESCE(MAX(id), 0) FROM {table}"
            )))
            .fetch_one(pool)
            .await?
        }
    };
    Ok(id)
}

/// What arrived after `cursor` that a switch asks for. Without a cursor, only a
/// cursor: the phone starts from now, not from the archive's beginning.
pub async fn since(pool: &MySqlPool, cursor: Option<Cursor>) -> Result<Notifications> {
    let to = Cursor {
        irc: settled(pool, "irc_messages", cursor.map(|c| c.irc)).await?,
        signal: SignalRowId(settled(pool, "messages", cursor.map(|c| c.signal.0)).await?),
        telegram: TgRowId(settled(pool, "telegram_messages", cursor.map(|c| c.telegram.0)).await?),
        gchat: settled(pool, "gchat_messages", cursor.map(|c| c.gchat)).await?,
    };
    let Some(from) = cursor else {
        return Ok(Notifications {
            cursor: to.to_string(),
            notifications: Vec::new(),
        });
    };
    let on: HashSet<(Origin, NotifyKind)> = rules(pool)
        .await?
        .into_iter()
        .filter(|r| r.enabled)
        .map(|r| (r.origin, r.kind))
        .collect();
    let wants = |origin, kind| on.contains(&(origin, kind));

    let mut out = Vec::new();
    if wants(Origin::Irc, NotifyKind::Direct) || wants(Origin::Irc, NotifyKind::Mention) {
        out.extend(irc(pool, from.irc, to.irc, &wants).await?);
    }
    if wants(Origin::Signal, NotifyKind::Direct) || wants(Origin::Signal, NotifyKind::Mention) {
        out.extend(signal(pool, from.signal, to.signal, &wants).await?);
    }
    if wants(Origin::Telegram, NotifyKind::Direct) {
        out.extend(telegram(pool, from.telegram, to.telegram).await?);
    }
    if wants(Origin::Gchat, NotifyKind::Direct) {
        out.extend(gchat(pool, from.gchat, to.gchat).await?);
    }
    out.sort_by_key(|n| n.ts);
    Ok(Notifications {
        cursor: to.to_string(),
        notifications: out,
    })
}

// Each source's rows are new to the archive, not necessarily new: a backfill
// writes old history with new ids. Only a message sent within the last day is
// told.

async fn irc(
    pool: &MySqlPool,
    from: i64,
    to: i64,
    wants: &impl Fn(Origin, NotifyKind) -> bool,
) -> Result<Vec<Notification>> {
    // The nicks on my newest lines, on any network. Asked per network, a
    // network I never speak on is a scan of the whole table.
    let nicks: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT nick FROM (SELECT nick FROM irc_messages
          WHERE is_self = 1 AND nick IS NOT NULL ORDER BY id DESC LIMIT 50) mine",
    )
    .fetch_all(pool)
    .await?;
    let rows = sqlx::query(
        "SELECT m.conversation_id AS conversation_id, c.target AS target,
                c.network AS network, c.is_channel AS is_channel, m.nick AS nick,
                m.text AS text,
                TIMESTAMPDIFF(SECOND, '1970-01-01 00:00:00', m.sent_at) AS ts_s
           FROM irc_messages m JOIN irc_conversations c ON c.id = m.conversation_id
          WHERE m.id > ? AND m.id <= ? AND m.is_self = 0
            AND m.kind IN ('message', 'action') AND c.is_status = 0
            AND m.sent_at > UTC_TIMESTAMP() - INTERVAL 1 DAY
          ORDER BY m.id",
    )
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for r in rows {
        let text: Option<String> = r.try_get("text")?;
        let kind = if !r.try_get::<bool, _>("is_channel")? {
            NotifyKind::Direct
        } else if nicks
            .iter()
            .any(|n| text.as_deref().is_some_and(|t| mentions(t, n)))
        {
            NotifyKind::Mention
        } else {
            continue;
        };
        if !wants(Origin::Irc, kind) {
            continue;
        }
        out.push(Notification {
            origin: Origin::Irc,
            conversation_id: r.try_get::<i32, _>("conversation_id")?.to_string(),
            conversation: r.try_get("target")?,
            network: r.try_get("network")?,
            kind,
            sender: r.try_get("nick")?,
            text: excerpt(text.as_deref()),
            ts: s_to_ms(r.try_get("ts_s")?),
        });
    }
    Ok(out)
}

async fn signal(
    pool: &MySqlPool,
    from: SignalRowId,
    to: SignalRowId,
    wants: &impl Fn(Origin, NotifyKind) -> bool,
) -> Result<Vec<Notification>> {
    // Every message I send carries the one uuid of this account.
    let me: Option<String> = sqlx::query_scalar(
        "SELECT sender_uuid FROM messages WHERE is_outgoing = 1 ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    let rows = sqlx::query(
        "SELECT m.thread_id AS thread_id, c.name AS name, c.type AS type,
                COALESCE(ct.display_name, m.sender_uuid) AS sender, m.body AS body,
                m.server_ts AS ts,
                (SELECT COUNT(*) FROM signal_mentions s
                  WHERE s.message_id = m.id AND s.uuid = ?) AS names_me
           FROM messages m
           JOIN conversations c ON c.thread_id = m.thread_id
           LEFT JOIN contacts ct ON ct.uuid = m.sender_uuid
          WHERE m.id > ? AND m.id <= ? AND m.is_outgoing = 0 AND m.deleted = 0
            AND m.edit_of_ts IS NULL AND m.group_call_era IS NULL
            AND m.event IS NULL
            AND m.server_ts > (UNIX_TIMESTAMP() - 86400) * 1000
          ORDER BY m.id",
    )
    .bind(me)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for r in rows {
        let kind = if r.try_get::<String, _>("type")? == "dm" {
            NotifyKind::Direct
        } else if r.try_get::<i64, _>("names_me")? > 0 {
            NotifyKind::Mention
        } else {
            continue;
        };
        if !wants(Origin::Signal, kind) {
            continue;
        }
        out.push(Notification {
            origin: Origin::Signal,
            conversation_id: r.try_get("thread_id")?,
            conversation: r.try_get("name")?,
            network: None,
            kind,
            sender: r.try_get("sender")?,
            text: excerpt(r.try_get::<Option<String>, _>("body")?.as_deref()),
            ts: r.try_get("ts")?,
        });
    }
    Ok(out)
}

async fn telegram(pool: &MySqlPool, from: TgRowId, to: TgRowId) -> Result<Vec<Notification>> {
    let rows = sqlx::query(
        "SELECT m.conversation_id AS conversation_id, c.name AS name,
                m.sender_name AS sender, m.text AS text, m.sent_at AS sent_at
           FROM telegram_messages m
           JOIN telegram_conversations c ON c.id = m.conversation_id
          WHERE m.id > ? AND m.id <= ? AND m.is_outgoing = 0 AND m.deleted = 0
            AND m.kind = 'message' AND c.kind = 'dm'
            AND m.sent_at > UNIX_TIMESTAMP() - 86400
          ORDER BY m.id",
    )
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(Notification {
                origin: Origin::Telegram,
                conversation_id: r.try_get::<i64, _>("conversation_id")?.to_string(),
                conversation: r.try_get("name")?,
                network: None,
                kind: NotifyKind::Direct,
                sender: r.try_get("sender")?,
                text: excerpt(r.try_get::<Option<String>, _>("text")?.as_deref()),
                ts: s_to_ms(r.try_get("sent_at")?),
            })
        })
        .collect()
}

async fn gchat(pool: &MySqlPool, from: i64, to: i64) -> Result<Vec<Notification>> {
    let rows = sqlx::query(
        "SELECT m.group_id AS group_id, c.name AS name, m.sender_name AS sender,
                m.text AS text, m.ts_us AS ts_us
           FROM gchat_messages m
           JOIN gchat_conversations c ON c.group_id = m.group_id
          WHERE m.id > ? AND m.id <= ? AND m.is_self = 0 AND c.is_dm = 1
            AND m.ts_us > (UNIX_TIMESTAMP() - 86400) * 1000000
          ORDER BY m.id",
    )
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(Notification {
                origin: Origin::Gchat,
                conversation_id: r.try_get("group_id")?,
                conversation: r
                    .try_get::<Option<String>, _>("name")?
                    .map(crate::archive::gchat::people),
                network: None,
                kind: NotifyKind::Direct,
                sender: r.try_get("sender")?,
                text: excerpt(r.try_get::<Option<String>, _>("text")?.as_deref()),
                ts: r.try_get::<i64, _>("ts_us")? / 1000,
            })
        })
        .collect()
}
