//! brownout watches a UPS and shuts down the hosts that the UPS powers before the battery runs out.
//!
//! `docs/design.md` describes how the parts fit together.

pub mod client;
pub mod config;
pub mod driver;
pub mod grpc;
pub mod model;
pub mod mqtt;
pub mod policy;
pub mod server;
pub mod shutdown;
pub mod telemetry;
