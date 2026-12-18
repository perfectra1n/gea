//! The command line's typed vocabulary.
//!
//! A flag whose value is one of a known set, or has a structure, is parsed here at the clap
//! boundary into a type, so code downstream matches on variants rather than comparing strings
//! and an invalid value never gets past `clap`. Each type keeps the command line exactly as it
//! was: the same `[possible values: ..]`, the same defaults, and the same leniency (a flag that
//! rejected an unknown value still does; one that passed it through to the server still does).
//!
//! Values that mean something to the API itself (ids, `RepoSlug`, `HexColor`) live in
//! `gitea_core::types` instead; this module holds the grammar of `gea`'s own flags.

pub mod actions;
pub mod open_enum;
pub mod state;

pub use actions::{ActionsOutcome, Conclusion, RunStatus, RunStatusFilter};
pub use open_enum::{OpenEnumParser, known_enum, open_enum};
pub use state::{OpenClosed, PrState, PrStateFilter, SortOrder, StateFilter, ThreadState};
