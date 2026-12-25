//! Control entries for the ceremony tests.

use base64::Engine as _;
use signing_gate::record::PartyRecord;

/// The record's first control entry, made at `made`, and the state after it.
pub(crate) fn first_entry(record: &PartyRecord, made: i64) -> (Vec<u8>, agent_control::ControlState) {
    use agent_control::{
        Capability, CapabilitySet, ControlState, ControllerDescriptor, ControllerKey, EntryBuilder, Label,
        LinkDescriptor, LinkPurpose, Network, Nonce16, OwnerAccount, PartyId, RpPolicy, UtcTime,
    };
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let at = |secs| UtcTime::from_unix_secs(secs).unwrap();
    let party = PartyId::parse(&record.party_id).unwrap();
    let key: [u8; 32] = URL_SAFE_NO_PAD
        .decode(message_signing::sign_canonical(&test_keys::seed32("cloud_agent.ceremony.controller"), b"").public_key_b64url)
        .unwrap()
        .try_into()
        .unwrap();
    let controller = ControllerDescriptor::new(
        ControllerKey::Ed25519(key),
        Label::parse("Controller").unwrap(),
        CapabilitySet::of(&[Capability::Policy, Capability::Direct, Capability::Read]),
    )
    .unwrap();
    let descriptor = LinkDescriptor::new(
        Network::Devnet,
        LinkPurpose::Link,
        OwnerAccount::new(42).unwrap(),
        Some(party.clone()),
        Nonce16([0x31; 16]),
        at(made + 86_400),
        vec![controller],
    )
    .unwrap();
    let state = ControlState::empty(Network::Devnet, party, record.current_agent_key().unwrap());
    let pending = EntryBuilder::new(&state)
        .link(
            &descriptor.encode().unwrap(),
            &descriptor.commitment().unwrap(),
            &RpPolicy::for_network(Network::Devnet),
            false,
            at(made),
        )
        .unwrap();
    (pending.signable().bytes().to_vec(), pending.state_after().clone())
}
