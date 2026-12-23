//! Shared domain types used by both the hand-written runtime and the generated code.

pub mod color;
pub mod duration;
pub mod ids;
pub mod instance_url;
pub mod scope;
pub mod sha;
pub mod slug;
pub mod timestamp;
pub mod typed_url;

pub use color::{HexColor, ParseColorError};
pub use duration::{DurationError, HttpTimeout};
pub use instance_url::{
    InstanceUrl, OnInstance, WITHHELD_VALUE, carries_credentials, credentials_before_a_path,
    credentials_before_a_repository, echoed, holds_unreadable_url, masked, masked_text,
    refuse_other_host, refuse_plain_http, shown, shown_quoted, surely_carries_credentials,
    unwrapped, written_as_address, written_as_url,
};
pub use scope::{Access, Scope};
pub use sha::{AbbrevSha, CommitSha, ParseShaError};
pub use slug::{RepoRef, RepoSlug, same_name_ci};
pub use timestamp::{Timestamp, opt_timestamp};
pub use typed_url::TypedUrl;
