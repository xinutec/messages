//! Ids of their own types: a Telegram message number passed where a row id is
//! wanted compiles, runs, and touches the wrong message. Each is its column's
//! integer in SQL and a plain number on the wire.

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
    /// A Telegram peer, normalised: a user, a group or a channel, in one id space
    /// (`telegram::map::PeerSpace` says which), so a group sender and the DM with
    /// them share an id. `telegram_conversations.id`.
    TgPeerId(i64)
);

id_type!(
    /// A message's number inside its Telegram conversation (`msg_id`): unique
    /// only with the conversation's [`TgPeerId`].
    TgMsgId(i32)
);

id_type!(
    /// A `telegram_messages` row.
    TgRowId(i64)
);

id_type!(
    /// A queued Telegram send (`telegram_outbox.id`).
    TgSendId(i64)
);

id_type!(
    /// A Telegram document: a custom emoji's picture.
    TgDocumentId(i64)
);

id_type!(
    /// A Telegram call.
    TgCallId(i64)
);

id_type!(
    /// A Telegram album: the messages sent as one group.
    TgAlbumId(i64)
);

id_type!(
    /// A Signal message row (`messages.id`).
    SignalRowId(u64)
);

id_type!(
    /// A queued Signal send (`signal_outbox.id`).
    SignalSendId(i64)
);

id_type!(
    /// A Signal link preview (`signal_link_previews.id`).
    SignalPreviewId(i64)
);

id_type!(
    /// A Signal call, across its signalling frames.
    SignalCallId(i64)
);

id_type!(
    /// One of an account's Signal devices, as an envelope names its sender's.
    SignalDeviceId(i64)
);

id_type!(
    /// An IRC conversation (`irc_conversations.id`).
    IrcConversationId(u64)
);
