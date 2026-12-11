//! The seven views plus the transcript's player bar and AI summary panel.
//! Each view is a struct remounted when the view key changes (`ui::View::key`); its loads are view-owned `Task`s and its
//! actions go through `Tasks::spawn_op`.

pub mod ai_summary;
pub mod meetings;
pub mod people;
pub mod player_bar;
pub mod review;
pub mod search;
pub mod settings;
pub mod stats;
pub mod transcript;
