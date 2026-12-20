//! The agents' store on the signer's socket, kept in the records folder: `config/`, `state/`,
//! `leases/`, `logs/`, each under `<network>/<party>/`. Only parties with a record are served.

use std::path::PathBuf;

use agent_store::Scope;
use agent_store::server::Admit;
use signing_gate::{Network, PartyId};

/// A scope is served when the records hold that party on that network.
pub struct RecordAdmit {
    records: PathBuf,
    owner: u32,
}

impl RecordAdmit {
    pub fn new(records: PathBuf, owner: u32) -> Self {
        Self { records, owner }
    }
}

impl Admit for RecordAdmit {
    async fn admits(&self, scope: &Scope) -> bool {
        let (Ok(network), Ok(party)) = (Network::parse(scope.network()), PartyId::parse(scope.party())) else {
            return false;
        };
        matches!(crate::store::find_record(&self.records, self.owner, network, &party).await, Ok(Some(_)))
    }
}
