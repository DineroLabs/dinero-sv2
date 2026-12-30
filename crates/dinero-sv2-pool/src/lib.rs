//! Library surface for `dinero-sv2-pool`.
//!
//! The crate primarily exists as a binary (`main.rs`); the lib target
//! is only here so integration tests and other crates can reuse the
//! pool's JSON-RPC client, block assembly, target math, and share
//! accounting without duplicating them.

pub mod accounting;
pub mod backend;
pub mod bans;
pub mod block;
pub mod dedup;
pub mod extranonce;
pub mod fee;
pub mod job_generation;
pub mod journal;
pub mod mapper;
pub mod mempool;
pub mod ops;
pub mod pace;
pub mod payout;
pub mod rpc;
pub mod shared_template;
pub mod split;
pub mod stats;
pub mod supervisor;
pub mod target;

pub mod orchard;
