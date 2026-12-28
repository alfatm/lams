//! LAMS: Local-first Agent Memory Server.

pub mod access;
pub mod archive;
pub mod engram;
pub mod error;
pub mod gate;
mod injection;
pub mod memory;
pub mod model;
pub mod project;
pub mod rank;
mod secret;
pub mod store;
mod words;

pub use error::{Error, Result};
