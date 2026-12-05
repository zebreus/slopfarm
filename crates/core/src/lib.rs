//! The gateway: it routes consumer requests to upstream providers and records them.
//!
//! A request names a model as `<provider>/<model>` or by an alias. The gateway adapts
//! the request to the provider, emulates what the provider lacks, hides secrets, keeps
//! models within their budgets, and passes the answer back. Each request leaves a log
//! line and a [`Record`] in the turso database.

mod budget;
mod config;
mod emulate;
mod gateway;
mod hiding;
mod images;
mod journal;
mod meter;
mod pricing;
mod secret;

pub use budget::{BudgetStatus, Spending};
pub use config::{
    BUILTIN, Budget, Budgets, Client, Config, ConfigError, CostMultiplier, Database, Price, Provider, Source, Targets,
    standard_paths,
};
pub use gateway::{Caller, Gateway};
pub use journal::{Journal, ModelTotals, Record, Store, Totals};
pub use pricing::ListedPrice;
/// Why the database failed.
pub use turso::Error as DatabaseError;
