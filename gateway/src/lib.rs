//! Re-exports so integration tests in gateway/tests/ can reach
//! internal modules. The binary entry-point is still main.rs.

pub mod anchoring;
pub mod api_keys;
pub mod audio;
pub mod auth;
pub mod benchmark;
pub mod catalog;
pub mod collect;
pub mod config;
pub mod db;
pub mod error;
pub mod handlers;
pub mod identity;
pub mod ledger;
pub mod metrics;
pub mod model_metrics;
pub mod node_bench_record;
pub mod openrouter_doc;
pub mod pins;
pub mod probe;
pub mod providers;
pub mod registry;
pub mod relay_client;
pub mod router;
pub mod scheduler;
pub mod shadow;
pub mod solana;
pub mod sponsorships;
pub mod state;
