//! Pure parsing of signal-cli-rest-api receive frames into archive actions.
//!
//! No I/O: a `serde_json::Value` frame becomes a `Parsed` describing what to
//! write, which `main.rs` executes.

use crate::ids::{SignalCallId, SignalDeviceId};
use serde_json::Value;

/// Which kind of conversation a message belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadKind {
    Dm,
    Group,
}

impl ThreadKind {
    /// The value stored in the `conversations.type` ENUM.
    pub fn as_str(self) -> &'static str {
        match self {
            ThreadKind::Dm => "dm",
            ThreadKind::Group => "group",
        }
    }
}

/// A conversation identity. A DM carries the other party's id (ACI UUID or
/// E.164); a group carries its group id. `Display` gives the stored
/// `dm:`/`group:` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadId {
    Dm(String),
    Group(String),
}

impl ThreadId {
    /// The stored key back, as `Display` writes it.
    pub fn parse(key: &str) -> Option<ThreadId> {
        if let Some(id) = key.strip_prefix("dm:") {
            return Some(ThreadId::Dm(id.to_string()));
        }
        key.strip_prefix("group:")
            .map(|id| ThreadId::Group(id.to_string()))
    }

    pub fn kind(&self) -> ThreadKind {
        match self {
            ThreadId::Dm(_) => ThreadKind::Dm,
            ThreadId::Group(_) => ThreadKind::Group,
        }
    }
}

impl std::fmt::Display for ThreadId {
    /// The stored key in `conversations.thread_id` / `messages.thread_id`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ThreadId::Dm(id) => write!(f, "dm:{id}"),
            ThreadId::Group(id) => write!(f, "group:{id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub uuid: String,
    pub phone: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub id: Option<String>,
    pub content_type: Option<String>,
    pub file_name: Option<String>,
    pub size: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub thread_id: ThreadId,
    pub sender: String,
    /// `envelope.timestamp`: the sending device's clock, and the message's
    /// identity.
    pub server_ts: i64,
    /// When Signal's server received it.
    pub server_received_ts: Option<i64>,
    /// When Signal's server delivered it to this device.
    pub server_delivered_ts: Option<i64>,
    /// The disappearing-message timer. `None` means the frame carried none;
    /// `Some(0)` means it was turned off.
    pub expires_in_seconds: Option<i32>,
    pub body: Option<String>,
    pub quote_target_ts: Option<i64>,
    /// Who the quoted message was from, as the quote names them.
    pub quote_author: Option<String>,
    /// The quoted message's text as the quote carries it, for a target the
    /// archive does not hold.
    pub quote_text: Option<String>,
    pub is_outgoing: bool,
    pub attachments: Vec<Attachment>,
    pub styles: Vec<TextStyle>,
    pub mentions: Vec<Mention>,
    pub previews: Vec<LinkPreview>,
    /// The call a `groupCallUpdate` announces: its `eraId`, shared by every
    /// update of one call. The message then has no text of its own.
    pub group_call: Option<String>,
    /// What a message with no words of its own did instead.
    pub event: Option<Event>,
}

/// A message that is an act rather than words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Pinned the message `target_ts` from `author` to the conversation.
    Pin { target_ts: i64, author: String },
    /// Took that pin back.
    Unpin { target_ts: i64, author: String },
    /// The sender's app handing over the key to their name and picture; the
    /// chat shows nothing for it.
    ProfileKey,
}

impl Event {
    /// The `messages.event` value.
    pub fn as_str(&self) -> &'static str {
        match self {
            Event::Pin { .. } => "pin",
            Event::Unpin { .. } => "unpin",
            Event::ProfileKey => "profile_key",
        }
    }

    /// The pinned message, as its timestamp and author.
    pub fn target(&self) -> Option<(i64, &str)> {
        match self {
            Event::Pin { target_ts, author } | Event::Unpin { target_ts, author } => {
                Some((*target_ts, author))
            }
            Event::ProfileKey => None,
        }
    }
}

