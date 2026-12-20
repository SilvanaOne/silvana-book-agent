// Adapted from canton-rust-sdk (https://github.com/nodejumper-org/canton-rust-sdk):
// fuzz/fuzz_targets/prepared_transaction_hash.rs at release 0.3.4 (commit 6a1629a).
//
// Copyright 2026 NODEJUMPER
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file
// except in compliance with the License. A copy is in LICENSE at the repository root, or at
// http://www.apache.org/licenses/LICENSE-2.0. Distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//
// Modified from the original: the bytes go to both the agent's hasher and canton-ledger's
// (through `hash_oracle::answers`), under the scheme names the agent is given, and the two
// answers must be the same, besides neither panicking nor hanging.

//! The hash a prepared transaction is signed over, recomputed from bytes a
//! participant chose. Whatever decodes is hashed under both schemes; the
//! answer may be an error and must not be a panic or a hang.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    for scheme in [
        "HASHING_SCHEME_VERSION_UNSPECIFIED",
        "HASHING_SCHEME_VERSION_V2",
        "HASHING_SCHEME_VERSION_V3",
        "V2",
        "V3",
    ] {
        let answers = hash_oracle::answers(data, scheme);
        assert!(answers.agree(), "{scheme}: {answers:?}");
    }
});
