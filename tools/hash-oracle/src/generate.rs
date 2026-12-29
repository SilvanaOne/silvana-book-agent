//! Deterministic prepared transactions for the differential tests.
//!
//! Mostly what a participant prepares, with every node kind, value type and metadata
//! field, under hashing scheme V2 or V3; now and then something the agent refuses (a missing
//! seed, node or value, a node listed twice or under itself, which upstream may still hash, a
//! contract id that is not lower-case hex, a serialization version or a contract key the
//! scheme does not cover, a time or count beyond what the encoding holds) or a scheme name it
//! does not implement. The same seed gives the same transaction.

#![allow(clippy::indexing_slicing, reason = "a generator for the tests: a wrong index only stops one of them")]

use api::interactive as ipb;
use api::interactive::transaction::v1 as node;
use api::value::Sum;
use canton_ledger::proto as api;
use prost::Message as _;

/// xorshift64: small, fast and reproducible.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // xorshift never leaves zero; the constant only spreads small seeds
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number below `n` (`n > 0`).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    /// True `percent` times in a hundred.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.next_u64() % 100 < percent
    }

    /// True once in `n` times (`n > 0`).
    pub fn one_in(&mut self, n: u64) -> bool {
        self.next_u64().is_multiple_of(n)
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next_u64().to_le_bytes()[0]).collect()
    }
}

/// One generated case: the prepared transaction's bytes and the scheme name to hash under.
#[derive(Debug, Clone)]
pub struct Case {
    pub bytes: Vec<u8>,
    pub scheme: &'static str,
}

/// The case for `seed`.
pub fn case(seed: u64) -> Case {
    let mut rng = Rng::new(seed);
    let scheme = *rng.pick(&[
        "HASHING_SCHEME_VERSION_V2",
        "V2",
        "HASHING_SCHEME_VERSION_V2",
        "HASHING_SCHEME_VERSION_V3",
        "V3",
        "HASHING_SCHEME_VERSION_V3",
    ]);
    let scheme = if rng.chance(4) {
        *rng.pick(&[
            "",
            "V4",
            "HASHING_SCHEME_VERSION_V4",
            "HASHING_SCHEME_VERSION_UNSPECIFIED",
            "v2",
            "3",
            "V2 ",
        ])
    } else {
        scheme
    };
    let v3 = scheme.ends_with("V3");
    let mut g = Gen { rng, v3 };
    let prepared = g.prepared();
    Case {
        bytes: prepared.encode_to_vec(),
        scheme,
    }
}

struct Gen {
    rng: Rng,
    /// Generate for V3: contract keys and serialization version `2` are fair game.
    v3: bool,
}

const PARTIES: [&str; 6] = [
    "alice::1220aa",
    "bob::1220bb",
    "charlie::1220cc",
    "dso::1220dd",
    "é-party::1220ee",
    "alice::1220aa",
];

impl Gen {
    fn chance(&mut self, percent: u64) -> bool {
        self.rng.chance(percent)
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.rng.one_in(n)
    }

    fn party(&mut self) -> String {
        self.rng.pick(&PARTIES).to_string()
    }

    fn parties(&mut self, max: usize) -> Vec<String> {
        let n = self.rng.below(max + 1);
        (0..n).map(|_| self.party()).collect()
    }

    fn text(&mut self) -> String {
        self.rng
            .pick(&[
                "",
                "a",
                "hello world!",
                "1284",
                "Ünïcödé €",
                "dotted.name",
                "x".repeat(40).as_str(),
            ])
            .to_string()
    }

    fn label(&mut self) -> String {
        self.rng
            .pick(&["amount", "owner", "field1", "Some", "None", "ENUM", "émoji"])
            .to_string()
    }

    /// Mostly a valid contract id; now and then one a hasher refuses.
    fn contract_id(&mut self) -> String {
        if !self.one_in(100) {
            let mut id = String::from("00");
            id.push_str(&hex::encode(self.rng.bytes(32)));
            if self.chance(30) {
                // a suffix, as a contract id from another synchronizer has
                id.push_str(&hex::encode(self.rng.bytes(3)));
            }
            id
        } else {
            self.rng
                .pick(&["00AB", "abc", "0g", "", "é0", "+f", "00ff"])
                .to_string()
        }
    }

    fn identifier(&mut self) -> api::Identifier {
        let package_id = if self.chance(80) {
            hex::encode(self.rng.bytes(32))
        } else {
            "package".to_string()
        };
        api::Identifier {
            package_id,
            module_name: self
                .rng
                .pick(&["Splice.Amulet", "M", "A.B.C", "module"])
                .to_string(),
            entity_name: self.rng.pick(&["Amulet", "T", "U.V", "name"]).to_string(),
        }
    }

