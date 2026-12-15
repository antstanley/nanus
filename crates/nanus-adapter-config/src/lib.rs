//! # nanus-adapter-config
//!
//! The configuration adapter: one schema, one TOML file, one precedence order.
//!
//! ## Precedence
//!
//! [`NanusConfig::load`] resolves its source in this order, first match winning:
//!
//! | Level | Source | Notes |
//! |---|---|---|
//! | 1 | the explicit path argument | `None` falls through to the next level |
//! | 2 | `$NANUS_CONFIG` | set but empty falls through |
//! | 3 | `<config dir>/nanus/config.toml` | `etcetera`'s platform directory |
//! | 4 | the built-in defaults | reached only when the level-3 file is absent |
//!
//! A **missing** file at level 1–3 is not an error: it yields
//! [`NanusConfig::default`]. A **malformed** file is always an error, because
//! silence is for absence and never for damage. A file whose `config_version` is
//! newer than [`CONFIG_VERSION`] is refused outright rather than partially read.
//!
//! ## A credential is not configuration
//!
//! A provider key is never a field of [`NanusConfig`]: it lives in the secret store
//! `nanus auth` writes to, behind `nanus_ports::SecretPort`. This crate writes
//! configuration to disk and has no code path that could write a key — the type the
//! writer serialises has nowhere to put one, and a file that contains one is loaded
//! with that key ignored. The `Debug` rendering of a loaded configuration therefore
//! cannot contain a secret.
//!
//! What the file *does* name is which provider, plan, endpoint, and model to use;
//! each is optional, and absent means "the provider's own answer applies".
//!
//! ## Migrations
//!
//! The schema carries [`CONFIG_VERSION`] and a real migration chain, applied
//! through [`nanus_kernel::run_startup_migrations`] before the document is
//! deserialised. Version 0 files used `max_output_tokens`; the 0 → 1 step renames
//! it to `max_tokens`. Running migrations on the raw document — rather than on the
//! typed struct — is what lets a genuinely old shape be read at all.
//!
//! A *new* field with a default is not a migration. Every field defaults at the struct level, so
//! a file written before the field existed reads as the default, and an older build ignores the
//! key it does not know; the version moves only when an existing field changes its name or its
//! meaning, which is the one change a default cannot absorb.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
// A `pub` item inside a private module is reachable only through this crate's own
// re-exports. The lint cannot tell that from an orphaned item, and every such item
// here is deliberate.
#![allow(unreachable_pub)]

mod config;
mod error;

pub use config::{
    CONFIG_ENV, CONFIG_VERSION, CustomProviderConfig, CustomProviderKind,
    DEFAULT_MAX_PARALLEL_TOOLS, DEFAULT_MAX_STEPS_PER_TURN, HttpVersion, NanusConfig,
    ReasoningEffort, TuiDetail, TuiTheme,
};
pub use error::ConfigError;
