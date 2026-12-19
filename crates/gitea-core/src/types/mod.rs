//! Shared domain types used by both the hand-written runtime and the generated code.

pub mod color;
pub mod ids;
pub mod scope;
pub mod sha;
pub mod slug;
pub mod timestamp;

pub use color::{HexColor, ParseColorError};
pub use scope::{Access, Scope};
pub use sha::{AbbrevSha, CommitSha, ParseShaError};
pub use slug::{RepoRef, RepoSlug, WebPath, same_name};
pub use timestamp::{Timestamp, opt_timestamp};
