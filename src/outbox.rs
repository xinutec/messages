//! Waiting for a send to be answered. The viewer takes no connection to Telegram
//! or Signal: it queues a row, and the process that holds the account sends it
//! and answers in the row (archiver migrations v59 and v64 have the states).

use std::time::Duration;

use crate::ids::{SignalSendId, TgSendId};
use anyhow::Result;
use sqlx::MySqlPool;

/// How long a reader waits. Well inside each feed's own `OUTBOX_FRESH_SECS`, so
/// a send it has not reached by then is withdrawn first.
const WAIT: Duration = Duration::from_secs(20);

/// How often the row is read while waiting.
const POLL: Duration = Duration::from_millis(250);

/// A queued send, in the outbox of the account it goes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queued {
    /// In `telegram_outbox`, served by the Telegram feed.
    Telegram(TgSendId),
    /// In `signal_outbox`, served by the Signal ingester.
    Signal(SignalSendId),
}

impl Queued {
    /// The process that answers, as the reader is told.
    fn feed(self) -> &'static str {
        match self {
            Queued::Telegram(_) => "The Telegram feed",
            Queued::Signal(_) => "The Signal ingester",
        }
    }
}

/// What became of a send.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It went. `archived` is false when the feed could not store it yet;
    /// `note` is what the reader should still know, such as who it missed.
    Sent {
        archived: bool,
        note: Option<String>,
    },
    /// It did not go, and why.
    Refused(String),
    /// The feed took it and has not answered: it may yet go, or have gone.
    Unanswered,
}

/// Wait for a send to be answered, withdrawing it if the feed never reached it.
pub async fn wait(pool: &MySqlPool, send: Queued) -> Result<Outcome> {
    wait_for(pool, send, WAIT).await
}

/// [`wait`], for `patience` rather than `WAIT`.
pub async fn wait_for(pool: &MySqlPool, send: Queued, patience: Duration) -> Result<Outcome> {
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        if let Some(outcome) = answer(pool, send).await? {
            return Ok(outcome);
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(POLL).await;
    }
    // Conditional, so it loses to a feed that has just claimed it.
    let withdraw = match send {
        Queued::Telegram(id) => sqlx::query(
            "UPDATE telegram_outbox SET state = 'failed', done_at = CURRENT_TIMESTAMP,
                    note = 'the Telegram feed did not answer; not sent'
              WHERE id = ? AND state = 'queued'",
        )
        .bind(id),
        Queued::Signal(id) => sqlx::query(
            "UPDATE signal_outbox SET state = 'failed', done_at = CURRENT_TIMESTAMP,
                    note = 'the Signal ingester did not answer; not sent'
              WHERE id = ? AND state = 'queued'",
        )
        .bind(id),
    };
    if withdraw.execute(pool).await?.rows_affected() == 1 {
        return Ok(Outcome::Refused(format!(
            "{} did not answer; not sent.",
            send.feed()
        )));
    }
    Ok(answer(pool, send).await?.unwrap_or(Outcome::Unanswered))
}

/// The answer to a send, or `None` while there is none. Telegram's note on a
/// send says only that it is not archived; Signal's says who it missed, and its
/// `archived` column says the rest.
async fn answer(pool: &MySqlPool, send: Queued) -> Result<Option<Outcome>> {
    let (state, note, archived): (String, Option<String>, Option<bool>) = match send {
        Queued::Telegram(id) => {
            sqlx::query_as(
                "SELECT CAST(state AS CHAR), note, CAST(NULL AS SIGNED) FROM telegram_outbox WHERE id = ?",
            )
            .bind(id)
            .fetch_one(pool)
            .await?
        }
        Queued::Signal(id) => {
            sqlx::query_as("SELECT CAST(state AS CHAR), note, archived FROM signal_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(pool)
                .await?
        }
    };
    Ok(match state.as_str() {
        "sent" => Some(match send {
            Queued::Telegram(_) => Outcome::Sent {
                archived: note.is_none(),
                note: None,
            },
            Queued::Signal(_) => Outcome::Sent {
                archived: archived == Some(true),
                note,
            },
        }),
        "failed" => Some(Outcome::Refused(
            note.unwrap_or_else(|| "not sent".to_owned()),
        )),
        "queued" | "sending" => None,
        other => anyhow::bail!("{send:?} is in an unknown state: {other:?}"),
    })
}