/// A pin or unpin's target, from its `targetSentTimestamp` and author.
fn pin_target(p: &Value) -> Option<(i64, String)> {
    let ts = int(p, "targetSentTimestamp")?;
    let author = id_of(p.get("targetAuthorUuid"), p.get("targetAuthor"));
    (!author.is_empty()).then_some((ts, author))
}

/// What a data message did instead of saying something, if it did.
fn event(msg: &Value) -> Option<Event> {
    if let Some((target_ts, author)) = msg.get("pinMessage").and_then(pin_target) {
        return Some(Event::Pin { target_ts, author });
    }
    if let Some((target_ts, author)) = msg.get("unpinMessage").and_then(pin_target) {
        return Some(Event::Unpin { target_ts, author });
    }
    let said_nothing = msg.get("message").and_then(Value::as_str).is_none()
        && msg
            .get("attachments")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        && msg.get("sticker").is_none();
    (said_nothing && msg.get("isProfileKeyUpdate").and_then(Value::as_bool) == Some(true))
        .then_some(Event::ProfileKey)
}

/// A link preview the sender's app attached. Empty strings are absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkPreview {
    pub url: String,
    pub title: Option<String>,
    pub description: Option<String>,
    /// The picture the sender's app fetched for it.
    pub image: Option<Attachment>,
}

fn attachment(a: &Value) -> Attachment {
    let text = |k: &str| a.get(k).and_then(Value::as_str).map(str::to_string);
    Attachment {
        id: text("id"),
        content_type: text("contentType"),
        file_name: text("filename"),
        size: int(a, "size"),
    }
}

