//! General MCP sessions, independent of the private memory and browser clients.
pub(crate) mod boundary;
mod client;
mod protocol;
mod schema;
pub(crate) mod transport;
pub use boundary::{Approval, Scope};
pub use client::*;
pub use schema::{JsonSchemaSpec, validate_arguments};
pub use transport::*;
#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;
