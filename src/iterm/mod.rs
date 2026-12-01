//! Talking to iTerm2: querying its windows/tabs/panes, reconstructing split
//! layouts, and creating tabs and split panes via JXA (`osascript`).

pub mod client;
pub mod layout;
pub mod ls;

pub use client::Client;
