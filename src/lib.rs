//! LAMS: Local-first Agent Memory Server.

pub mod access;
pub mod archive;
pub mod config;
pub mod connect;
pub mod engram;
pub mod error;
pub mod gate;
pub mod hook;
pub mod http;
mod injection;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod operate;
pub mod peer;
pub mod project;
pub mod rank;
mod secret;
pub mod store;
pub mod sync;
pub mod tools;
mod words;

pub use error::{Error, Result};
