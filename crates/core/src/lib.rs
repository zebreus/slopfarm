//! The gateway: it routes consumer requests to upstream providers and records them.
//!
//! A request names a model as `<provider>/<model>` or by an alias. The gateway passes
//! it to the provider and the answer back, as it is; only the model name changes.
//! Each request leaves a log line in the journal of systemd and a [`Record`] in the
//! turso database.

mod config;
mod emulate;
mod gateway;
mod images;
mod journal;
mod meter;
mod secret;

pub use config::{BUILTIN, Client, Config, ConfigError, Database, Provider, Source, Targets, standard_paths};
pub use gateway::{Caller, Gateway};
pub use journal::{Journal, ModelTotals, Record, Store, Totals};
pub use slopfarm_upstream::{Capabilities, Dialect, Feature};
/// Why the database failed.
pub use turso::Error as DatabaseError;
