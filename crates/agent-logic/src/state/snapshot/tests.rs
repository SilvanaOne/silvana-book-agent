use std::collections::BTreeSet;
use std::time::Duration;

use super::*;
use crate::state::SavedTrackedOrder;
use crate::store::{MemoryStore, Scope, StoreHandle, lease};

const STOP: Duration = Duration::from_secs(10);
const PART: usize = 4096;

fn handle(store: &MemoryStore) -> StoreHandle {
    StoreHandle::in_memory(Scope::new("devnet", "lp-01::1220ab").unwrap(), store).unwrap()
}

fn state_with(orders: u64) -> SavedState {
    let mut state = SavedState::new("lp-01::1220ab".to_string(), 7);
    state.orders = (0..orders)
        .map(|order_id| SavedTrackedOrder {
            order_id,
            market_id: "CC-USDC".into(),
            order_type: 1,
            price: "0.1".into(),
            quantity: "100".into(),
            settled_quantity: "0".into(),
            pending_quantity: "0".into(),
            nonce: 1,
            signature: "s".repeat(64),
            signed_data: "d".repeat(64),
            placed_by: "grid".into(),
            is_active: true,
            inactive_since_ms: None,
        })
        .collect();
    state
}

fn orders(h: &StoreHandle) -> Option<usize> {
    load_parts(h).unwrap().map(|s| s.orders.len())
}

fn head(h: &StoreHandle) -> Head {
    serde_json::from_slice(&h.get_blocking(&key(HEAD).unwrap()).unwrap().unwrap().value).unwrap()
}

#[test]
fn a_snapshot_round_trips_in_parts_under_the_agent_lease() {
    let h = handle(&MemoryStore::new());
    assert!(save_parts(&h, &state_with(40), PART, MAX_PARTS).is_err(), "not without the agent lease");
    let agent = h.lease_blocking(lease::AGENT, Duration::ZERO).unwrap();
    save_parts(&h, &state_with(40), PART, MAX_PARTS).unwrap();
    assert!(head(&h).parts >= 2, "{:?}", head(&h));
    let loaded = load_parts(&h).unwrap().unwrap();
    assert_eq!((loaded.orders.len(), loaded.start_time_ms), (40, 7));

    save_parts(&h, &state_with(3), PART, MAX_PARTS).unwrap();
    assert_eq!(orders(&h), Some(3));
    let keys = h.list_blocking(PREFIX).unwrap();
    let generations: BTreeSet<u64> = keys.iter().filter_map(|k| generation_of(k.as_str())).collect();
    assert_eq!(generations.len(), 1, "only the published generation is left: {keys:?}");

    Snapshot::Store(h.clone()).delete();
    assert!(h.list_blocking(PREFIX).unwrap().is_empty());
    assert_eq!(orders(&h), None);
    drop(agent);
    h.shutdown(STOP).unwrap();
}

#[test]
fn a_save_cut_short_leaves_the_last_snapshot_whole() {
    let h = handle(&MemoryStore::new());
    let agent = h.lease_blocking(lease::AGENT, Duration::ZERO).unwrap();
    save_parts(&h, &state_with(5), PART, MAX_PARTS).unwrap();
    // A part of a newer generation without its head, as a save cut short leaves it.
    h.put_blocking(&part_key(99, 0).unwrap(), b"{\"partial\":", &Expect::Absent).unwrap();
    assert_eq!(orders(&h), Some(5), "the published snapshot still loads");
    save_parts(&h, &state_with(6), PART, MAX_PARTS).unwrap();
    assert_eq!(orders(&h), Some(6));
    assert!(h.get_blocking(&part_key(99, 0).unwrap()).unwrap().is_none(), "the next save removed the leftover");
    assert!(head(&h).generation > 99, "a new generation, never a leftover's");
    drop(agent);
    h.shutdown(STOP).unwrap();
}

#[test]
fn a_damaged_snapshot_starts_empty_and_an_unreachable_store_stops_the_start() {
    let h = handle(&MemoryStore::new());
    let agent = h.lease_blocking(lease::AGENT, Duration::ZERO).unwrap();
    save_parts(&h, &state_with(30), PART, MAX_PARTS).unwrap();
    h.put_blocking(&part_key(head(&h).generation, 0).unwrap(), b"tampered", &Expect::Any).unwrap();
    assert_eq!(orders(&h), None, "a part that does not match its head");

    save_parts(&h, &state_with(30), PART, MAX_PARTS).unwrap();
    h.delete_blocking(&part_key(head(&h).generation, 1).unwrap(), &Expect::Any).unwrap();
    assert_eq!(orders(&h), None, "a missing part");

    h.put_blocking(&key(HEAD).unwrap(), b"not json", &Expect::Any).unwrap();
    assert_eq!(orders(&h), None, "a head that does not parse");
    save_parts(&h, &state_with(2), PART, MAX_PARTS).unwrap();
    assert_eq!(orders(&h), Some(2), "a save after damage publishes a whole snapshot");

    drop(agent);
    h.shutdown(STOP).unwrap();
    assert!(Snapshot::Store(h).load().is_err(), "an unreachable store is not an empty one");
}

#[test]
fn a_snapshot_over_the_cap_is_refused_and_the_last_one_kept() {
    let h = handle(&MemoryStore::new());
    let agent = h.lease_blocking(lease::AGENT, Duration::ZERO).unwrap();
    save_parts(&h, &state_with(2), PART, MAX_PARTS).unwrap();
    let err = save_parts(&h, &state_with(400), 1024, MAX_PARTS).unwrap_err();
    assert!(format!("{err:#}").contains("more than the store keeps"), "{err:#}");
    assert_eq!(orders(&h), Some(2));
    drop(agent);
    h.shutdown(STOP).unwrap();
}

#[test]
fn the_file_backend_is_today_s_file() {
    let dir = std::env::temp_dir().join(format!("snapshot-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("agent-state.json");
    let at = Snapshot::File(path.clone());
    assert!(at.load().unwrap().is_none());
    at.save(&state_with(4)).unwrap();
    assert_eq!(load_state(&path).unwrap().orders.len(), 4, "the file today's loader reads");
    assert_eq!(at.load().unwrap().unwrap().orders.len(), 4);
    at.delete();
    assert!(!path.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