fn link_previews(msg: &Value) -> Vec<LinkPreview> {
    let text = |p: &Value, k: &str| {
        p.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    msg.get("previews")
        .and_then(Value::as_array)
        .map(|ps| {
            ps.iter()
                .filter_map(|p| {
                    Some(LinkPreview {
                        url: text(p, "url")?,
                        title: text(p, "title"),
                        description: text(p, "description"),
                        image: p.get("image").filter(|i| i.is_object()).map(attachment),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One styled run of a message body, as Signal sends it: `style` is Signal's
/// own name (`BOLD`, `ITALIC`, `STRIKETHROUGH`, `MONOSPACE`, `SPOILER`), and the
/// positions are UTF-16 code units. Runs may overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextStyle {
    pub style: String,
    pub start_utf16: i32,
    pub length_utf16: i32,
}

/// Someone named in a message body: the U+FFFC standing for them, in UTF-16
/// code units, and their uuid. Signal's `name` is the number, so it is dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub start_utf16: i32,
    pub length_utf16: i32,
    pub uuid: String,
}

/// A payload's `textStyles`, dropping any run that lacks a field or has a
/// negative position.
fn text_styles(msg: &Value) -> Vec<TextStyle> {
    msg.get("textStyles")
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter_map(|r| {
                    Some(TextStyle {
                        style: r.get("style")?.as_str()?.to_string(),
                        start_utf16: position(r, "start")?,
                        length_utf16: position(r, "length")?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A run's UTF-16 position field, when present and not negative.
fn position(r: &Value, key: &str) -> Option<i32> {
    i32::try_from(int(r, key)?).ok().filter(|n| *n >= 0)
}

/// A payload's `mentions`, dropping any without a uuid or with a negative position.
fn mentions(msg: &Value) -> Vec<Mention> {
    msg.get("mentions")
        .and_then(Value::as_array)
        .map(|ms| {
            ms.iter()
                .filter_map(|r| {
                    Some(Mention {
                        start_utf16: position(r, "start")?,
                        length_utf16: position(r, "length")?,
                        uuid: r
                            .get("uuid")?
                            .as_str()
                            .filter(|u| !u.is_empty())?
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub thread_id: ThreadId,
    pub target_ts: i64,
    pub author: String,
    pub emoji: Option<String>,
    pub reaction_ts: i64,
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub thread_id: ThreadId,
    pub sender: String,
    /// When the edit was made: this version's timestamp.
    pub edit_ts: i64,
    /// The edited original's `server_ts`.
    pub target_ts: i64,
    pub body: Option<String>,
    pub is_outgoing: bool,
    pub styles: Vec<TextStyle>,
    pub mentions: Vec<Mention>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    // Boxed: a message is far larger than any other action.
    Message(Box<Message>),
    Reaction(Reaction),
    Edit(Edit),
    Delete {
        sender: String,
        target_ts: i64,
    },
    /// Delivery, read or viewed; see migration v40.
    Receipt(Receipt),
    /// One WebRTC signalling frame of a call.
    Call(CallEvent),
    Skip,
}

/// Delivery, read or viewed, for one or more messages at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Who acknowledged; us, for `syncMessage.readMessages`.
    pub author: String,
    pub kind: ReceiptKind,
    /// Signal's own `when`, in milliseconds.
    pub when_ts: i64,
    /// Every message this receipt acknowledges.
    pub targets: Vec<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptKind {
    Delivery,
    Read,
    Viewed,
}

impl ReceiptKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ReceiptKind::Delivery => "delivery",
            ReceiptKind::Read => "read",
            ReceiptKind::Viewed => "viewed",
        }
    }
}

/// One frame of a call's signalling, uninterpreted; see migration v38.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallEvent {
    pub call_id: SignalCallId,
    /// The other party. A call has no thread of its own.
    pub peer: String,
    pub event: CallEventKind,
    /// `audio` or `video` on an offer; the hangup's reason on a hangup.
    pub detail: Option<String>,
    pub device_id: Option<SignalDeviceId>,
    /// The envelope's timestamp, in milliseconds.
    pub event_ts: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEventKind {
    Offer,
    Answer,
    Busy,
    Hangup,
}

impl CallEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CallEventKind::Offer => "offer",
            CallEventKind::Answer => "answer",
            CallEventKind::Busy => "busy",
            CallEventKind::Hangup => "hangup",
        }
    }
}

/// The full outcome of parsing one frame: the primary action, plus optional
/// enrichment (contact to upsert / DM thread name) that the dispatcher applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub action: Action,
    pub contact: Option<Contact>,
    pub dm_name: Option<(ThreadId, String)>,
}

impl Parsed {
    /// An action with nothing to learn about a contact.
    fn only(action: Action) -> Self {
        Parsed {
            action,
            contact: None,
            dm_name: None,
        }
    }

    fn skip() -> Self {
        Self::only(Action::Skip)
    }
}

/// A frame's or payload's integer field.
fn int(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(Value::as_i64)
}

/// Who an envelope is from: us, for a sync or a receipt of ours.
fn source_of(env: &Value) -> String {
    id_of(env.get("sourceUuid"), env.get("source"))
}

/// Prefer the stable ACI UUID; fall back to the E.164 number, then "unknown".
pub fn id_of(uuid: Option<&Value>, fallback: Option<&Value>) -> String {
    uuid.and_then(Value::as_str)
        .or_else(|| fallback.and_then(Value::as_str))
        .unwrap_or("unknown")
        .to_string()
}

/// The sender of an incoming envelope, as a contact to upsert, and the name to
/// give their DM when `payload` is not a group message.
fn sender_contact(
    env: &Value,
    sender: &str,
    payload: &Value,
) -> (Contact, Option<(ThreadId, String)>) {
    let name = env.get("sourceName").and_then(Value::as_str);
    let contact = Contact {
        uuid: sender.to_string(),
        phone: env
            .get("sourceNumber")
            .and_then(Value::as_str)
            .map(str::to_string),
        name: name.map(str::to_string),
    };
    let dm_name = match (payload.get("groupInfo"), name) {
        (None, Some(n)) => Some((ThreadId::Dm(sender.to_string()), n.to_string())),
        _ => None,
    };
    (contact, dm_name)
}

/// A message belongs to its `groupInfo.groupId` group if present, else the DM
/// with `dm_peer` (the other party for incoming, the destination for outgoing).
fn thread_of(msg: &Value, dm_peer: &str) -> ThreadId {
    match msg
        .get("groupInfo")
        .and_then(|g| g.get("groupId"))
        .and_then(Value::as_str)
    {
        Some(gid) => ThreadId::Group(gid.to_string()),
        None => ThreadId::Dm(dm_peer.to_string()),
    }
}

/// The Signal server's two timestamps from the envelope, which no sender can set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerTimes {
    pub received: Option<i64>,
    pub delivered: Option<i64>,
}

impl ServerTimes {
    fn of(env: &Value) -> Self {
        ServerTimes {
            received: int(env, "serverReceivedTimestamp"),
            delivered: int(env, "serverDeliveredTimestamp"),
        }
    }
}

/// Turn the message payload (dataMessage or sentMessage — same shape) into an
/// Action: a delete request, a reaction, or a stored message.
fn payload_action(
    msg: &Value,
    sender: &str,
    ts: i64,
    is_outgoing: bool,
    dm_peer: &str,
    times: ServerTimes,
) -> Action {
    let thread_id = thread_of(msg, dm_peer);

    if let Some(rd) = msg.get("remoteDelete") {
        if let Some(target) = rd
            .get("targetSentTimestamp")
            .or_else(|| rd.get("timestamp"))
            .and_then(Value::as_i64)
        {
            return Action::Delete {
                sender: sender.to_string(),
                target_ts: target,
            };
        }
        return Action::Skip;
    }

    if let Some(reaction) = msg.get("reaction") {
        if let Some(target) = int(reaction, "targetSentTimestamp") {
            return Action::Reaction(Reaction {
                thread_id,
                target_ts: target,
                author: sender.to_string(),
                emoji: reaction
                    .get("emoji")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                reaction_ts: ts,
                removed: reaction
                    .get("isRemove")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        return Action::Skip;
    }

    let body = match msg.get("message").and_then(Value::as_str) {
        Some(t) => Some(t.to_string()),
        // signal-cli's `JsonSticker` is `(packId, stickerId)`; it has no emoji.
        None if msg.get("sticker").is_some() => {
            let sticker = msg.get("sticker");
            let pack = sticker
                .and_then(|s| s.get("packId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let id = sticker
                .and_then(|s| s.get("stickerId"))
                .and_then(Value::as_i64);
            Some(match (pack, id) {
                ("", None) => "[sticker]".to_string(),
                (p, Some(i)) => format!("[sticker {p}#{i}]"),
                (p, None) => format!("[sticker {p}]"),
            })
        }
        None => None,
    };
    let quote_obj = msg.get("quote");
    let quote = quote_obj.and_then(|q| q.get("id")).and_then(Value::as_i64);
    let quote_author = quote_obj
        .filter(|q| q.get("authorUuid").is_some() || q.get("author").is_some())
        .map(|q| id_of(q.get("authorUuid"), q.get("author")));
    let quote_text = quote_obj
        .and_then(|q| q.get("text"))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let attachments = msg
        .get("attachments")
        .and_then(Value::as_array)
        .map(|atts| atts.iter().map(attachment).collect())
        .unwrap_or_default();

    Action::Message(Box::new(Message {
        thread_id,
        sender: sender.to_string(),
        server_ts: ts,
        server_received_ts: times.received,
        server_delivered_ts: times.delivered,
        expires_in_seconds: int(msg, "expiresInSeconds").and_then(|n| i32::try_from(n).ok()),
        body,
        quote_target_ts: quote,
        quote_author,
        quote_text,
        is_outgoing,
        attachments,
        styles: text_styles(msg),
        mentions: mentions(msg),
        previews: link_previews(msg),
        group_call: msg
            .get("groupCallUpdate")
            .and_then(|g| g.get("eraId"))
            .and_then(Value::as_str)
            .map(str::to_string),
        event: event(msg),
    }))
}

/// Build an Edit action from an edit's inner dataMessage (same shape as a
/// normal message payload — has `message`, `groupInfo`, …).
fn edit_action(
    inner: &Value,
    sender: &str,
    edit_ts: i64,
    target_ts: i64,
    is_outgoing: bool,
    dm_peer: &str,
) -> Action {
    let thread_id = thread_of(inner, dm_peer);
    Action::Edit(Edit {
        thread_id,
        sender: sender.to_string(),
        edit_ts,
        target_ts,
        body: inner
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        is_outgoing,
        styles: text_styles(inner),
        mentions: mentions(inner),
    })
}

/// Parse one received frame. Accepts both the unwrapped `{"envelope": {...}}`
/// shape and a JSON-RPC `{"params": {"envelope": {...}}}` notification.
pub fn parse_frame(frame: &Value) -> Parsed {
    let Some(env) = frame
        .get("envelope")
        .or_else(|| frame.get("params").and_then(|p| p.get("envelope")))
    else {
        return Parsed::skip();
    };

    // Incoming edit ("edit for everyone"): editMessage wraps the new content.
    if let Some(edit) = env.get("editMessage") {
        let Some(inner) = edit.get("dataMessage") else {
            return Parsed::skip();
        };
        let sender = source_of(env);
        let Some(edit_ts) = int(env, "timestamp").or_else(|| int(inner, "timestamp")) else {
            return Parsed::skip();
        };
        let Some(target) = int(edit, "targetSentTimestamp") else {
            return Parsed::skip();
        };
        let (contact, dm_name) = sender_contact(env, &sender, inner);
        return Parsed {
            action: edit_action(inner, &sender, edit_ts, target, false, &sender),
            contact: Some(contact),
            dm_name,
        };
    }

    // Outgoing edit, synced from another of our devices.
    if let Some(sync) = env.get("syncMessage") {
        let sent = sync.get("sentMessage");
        if let Some(edit) = sync
            .get("editMessage")
            .or_else(|| sent.and_then(|s| s.get("editMessage")))
        {
            if let Some(inner) = edit.get("dataMessage") {
                let sender = source_of(env);
                let Some(edit_ts) = sent
                    .and_then(|s| int(s, "timestamp"))
                    .or_else(|| int(inner, "timestamp"))
                else {
                    return Parsed::skip();
                };
                let Some(target) = int(edit, "targetSentTimestamp") else {
                    return Parsed::skip();
                };
                let dest = id_of(
                    sent.and_then(|s| s.get("destinationUuid")),
                    sent.and_then(|s| s.get("destination")),
                );
                let action = edit_action(inner, &sender, edit_ts, target, true, &dest);
                return Parsed::only(action);
            }
            return Parsed::skip();
        }
    }

    if let Some(dm) = env.get("dataMessage") {
        let sender = source_of(env);
        let Some(ts) = int(env, "timestamp").or_else(|| int(dm, "timestamp")) else {
            return Parsed::skip();
        };
        let (contact, dm_name) = sender_contact(env, &sender, dm);
        let action = payload_action(dm, &sender, ts, false, &sender, ServerTimes::of(env));
        // A delete names no thread.
        let dm_name =
            dm_name.filter(|_| matches!(action, Action::Message(_) | Action::Reaction(_)));
        return Parsed {
            action,
            contact: Some(contact),
            dm_name,
        };
    }

    // Our own reads, synced from another device, arrive inside `syncMessage`.
    if let Some(reads) = env
        .get("syncMessage")
        .and_then(|s| s.get("readMessages"))
        .and_then(Value::as_array)
        && !reads.is_empty()
    {
        let me = source_of(env);
        let targets: Vec<i64> = reads.iter().filter_map(|r| int(r, "timestamp")).collect();
        if !targets.is_empty() {
            return Parsed::only(Action::Receipt(Receipt {
                author: me,
                kind: ReceiptKind::Read,
                // A sync read has no `when`; the envelope's clock is closest.
                when_ts: int(env, "timestamp").unwrap_or(0),
                targets,
            }));
        }
    }

    if let Some(receipt) = env.get("receiptMessage") {
        let targets: Vec<i64> = receipt
            .get("timestamps")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        // The flags can co-occur; keep the strongest.
        let flag = |k: &str| receipt.get(k).and_then(Value::as_bool).unwrap_or(false);
        let kind = if flag("isViewed") {
            Some(ReceiptKind::Viewed)
        } else if flag("isRead") {
            Some(ReceiptKind::Read)
        } else if flag("isDelivery") {
            Some(ReceiptKind::Delivery)
        } else {
            None
        };
        if let Some(kind) = kind
            && !targets.is_empty()
        {
            return Parsed::only(Action::Receipt(Receipt {
                author: source_of(env),
                kind,
                when_ts: int(receipt, "when")
                    .or_else(|| int(env, "timestamp"))
                    .unwrap_or(0),
                targets,
            }));
        }
        return Parsed::skip();
    }

    if let Some(call) = env.get("callMessage") {
        let peer = source_of(env);
        let event_ts = int(env, "timestamp").unwrap_or(0);
        // Not `iceUpdateMessages`: opaque transport, many per call.
        let found = [
            ("offerMessage", CallEventKind::Offer),
            ("answerMessage", CallEventKind::Answer),
            ("busyMessage", CallEventKind::Busy),
            ("hangupMessage", CallEventKind::Hangup),
        ]
        .into_iter()
        .find_map(|(key, kind)| call.get(key).map(|v| (kind, v)));
        if let Some((event, body)) = found
            && let Some(call_id) = int(body, "id")
        {
            return Parsed::only(Action::Call(CallEvent {
                call_id: SignalCallId(call_id),
                peer,
                event,
                detail: body.get("type").and_then(Value::as_str).map(str::to_string),
                device_id: int(body, "deviceId").map(SignalDeviceId),
                event_ts,
            }));
        }
        return Parsed::skip();
    }

    if let Some(sent) = env.get("syncMessage").and_then(|s| s.get("sentMessage")) {
        let sender = source_of(env); // ourselves
        let Some(ts) = int(sent, "timestamp") else {
            return Parsed::skip();
        };
        let dest = id_of(sent.get("destinationUuid"), sent.get("destination"));
        let action = payload_action(sent, &sender, ts, true, &dest, ServerTimes::of(env));
        return Parsed::only(action);
    }

    Parsed::skip()
}

/// The display name Signal itself would show for a contact, by signal-cli's
/// `ManagerImpl.getContactOrProfileName` at v0.14.7:
///
/// ```text
/// final var nickname = contact.getDisplayNickname();
/// if (!Util.isEmpty(nickname)) return nickname;
/// if (!Util.isEmpty(contact.getName())) return contact.getName();
/// return profile.getDisplayName();
/// ```
///
/// `getDisplayNickname` and `getName` are each `given + " " + family`, or
/// whichever half is non-empty.
///
/// Applied to `/v1/contacts`, which sends the fields rather than the result.
pub fn display_name_of(c: &Value) -> Option<String> {
    let joined = |obj: Option<&Value>, given: &str, family: &str| -> Option<String> {
        let obj = obj?;
        let part = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        match (part(given), part(family)) {
            (Some(g), Some(f)) => Some(format!("{g} {f}")),
            (Some(g), None) => Some(g.to_string()),
            (None, Some(f)) => Some(f.to_string()),
            (None, None) => None,
        }
    };
    let flat = |k: &str| {
        c.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let nick = c.get("nickname");
    // The single-field form first, as `getDisplayNickname` does.
    nick.and_then(|n| {
        n.get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
    .or_else(|| joined(nick, "given_name", "family_name"))
    .or_else(|| flat("name"))
    .or_else(|| joined(Some(c), "given_name", "family_name"))
    .or_else(|| joined(c.get("profile"), "given_name", "lastname"))
}
