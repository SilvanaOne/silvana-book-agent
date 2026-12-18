use super::*;

/// A folder removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos();
        let path = std::env::temp_dir().join(format!("recover-op-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fresh P-384 + ML-DSA-65 pair: (private, public) of each.
struct Keys {
    p384: (Zeroizing<String>, String),
    mldsa: (Zeroizing<String>, String),
}

fn keys() -> Keys {
    Keys {
        p384: agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap(),
        mldsa: agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap(),
    }
}

fn root_lines(roots: &Keys, private: bool) -> Vec<(&'static str, String)> {
    let mut lines = vec![
        ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", roots.p384.1.clone()),
        ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", roots.mldsa.1.clone()),
    ];
    if private {
        lines.push(("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", roots.p384.0.to_string()));
        lines.push(("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", roots.mldsa.0.to_string()));
    }
    lines
}

fn op_lines(ops: &Keys) -> Vec<(&'static str, String)> {
    vec![
        ("PARTY_AGENT_OP_P384_PRIVATE_KEY", ops.p384.0.to_string()),
        ("PARTY_AGENT_OP_P384_PUBLIC_KEY", ops.p384.1.clone()),
        ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", ops.mldsa.0.to_string()),
        ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", ops.mldsa.1.clone()),
    ]
}

fn write_env(path: &Path, lines: &[(&str, String)]) -> crate::env::FileVars {
    let mut text = String::from("PARTY_AGENT=lp-1::1220aaaa\nPARTY_AGENT_KEY_SPEC=composite\n");
    for (key, value) in lines {
        text.push_str(&format!("{key}={value}\n"));
    }
    std::fs::write(path, text).unwrap();
    crate::env::FileVars::load_if_exists(path).unwrap()
}

fn new_pair(ops: &Keys) -> NewPair {
    NewPair {
        p384_priv: ops.p384.0.clone(),
        p384_pub: ops.p384.1.clone(),
        mldsa_priv: ops.mldsa.0.clone(),
        mldsa_pub: ops.mldsa.1.clone(),
    }
}

fn public(text: &str) -> PartyPublicKey {
    agent_logic::config::parse_party_public_key_env(text).unwrap()
}

#[test]
fn the_new_pair_is_certified_at_the_next_hosting_serial() {
    assert_eq!(target_serials(Some((2, 5)), Some((1, 3)), Some((1, 1))).unwrap(), (2, 6), "the flags first");
    assert_eq!(target_serials(None, Some((1, 3)), Some((1, 1))).unwrap(), (1, 3), "then a staged file");
    assert_eq!(target_serials(None, None, Some((1, 4))).unwrap(), (1, 5), "then op-cert.json");
    let none = target_serials(None, None, None).unwrap_err().to_string();
    assert!(none.contains("--dnd-serial"), "{none}");
    assert!(target_serials(Some((1, u32::MAX)), None, None).is_err());
}

#[test]
fn the_recovery_signer_takes_the_roots_and_never_the_old_operational_keys() {
    let folder = Folder::new("signer");
    let (roots, old, new) = (keys(), keys(), keys());
    let mut mixed = op_lines(&old);
    mixed[1].1 = new.p384.1.clone();
    let mut lines = root_lines(&roots, true);
    lines.extend(mixed);
    let vars = write_env(&folder.0.join(".env"), &lines);
    assert!(
        load_composite_sealed_from_lookup(&|name| lookup_from_file_vars(&vars, name)).is_err(),
        "the old operational keys in .env do not even load"
    );

    let pair = new_pair(&new);
    let (signer, op_only) = recovery_signer(&vars, &pair.env_pairs(), None).unwrap();
    assert!(signer.has_root_private_keys());
    let (op_p384, op_mldsa) = signer.operational_public_keys().unwrap();
    assert_eq!((op_p384, op_mldsa), (public(&new.p384.1), public(&new.mldsa.1)));
    let (root_p384, root_mldsa) = signer.root_public_keys().unwrap();
    assert_eq!((root_p384, root_mldsa), (public(&roots.p384.1), public(&roots.mldsa.1)));
    let op_signer = agent_logic::signer::resolve_with(&op_only, &ControlEnv::default()).unwrap();
    assert!(!op_signer.has_root_private_keys());
    assert_eq!(op_signer.public_key(), signer.public_key());

    let gone = write_env(&folder.0.join(".env.gone"), &root_lines(&roots, true));
    recovery_signer(&gone, &pair.env_pairs(), None).unwrap();
}

#[test]
fn cold_roots_come_from_the_root_keys_file_and_are_required() {
    let folder = Folder::new("cold");
    let (roots, new) = (keys(), keys());
    let vars = write_env(&folder.0.join(".env"), &root_lines(&roots, false));
    let pair = new_pair(&new);
    let refused = recovery_signer(&vars, &pair.env_pairs(), None).unwrap_err().to_string();
    assert!(refused.contains("--root-keys-file"), "{refused}");

    let cold = folder.0.join("cold-roots.env");
    let lines: Vec<String> = root_lines(&roots, true)
        .into_iter()
        .filter(|(key, _)| key.ends_with("PRIVATE_KEY"))
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect();
    std::fs::write(&cold, lines.concat()).unwrap();
    let (signer, _) = recovery_signer(&vars, &pair.env_pairs(), Some(&cold)).unwrap();
    assert!(signer.has_root_private_keys());

    let other = keys();
    let other_cold = folder.0.join("other-roots.env");
    let lines: Vec<String> = root_lines(&other, true)
        .into_iter()
        .filter(|(key, _)| key.ends_with("PRIVATE_KEY"))
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect();
    std::fs::write(&other_cold, lines.concat()).unwrap();
    assert!(recovery_signer(&vars, &pair.env_pairs(), Some(&other_cold)).is_err(), "other roots");
}

#[test]
fn the_new_op_cert_needs_root_links_up_to_the_namespace_serial() {
    let folder = Folder::new("links");
    let (roots, next_roots, ops) = (keys(), keys(), keys());
    let signer_of = |name: &str, roots: &Keys| {
        let mut lines = root_lines(roots, true);
        lines.extend(op_lines(&ops));
        let vars = write_env(&folder.0.join(name), &lines);
        let sealed = load_composite_sealed_from_lookup(&|key| lookup_from_file_vars(&vars, key))
            .unwrap()
            .unwrap();
        agent_logic::signer::resolve_with(&sealed, &ControlEnv::default()).unwrap()
    };
    let (old, new) = (signer_of(".env.old", &roots), signer_of(".env.new", &next_roots));
    let party = "lp-1::1220aaaa";
    let linked = build_candidate_op_cert_bundle(RotationKind::Root, "devnet", party, 1, 2, 1, None, &old, &new).unwrap();

    ensure_links_reach(None, 1).unwrap();
    ensure_links_reach(Some(&linked), 2).unwrap();
    assert!(ensure_links_reach(None, 2).is_err(), "no op-cert.json");
    assert!(ensure_links_reach(Some(&linked), 3).is_err(), "links that stop short");

    let recovered = build_candidate_op_cert_bundle(RotationKind::Operational, "devnet", party, 2, 2, 4, Some(&linked), &new, &new)
        .unwrap();
    assert_eq!(recovered.root_links.len(), 1, "the recovery op-cert keeps the links");
    let (cert, ..) = recovered.to_parsed().unwrap();
    assert_eq!((cert.dnd_serial, cert.ptp_serial), (2, 4));
}
