//! Node.js conversion primitives used by generated addon wrappers.
//!
//! Values cross as they cross the Wasm module, so one generated JavaScript
//! package serves both: scalars directly through Node-API, compound Serde
//! values through the shared binary wire codec (`js_wire`), bytes and buffers
//! as plain typed arrays, and Arrow values as binary metadata and raw column
//! buffers (`arrow`).
//! Failures are the same JavaScript exceptions: an untyped
//! failure is an `Error`, a `TypeError` when an argument has the wrong shape,
//! or a `RangeError` when it breaks a field rule, and a typed contract error
//! is a plain payload object that the wrapper turns into its error class.

#[cfg(feature = "arrow-api")]
mod arrow;
mod boundary;

#[cfg(feature = "arrow-api")]
pub use arrow::{arrow_from_host, arrow_to_host};
pub use boundary::*;