    fn opt_identifier(&mut self) -> Option<api::Identifier> {
        self.chance(60).then(|| self.identifier())
    }

    fn value(&mut self, depth: usize) -> api::Value {
        if self.one_in(400) {
            return api::Value { sum: None };
        }
        let scalar = depth >= 4 || self.chance(55);
        let sum = if scalar {
            match self.rng.below(9) {
                0 => Sum::Unit(()),
                1 => Sum::Bool(self.chance(50)),
                2 => Sum::Int64(self.rng.next_u64() as i64),
                3 => Sum::Numeric(
                    self.rng
                        .pick(&["0", "125.1002", "-1.0000000000", "31380.0"])
                        .to_string(),
                ),
                4 => Sum::Timestamp(self.rng.next_u64() as i64),
                5 => Sum::Date(self.rng.next_u64() as i32),
                6 => Sum::Party(self.party()),
                7 => Sum::Text(self.text()),
                _ => Sum::ContractId(self.contract_id()),
            }
        } else {
            let n = self.rng.below(4);
            match self.rng.below(7) {
                0 => Sum::Optional(Box::new(api::Optional {
                    value: self.chance(70).then(|| Box::new(self.value(depth + 1))),
                })),
                1 => Sum::List(api::List {
                    elements: (0..n).map(|_| self.value(depth + 1)).collect(),
                }),
                2 => Sum::TextMap(api::TextMap {
                    entries: (0..n)
                        .map(|_| api::text_map::Entry {
                            key: self.text(),
                            value: (!self.one_in(200)).then(|| self.value(depth + 1)),
                        })
                        .collect(),
                }),
                3 => Sum::GenMap(api::GenMap {
                    entries: (0..n)
                        .map(|_| api::gen_map::Entry {
                            key: (!self.one_in(200)).then(|| self.value(depth + 1)),
                            value: (!self.one_in(200)).then(|| self.value(depth + 1)),
                        })
                        .collect(),
                }),
                4 => Sum::Record(api::Record {
                    record_id: self.opt_identifier(),
                    fields: (0..n)
                        .map(|_| api::RecordField {
                            label: if self.chance(20) {
                                String::new()
                            } else {
                                self.label()
                            },
                            value: (!self.one_in(200)).then(|| self.value(depth + 1)),
                        })
                        .collect(),
                }),
                5 => Sum::Variant(Box::new(api::Variant {
                    variant_id: self.opt_identifier(),
                    constructor: self.label(),
                    value: (!self.one_in(200)).then(|| Box::new(self.value(depth + 1))),
                })),
                _ => Sum::Enum(api::Enum {
                    enum_id: self.opt_identifier(),
                    constructor: self.label(),
                }),
            }
        };
        api::Value { sum: Some(sum) }
    }

    /// The serialization version of a node: `2.1` mostly, `2` (contract keys) under V3,
    /// and now and then one neither scheme covers.
    fn lf_version(&mut self) -> String {
        if self.one_in(100) {
            return self
                .rng
                .pick(&["2.2", "3", "", "2.dev", "1.17"])
                .to_string();
        }
        if self.v3 && self.chance(40) {
            "2"
        } else {
            "2.1"
        }
        .to_string()
    }

    /// A key when the node's version has keys (and now and then when it does not).
    fn key(&mut self, lf_version: &str) -> Option<ipb::GlobalKeyWithMaintainers> {
        let keyed = if lf_version == "2" {
            self.chance(60)
        } else {
            self.one_in(100)
        };
        keyed.then(|| self.global_key())
    }

    fn global_key(&mut self) -> ipb::GlobalKeyWithMaintainers {
        ipb::GlobalKeyWithMaintainers {
            key: (!self.one_in(200)).then(|| {
                let hash_len = if self.one_in(200) { 31 } else { 32 };
                ipb::GlobalKey {
                    template_id: (!self.one_in(200)).then(|| self.identifier()),
                    package_name: self.text(),
                    key: (!self.one_in(200)).then(|| self.value(1)),
                    hash: self.rng.bytes(hash_len),
                }
            }),
            maintainers: self.parties(2),
        }
    }

    fn by_key(&mut self, lf_version: &str) -> bool {
        if lf_version == "2" {
            self.chance(30)
        } else {
            self.one_in(200)
        }
    }

