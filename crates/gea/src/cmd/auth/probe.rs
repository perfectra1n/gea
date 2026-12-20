//! "Does this login work?", asked once: the requests `gea auth status` makes for every saved
//! login and `gea doctor` makes for the selected one, so the two can never answer differently.

use gitea_core::error::Result;
use gitea_core::http::Client;

/// What `GET /user` said about the account a client authenticates as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    /// The account's login, as the server spells it.
    pub login: String,
    /// Whether it is a site administrator.
    pub is_admin: bool,
}

/// `GET /user`, which is the only honest test of a credential.
pub async fn account(client: &Client) -> Result<Probed> {
    let user = super::common::whoami(client).await?;
    Ok(Probed { login: user.login, is_admin: user.is_admin })
}
