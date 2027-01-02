//! What an onboarding writes depends on what the rpc proves.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_logic::control_store::NETWORK_ENV;
use agent_logic::rpc_check::testkit::{NETWORK, TestRpc, ledger_key, with_settings};
use agent_logic::rpc_check::{LEDGER_KEY_ENV, PROOF_ENV};
use agent_logic::secret::Zeroizing;

use super::*;
use crate::composite_ops::{CompositeOnboardOptions, run_onboard_composite};
use crate::test_util::{Fake, fake_services};

const POLL: OnboardPolling = OnboardPolling { interval: Duration::from_millis(10), limit: Duration::from_millis(50) };
const FALSE_KEY: &str = "is not the key of the ledger service that vouches for it";

/// An rpc whose config offers `offered` as the ledger service's key; its proof names `answers`.
async fn rpc_offering(offered: &str) -> TestRpc {
    let template = format!("CANTON_CHAIN=devnet\nSYNCHRONIZER_ID=s::1220\n{LEDGER_KEY_ENV}={offered}\n");
    TestRpc::start("127.0.0.1:0", fake_services(Fake::Config(template.leak()))).await.unwrap()
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("onboard-proof-{}-{name}", agent_logic::clock::now_micros_i64()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// All files of `dir` with their content.
fn files(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| (path.clone(), std::fs::read_to_string(&path).unwrap_or_default()))
        .collect();
    files.sort();
    files
}

/// How `onboard` gets its key.
#[derive(Default)]
struct Keys {
    private: Option<Zeroizing<String>>,
    spec: Option<PartyKeySpec>,
    replace_refused: bool,
}

/// Onboards in `dir` with `--network devnet`, as a process with `variables` in its environment.
async fn onboard(rpc: &TestRpc, dir: &Path, keys: Keys, variables: &[(&str, &str)]) -> Result<()> {
    let target = OnboardTarget { rpc: rpc.url(), network: Some(NETWORK.into()) };
    let (env, toml) = (dir.join(".env"), dir.join("agent.toml"));
    let usdcx = UsdcxOnboarding::default();
    let Keys { private, spec, replace_refused } = keys;
    let (code, name) = ("AGT-x".into(), "n".into());
    let run = run_onboard(target, None, private, spec, replace_refused, code, name, None, env, toml, POLL, usdcx);
    // On the heap, as the program does it.
    let run = with_settings(rpc.settings(variables).unwrap(), Box::pin(run));
    tokio::time::timeout(Duration::from_secs(30), run).await.expect("bounded")
}

#[tokio::test]
async fn onboarding_writes_nothing_when_the_rpc_offers_a_ledger_key_that_it_cannot_prove() {
    let rpc = rpc_offering(&ledger_key("false")).await;
    let (private, _) = agent_logic::sign::generate_keypair().unwrap();
    let signer = agent_logic::signer::AgentSigner::from_private_key(&private).unwrap();
    let party = format!("agent::{}", agent_logic::config::key_namespace(signer.public_key().as_bytes()));
    let held = format!("PARTY_AGENT_PRIVATE_KEY={}\n", *private);
    for (name, env, keys) in [
        ("fresh", None, Keys::default()),
        ("spec", None, Keys { spec: Some(PartyKeySpec::EcP384), ..Keys::default() }),
        ("supplied", None, Keys { private: Some(private.clone()), ..Keys::default() }),
        ("held", Some(held.clone()), Keys::default()),
        ("refused", Some(held.clone()), Keys { replace_refused: true, ..Keys::default() }),
        ("party", Some(format!("{held}PARTY_AGENT={party}\n")), Keys::default()),
    ] {
        let dir = folder(name);
        if let Some(env) = env {
            std::fs::write(dir.join(".env"), env).unwrap();
        }
        let before = files(&dir);
        // The network is the user's choice; a key from before is not what is compared.
        let other = ledger_key("earlier");
        let variables = [(NETWORK_ENV, "mainnet"), (LEDGER_KEY_ENV, other.as_str())];
        let error = onboard(&rpc, &dir, keys, &variables).await.unwrap_err();
        assert!(format!("{error:#}").contains(FALSE_KEY), "{name}: {error:#}");
        assert_eq!(files(&dir), before, "{name}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    let dir = folder("composite");
    let target = OnboardTarget { rpc: rpc.url(), network: Some(NETWORK.into()) };
    let (env, toml, options) = (dir.join(".env"), dir.join("agent.toml"), CompositeOnboardOptions::default());
    let usdcx = UsdcxOnboarding::default();
    let run = run_onboard_composite(&dir, &env, &toml, &target, None, "n", None, "AGT-x", POLL, usdcx, &options);
    let error = with_settings(rpc.settings(&[]).unwrap(), Box::pin(run)).await.unwrap_err();
    assert!(format!("{error:#}").contains(FALSE_KEY), "{error:#}");
    assert_eq!(files(&dir), []);

    let out = dir.join("out");
    let run = crate::ceremony::server_config::write_config(&target, &out);
    let error = with_settings(rpc.settings(&[]).unwrap(), run).await.unwrap_err();
    assert!(format!("{error:#}").contains(FALSE_KEY), "{error:#}");
    assert_eq!(files(&dir), []);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn onboarding_takes_a_proven_key_and_a_missing_proof_only_when_none_is_required() {
    let offered = ledger_key("answers");
    let rpc = rpc_offering(&offered).await;
    let line = format!("{LEDGER_KEY_ENV}={offered}\n");
    for (name, proves, variables, writes) in [
        ("proven", true, &[(PROOF_ENV, "required")][..], true),
        ("not-proven", false, &[], true),
        ("required", false, &[(PROOF_ENV, "required")], false),
    ] {
        if !proves {
            rpc.speak_http2_only().unwrap();
        }
        let dir = folder(name);
        // The fake registers nobody, so the onboarding ends after it wrote the config.
        let error = format!("{:#}", onboard(&rpc, &dir, Keys::default(), variables).await.unwrap_err());
        let written = files(&dir);
        assert_eq!(error.contains("gave no proof, and RPC_PROOF=required"), !writes, "{name}: {error}");
        assert_eq!(written.iter().any(|(_, text)| text.contains(&line)), writes, "{name}: {error}");
        assert_eq!(written.is_empty(), !writes, "{name}");

        let target = OnboardTarget { rpc: rpc.url(), network: Some(NETWORK.into()) };
        let out = dir.join("out");
        let run = crate::ceremony::server_config::write_config(&target, &out);
        let result = with_settings(rpc.settings(variables).unwrap(), run).await;
        assert_eq!(result.is_ok(), writes, "{name}: {result:?}");
        assert_eq!(out.exists(), writes, "{name}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