    fn create(&mut self) -> node::Create {
        let lf_version = self.lf_version();
        node::Create {
            contract_id: self.contract_id(),
            package_name: self.text(),
            template_id: (!self.one_in(200)).then(|| self.identifier()),
            argument: (!self.one_in(200)).then(|| self.value(0)),
            signatories: self.parties(3),
            stakeholders: self.parties(3),
            key: self.key(&lf_version),
            lf_version,
        }
    }

    fn exercise(&mut self, children: Vec<String>) -> node::Exercise {
        let lf_version = self.lf_version();
        node::Exercise {
            contract_id: self.contract_id(),
            package_name: self.text(),
            template_id: (!self.one_in(200)).then(|| self.identifier()),
            signatories: self.parties(3),
            stakeholders: self.parties(3),
            acting_parties: self.parties(3),
            interface_id: self.opt_identifier(),
            choice_id: self.label(),
            chosen_value: (!self.one_in(200)).then(|| self.value(0)),
            consuming: self.chance(50),
            children,
            exercise_result: self.chance(70).then(|| self.value(0)),
            choice_observers: self.parties(2),
            key: self.key(&lf_version),
            by_key: self.by_key(&lf_version),
            lf_version,
        }
    }

    fn fetch(&mut self) -> node::Fetch {
        let lf_version = self.lf_version();
        node::Fetch {
            contract_id: self.contract_id(),
            package_name: self.text(),
            template_id: (!self.one_in(200)).then(|| self.identifier()),
            signatories: self.parties(3),
            stakeholders: self.parties(3),
            acting_parties: self.parties(3),
            interface_id: self.opt_identifier(),
            key: self.key(&lf_version),
            by_key: self.by_key(&lf_version),
            lf_version,
        }
    }

    fn query_by_key(&mut self) -> node::QueryByKey {
        // a lookup by key is at serialization version `2`, keys' version
        let lf_version = if self.one_in(50) {
            self.lf_version()
        } else {
            "2".to_string()
        };
        node::QueryByKey {
            package_name: self.text(),
            template_id: (!self.one_in(200)).then(|| self.identifier()),
            exhaustive: self.chance(50),
            key: (!self.one_in(50)).then(|| self.global_key()),
            result: (0..self.rng.below(3)).map(|_| self.contract_id()).collect(),
            lf_version,
        }
    }

    fn transaction(&mut self) -> ipb::DamlTransaction {
        #[derive(Clone, Copy, PartialEq)]
        enum Kind {
            Create,
            Exercise,
            Fetch,
            Rollback,
            QueryByKey,
        }
        let n = 1 + self.rng.below(10);
        let kinds: Vec<Kind> = (0..n)
            .map(|_| match self.rng.below(100) {
                0..=29 => Kind::Create,
                30..=69 => Kind::Exercise,
                70..=84 => Kind::Fetch,
                85..=94 => Kind::Rollback,
                _ if self.v3 => Kind::QueryByKey,
                _ => *self
                    .rng
                    .pick(&[Kind::Create, Kind::Exercise, Kind::Fetch, Kind::QueryByKey]),
            })
            .collect();
        // A tree: each node after the first goes under an earlier node that has children,
        // or becomes a root.
        let mut roots = vec!["0".to_string()];
        let mut children: Vec<Vec<String>> = vec![Vec::new(); n];
        for j in 1..n {
            let parents: Vec<usize> = (0..j)
                .filter(|&i| matches!(kinds[i], Kind::Exercise | Kind::Rollback))
                .collect();
            if parents.is_empty() || self.chance(20) {
                roots.push(j.to_string());
            } else {
                let parent = *self.rng.pick(&parents);
                children[parent].push(j.to_string());
            }
        }
        // Now and then a tree that is not one.
        if self.chance(3) {
            // a node listed twice
            let j = self.rng.below(n).to_string();
            match self.rng.below(2) {
                0 => roots.push(j),
                _ => children[self.rng.below(n)].push(j),
            }
        }
        if self.chance(2) {
            // a node under itself or under a descendant
            let i = self.rng.below(n);
            children[i].push(self.rng.below(i + 1).to_string());
        }
        if self.chance(2) {
            roots.push(n.to_string()); // a node that is not there
        }
        let mut nodes = Vec::with_capacity(n);
        let mut node_seeds = Vec::new();
        for (i, kind) in kinds.iter().enumerate() {
            let node_type = match kind {
                Kind::Create => node::node::NodeType::Create(self.create()),
                Kind::Exercise => {
                    node::node::NodeType::Exercise(self.exercise(children[i].clone()))
                }
                Kind::Fetch => node::node::NodeType::Fetch(self.fetch()),
                Kind::Rollback => node::node::NodeType::Rollback(node::Rollback {
                    children: children[i].clone(),
                }),
                Kind::QueryByKey => node::node::NodeType::QueryByKey(self.query_by_key()),
            };
            if matches!(kind, Kind::Create | Kind::Exercise) && !self.one_in(100) {
                let seed_len = if self.one_in(200) { 16 } else { 32 };
                let seed = self.rng.bytes(seed_len);
                node_seeds.push(ipb::daml_transaction::NodeSeed {
                    node_id: i as i32,
                    seed,
                });
            } else if self.chance(3) {
                // a seed for a node without one, or for no node at all
                let node_id = if self.chance(50) {
                    i as i32
                } else {
                    -1 - i as i32
                };
                node_seeds.push(ipb::daml_transaction::NodeSeed {
                    node_id,
                    seed: self.rng.bytes(32),
                });
            }
            let empty = self.one_in(200);
            nodes.push(ipb::daml_transaction::Node {
                node_id: i.to_string(),
                versioned_node: Some(ipb::daml_transaction::node::VersionedNode::V1(node::Node {
                    node_type: (!empty).then_some(node_type),
                })),
            });
        }
        if self.chance(2) && n > 1 {
            // a node id used twice
            nodes[1].node_id = "0".to_string();
        }
        if self.chance(5) {
            // nodes in another order than their ids
            nodes.reverse();
        }
        let version = if self.one_in(100) {
            self.rng.pick(&["2.2", "", "2.dev"]).to_string()
        } else if self.v3 && self.chance(50) {
            "2".to_string()
        } else {
            "2.1".to_string()
        };
        ipb::DamlTransaction {
            version,
            roots,
            nodes,
            node_seeds,
        }
    }

