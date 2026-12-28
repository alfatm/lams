//! LAMS: Local-first Agent Memory Server.

pub mod access;
pub mod archive;
pub mod config;
pub mod engram;
pub mod error;
pub mod gate;
pub mod http;
mod injection;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod project;
pub mod rank;
mod secret;
pub mod store;
pub mod tools;
mod words;

pub use error::{Error, Result};
