//! Ids of their own types, so one kind cannot be passed where another is meant.
//! The archiver declares its own: this crate reads the tables it writes and
//! does not link it. Each is its column's integer in SQL and a plain number on
//! the wire, except where a field says otherwise.

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident($int:ty)) => {
        $(#[$doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash,
            sqlx::Type, serde::Serialize, serde::Deserialize,
        )]
        #[sqlx(transparent)]
        pub struct $name(pub $int);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

id_type!(
    /// A message, attachment or reply target as the API names it: its origin's
    /// row id, unique only with the origin the route names. Sent as text.
    ApiId(i64)
);

id_type!(
    /// A Telegram peer as the archiver normalises it (`telegram_conversations.id`).
    TgPeerId(i64)
);

id_type!(
    /// A `telegram_messages` row.
    TgRowId(i64)
);

id_type!(
    /// A Signal message row (`messages.id`).
    SignalRowId(i64)
);

id_type!(
    /// A queued Telegram send (`telegram_outbox.id`).
    TgSendId(i64)
);

id_type!(
    /// A queued Signal send (`signal_outbox.id`).
    SignalSendId(i64)
);

id_type!(
    /// A Signal attachment (`attachments.id`).
    SignalAttachmentId(i64)
);

id_type!(
    /// A Signal link preview (`signal_link_previews.id`).
    SignalPreviewId(i64)
);

id_type!(
    /// A Google Chat attachment (`gchat_attachments.id`).
    GchatAttachmentId(i64)
);

id_type!(
    /// A transcription job (`transcripts.id`), as recall's runner leases it.
    TranscriptId(i64)
);
