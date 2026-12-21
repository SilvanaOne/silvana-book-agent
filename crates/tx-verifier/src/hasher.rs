//! Transaction hash computation
//!
//! Decodes `PreparedTransaction` bytes and recomputes the hash Canton signs, under the
//! hashing scheme the server named, with [`crate::canton_hashing`] (Canton's schemes V2
//! and V3, byte for byte):
//!   transaction_hash = SHA-256(purpose || version || root_node_hashes)
//!   metadata_hash    = SHA-256(purpose || [V2: encoding version] || act_as || ... || input_contracts || [V3: max_record_time])
//!   final_hash       = SHA-256(purpose || scheme || transaction_hash || metadata_hash)
//!
//! A scheme name other than V2 or V3, and a transaction the scheme does not cover or that
//! is not self-consistent, compute no hash: `try_compute_hash` returns an error and
//! `compute_hash` the `[0u8; 32]` sentinel. No hash is then signed, not even the server's.

use anyhow::{anyhow, bail, Context, Result};
use prost::Message;
use tracing::debug;

use crate::canton_hashing;
use crate::decode::canton_proto::com::daml::ledger::api::v2::interactive::{
    HashingSchemeVersion, PreparedTransaction,
};
use crate::text::short;

/// The most characters of a hashing error kept: the error can quote a field of the
/// transaction, whose length the server chose.
const MAX_REASON_CHARS: usize = 300;

/// The hashing scheme `name` names: as the Ledger API spells it (`HASHING_SCHEME_VERSION_V2`)
/// or short (`V2`). Any other name is an error rather than a guess.
fn scheme_of(name: &str) -> Result<HashingSchemeVersion> {
    match name {
        "HASHING_SCHEME_VERSION_V2" | "V2" => Ok(HashingSchemeVersion::V2),
        "HASHING_SCHEME_VERSION_V3" | "V3" => Ok(HashingSchemeVersion::V3),
        other => bail!(
            "hashing scheme {:?} is not one the verifier recomputes (V2 or V3)",
            short(other, 64)
        ),
    }
}

/// Compute the transaction hash from `PreparedTransaction` bytes.
///
/// Returns the `[0u8; 32]` sentinel when no hash can be computed: nothing may then be signed.
#[cfg(test)]
pub(crate) fn compute_hash(
    prepared_transaction_bytes: &[u8],
    hashing_scheme_version: &str,
) -> Result<[u8; 32]> {
    match decode_and_hash(prepared_transaction_bytes, hashing_scheme_version)? {
        Ok(hash) => Ok(hash),
        Err(e) => {
            tracing::error!("TX HASH computation failed: {:#}", e);
            Ok([0u8; 32]) // sentinel: no hash to sign
        }
    }
}

/// Compute the transaction hash from `PreparedTransaction` bytes, or an error
/// when the bytes do not decode or no non-zero hash can be computed.
pub fn try_compute_hash(
    prepared_transaction_bytes: &[u8],
    hashing_scheme_version: &str,
) -> Result<[u8; 32]> {
    let hash = decode_and_hash(prepared_transaction_bytes, hashing_scheme_version)??;
    if hash == [0u8; 32] {
        bail!("the computed transaction hash is all zero");
    }
    Ok(hash)
}

/// The outer error is a decode failure, the inner one a hash computation failure
/// (an unknown scheme name included).
pub(crate) fn decode_and_hash(
    prepared_transaction_bytes: &[u8],
    hashing_scheme_version: &str,
) -> Result<Result<[u8; 32]>> {
    let prepared = PreparedTransaction::decode(prepared_transaction_bytes)
        .context("Failed to decode PreparedTransaction")?;
    Ok(hash_prepared(&prepared, hashing_scheme_version).inspect(|hash| {
        debug!(
            "TX HASH computed: {} (scheme={})",
            hex::encode(hash),
            hashing_scheme_version
        );
    }))
}

/// Why the transaction in `prepared_transaction_bytes` is no tree the hasher takes: a node
/// listed twice, under itself, missing or unreached, a stray seed; `None` when it is one.
pub fn tree_refusal(prepared_transaction_bytes: &[u8]) -> Option<String> {
    let prepared = PreparedTransaction::decode(prepared_transaction_bytes).ok()?;
    crate::structure::walk(prepared.transaction.as_ref()?).err()
}

