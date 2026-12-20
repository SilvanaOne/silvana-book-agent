//! Canton's value vectors (`ValueHashTest.scala` in Canton's
//! `community/common/src/test/scala/com/digitalasset/canton/protocol/hash/`, Apache-2.0):
//! one value of each type, hashed alone by the value encoding of the node hashes.
//!
//! Canton's test builder adds neither the purpose nor a version byte before the value, and
//! nor does a V3 node builder, so each value is encoded with `Builder::for_node(Scheme::V3)`.
//! Each case carries Canton's digest and the bytes its trace lists; the trace is checked to
//! hash to the digest, so the digest pins those exact bytes.

use super::*;
use api::value::Sum;

fn value(sum: Sum) -> api::Value {
    api::Value { sum: Some(sum) }
}

fn text(s: &str) -> api::Value {
    value(Sum::Text(s.to_string()))
}

/// Canton's `defRef`: package `package`.
fn def_ref(module: &str, name: &str) -> api::Identifier {
    api::Identifier {
        package_id: "package".to_string(),
        module_name: module.to_string(),
        entity_name: name.to_string(),
    }
}

fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// `value` hashes to `digest`, and Canton's `trace` of its encoding hashes to it too.
fn assert_encodes(value: &api::Value, digest: &str, trace: &str) {
    let traced = decode_hex(trace).expect("the trace is lower-case hex");
    assert_eq!(
        hex_of(&Sha256::digest(&traced)),
        digest,
        "the trace hashes to the digest"
    );
    let mut builder = Builder::for_node(Scheme::V3);
    builder.value(value, 0).expect("the value encodes");
    assert_eq!(hex_of(&builder.finish()), digest);
}

#[test]
fn encode_unit_value() {
    assert_encodes(
        &value(Sum::Unit(())),
        "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d",
        "00",
    );
}

#[test]
fn encode_true_value() {
    assert_encodes(
        &value(Sum::Bool(true)),
        "9dcf97a184f32623d11a73124ceb99a5709b083721e878a16d78f596718ba7b2",
        "0101",
    );
}

#[test]
fn encode_false_value() {
    assert_encodes(
        &value(Sum::Bool(false)),
        "47dc540c94ceb704a23875c11273e16bb0b8a87aed84de911f2133568115f254",
        "0100",
    );
}

#[test]
fn encode_text_value() {
    assert_encodes(
        &text("hello world!"),
        "a24821b4741b3616920a37dfccf3b1e271184c82fc89377ab22e5d96d9330e5c",
        "070000000c68656c6c6f20776f726c6421",
    );
}

#[test]
fn encode_numeric_value() {
    assert_encodes(
        &value(Sum::Numeric("125.1002".to_string())),
        "fd23ea3b05b8b0e1d15902cccf7c6c0e6e292f0ae3e96513c8d8cec9d4f9bda9",
        "03000000083132352e31303032",
    );
}

#[test]
fn encode_contract_id_value() {
    assert_encodes(
        &value(Sum::ContractId(
            "0059b59ad7a6b6066e77b91ced54b8282f0e24e7089944685cb8f22f32fcbc4e1b".to_string(),
        )),
        "6a3e241cebc1dc5e7574be0cf122edc9cb65ffc3fa59fb069c5ab3bbb4598414",
        concat!(
            "08000000210059b59ad7a6b6066e77b91ced54b8282f0e24e7089944685cb8f2",
            "2f32fcbc4e1b",
        ),
    );
}

#[test]
fn encode_enum_value() {
    assert_encodes(
        &value(Sum::Enum(api::Enum {
            enum_id: Some(def_ref("module", "name")),
            constructor: "ENUM".to_string(),
        })),
        "9c8f627c22d6871e111e1f5d1980a6a24bcc6311bbc73fd3932a4d79fa9c09f2",
        concat!(
            "0e01000000077061636b61676500000001000000066d6f64756c650000000100",
            "0000046e616d6500000004454e554d",
        ),
    );
}

#[test]
fn encode_int64_value() {
    assert_encodes(
        &value(Sum::Int64(10)),
        "a74730eb88baf5118934d3675ccf50eac1e4e873000ecd75b5917c78ee30ef26",
        "02000000000000000a",
    );
}

