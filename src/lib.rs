macro_rules! eprintln {
    ($($arg:tt)*) => {
        if !crate::config::hosted_worker() {
            std::eprintln!($($arg)*);
        }
    };
}

pub mod auth;
pub mod cli;
pub mod config;
pub mod error;
pub mod gateway;
pub mod hosted;
pub mod hosted_update;
pub mod httptrace;
pub mod instances;
pub mod invoke;
pub mod mcp;
pub mod news;
pub mod node;
mod outbound;
pub mod providers;
pub mod proxy;
pub mod remote;
pub mod router;
pub mod secrets;
pub(crate) mod skills;
pub mod ui;
pub mod update;
pub mod usage;
pub mod web;

pub use error::{Error, Result};

pub fn log_event_enabled(metadata: &tracing::Metadata<'_>) -> bool {
    !(metadata.target() == "rmcp" || metadata.target().starts_with("rmcp::"))
        || *metadata.level() <= tracing::Level::INFO
}
