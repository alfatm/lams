//! LAMS: Local-first Agent Memory Server.

pub mod error;
pub mod gate;
pub mod memory;
pub mod project;
mod secret;
pub mod store;

pub use error::{Error, Result};
