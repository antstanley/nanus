//! # nanus-http3
//!
//! HTTP/3 over QUIC streaming transport and same-origin `Alt-Svc` discovery for
//! `nanus` model adapters.
//!
//! Built directly on `quinn` + `h3` + `h3-quinn` + `rustls` (with `aws-lc-rs` and
//! `rustls-platform-verifier`), so the workspace stays on stable Rust with zero
//! `unsafe` code and no unstable `reqwest` `cfg` flags.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![allow(unreachable_pub)]
#![allow(
    clippy::unwrap_or_default,
    clippy::manual_unwrap_or,
    clippy::manual_unwrap_or_default
)]

mod alt_svc;
mod client;
mod error;
mod tls;

#[cfg(feature = "test-server")]
pub mod test_server;

pub use alt_svc::{AltSvcCache, AltSvcDirective, Origin, parse_alt_svc_h3};
pub use client::{ByteStream, DispatchPlan, Http3Client, Http3Response};
pub use error::Http3Error;
