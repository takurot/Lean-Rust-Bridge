//! Runtime support for Lean-Rust-Bridge.
//!
//! Provides strict JSON parsing (rejecting duplicate object keys and invalid
//! integer encodings), JSON Lines v1 wire types, a timeout-bounded persistent
//! Lean oracle IPC client, and structured Lean `Audit` output classification.

pub mod audit;
pub mod cases;
pub mod collections;
pub mod coverage;
pub mod harness;
pub mod oracle;
pub mod protocol;
pub mod record;
pub mod strict_json;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
pub mod value;
