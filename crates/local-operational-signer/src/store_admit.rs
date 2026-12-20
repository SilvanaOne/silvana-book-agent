//! Who may use the agents' store on the reference signer: a caller whose token checks out, for the
//! scope of the record on the signer's network that names the token's LP.

use std::path::PathBuf;

use agent_store::server::Authorize;
use agent_store::token::Verified;
use agent_store::{Scope, StoreCode, StoreError};
use signing_gate::PartyId;
use tracing::warn;

use crate::tokens::TokenRules;

pub struct TokenAuthorize {
    records: PathBuf,
    owner: u32,
    rules: TokenRules,
}

fn denied() -> StoreError {
    StoreError::new(StoreCode::Denied, "a scope the token does not grant")
}

fn unauthenticated() -> StoreError {
    StoreError::new(StoreCode::Unauthenticated, "a token the signer does not accept")
}

fn unavailable(e: &anyhow::Error) -> StoreError {
    warn!(error = %format!("{e:#}"), "the records could not be read for a store call");
    StoreError::new(StoreCode::Unavailable, "the records cannot be read")
}

impl TokenAuthorize {
    pub fn new(records: PathBuf, owner: u32, rules: TokenRules) -> Self {
        Self { records, owner, rules }
    }

    fn verified(&self, bearer: Option<&str>) -> Result<Verified, StoreError> {
        self.rules.check(bearer).map_err(|reason| {
            warn!(%reason, "a store call whose token the signer does not accept");
            unauthenticated()
        })
    }
}

impl Authorize for TokenAuthorize {
    /// The scope of the one record on this network whose `lp_id` is the token's LP.
    async fn own_scope(&self, bearer: Option<&str>) -> Result<Scope, StoreError> {
        let verified = self.verified(bearer)?;
        let network = self.rules.network;
        match crate::store::find_record_for_lp(&self.records, self.owner, network, &verified.lp).await {
            Ok(Some(record)) => Scope::new(network.as_str(), &record.party_id).map_err(|_| denied()),
            Ok(None) => Err(denied()),
            Err(e) => Err(unavailable(&e)),
        }
    }

    async fn authorize(&self, bearer: Option<&str>, scope: &Scope) -> Result<(), StoreError> {
        let verified = self.verified(bearer)?;
        if scope.network() != self.rules.network.as_str() {
            return Err(denied());
        }
        let Ok(party) = PartyId::parse(scope.party()) else {
            return Err(denied());
        };
        match crate::store::find_record(&self.records, self.owner, self.rules.network, &party).await {
            Ok(Some(record)) if record.lp_id == verified.lp => Ok(()),
            Ok(_) => Err(denied()),
            Err(e) => Err(unavailable(&e)),
        }
    }
}
