//! # DisQL
//!
//! A SQL database that stores its data on a Discord server instead of on disk.
//!
//! - The **server category** is the database. Each **forum channel** in it is a table.
//! - Each **forum post** is a page of rows, and each **message** in it is one row, written as JSON.
//! - Queries run on a copy kept in memory, so reads are fast. Writes go to Discord and
//!   are spread over many pages (and bot tokens) at once, because Discord rate-limits each channel.
//! - It's a full SQL engine ([GlueSQL](https://github.com/gluesql/gluesql)): `JOIN`, `GROUP BY`,
//!   subqueries, transactions and more. DisQL adds triggers and stored procedures on top.
//!
//! Start with [`Disql::open`]. Pass it a [`discord::DiscordRemote`] for a real server, or a
//! [`mock::MockRemote`] to try things without Discord.

pub mod backup;
pub mod codec;
pub mod commands;
pub mod config;
pub mod crypto;
pub mod discord;
pub mod engine;
pub mod error;
pub mod export;
pub mod http;
pub mod import;
pub mod mock;
pub mod output;
pub mod params;
pub mod pg;
pub mod remote;
pub mod service;
pub mod settings;
pub mod setup;
pub mod storage;
pub mod sync;
pub mod update;

pub use engine::{Disql, ExportData, External, ExternalOutcome, OpenReport, Options, Session};
pub use error::{DisqlError, Result};
pub use output::{Output, render};
pub use remote::Remote;
pub use sync::SyncConfig;
