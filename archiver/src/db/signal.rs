//! Signal's writes: conversations, contacts and their names, messages with their
//! edits, styles, previews, attachments and reactions, receipts, calls, and the
//! raw frames everything is parsed from.

use anyhow::Result;
use sqlx::{Connection, MySqlConnection};

use super::Db;
use crate::ids::{SignalPreviewId, SignalRowId, SignalSendId};
use crate::parse::ThreadId;

/// Close the previous name and open the current one, on the caller's
/// transaction.
///
/// Separate statements because MariaDB refuses an `INSERT … WHERE NOT EXISTS`
/// whose subquery reads the target table.
async fn record_contact_name(conn: &mut MySqlConnection, uuid: &str, name: &str) -> Result<()> {
    sqlx::query(
        "UPDATE contact_names SET seen_until = CURRENT_TIMESTAMP
          WHERE uuid = ? AND seen_until IS NULL AND name <> ?",
    )
    .bind(uuid)
    .bind(name)
    .execute(&mut *conn)
    .await?;
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM contact_names WHERE uuid = ? AND seen_until IS NULL",
    )
    .bind(uuid)
    .fetch_one(&mut *conn)
    .await?;
    if open == 0 {
        sqlx::query("INSERT INTO contact_names (uuid, name) VALUES (?, ?)")
            .bind(uuid)
            .bind(name)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

impl Db {
    pub async fn upsert_conversation(&self, thread: &ThreadId) -> Result<()> {
        upsert_conversation(&mut *self.pool.acquire().await?, thread).await
    }

    /// Set a conversation's display name (DM contact name or group title). No-op
    /// for an empty name.
    pub async fn set_conversation_name(&self, thread_id: &ThreadId, name: &str) -> Result<()> {
        if name.is_empty() {
            return Ok(());
        }
        sqlx::query("UPDATE conversations SET name = ? WHERE thread_id = ?")
            .bind(name)
            .bind(thread_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Record a contact, dating the name it wore when it is renamed.
    ///
    /// The name is written by a second statement whose `rows_affected` is the
    /// rename: a name arrives with every message, almost always unchanged, and
    /// the `<>` makes that a no-op. A sighting without a name (receipts, typing,
    /// unknown group members) never blanks one we hold.
    ///
    /// `name` is `envelope.sourceName`, a display name; see migration v41.
    pub async fn upsert_contact(
        &self,
        uuid: &str,
        phone: Option<&str>,
        name: Option<&str>,
    ) -> Result<()> {
        let phone = phone.filter(|s| !s.is_empty());
        let name = name.filter(|s| !s.is_empty());
        // One transaction: a rename and its history row land together, or
        // neither does. READ COMMITTED, so closing a previous name that does not
        // exist locks no gap: under REPEATABLE READ two first sightings deadlock
        // on each other's gap when they insert.
        let mut conn = self.pool.acquire().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *conn)
            .await?;
        let mut tx = conn.begin().await?;
        sqlx::query(
            "INSERT INTO contacts (uuid, phone) VALUES (?, ?)
             ON DUPLICATE KEY UPDATE phone = COALESCE(VALUES(phone), phone)",
        )
        .bind(uuid)
        .bind(phone)
        .execute(&mut *tx)
        .await?;

        if let Some(name) = name {
            // The row's name is set here, never by the INSERT, so one count says
            // the name is new for this contact: its first, or a rename.
            // `IS NULL`: a contact first seen nameless gets its first name here.
            let moved = sqlx::query(
                "UPDATE contacts SET display_name = ?
                  WHERE uuid = ? AND (display_name IS NULL OR display_name <> ?)",
            )
            .bind(name)
            .bind(uuid)
            .bind(name)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if moved > 0 {
                record_contact_name(&mut tx, uuid, name).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Keep the frame exactly as it arrived, before parsing. Callers treat a
    /// failure here as non-fatal: losing the row beats losing the message.
    ///
    /// Returns whether the frame was new; a re-delivery hashes the same and is
    /// ignored.
    pub async fn record_signal_frame(&self, frame: &serde_json::Value) -> Result<bool> {
        use sha2::{Digest, Sha256};
        // The same bytes are hashed and stored.
        let bytes = serde_json::to_vec(frame)?;
        let digest = Sha256::digest(&bytes);
        let env = frame
            .get("envelope")
            .or_else(|| frame.get("params").and_then(|p| p.get("envelope")));
        let envelope_ts = env
            .and_then(|e| e.get("timestamp"))
            .and_then(|t| t.as_i64());
        let source_uuid = env
            .and_then(|e| e.get("sourceUuid"))
            .and_then(|s| s.as_str());
        let n = sqlx::query(
            "INSERT IGNORE INTO signal_frames (digest, envelope_ts, source_uuid, frame)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&digest[..])
        .bind(envelope_ts)
        .bind(source_uuid)
        .bind(&bytes)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n > 0)
    }

    /// Insert a message, returning its row id, or `None` for a duplicate.
    pub async fn insert_message(&self, m: &crate::parse::Message) -> Result<Option<SignalRowId>> {
        insert_message(&mut *self.pool.acquire().await?, m).await
    }

    /// Whether a message from `sender` at `server_ts` is already archived: a
    /// re-delivered frame, whose attachments need no second download.
    pub async fn has_message(&self, sender: &str, server_ts: i64) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM messages WHERE sender_uuid = ? AND server_ts = ?",
        )
        .bind(sender)
        .bind(server_ts)
        .fetch_one(&self.pool)
        .await?
            > 0)
    }

    /// A new message and everything it carries, in one transaction: a message is
    /// never archived without its parts, since a re-delivery is a duplicate and
    /// adds none. `stored` holds where each preview picture and attachment, in
    /// the message's order, was written, if it was. `None` for a duplicate.
    pub async fn store_message(
        &self,
        m: &crate::parse::Message,
        stored: &StoredFiles,
    ) -> Result<Option<SignalRowId>> {
        let mut tx = self.pool.begin().await?;
        upsert_conversation(&mut tx, &m.thread_id).await?;
        let Some(id) = insert_message(&mut tx, m).await? else {
            return Ok(None);
        };
        insert_text_styles(&mut tx, id, &m.styles).await?;
        insert_mentions(&mut tx, id, &m.mentions).await?;
        for (position, p) in m.previews.iter().enumerate() {
            let path = stored.previews.get(position).cloned().flatten();
            insert_link_preview(&mut tx, id, position, p, path.as_deref()).await?;
        }
        for (i, a) in m.attachments.iter().enumerate() {
            let path = stored.attachments.get(i).cloned().flatten();
            insert_attachment(&mut tx, id, a, path.as_deref()).await?;
        }
        tx.commit().await?;
        Ok(Some(id))
    }

    /// Flag an archived message as deleted-for-everyone (content is kept).
    /// Returns the number of rows marked (0 if we never archived the original).
    pub async fn mark_deleted(&self, sender_uuid: &str, target_ts: i64) -> Result<u64> {
        let res = sqlx::query(
            "UPDATE messages SET deleted = 1, deleted_at = CURRENT_TIMESTAMP \
             WHERE sender_uuid = ? AND server_ts = ? AND deleted = 0",
        )
        .bind(sender_uuid)
        .bind(target_ts)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    /// Flag an archived original as edited (content kept; edits are separate rows).
    /// Returns rows marked (0 if we never archived the original).
    pub async fn mark_edited(&self, sender_uuid: &str, target_ts: i64) -> Result<u64> {
        mark_edited(&mut *self.pool.acquire().await?, sender_uuid, target_ts).await
    }

    /// Store an edited version as its own row, linked to the original via
    /// `edit_of_ts`, also when Signal named an earlier edit.
    pub async fn insert_edit(&self, e: &crate::parse::Edit) -> Result<Option<SignalRowId>> {
        insert_edit(&mut *self.pool.acquire().await?, e).await
    }

    /// An edit and everything it carries, in one transaction, as
    /// [`Self::store_message`] stores a message: the original flagged, the new
    /// version with its styles and mentions. Returns the originals flagged.
    pub async fn store_edit(&self, e: &crate::parse::Edit) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        upsert_conversation(&mut tx, &e.thread_id).await?;
        let flagged = mark_edited(&mut tx, &e.sender, e.target_ts).await?;
        if let Some(row) = insert_edit(&mut tx, e).await? {
            insert_text_styles(&mut tx, row, &e.styles).await?;
            insert_mentions(&mut tx, row, &e.mentions).await?;
        }
        tx.commit().await?;
        Ok(flagged)
    }

    /// Record a message row's styled runs.
    pub async fn insert_text_styles(
        &self,
        message_id: SignalRowId,
        styles: &[crate::parse::TextStyle],
    ) -> Result<()> {
        insert_text_styles(&mut *self.pool.acquire().await?, message_id, styles).await
    }

    /// Record who a message row's body names, and where.
    pub async fn insert_mentions(
        &self,
        message_id: SignalRowId,
        mentions: &[crate::parse::Mention],
    ) -> Result<()> {
        insert_mentions(&mut *self.pool.acquire().await?, message_id, mentions).await
    }

    /// Record one of a message row's link previews; `position` is its place in
    /// the order sent, and `image_path` where its picture was stored, if it was.
    pub async fn insert_link_preview(
        &self,
        message_id: SignalRowId,
        position: usize,
        p: &crate::parse::LinkPreview,
        image_path: Option<&str>,
    ) -> Result<()> {
        insert_link_preview(
            &mut *self.pool.acquire().await?,
            message_id,
            position,
            p,
            image_path,
        )
        .await
    }

    /// Previews whose picture is named but not stored: (preview id, attachment id).
    pub async fn preview_images_to_fetch(&self) -> Result<Vec<(SignalPreviewId, String)>> {
        Ok(sqlx::query_as(
            "SELECT id, image_id FROM signal_link_previews
              WHERE image_id IS NOT NULL AND image_path IS NULL",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn set_preview_image_path(&self, id: SignalPreviewId, path: &str) -> Result<()> {
        sqlx::query("UPDATE signal_link_previews SET image_path = ? WHERE id = ?")
            .bind(path)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Record one of a message row's attachments, and where its bytes were
    /// stored, if they were.
    pub async fn insert_attachment(
        &self,
        message_id: SignalRowId,
        a: &crate::parse::Attachment,
        stored_path: Option<&str>,
    ) -> Result<()> {
        insert_attachment(&mut *self.pool.acquire().await?, message_id, a, stored_path).await
    }

    pub async fn insert_reaction(&self, r: &crate::parse::Reaction) -> Result<()> {
        insert_reaction(&mut *self.pool.acquire().await?, r).await
    }

    /// A reaction and its conversation, in one transaction.
    pub async fn store_reaction(&self, r: &crate::parse::Reaction) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        upsert_conversation(&mut tx, &r.thread_id).await?;
        insert_reaction(&mut tx, r).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record a receipt, keeping the first observation's time. Returns how many
    /// rows were new.
    pub async fn record_signal_receipt(&self, receipt: &crate::parse::Receipt) -> Result<u64> {
        let mut written = 0;
        for target in &receipt.targets {
            written += sqlx::query(
                "INSERT IGNORE INTO signal_receipts
                    (target_ts, author_uuid, kind, when_ts)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(target)
            .bind(&receipt.author)
            .bind(receipt.kind.as_str())
            .bind(receipt.when_ts)
            .execute(&self.pool)
            .await?
            .rows_affected();
        }
        Ok(written)
    }

    /// Record one frame of a call's signalling. `event_ts` is in the key because
    /// a call can carry two frames of one kind, such as a hangup per device.
    pub async fn record_signal_call_event(&self, call: &crate::parse::CallEvent) -> Result<u64> {
        Ok(sqlx::query(
            "INSERT IGNORE INTO signal_call_events
                (call_id, peer_uuid, event, detail, device_id, event_ts)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(call.call_id)
        .bind(&call.peer)
        .bind(call.event.as_str())
        .bind(call.detail.as_deref())
        .bind(call.device_id)
        .bind(call.event_ts)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }
    /// Take the oldest queued Signal send, marking it `sending` first, so the send
    /// that follows happens at most once. One queued longer ago than
    /// `fresh_secs` is failed instead: the viewer that asked has stopped waiting.
    /// A quote is read from the archive here: Signal wants its author and text.
    pub async fn claim_signal_send(&self, fresh_secs: i64) -> Result<Option<SignalSend>> {
        sqlx::query(
            "UPDATE signal_outbox SET state = 'failed', done_at = CURRENT_TIMESTAMP,
                    note = 'expired before the ingester reached it'
              WHERE state = 'queued' AND queued_at < CURRENT_TIMESTAMP - INTERVAL ? SECOND",
        )
        .bind(fresh_secs)
        .execute(&self.pool)
        .await?;
        let next: Option<QueuedSignalSend> = sqlx::query_as(
            "SELECT o.id, o.thread_id, o.text, o.quote_ts, q.sender_uuid, q.body
                   FROM signal_outbox o
                   LEFT JOIN messages q
                          ON q.thread_id = o.thread_id AND q.server_ts = o.quote_ts
                         AND q.edit_of_ts IS NULL
                  WHERE o.state = 'queued' ORDER BY o.queued_at, o.id LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        let Some((id, thread, text, quote_ts, author, quoted)) = next else {
            return Ok(None);
        };
        // Conditional, so a viewer withdrawing it in between wins.
        let claimed = sqlx::query(
            "UPDATE signal_outbox SET state = 'sending' WHERE id = ? AND state = 'queued'",
        )
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if claimed != 1 {
            return Ok(None);
        }
        let Some(thread) = ThreadId::parse(&thread) else {
            self.record_signal_send_failed(id, "not a Signal conversation")
                .await?;
            return Ok(None);
        };
        let quote = match (quote_ts, author) {
            (None, _) => None,
            (Some(ts), Some(author)) => Some(SignalQuote {
                ts,
                author,
                text: quoted,
            }),
            (Some(_), None) => {
                self.record_signal_send_failed(id, "the message it answers is not in the archive")
                    .await?;
                return Ok(None);
            }
        };
        Ok(Some(SignalSend {
            id,
            thread,
            text,
            quote,
        }))
    }

    /// The send went out at Signal's `sent_ts`; `archived` says whether its row
    /// was written, and `note` who it did not reach.
    pub async fn record_signal_sent(
        &self,
        id: SignalSendId,
        sent_ts: i64,
        archived: bool,
        note: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE signal_outbox SET state = 'sent', sent_ts = ?, archived = ?, note = ?,
                    done_at = CURRENT_TIMESTAMP
              WHERE id = ? AND state = 'sending'",
        )
        .bind(sent_ts)
        .bind(archived)
        .bind(note.map(fit_note))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The send did not go out, or may not have.
    pub async fn record_signal_send_failed(&self, id: SignalSendId, note: &str) -> Result<()> {
        sqlx::query(
            "UPDATE signal_outbox SET state = 'failed', note = ?, done_at = CURRENT_TIMESTAMP
              WHERE id = ? AND state = 'sending'",
        )
        .bind(fit_note(note))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Sends a previous run claimed and never finished: whether Signal has them
    /// is unknown, so they are failed with that said, never retried.
    pub async fn abandon_interrupted_signal_sends(&self) -> Result<u64> {
        Ok(sqlx::query(
            "UPDATE signal_outbox SET state = 'failed', done_at = CURRENT_TIMESTAMP,
                    note = 'interrupted mid-send: it may or may not have gone; check Signal'
              WHERE state = 'sending'",
        )
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// This account's own uuid, as the sender of what it sent from the phone.
    /// `None` until one such message is archived.
    pub async fn own_uuid(&self) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT sender_uuid FROM messages WHERE is_outgoing = 1 ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Mark row `id` as sent by this app; see migration v65.
    pub async fn mark_sent_here(&self, id: SignalRowId) -> Result<()> {
        sqlx::query("UPDATE messages SET sent_here = 1 WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

// The writes a stored message is made of, on the caller's connection, so
// `Db::store_message` can make them one transaction.

async fn upsert_conversation(conn: &mut MySqlConnection, thread: &ThreadId) -> Result<()> {
    sqlx::query(
        "INSERT INTO conversations (thread_id, type) VALUES (?, ?)
         ON DUPLICATE KEY UPDATE updated_at = CURRENT_TIMESTAMP",
    )
    .bind(thread.to_string())
    .bind(thread.kind().as_str())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn insert_message(
    conn: &mut MySqlConnection,
    m: &crate::parse::Message,
) -> Result<Option<SignalRowId>> {
    let res = sqlx::query(
        "INSERT IGNORE INTO messages
            (thread_id, sender_uuid, server_ts, body, quote_target_ts, is_outgoing,
             server_received_ts, server_delivered_ts, expires_in_seconds,
             quote_author_uuid, quote_text, group_call_era,
             event, event_target_ts, event_target_author)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(m.thread_id.to_string())
    .bind(&m.sender)
    .bind(m.server_ts)
    .bind(m.body.as_deref())
    .bind(m.quote_target_ts)
    .bind(m.is_outgoing)
    .bind(m.server_received_ts)
    .bind(m.server_delivered_ts)
    .bind(m.expires_in_seconds)
    .bind(m.quote_author.as_deref())
    .bind(m.quote_text.as_deref())
    .bind(m.group_call.as_deref())
    .bind(m.event.as_ref().map(crate::parse::Event::as_str))
    .bind(m.event.as_ref().and_then(|e| e.target()).map(|(ts, _)| ts))
    .bind(m.event.as_ref().and_then(|e| e.target()).map(|(_, a)| a))
    .execute(&mut *conn)
    .await?;
    Ok((res.rows_affected() != 0).then(|| SignalRowId(res.last_insert_id())))
}

async fn insert_text_styles(
    conn: &mut MySqlConnection,
    message_id: SignalRowId,
    styles: &[crate::parse::TextStyle],
) -> Result<()> {
    for st in styles {
        sqlx::query(
            "INSERT IGNORE INTO signal_text_styles
                (message_id, style, start_utf16, length_utf16)
             VALUES (?, ?, ?, ?)",
        )
        .bind(message_id)
        .bind(&st.style)
        .bind(st.start_utf16)
        .bind(st.length_utf16)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn insert_mentions(
    conn: &mut MySqlConnection,
    message_id: SignalRowId,
    mentions: &[crate::parse::Mention],
) -> Result<()> {
    for x in mentions {
        sqlx::query(
            "INSERT IGNORE INTO signal_mentions (message_id, start_utf16, length_utf16, uuid)
             VALUES (?, ?, ?, ?)",
        )
        .bind(message_id)
        .bind(x.start_utf16)
        .bind(x.length_utf16)
        .bind(&x.uuid)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn insert_link_preview(
    conn: &mut MySqlConnection,
    message_id: SignalRowId,
    position: usize,
    p: &crate::parse::LinkPreview,
    image_path: Option<&str>,
) -> Result<()> {
    let image = p.image.as_ref();
    sqlx::query(
        "INSERT IGNORE INTO signal_link_previews
            (message_id, position, url, title, description,
             image_id, image_content_type, image_path)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(message_id)
    .bind(i32::try_from(position)?)
    .bind(&p.url)
    .bind(p.title.as_deref())
    .bind(p.description.as_deref())
    .bind(image.and_then(|i| i.id.as_deref()))
    .bind(image.and_then(|i| i.content_type.as_deref()))
    .bind(image_path)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn insert_attachment(
    conn: &mut MySqlConnection,
    message_id: SignalRowId,
    a: &crate::parse::Attachment,
    stored_path: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO attachments (message_id, content_type, file_name, size_bytes, stored_path)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(message_id)
    .bind(a.content_type.as_deref())
    .bind(a.file_name.as_deref())
    .bind(a.size)
    .bind(stored_path)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Where a message's files were written, in the message's own order; see
/// [`Db::store_message`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StoredFiles {
    pub previews: Vec<Option<String>>,
    pub attachments: Vec<Option<String>>,
}

/// An outbox row as `claim_signal_send` reads it: id, thread, text, the quoted
/// message's `server_ts`, and that message's author and text when archived.
type QueuedSignalSend = (
    SignalSendId,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
);

/// A send the ingester has claimed (`Db::claim_signal_send`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalSend {
    /// The `signal_outbox` row.
    pub id: SignalSendId,
    /// Where it goes: a thread the archive holds, never the reader's word.
    pub thread: ThreadId,
    pub text: String,
    pub quote: Option<SignalQuote>,
}

/// The message a send answers, as Signal's quote names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalQuote {
    pub ts: i64,
    pub author: String,
    pub text: Option<String>,
}

fn fit_note(note: &str) -> String {
    note.chars().take(255).collect()
}

// An edit's and a reaction's writes, on the caller's connection, so
// `Db::store_edit` and `Db::store_reaction` can make each one transaction.

/// The original an edit's target stands for: Signal can address an edit to
/// the edit before it, and every version is filed against the original, as
/// the viewer gathers them. The target itself when it is no edit, or unknown.
async fn edit_root(conn: &mut MySqlConnection, sender_uuid: &str, target_ts: i64) -> Result<i64> {
    let root: Option<i64> = sqlx::query_scalar(
        "SELECT edit_of_ts FROM messages
          WHERE sender_uuid = ? AND server_ts = ? AND edit_of_ts IS NOT NULL
          LIMIT 1",
    )
    .bind(sender_uuid)
    .bind(target_ts)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(root.unwrap_or(target_ts))
}

/// Flag an archived original as edited (content kept; edits are separate rows).
/// Returns rows marked (0 if we never archived the original).
async fn mark_edited(conn: &mut MySqlConnection, sender_uuid: &str, target_ts: i64) -> Result<u64> {
    let target_ts = edit_root(&mut *conn, sender_uuid, target_ts).await?;
    let res = sqlx::query(
        "UPDATE messages SET edited = 1 \
         WHERE sender_uuid = ? AND server_ts = ? AND edit_of_ts IS NULL",
    )
    .bind(sender_uuid)
    .bind(target_ts)
    .execute(&mut *conn)
    .await?;
    Ok(res.rows_affected())
}

/// Store an edited version as its own row, linked to the original via
/// `edit_of_ts`, also when Signal named an earlier edit (`edit_root`).
async fn insert_edit(
    conn: &mut MySqlConnection,
    e: &crate::parse::Edit,
) -> Result<Option<SignalRowId>> {
    let edit_of_ts = edit_root(&mut *conn, &e.sender, e.target_ts).await?;
    let res = sqlx::query(
        "INSERT IGNORE INTO messages \
            (thread_id, sender_uuid, server_ts, body, is_outgoing, edit_of_ts) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(e.thread_id.to_string())
    .bind(&e.sender)
    .bind(e.edit_ts)
    .bind(e.body.as_deref())
    .bind(e.is_outgoing)
    .bind(edit_of_ts)
    .execute(&mut *conn)
    .await?;
    Ok((res.rows_affected() != 0).then(|| SignalRowId(res.last_insert_id())))
}

async fn insert_reaction(conn: &mut MySqlConnection, r: &crate::parse::Reaction) -> Result<()> {
    sqlx::query(
        "INSERT IGNORE INTO reactions
            (thread_id, target_ts, author_uuid, emoji, reaction_ts, removed)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(r.thread_id.to_string())
    .bind(r.target_ts)
    .bind(&r.author)
    .bind(r.emoji.as_deref())
    .bind(r.reaction_ts)
    .bind(r.removed)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