#[test]
fn encode_variant_value() {
    assert_encodes(
        &value(Sum::Variant(Box::new(api::Variant {
            variant_id: Some(def_ref("module", "name")),
            constructor: "ENUM".to_string(),
            value: Some(Box::new(value(Sum::Bool(true)))),
        }))),
        "bceee77c48d80db35f237c3877c6711db19a8c135d2d0323c21f01afc2eb7612",
        concat!(
            "0d01000000077061636b61676500000001000000066d6f64756c650000000100",
            "0000046e616d6500000004454e554d0101",
        ),
    );
}

#[test]
fn encode_list_value() {
    assert_encodes(
        &value(Sum::List(api::List {
            elements: vec![text("five"), value(Sum::Int64(5)), value(Sum::Bool(true))],
        })),
        "6049408351d7be2c9d6ae7a1beecf08676fa72955c376c89571a1c5f04f272bd",
        "0a000000030700000004666976650200000000000000050101",
    );
}

#[test]
fn encode_text_map_value() {
    // Canton's text map is sorted by key, and so are the entries a participant sends.
    assert_encodes(
        &value(Sum::TextMap(api::TextMap {
            entries: vec![
                api::text_map::Entry {
                    key: "bar".to_string(),
                    value: Some(text("1284")),
                },
                api::text_map::Entry {
                    key: "foo".to_string(),
                    value: Some(value(Sum::Numeric("31380.0".to_string()))),
                },
            ],
        })),
        "b318100aac8cde766598a0a5bc05451feaec7c90400f75de93100d0c87ec24cf",
        concat!(
            "0b000000020000000362617207000000043132383400000003666f6f03000000",
            "0733313338302e30",
        ),
    );
}

#[test]
fn encode_gen_map_value() {
    assert_encodes(
        &value(Sum::GenMap(api::GenMap {
            entries: vec![
                api::gen_map::Entry {
                    key: Some(value(Sum::Int64(5))),
                    value: Some(text("five")),
                },
                api::gen_map::Entry {
                    key: Some(value(Sum::Int64(10))),
                    value: Some(text("ten")),
                },
            ],
        })),
        "523c5247ed42efa40dd6b0165a01c1b14dcede7b39a1f33a3590fc7defc4a610",
        concat!(
            "0f0000000202000000000000000507000000046669766502000000000000000a",
            "070000000374656e",
        ),
    );
}

#[test]
fn encode_optional_empty_value() {
    assert_encodes(
        &value(Sum::Optional(Box::new(api::Optional { value: None }))),
        "a2c4aed1cf757cd9a509734a267ffc7b1166b55f4c8f9c3e3550c56e743328fc",
        "0900",
    );
}

#[test]
fn encode_optional_defined_value() {
    assert_encodes(
        &value(Sum::Optional(Box::new(api::Optional {
            value: Some(Box::new(text("hello"))),
        }))),
        "dfba7295cf094b6b3ffdf3e44411793264882b38c810f9dff63148890a466171",
        "0901070000000568656c6c6f",
    );
}

#[test]
fn encode_timestamp_value() {
    // Thursday, 24 October 2024 16:43:46 UTC, in microseconds
    assert_encodes(
        &value(Sum::Timestamp(1_729_788_226_000_000)),
        "18efa9ad9adfa83fc3e84cdbe9c4b9f0e7305376e858e5bd909117209111c9d5",
        "040006253bb4bf5480",
    );
}

#[test]
fn encode_date_value() {
    // Thursday, 24 October 2024, in days since the epoch
    assert_encodes(
        &value(Sum::Date(20020)),
        "6892b74f329df4e0fd850c0e4d35384d3a4aef0a2f0f32070172c1f121ff632f",
        "0500004e34",
    );
}

#[test]
fn encode_record_value() {
    assert_encodes(
        &value(Sum::Record(api::Record {
            record_id: Some(def_ref("module", "name")),
            fields: vec![
                api::RecordField {
                    label: "field1".to_string(),
                    value: Some(value(Sum::Bool(true))),
                },
                api::RecordField {
                    label: "field2".to_string(),
                    value: Some(text("hello")),
                },
            ],
        })),
        "ae594f7684700c299af9bc0b83758f2d71836ae6d9ea628d310f0305698df6f2",
        concat!(
            "0c01000000077061636b61676500000001000000066d6f64756c650000000100",
            "0000046e616d650000000201000000066669656c643101010100000006666965",
            "6c6432070000000568656c6c6f",
        ),
    );
}
