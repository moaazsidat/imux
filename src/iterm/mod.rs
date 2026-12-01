//! Talking to iTerm2: querying its windows/tabs/panes, reconstructing split
//! layouts, creating tabs and split panes via JXA (`osascript`), and setting
//! native tab titles via iTerm2's local API socket.

pub mod api;
pub mod client;
pub mod layout;
pub mod ls;

pub use client::Client;
