//! The gRPC API that the server provides to clients and to the CLI.

pub mod client;
pub mod convert;
pub mod listen;
pub mod permissions;
pub mod service;

/// The types that `tonic` generates from `proto/brownout/v1/brownout.proto`.
#[allow(clippy::pedantic)]
pub mod proto {
    tonic::include_proto!("brownout.v1");
}