    fn metadata(&mut self) -> ipb::Metadata {
        let inputs = self.rng.below(4);
        let mut input_contracts: Vec<ipb::metadata::InputContract> = (0..inputs)
            .map(|_| ipb::metadata::InputContract {
                contract: (!self.one_in(200))
                    .then(|| ipb::metadata::input_contract::Contract::V1(self.create())),
                created_at: if self.one_in(200) {
                    u64::MAX
                } else {
                    self.rng.next_u64() >> 12
                },
                event_blob: self.rng.bytes(4),
            })
            .collect();
        if self.chance(10) && !input_contracts.is_empty() {
            // the same contract twice, last entry wins
            let mut again = input_contracts[0].clone();
            again.created_at = again.created_at.wrapping_add(1);
            input_contracts.push(again);
        }
        let time = |g: &mut Gen| {
            if g.one_in(200) {
                u64::MAX
            } else {
                g.rng.next_u64() >> 12
            }
        };
        ipb::Metadata {
            submitter_info: self.chance(99).then(|| ipb::metadata::SubmitterInfo {
                act_as: self.parties(3),
                command_id: self.text(),
            }),
            synchronizer_id: self.text(),
            mediator_group: if self.one_in(100) {
                u32::MAX
            } else {
                self.rng.below(4) as u32
            },
            transaction_uuid: self.text(),
            preparation_time: time(self),
            input_contracts,
            min_ledger_effective_time: if self.chance(50) {
                Some(time(self))
            } else {
                None
            },
            max_ledger_effective_time: if self.chance(50) {
                Some(time(self))
            } else {
                None
            },
            max_record_time: if self.chance(if self.v3 { 50 } else { 5 }) {
                Some(time(self))
            } else {
                None
            },
            ..Default::default()
        }
    }

    fn prepared(&mut self) -> ipb::PreparedTransaction {
        ipb::PreparedTransaction {
            transaction: self.chance(99).then(|| self.transaction()),
            metadata: self.chance(99).then(|| self.metadata()),
        }
    }
}

/// `bytes` with a few bytes overwritten, cut or extended, at positions `rng` picks.
pub fn mutate(rng: &mut Rng, bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    if out.is_empty() {
        let len = rng.below(64);
        return rng.bytes(len);
    }
    match rng.below(4) {
        0 => {
            let at = rng.below(out.len());
            out[at] = rng.next_u64().to_le_bytes()[0];
        }
        1 => {
            for _ in 0..4 {
                let at = rng.below(out.len());
                out[at] = rng.next_u64().to_le_bytes()[0];
            }
        }
        2 => out.truncate(rng.below(out.len())),
        _ => {
            let extra = rng.below(32);
            out.extend(rng.bytes(extra));
        }
    }
    out
}
