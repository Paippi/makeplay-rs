//! # makeplay
//!
//! Keep a video library playable on your devices. For every video and every configured
//! device profile, makeplay asks [canplay](https://github.com/Paippi/canplay-rs) whether the
//! device plays it as it is, links the file if it does, and converts it with FFmpeg if it
//! doesn't, re-encoding only the streams that need it.

pub mod analyze;
pub mod config;
pub mod coordinator;
pub mod embed;
pub mod fonts;
pub mod fontstore;
pub mod history;
pub mod job;
pub mod library;
pub mod pool;
pub mod priority;
pub mod prune;
pub mod queue;
pub mod report;
pub mod run;
pub mod selfupdate;
pub mod status;
pub mod watch;
pub mod worker;
