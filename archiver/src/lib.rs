//! signal-archiver library: pure parsing (`parse` for Signal frames,
//! `telegram::map` for Telegram; irssi autologs are the `irclog` crate) and the
//! MariaDB store (`db`), and what a Signal send asks and answers (`send`). The
//! binaries connect these to their feeds.

pub mod attach;
pub mod db;
pub mod http;
pub mod ids;
pub mod parse;
pub mod send;
pub mod telegram;
