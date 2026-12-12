//! messages — the viewer's backend, over the Signal, Google Chat, IRC and
//! Telegram archive in the `signal` MariaDB.
//!
//! ⚠ It can send on IRC, Telegram and Signal, as the user, to other people;
//! [`irc_send`], [`telegram_send`] and [`signal_send`] say what bounds that.

pub mod archive;
pub mod avatars;
pub mod config;
pub mod db;
pub mod error;
pub mod http;
pub mod ids;
pub mod irc_send;
pub mod link_fetch;
pub mod link_image;
pub mod nextcloud;
pub mod notify;
pub mod outbox;
pub mod pending_login;
pub mod routes;
pub mod session;
pub mod signal_send;
pub mod state;
pub mod telegram_send;
pub mod transcribe;