fn hash_prepared(prepared: &PreparedTransaction, hashing_scheme_version: &str) -> Result<[u8; 32]> {
    let scheme = scheme_of(hashing_scheme_version)?;
    let tx = prepared.transaction.as_ref().ok_or_else(|| anyhow!("the prepared transaction has no transaction"))?;
    crate::structure::walk(tx).map_err(|reason| anyhow!("the transaction is no tree: {reason}"))?;
    canton_hashing::hash_prepared_transaction(prepared, scheme).map_err(|e| {
        let reason = e.to_string();
        match short(&reason, MAX_REASON_CHARS) {
            kept if kept.len() < reason.len() => anyhow!("{kept}..."),
            _ => anyhow!(reason),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::canton_proto::com::daml::ledger::api::v2::Value;
    use crate::test_support::*;
    use std::time::{Duration, Instant};

    const SENTINEL: [u8; 32] = [0u8; 32];

    /// A create seeded like every create a participant prepares.
    fn leaf(id: &str) -> Node {
        create_node(id, create(ident("M", "T"), boolean(true), &["p"]))
    }

    /// An exercise over one seeded create: hashes under V2 and V3.
    fn plain() -> PreparedTransaction {
        prepared(
            &["0"],
            vec![exercise_node("0", exercise("C", &["p"], ids(&["1"]))), leaf("1")],
            vec![seed(0, 1), seed(1, 2)],
            &["p"],
        )
    }

    #[test]
    fn the_scheme_names_the_ledger_api_and_the_short_form_use() {
        let bytes = encode(&plain());
        let v2 = try_compute_hash(&bytes, "HASHING_SCHEME_VERSION_V2").unwrap();
        assert_eq!(try_compute_hash(&bytes, "V2").unwrap(), v2);
        let v3 = try_compute_hash(&bytes, "HASHING_SCHEME_VERSION_V3").unwrap();
        assert_eq!(try_compute_hash(&bytes, "V3").unwrap(), v3);
        assert_ne!(v2, SENTINEL);
        assert_ne!(v3, SENTINEL);
        assert_ne!(v2, v3, "V3 hashes without the encoding-version bytes and with its own scheme byte");
    }

    #[test]
    fn any_other_scheme_name_computes_no_hash() {
        let bytes = encode(&plain());
        for name in [
            "",
            "2",
            "3",
            "v2",
            "V4",
            " V2",
            "V2 ",
            "HASHING_SCHEME_VERSION_V4",
            "HASHING_SCHEME_VERSION_UNSPECIFIED",
            "hashing_scheme_version_v2",
        ] {
            let err = try_compute_hash(&bytes, name).expect_err(name);
            assert!(err.to_string().contains("not one the verifier recomputes"), "{name:?}: {err}");
            assert_eq!(compute_hash(&bytes, name).unwrap(), SENTINEL, "{name:?}");
            assert!(decode_and_hash(&bytes, name).unwrap().is_err(), "{name:?}: not a decode failure");
        }
    }

    #[test]
    fn an_upper_case_contract_id_computes_no_hash() {
        let mut c = create(ident("M", "T"), boolean(true), &["p"]);
        c.contract_id = "00AB".into();
        let p = prepared(&["0"], vec![create_node("0", c)], vec![seed(0, 1)], &["p"]);
        let err = try_compute_hash(&encode(&p), "V2").unwrap_err();
        assert!(err.to_string().contains("not lower-case hex"), "{err}");
        // the same id in lower case hashes
        let mut c = create(ident("M", "T"), boolean(true), &["p"]);
        c.contract_id = "00ab".into();
        let p = prepared(&["0"], vec![create_node("0", c)], vec![seed(0, 1)], &["p"]);
        assert_ne!(try_compute_hash(&encode(&p), "V2").unwrap(), SENTINEL);
        // and inside a value
        let mut ex = exercise("C", &["p"], vec![]);
        ex.chosen_value = Some(contract_id("00AB"));
        let p = prepared(&["0"], vec![exercise_node("0", ex)], vec![seed(0, 1)], &["p"]);
        assert!(try_compute_hash(&encode(&p), "V2").is_err());
    }

    #[test]
    fn a_long_field_in_a_refusal_is_cut() {
        let mut c = create(ident("M", "T"), boolean(true), &["p"]);
        c.contract_id = "Z".repeat(100_000);
        let p = prepared(&["0"], vec![create_node("0", c)], vec![seed(0, 1)], &["p"]);
        let err = try_compute_hash(&encode(&p), "V2").unwrap_err().to_string();
        assert!(err.len() <= MAX_REASON_CHARS + 3, "{} characters", err.len());
        assert!(err.ends_with("..."), "{err}");
        // a short one is kept whole
        let mut c = create(ident("M", "T"), boolean(true), &["p"]);
        c.contract_id = "0Z".into();
        let p = prepared(&["0"], vec![create_node("0", c)], vec![seed(0, 1)], &["p"]);
        let err = try_compute_hash(&encode(&p), "V2").unwrap_err().to_string();
        assert_eq!(err, "`0Z` is not a contract id (not lower-case hex)");
    }

    #[test]
    fn a_max_record_time_computes_no_hash_under_v2_only() {
        let mut p = plain();
        p.metadata.as_mut().unwrap().max_record_time = Some(1);
        let bytes = encode(&p);
        let err = try_compute_hash(&bytes, "V2").unwrap_err();
        assert!(err.to_string().contains("max record time"), "{err}");
        assert_ne!(try_compute_hash(&bytes, "V3").unwrap(), SENTINEL);
    }

    fn nested(levels: usize) -> Value {
        let mut v = boolean(true);
        for _ in 1..levels {
            v = optional(Some(v));
        }
        v
    }

    /// A chain of `nodes` exercises, the last one holding a value nested `values` deep.
    fn deep(nodes: usize, values: usize) -> PreparedTransaction {
        let mut p = prepared(&["0"], vec![], vec![], &["p"]);
        let tx = p.transaction.as_mut().unwrap();
        for i in 0..nodes {
            let children = if i + 1 < nodes { vec![(i + 1).to_string()] } else { vec![] };
            let mut ex = exercise("C", &["p"], children);
            if i + 1 == nodes {
                ex.chosen_value = Some(nested(values));
            }
            tx.nodes.push(exercise_node(&i.to_string(), ex));
            tx.node_seeds.push(seed(i as i32, 1));
        }
        p
    }

    /// Node depths 0..=256 and value depths 0..=256 are accepted.
    const LEVELS: usize = 257;

    /// The deepest transaction the hasher accepts from bytes, as deep as its tree check lets
    /// it, whose deepest node also holds the deepest value that still decodes, hashes on the
    /// two mebibytes an async runtime gives a thread, in an unoptimized build where frames are
    /// largest. One node more is refused.
    #[test]
    fn the_deepest_transaction_from_bytes_fits_a_small_stack() {
        let nodes = crate::structure::MAX_NODE_DEPTH;
        let (values, deepest) = (1..=LEVELS)
            .rev()
            .map(|values| (values, encode(&deep(nodes, values))))
            .find(|(_, bytes)| PreparedTransaction::decode(bytes.as_slice()).is_ok())
            .unwrap();
        assert!(values > 8, "only {values} value levels decode");
        let too_deep = encode(&deep(nodes + 1, values));
        let hashed = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                for scheme in ["V2", "V3"] {
                    assert_ne!(try_compute_hash(&deepest, scheme).unwrap(), SENTINEL);
                    let err = try_compute_hash(&too_deep, scheme).unwrap_err();
                    assert!(err.to_string().contains("deeper"), "{err}");
                }
            })
            .unwrap()
            .join();
        assert!(hashed.is_ok(), "the hasher panicked on a deep transaction");
    }

    /// A value nested as deep as the hasher accepts hashes on a small stack, and one level
    /// deeper is refused.
    #[test]
    fn the_deepest_value_fits_a_small_stack() {
        let cases = [deep(1, LEVELS), deep(1, LEVELS + 1)];
        let hashed = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let [deepest, too_deep] = &cases;
                for scheme in [HashingSchemeVersion::V2, HashingSchemeVersion::V3] {
                    let hash = |p| canton_hashing::hash_prepared_transaction(p, scheme);
                    assert_ne!(hash(deepest).unwrap(), SENTINEL);
                    let err = hash(too_deep).unwrap_err();
                    assert!(err.to_string().contains("deeper"), "{err}");
                }
            })
            .unwrap()
            .join();
        assert!(hashed.is_ok(), "the hasher panicked on a deep value");
    }

    #[test]
    fn many_nodes_and_seeds_hash_in_linear_time() {
        // 10k seeded creates under one exercise; a seed of no node of the transaction is refused
        const N: usize = 10_000;
        let mut nodes: Vec<Node> = (1..=N).map(|i| leaf(&i.to_string())).collect();
        let children = (1..=N).map(|i| i.to_string()).collect();
        nodes.push(exercise_node("0", exercise("C", &["p"], children)));
        let seeds: Vec<NodeSeed> = (0..=N).map(|i| seed(i as i32, 1)).collect();
        let p = prepared(&["0"], nodes, seeds, &["p"]);
        let start = Instant::now();
        assert_ne!(try_compute_hash(&encode(&p), "V2").unwrap(), SENTINEL);
        assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
        let mut stray = p.clone();
        stray.transaction.as_mut().unwrap().node_seeds.push(seed(-1, 2));
        let err = try_compute_hash(&encode(&stray), "V2").unwrap_err();
        assert!(err.to_string().contains("seed"), "{err}");
    }

    #[test]
    fn try_compute_hash_errors_where_compute_hash_returned_the_sentinel() {
        let mut bad_cid = create(ident("M", "T"), boolean(true), &["p"]);
        bad_cid.contract_id = "€".repeat(30);
        let unseeded = exercise_node("0", exercise("C", &["p"], vec![]));
        let mut newer = exercise("C", &["p"], vec![]);
        newer.lf_version = "2.2".into();
        let mut deep = prepared(&["0"], vec![], vec![], &["p"]);
        let tx = deep.transaction.as_mut().unwrap();
        for i in 0..300 {
            let children = if i + 1 < 300 { vec![(i + 1).to_string()] } else { vec![] };
            tx.nodes.push(exercise_node(&i.to_string(), exercise("C", &["p"], children)));
            tx.node_seeds.push(seed(i, 1));
        }
        let failing = [
            // a node that is its own child, directly and through a rollback
            prepared(&["0"], vec![exercise_node("0", exercise("C", &["p"], ids(&["0"])))], vec![seed(0, 0)], &["p"]),
            prepared(
                &["0"],
                vec![exercise_node("0", exercise("C", &["p"], ids(&["1"]))), rollback_node("1", ids(&["0"]))],
                vec![seed(0, 0)],
                &["p"],
            ),
            // a node id listed twice among the nodes
            prepared(&["0"], vec![leaf("0"), leaf("0")], vec![seed(0, 1)], &["p"]),
            // an exercise and a create without their seeds
            prepared(&["0"], vec![unseeded.clone()], vec![], &["p"]),
            prepared(&["0"], vec![leaf("0")], vec![], &["p"]),
            // a contract id that is not hex, a missing node, a newer LF version, too deep
            prepared(&["0"], vec![create_node("0", bad_cid)], vec![seed(0, 1)], &["p"]),
            prepared(&["0"], vec![leaf("1")], vec![seed(1, 1)], &["p"]),
            prepared(&["0"], vec![exercise_node("0", newer)], vec![seed(0, 1)], &["p"]),
            deep,
        ];
        for (i, p) in failing.iter().enumerate() {
            let bytes = encode(p);
            assert_eq!(compute_hash(&bytes, "V2").unwrap(), SENTINEL, "case {i}");
            assert!(try_compute_hash(&bytes, "V2").is_err(), "case {i}");
        }

        let seeded = encode(&prepared(&["0"], vec![unseeded], vec![seed(0, 1)], &["p"]));
        let h = try_compute_hash(&seeded, "V2").unwrap();
        assert_ne!(h, SENTINEL);
        assert_eq!(compute_hash(&seeded, "V2").unwrap(), h);

        // undecodable bytes are an error for both
        assert!(compute_hash(&[0xff], "V2").is_err());
        assert!(try_compute_hash(&[0xff], "V2").is_err());
    }
}
