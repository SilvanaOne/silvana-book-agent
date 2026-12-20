//! `cloud-agent ceremony server-config`: the rpc's agent config, for the operator of a signer who
//! writes a new party's record and its agent's config from it. No agent, key or login is needed.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use orderbook_proto::ledger::d_app_provider_service_client::DAppProviderServiceClient;

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("{} (a new file)", path.display()))?;
    file.write_all(bytes).with_context(|| format!("{}", path.display()))?;
    file.sync_all().with_context(|| format!("{}", path.display()))
}

/// The `KEY=value` lines of the server's values an agent takes, its platform parties and the
/// rpc, each value as it is: a signer's config reads them so.
pub(crate) fn server_env(env: &str, rpc: &str) -> Result<(String, Vec<&'static str>)> {
    let pins = crate::control::pins::template_pins(env)?;
    let (writes, skipped) = crate::server_template::plan(env);
    for skipped in &skipped {
        tracing::info!("server-config leaves out {skipped}");
    }
    let mut text = String::new();
    let mut names = Vec::new();
    let all = writes
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .chain(pins.iter().map(|(key, value)| (*key, value.as_str())))
        .chain(std::iter::once(("ORDERBOOK_GRPC_URL", rpc)));
    for (key, value) in all {
        crate::env::assignment(key, value)?;
        ensure!(!value.chars().any(char::is_control), "the value of {key} holds a control character");
        text.push_str(key);
        text.push('=');
        text.push_str(value);
        text.push('\n');
        names.push(key);
    }
    Ok((text, names))
}

/// Fetches the agent config of `network`'s rpc and writes `server.env` and `agent.toml` into the
/// new folder `out`.
pub async fn run(network: &str, out: &Path) -> Result<()> {
    let target = crate::OnboardTarget::resolve(Some(network), None)?;
    let channel = crate::create_onboarding_channel(&target.rpc).await?;
    let mut client = DAppProviderServiceClient::new(channel);
    let config = crate::fetch_agent_config(&mut client, &target).await?;
    let (text, names) = server_env(&config.env, &target.rpc)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(out)
        .with_context(|| format!("{} (a new folder)", out.display()))?;
    write_new(&out.join("server.env"), text.as_bytes())?;
    println!("Wrote {}: {}", out.join("server.env").display(), names.join(" "));
    if !config.agent_toml.trim().is_empty() {
        write_new(&out.join("agent.toml"), config.agent_toml.as_bytes())?;
        println!("Wrote {}", out.join("agent.toml").display());
    }
    println!(
        "Next, on the signer: `local-operational-signer record new --server-env {}` and `config put`.",
        out.join("server.env").display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_env_holds_the_taken_values_the_pins_and_the_rpc_as_they_are() {
        let party = |tag: char| format!("{tag}{tag}::1220{}", tag.to_string().repeat(64));
        let template = format!(
            "CANTON_CHAIN=devnet\nDSO={}\nPARTY_FEE={}\nPARTY_PREPAID_TRAFFIC={}\nPARTY_TRAFFIC_FEE={}\nSOMETHING_ELSE=x\n",
            party('d'),
            party('f'),
            party('b'),
            party('e')
        );
        let (text, names) = server_env(&template, "https://rpc.example:443").unwrap();
        assert!(text.contains("CANTON_CHAIN=devnet\n"));
        assert!(text.contains(&format!("PARTY_FEE={}\n", party('f'))));
        assert!(text.ends_with("ORDERBOOK_GRPC_URL=https://rpc.example:443\n"));
        assert!(!text.contains("SOMETHING_ELSE"), "only what an agent takes");
        assert!(names.contains(&"DSO"));
    }
}
