use std::sync::atomic::{AtomicU32, Ordering};

use agent_logic::store::{MemoryStore, Scope};

use super::*;

const PARTY: &str = "lp-01::1220ab";
const CEREMONY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.json";
static N: AtomicU32 = AtomicU32::new(0);

fn new_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("store-cmd-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// An agent folder in today's layout, with files import skips as well.
fn agent_folder() -> PathBuf {
    let from = new_path("from");
    write(&from.join(".env"), "PARTY_AGENT=lp-01::1220ab\nAGENT_CONTROL_HEAD=devnet:3:abcd\n");
    write(&from.join("net-positions.json"), "{\"version\":1}");
    write(&from.join("control/log.json"), "{\"log\":1}");
    write(&from.join("control/head.json"), "{\"head\":1}");
    write(&from.join("control/policies/ab.json"), "{\"policy\":1}");
    write(&from.join("control/control.lock"), "");
    write(&from.join("control/op-cert.json"), "{}");
    write(&from.join("usdcx/testnet/lp-01__1220ab/burns.json"), "{\"burns\":[]}");
    write(&from.join("ceremonies").join(CEREMONY), "{\"request\":1}");
    write(&from.join("agent-state.json.sessions/not-a-record.json"), "{}");
    agent_logic::state::save_state(&from.join(STATE_FILE), &agent_logic::state::SavedState::new(PARTY.to_string(), 7)).unwrap();
    from
}

fn handle(memory: &MemoryStore) -> StoreHandle {
    StoreHandle::in_memory(Scope::new("devnet", PARTY).unwrap(), memory).unwrap()
}

fn keys(store: &StoreHandle) -> Vec<String> {
    store.list_blocking("").unwrap().iter().map(|k| k.as_str().to_string()).collect()
}

#[tokio::test]
async fn an_agent_folder_moves_into_the_store_and_back() {
    let store = handle(&MemoryStore::new());
    let from = agent_folder();
    let held = take_all(&store).await.unwrap();
    let mut said = Vec::new();
    import(&store, &from, &mut said).unwrap();
    assert!(String::from_utf8(said).unwrap().contains("Imported 7 files"), "six files and the marker");
    let stored = keys(&store);
    for wanted in ["net-positions.json", "control/log.json", "control/head.json", "control/policies/ab.json", "usdcx/burns.json", "env/agent-control-head"] {
        assert!(stored.iter().any(|k| k == wanted), "{wanted} in {stored:?}");
    }
    assert!(stored.iter().any(|k| k.starts_with("agent-state/")), "the snapshot in parts");
    assert!(!stored.iter().any(|k| k.contains("lock") || k.contains("op-cert") || k == IMPORT_INCOMPLETE), "{stored:?}");
    assert!(import(&store, &from, &mut Vec::new()).is_err(), "a store with state is not imported into");

    let to = new_path("to");
    let mut said = Vec::new();
    export(&store, &to, Some("testnet"), &mut said).unwrap();
    let said = String::from_utf8(said).unwrap();
    assert!(said.contains("AGENT_CONTROL_HEAD=devnet:3:abcd"), "{said}");
    for file in ["net-positions.json", "control/log.json", "control/policies/ab.json", "usdcx/testnet/lp-01__1220ab/burns.json"] {
        assert_eq!(std::fs::read(to.join(file)).unwrap(), std::fs::read(from.join(file)).unwrap(), "{file}");
    }
    assert_eq!(std::fs::read(to.join("ceremonies").join(CEREMONY)).unwrap(), std::fs::read(from.join("ceremonies").join(CEREMONY)).unwrap());
    assert_eq!(agent_logic::state::load_state(&to.join(STATE_FILE)).unwrap().start_time_ms, 7);
    assert!(export(&store, &to, Some("testnet"), &mut Vec::new()).is_err(), "export writes a new folder only");
    assert!(export(&store, &new_path("to"), None, &mut Vec::new()).is_err(), "USDCx logs need their network");

    for guard in held {
        guard.release().await.unwrap();
    }
    store.shutdown(Duration::from_secs(10)).unwrap();
    let _ = std::fs::remove_dir_all(&from);
    let _ = std::fs::remove_dir_all(&to);
}

#[tokio::test]
async fn an_import_cut_short_runs_again_and_the_leases_keep_others_out() {
    let memory = MemoryStore::new();
    let store = handle(&memory);
    let other = handle(&memory);
    let held = take_all(&store).await.unwrap();
    let busy = take_all(&other).await.unwrap_err();
    assert!(busy.to_string().contains("stop the agent"), "{busy:#}");

    store.put_blocking(&key(IMPORT_INCOMPLETE).unwrap(), b"1\n", &Expect::Any).unwrap();
    store.put_blocking(&key("net-positions.json").unwrap(), b"partial", &Expect::Any).unwrap();
    assert!(export(&store, &new_path("to"), None, &mut Vec::new()).is_err(), "not while an import is unfinished");
    let from = agent_folder();
    import(&store, &from, &mut Vec::new()).unwrap();
    let back = store.get_blocking(&key("net-positions.json").unwrap()).unwrap().unwrap().value;
    assert_eq!(back, std::fs::read(from.join("net-positions.json")).unwrap());
    assert!(!keys(&store).iter().any(|k| k == IMPORT_INCOMPLETE), "a finished import removes its mark");

    for guard in held {
        guard.release().await.unwrap();
    }
    store.shutdown(Duration::from_secs(10)).unwrap();
    other.shutdown(Duration::from_secs(10)).unwrap();
    let _ = std::fs::remove_dir_all(&from);
}
