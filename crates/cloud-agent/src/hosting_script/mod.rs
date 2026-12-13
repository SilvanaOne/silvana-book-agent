//! Auditable, zero-secret TypeScript bundle generator (`join-hosting.ts`) for adding an
//! external Canton validator/participant node as a `CONFIRMATION` or `OBSERVATION` host
//! for a composite 2-of-2 (`P-384 + ML-DSA-65`) Silvana party.
//!
//! Security properties:
//! - Contains ZERO party private keys, ZERO Silvana SDKs, and ZERO cloud dependencies.
//! - Depends ONLY on `@grpc/grpc-js` and `@grpc/proto-loader`.
//! - Uses native `@grpc/proto-loader` service stubs with exact Canton 3.7.7 (`v30`/`v31`) tags.
//! - Pins all audit invariants at the top of `join-hosting.ts` so the external node operator
//!   can read the entire ~220-line script in 2 minutes, run `--dry-run` (enforcing all 8
//!   invariance checks + anti-stealth-proposal check), and then run `--authorize`.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::path::Path;

use anyhow::{Context, Result, ensure};

/// One hosting participant entry pinned into the generated audit script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedHost {
    pub uid: String,
    /// `"PARTICIPANT_PERMISSION_CONFIRMATION"` or `"PARTICIPANT_PERMISSION_OBSERVATION"`.
    pub permission: String,
}

/// Parameters required to generate a self-contained `hosting-bundle-s<serial>/` folder.
#[derive(Clone, Debug)]
pub struct HostingBundleParams {
    pub party_id: String,
    pub decentralized_ns_owners: Vec<String>,
    pub synchronizer_id: String,
    pub serial: u32,
    pub proposal_tx_hash_hex: String,
    pub target_participant_uid: String,
    /// `"PARTICIPANT_PERMISSION_CONFIRMATION"` or `"PARTICIPANT_PERMISSION_OBSERVATION"`.
    pub target_permission: String,
    /// `true` only for post-onboarding `CONFIRMATION` catch-up requiring ACS import.
    pub target_onboarding_flag: bool,
    pub confirmation_threshold: u32,
    pub other_hosts: Vec<PinnedHost>,
    pub operational_key_fingerprints: Vec<String>,
    pub required_package_ids: Vec<String>,
    pub acs_snapshot_sha256: String,
}

/// Exact Canton 3.7.7 (`Splice 0.10.6`, PV 37) wire tags for `com.digitalasset.canton.topology.admin.v30`.
const TOPOLOGY_ADMIN_PROTO: &str = r#"syntax = "proto3";

package com.digitalasset.canton.topology.admin.v30;

message EmptyMsg {}

message SigningPublicKey {
  int32 format = 2;
  bytes public_key = 3;
  int32 scheme = 4;
  repeated int32 usage = 5;
  int32 key_spec = 6;
}

message SigningKeysWithThreshold {
  repeated SigningPublicKey keys = 1;
  uint32 threshold = 2;
}

message CanSignAllMappings {}
message CanSignAllButNamespaceDelegations {}
message CanSignSpecificMappings {
  repeated int32 mappings = 1;
}

message NamespaceDelegation {
  string namespace = 1;
  SigningPublicKey target_key = 2;
  bool is_root_delegation = 3;
  oneof restriction {
    CanSignAllMappings can_sign_all_mappings = 4;
    CanSignAllButNamespaceDelegations can_sign_all_but_namespace_delegations = 5;
    CanSignSpecificMappings can_sign_specific_mappings = 6;
  }
}

message DecentralizedNamespaceDefinition {
  string decentralized_namespace = 1;
  int32 threshold = 2;
  repeated string owners = 3;
}

message SynchronizerTrustCertificate {
  string participant_uid = 1;
  string synchronizer_id = 2;
}

message ProtoTimestamp {
  int64 seconds = 1;
  int32 nanos = 2;
}

message VettedPackage {
  string package_id = 1;
  ProtoTimestamp valid_from_inclusive = 2;
  ProtoTimestamp valid_until_exclusive = 3;
}

message VettedPackages {
  string participant_uid = 1;
  repeated string package_ids = 2;
  repeated VettedPackage packages = 4;
}

message OnboardingMarker {}

message HostingParticipantV30 {
  string participant_uid = 1;
  int32 permission = 2;
  OnboardingMarker onboarding = 3;
}

message PartyToParticipantV30 {
  string party = 1;
  uint32 threshold = 2;
  repeated HostingParticipantV30 participants = 3;
  SigningKeysWithThreshold party_signing_keys = 6;
}

message HostingParticipantV31 {
  string participant_uid = 1;
  int32 permission = 2;
  int32 state = 3; // 0=UNSPECIFIED, 1=NOMINATED, 2=FREEZING, 3=ONBOARDING, 4=ACTIVE
}

message PartyToParticipantV31 {
  string party = 1;
  uint32 threshold = 2;
  repeated HostingParticipantV31 participants = 3;
  SigningKeysWithThreshold party_signing_keys = 4;
}

message StoreId {
  oneof store {
    AuthorizedStore authorized = 1;
    SynchronizerStore synchronizer = 2;
  }
  message SynchronizerStore {
    oneof kind {
      string id = 1;
      string physical_id = 2;
    }
  }
  message AuthorizedStore {}
}

message BaseQuery {
  StoreId store = 1;
  bool proposals = 2;
  int32 operation = 3;
  EmptyMsg head_state = 6;
  optional string client_version = 10;
}

message BaseResult {
  StoreId store = 1;
  int32 operation = 5;
  bytes transaction_hash = 6;
  int32 serial = 7;
  repeated string signed_by_fingerprints = 8;
}

message ListNamespaceDelegationRequest {
  BaseQuery base_query = 1;
  string filter_namespace = 2;
  string filter_target_key_fingerprint = 3;
}

message ListNamespaceDelegationResponse {
  message Result {
    BaseResult context = 1;
    oneof item {
      NamespaceDelegation v30 = 2;
    }
  }
  repeated Result results = 1;
}

message ListDecentralizedNamespaceDefinitionRequest {
  BaseQuery base_query = 1;
  string filter_namespace = 2;
}

message ListDecentralizedNamespaceDefinitionResponse {
  message Result {
    BaseResult context = 1;
    DecentralizedNamespaceDefinition item = 2;
  }
  repeated Result results = 1;
}

message ListSynchronizerTrustCertificateRequest {
  BaseQuery base_query = 1;
  string filter_uid = 2;
}

message ListSynchronizerTrustCertificateResponse {
  message Result {
    BaseResult context = 1;
    SynchronizerTrustCertificate item = 2;
  }
  repeated Result results = 1;
}

message ListVettedPackagesRequest {
  BaseQuery base_query = 1;
  string filter_participant = 2;
}

message ListVettedPackagesResponse {
  message Result {
    BaseResult context = 1;
    VettedPackages item = 2;
  }
  repeated Result results = 1;
}

message ListPartyToParticipantRequest {
  BaseQuery base_query = 1;
  string filter_party = 2;
  string filter_participant = 3;
}

message ListPartyToParticipantResponse {
  message Result {
    BaseResult context = 1;
    oneof item {
      PartyToParticipantV30 v30 = 2;
      PartyToParticipantV31 v31 = 3;
    }
  }
  repeated Result results = 2;
}

message AuthorizeRequest {
  oneof type {
    string transaction_hash = 2;
  }
  bool must_fully_authorize = 3;
  repeated string signed_by = 5;
  StoreId store = 6;
}

message AuthorizeResponse {
  bytes transaction = 1;
}

service TopologyManagerReadService {
  rpc ListNamespaceDelegation(ListNamespaceDelegationRequest) returns (ListNamespaceDelegationResponse);
  rpc ListDecentralizedNamespaceDefinition(ListDecentralizedNamespaceDefinitionRequest) returns (ListDecentralizedNamespaceDefinitionResponse);
  rpc ListSynchronizerTrustCertificate(ListSynchronizerTrustCertificateRequest) returns (ListSynchronizerTrustCertificateResponse);
  rpc ListVettedPackages(ListVettedPackagesRequest) returns (ListVettedPackagesResponse);
  rpc ListPartyToParticipant(ListPartyToParticipantRequest) returns (ListPartyToParticipantResponse);
}

service TopologyManagerWriteService {
  rpc Authorize(AuthorizeRequest) returns (AuthorizeResponse);
}
"#;

/// Exact Canton 3.7.7 (`Splice 0.10.6`, PV 37) wire tags for `com.digitalasset.canton.admin.participant.v30`.
const PARTICIPANT_ADMIN_PROTO: &str = r#"syntax = "proto3";

package com.digitalasset.canton.admin.participant.v30;

message ListConnectedSynchronizersRequest {}
message ListConnectedSynchronizersResponse {
  message Result {
    string synchronizer_alias = 1;
    string synchronizer_id = 2;
    string physical_synchronizer_id = 3;
    bool healthy = 4;
  }
  repeated Result connected_synchronizers = 1;
}

message DisconnectSynchronizerRequest {
  string synchronizer_alias = 1;
}
message DisconnectSynchronizerResponse {}

message ReconnectSynchronizerRequest {
  string synchronizer_alias = 1;
  bool retry = 2;
}
message ReconnectSynchronizerResponse {
  bool connected_successfully = 1;
}

message ImportPartyAcsRequest {
  bytes acs_snapshot = 1;
  optional string synchronizer_id = 2;
  optional string workflow_id_prefix = 3;
  optional int32 contract_import_mode = 4; // 2 = CONTRACT_IMPORT_MODE_VALIDATION
  optional string party_id = 6;
  repeated int32 force_flags = 7; // 1 = IMPORT_PARTY_ACS_FORCE_FLAG_ALLOW_IMPORT_AFTER_ACTIVATION
}
message ImportPartyAcsResponse {}

message ClearPartyOnboardingFlagRequest {
  string party_id = 1;
  string synchronizer_id = 2;
  int64 begin_offset_exclusive = 3;
}
message ClearPartyOnboardingFlagResponse {
  bool onboarded = 1;
}

service SynchronizerConnectivityService {
  rpc ListConnectedSynchronizers(ListConnectedSynchronizersRequest) returns (ListConnectedSynchronizersResponse);
  rpc DisconnectSynchronizer(DisconnectSynchronizerRequest) returns (DisconnectSynchronizerResponse);
  rpc ReconnectSynchronizer(ReconnectSynchronizerRequest) returns (ReconnectSynchronizerResponse);
}

service PartyManagementService {
  rpc ImportPartyAcs(stream ImportPartyAcsRequest) returns (ImportPartyAcsResponse);
  rpc ClearPartyOnboardingFlag(ClearPartyOnboardingFlagRequest) returns (ClearPartyOnboardingFlagResponse);
}
"#;

const PACKAGE_JSON: &str = r#"{
  "name": "silvana-external-hosting-helper",
  "version": "1.0.0",
  "private": true,
  "type": "module",
  "description": "Zero-secret auditable helper to authorize Canton external party hosting on your own validator node",
  "dependencies": {
    "@grpc/grpc-js": "^1.13.4",
    "@grpc/proto-loader": "^0.7.15"
  }
}
"#;

fn js_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn render_join_hosting_ts(params: &HostingBundleParams) -> String {
    let owners_json = serde_json::to_string(&params.decentralized_ns_owners)
        .unwrap_or_else(|_| "[]".to_string());
    let op_fps_json = serde_json::to_string(&params.operational_key_fingerprints)
        .unwrap_or_else(|_| "[]".to_string());
    let req_pkgs_json = serde_json::to_string(&params.required_package_ids)
        .unwrap_or_else(|_| "[]".to_string());
    let mut other_hosts_lines = String::new();
    for h in &params.other_hosts {
        other_hosts_lines.push_str(&format!(
            "  {{ uid: {}, permission: {} }},\n",
            js_string(&h.uid),
            js_string(&h.permission)
        ));
    }

    format!(
        r#"#!/usr/bin/env -S node --experimental-strip-types
// Auditable, zero-secret Canton 3.7.7 (Splice 0.10.6) external hosting helper.
// Inspect the pinned constants below, run `--dry-run`, then run `--authorize`.

import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import {{ fileURLToPath }} from "node:url";
import * as grpc from "@grpc/grpc-js";
import * as protoLoader from "@grpc/proto-loader";

// === PINNED AUDIT CONSTANTS (generated by cloud-agent; verify before running) ===
const EXPECTED_PARTY_ID = {party_id};
const EXPECTED_DECENTRALIZED_NS_OWNERS: string[] = {owners};
const EXPECTED_SYNCHRONIZER_ID = {sync_id};
const EXPECTED_SERIAL = {serial};
const EXPECTED_PROPOSAL_TX_HASH_HEX = {tx_hash};
const EXPECTED_TARGET_PARTICIPANT_UID = {target_uid};
const EXPECTED_MY_PERMISSION = {target_perm};
const EXPECTED_MY_ONBOARDING_FLAG = {onboarding_flag};
const EXPECTED_CONFIRMATION_THRESHOLD = {confirm_threshold};
const EXPECTED_OTHER_HOSTS: Array<{{ uid: string; permission: string }}> = [
{other_hosts}];
const EXPECTED_SIGNING_KEY_FINGERPRINTS: string[] = {op_fps};
const EXPECTED_REQUIRED_PACKAGES: string[] = {req_pkgs};
const EXPECTED_ACS_SNAPSHOT_SHA256 = {acs_sha256};

const PERM_NAME: Record<number, string> = {{
  2: "PARTICIPANT_PERMISSION_CONFIRMATION",
  3: "PARTICIPANT_PERMISSION_OBSERVATION",
}};

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgDef = protoLoader.loadSync(
  [
    path.join(__dirname, "proto/topology_admin.proto"),
    path.join(__dirname, "proto/participant_admin.proto"),
  ],
  {{ keepCase: true, longs: String, enums: Number, defaults: false, oneofs: true }},
);
const root = grpc.loadPackageDefinition(pkgDef) as any;
const topoPkg = root.com.digitalasset.canton.topology.admin.v30;
const partPkg = root.com.digitalasset.canton.admin.participant.v30;

function targetAndCreds(): {{ target: string; creds: grpc.ChannelCredentials }} {{
  const raw = process.env.ADMIN_GRPC_TARGET || "127.0.0.1:5002";
  const creds = raw.startsWith("https://") || process.env.ADMIN_GRPC_TLS === "1"
    ? grpc.credentials.createSsl()
    : grpc.credentials.createInsecure();
  return {{ target: raw.replace(/^https?:\/\//, ""), creds }};
}}

function clientOptions(): grpc.ChannelOptions {{
  const opts: grpc.ChannelOptions = {{}};
  if (process.env.ADMIN_GRPC_AUTHORITY) {{
    opts["grpc.default_authority"] = process.env.ADMIN_GRPC_AUTHORITY.trim();
  }}
  return opts;
}}

function authMeta(): grpc.Metadata {{
  const md = new grpc.Metadata();
  if (process.env.ADMIN_API_JWT) {{
    md.set("authorization", `Bearer ${{process.env.ADMIN_API_JWT.trim()}}`);
  }}
  return md;
}}

const callUnary = <T = any>(client: any, method: string, req: any): Promise<T> =>
  new Promise((resolve, reject) =>
    client[method](req, authMeta(), (err: any, res: T) => (err ? reject(err) : resolve(res)))
  );

function cantonFingerprint(spki: Buffer): string {{
  const h = crypto.createHash("sha256").update(Buffer.from([0, 0, 0, 12])).update(spki).digest("hex");
  return `1220${{h}}`;
}}

function unwrapPtp(row: any) {{
  const isV31 = Boolean(row.v31);
  const p = row.v31 || row.v30;
  if (!p) throw new Error("PartyToParticipant result missing both v30 and v31 payload");
  const hosts = (p.participants || []).map((h: any) => {{
    if (isV31) {{
      const st = Number(h.state);
      if (st !== 3 && st !== 4) {{
        throw new Error(`Unexpected v31 HostingState ${{st}} for participant ${{h.participant_uid}} (expected 3=ONBOARDING or 4=ACTIVE)`);
      }}
    }}
    return {{
      uid: h.participant_uid,
      permission: PERM_NAME[h.permission] || `UNKNOWN_${{h.permission}}`,
      onboarding: isV31 ? Number(h.state) === 3 : Boolean(h.onboarding),
    }};
  }});
  const skwt = p.party_signing_keys || {{ threshold: 0, keys: [] }};
  const keyFps = (skwt.keys || []).map((k: any) => {{
    const fmt = Number(k.format);
    if (fmt !== 4 && fmt !== 3) {{
      throw new Error(`Unexpected SigningPublicKey.format=${{fmt}} (expected 4=DER_X509_SPKI or 3=RAW)`);
    }}
    return cantonFingerprint(Buffer.from(k.public_key));
  }}).sort();
  return {{
    party: p.party,
    threshold: Number(p.threshold),
    hosts,
    signingThreshold: Number(skwt.threshold),
    signingKeyFps: keyFps,
  }};
}}

async function discoverMyUid(readClient: any, syncId = ""): Promise<string> {{
  const res = await callUnary(readClient, "ListSynchronizerTrustCertificate", {{
    base_query: {{ store: {{ authorized: {{}} }}, head_state: {{}}, client_version: "3.7.7" }},
    filter_uid: "",
  }});
  const matches = (res.results || []).filter(
    (r: any) => !syncId || r.item?.synchronizer_id === syncId
  );
  if (matches.length === 0) {{
    throw new Error(`No SynchronizerTrustCertificate found on local node for synchronizer ${{syncId || "(any)"}}`);
  }}
  return matches[0].item.participant_uid;
}}

async function runAuditChecks(readClient: any) {{
  const myUid = await discoverMyUid(readClient, EXPECTED_SYNCHRONIZER_ID);
  if (EXPECTED_TARGET_PARTICIPANT_UID && myUid !== EXPECTED_TARGET_PARTICIPANT_UID) {{
    throw new Error(`Participant UID mismatch: local=${{myUid}}, expected=${{EXPECTED_TARGET_PARTICIPANT_UID}}`);
  }}
  const store = {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }};
  const [, partyNs] = EXPECTED_PARTY_ID.split("::");

  // Check 1: DND threshold == 2 over exact owners, and each owner has strictly 1 self-signed NSD (No-OR-Path)
  const dndResp = await callUnary(readClient, "ListDecentralizedNamespaceDefinition", {{
    base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
    filter_namespace: partyNs,
  }});
  const dnds = dndResp.results || [];
  if (dnds.length !== 1) throw new Error(`Check 1 failed: expected 1 DND for ${{partyNs}}, found ${{dnds.length}}`);
  const dnd = dnds[0].item;
  const actualOwners = [...(dnd.owners || [])].sort();
  const expectedOwners = [...EXPECTED_DECENTRALIZED_NS_OWNERS].sort();
  if (Number(dnd.threshold) !== 2 || JSON.stringify(actualOwners) !== JSON.stringify(expectedOwners)) {{
    throw new Error(`Check 1 failed: DND threshold/owners mismatch (threshold=${{dnd.threshold}}, owners=${{actualOwners}})`);
  }}
  for (const ownerNs of expectedOwners) {{
    const nsdResp = await callUnary(readClient, "ListNamespaceDelegation", {{
      base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
      filter_namespace: ownerNs,
    }});
    const nsds = nsdResp.results || [];
    if (nsds.length !== 1) {{
      throw new Error(`Check 1 (No-OR-Path) failed: owner ${{ownerNs}} has ${{nsds.length}} NSDs (expected strictly 1)`);
    }}
    const nsd = nsds[0].v30;
    if (!nsd?.target_key?.public_key) {{
      throw new Error(`Check 1 (No-OR-Path) failed: owner ${{ownerNs}} NSD missing target_key`);
    }}
    const targetFp = cantonFingerprint(Buffer.from(nsd.target_key.public_key));
    if (targetFp !== ownerNs) {{
      throw new Error(`Check 1 (No-OR-Path) failed: owner ${{ownerNs}} NSD delegates to non-root key ${{targetFp}}`);
    }}
    const hasRestriction = Boolean(
      nsd.can_sign_all_mappings ||
      nsd.can_sign_all_but_namespace_delegations ||
      nsd.can_sign_specific_mappings
    );
    const fullRootDelegation =
      (nsd.is_root_delegation === true && !hasRestriction) ||
      (!nsd.is_root_delegation && Boolean(nsd.can_sign_all_mappings));
    if (!fullRootDelegation) {{
      throw new Error(`Check 1 (No-OR-Path) failed: owner ${{ownerNs}} NSD has invalid or restricted delegation`);
    }}
  }}

  // Checks 2-6: Inspect pending PartyToParticipant proposal for EXPECTED_PARTY_ID
  const ptpResp = await callUnary(readClient, "ListPartyToParticipant", {{
    base_query: {{ store, proposals: true, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
    filter_party: EXPECTED_PARTY_ID,
  }});
  const matches = (ptpResp.results || []).filter(
    (r: any) => Buffer.from(r.context.transaction_hash).toString("hex") === EXPECTED_PROPOSAL_TX_HASH_HEX
  );
  if (matches.length !== 1) {{
    throw new Error(`Check 2/3 failed: expected 1 proposal with hash ${{EXPECTED_PROPOSAL_TX_HASH_HEX}}, found ${{matches.length}}`);
  }}
  const row = matches[0];
  if (Number(row.context.serial) !== EXPECTED_SERIAL || Number(row.context.operation) !== 1) {{
    throw new Error(`Check 2 failed: serial=${{row.context.serial}} (expected ${{EXPECTED_SERIAL}}), op=${{row.context.operation}}`);
  }}
  const ptp = unwrapPtp(row);
  if (ptp.party !== EXPECTED_PARTY_ID) throw new Error(`Check 2 failed: party mismatch ${{ptp.party}}`);
  if (ptp.threshold !== EXPECTED_CONFIRMATION_THRESHOLD) {{
    throw new Error(`Check 5 failed: confirmation threshold ${{ptp.threshold}} != ${{EXPECTED_CONFIRMATION_THRESHOLD}}`);
  }}
  const me = ptp.hosts.find((h: any) => h.uid === myUid);
  if (!me || me.permission !== EXPECTED_MY_PERMISSION || me.onboarding !== EXPECTED_MY_ONBOARDING_FLAG) {{
    throw new Error(`Check 4 failed: target participant entry mismatch: ${{JSON.stringify(me)}}`);
  }}
  const others = ptp.hosts.filter((h: any) => h.uid !== myUid).map((h: any) => ({{ uid: h.uid, permission: h.permission }}));
  const sortHosts = (a: any[]) => [...a].sort((x, y) => x.uid.localeCompare(y.uid));
  if (JSON.stringify(sortHosts(others)) !== JSON.stringify(sortHosts(EXPECTED_OTHER_HOSTS))) {{
    throw new Error(`Check 5 failed: other hosts mismatch: ${{JSON.stringify(others)}}`);
  }}
  const expectedOpFps = [...EXPECTED_SIGNING_KEY_FINGERPRINTS].sort();
  if (ptp.signingThreshold !== 2 || JSON.stringify(ptp.signingKeyFps) !== JSON.stringify(expectedOpFps)) {{
    throw new Error(`Check 6 failed: party_signing_keys invariant mismatch`);
  }}

  // Check 7: Anti-stealth-proposal check — zero other pending proposals naming this participant
  const allProps = await callUnary(readClient, "ListPartyToParticipant", {{
    base_query: {{ store, proposals: true, head_state: {{}}, client_version: "3.7.7" }},
    filter_participant: myUid,
  }});
  const stealth = (allProps.results || []).filter(
    (r: any) => Buffer.from(r.context.transaction_hash).toString("hex") !== EXPECTED_PROPOSAL_TX_HASH_HEX
  );
  if (stealth.length > 0) {{
    throw new Error(`Check 7 (anti-stealth) failed: found ${{stealth.length}} unrelated pending proposal(s) targeting ${{myUid}}`);
  }}

  // Check 8: Vetted DAR check when CONFIRMATION is requested
  if (EXPECTED_MY_PERMISSION === "PARTICIPANT_PERMISSION_CONFIRMATION" && EXPECTED_REQUIRED_PACKAGES.length > 0) {{
    const vetted = await callUnary(readClient, "ListVettedPackages", {{
      base_query: {{ store, proposals: false, head_state: {{}}, client_version: "3.7.7" }},
      filter_participant: myUid,
    }});
    const vettedSet = new Set<string>();
    const nowSec = Math.floor(Date.now() / 1000);
    for (const r of vetted.results || []) {{
      for (const legacyId of r.item?.package_ids || []) vettedSet.add(legacyId);
      for (const p of r.item?.packages || []) {{
        const fromSec = p.valid_from_inclusive?.seconds != null ? Number(p.valid_from_inclusive.seconds) : null;
        const untilSec = p.valid_until_exclusive?.seconds != null ? Number(p.valid_until_exclusive.seconds) : null;
        if (fromSec !== null && nowSec < fromSec) continue;
        if (untilSec !== null && nowSec >= untilSec) continue;
        vettedSet.add(p.package_id);
      }}
    }}
    const missing = EXPECTED_REQUIRED_PACKAGES.filter((id) => !vettedSet.has(id));
    if (missing.length > 0) {{
      throw new Error(`Check 8 failed: missing vetted Daml package(s): ${{missing.join(", ")}}`);
    }}
  }}

  return {{ myUid, ptp }};
}}

async function main() {{
  const args = process.argv.slice(2);
  const {{ target, creds }} = targetAndCreds();
  const opts = clientOptions();
  const readClient = new topoPkg.TopologyManagerReadService(target, creds, opts);
  const writeClient = new topoPkg.TopologyManagerWriteService(target, creds, opts);
  const syncClient = new partPkg.SynchronizerConnectivityService(target, creds, opts);
  const partyClient = new partPkg.PartyManagementService(target, creds, opts);

  if (args.includes("--print-uid")) {{
    const syncs = await callUnary(syncClient, "ListConnectedSynchronizers", {{}});
    const firstSync = syncs.connected_synchronizers?.[0]?.synchronizer_id || "";
    const uid = await discoverMyUid(readClient, firstSync);
    console.log("Participant UID:", uid);
    for (const s of syncs.connected_synchronizers || []) {{
      console.log(`Synchronizer: alias=${{s.synchronizer_alias}} id=${{s.synchronizer_id}}`);
    }}
    return;
  }}

  if (args.includes("--dry-run")) {{
    const res = await runAuditChecks(readClient);
    console.log("ALL 8 AUDIT CHECKS PASSED (dry-run; nothing signed).");
    console.log(JSON.stringify({{ myUid: res.myUid, serial: EXPECTED_SERIAL, party: res.ptp }}, null, 2));
    return;
  }}

  if (args.includes("--prepare-acs-import")) {{
    if (!args.includes("--confirm-synchronizer-disconnect")) {{
      throw new Error("Refusing to disconnect synchronizer without --confirm-synchronizer-disconnect");
    }}
    await runAuditChecks(readClient);
    const syncs = await callUnary(syncClient, "ListConnectedSynchronizers", {{}});
    const targetSync = (syncs.connected_synchronizers || []).find((s: any) => s.synchronizer_id === EXPECTED_SYNCHRONIZER_ID);
    if (!targetSync) throw new Error(`Synchronizer ${{EXPECTED_SYNCHRONIZER_ID}} not connected`);
    const store = {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }};
    console.log(`Authorizing Onboarding proposal ${{EXPECTED_PROPOSAL_TX_HASH_HEX}} while connected to ${{targetSync.synchronizer_alias}}...`);
    await callUnary(writeClient, "Authorize", {{
      transaction_hash: EXPECTED_PROPOSAL_TX_HASH_HEX,
      must_fully_authorize: false,
      store,
    }});
    console.log("Waiting for Onboarding PartyToParticipant mapping to become effective on synchronizer...");
    let effective = false;
    for (let i = 0; i < 60; i++) {{
      const ptpLive = await callUnary(readClient, "ListPartyToParticipant", {{
        base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
        filter_party: EXPECTED_PARTY_ID,
      }});
      if ((ptpLive.results || []).some((r: any) => Number(r.context?.serial) >= EXPECTED_SERIAL)) {{
        effective = true;
        break;
      }}
      await new Promise((r) => setTimeout(r, 1000));
    }}
    if (!effective) {{
      throw new Error(`Timed out waiting for Onboarding PartyToParticipant serial ${{EXPECTED_SERIAL}} to become effective`);
    }}
    console.log(`Disconnecting synchronizer alias=${{targetSync.synchronizer_alias}} for offline ACS import...`);
    fs.writeFileSync(path.join(__dirname, ".hosting-sync-alias"), String(targetSync.synchronizer_alias), "utf8");
    await callUnary(syncClient, "DisconnectSynchronizer", {{ synchronizer_alias: targetSync.synchronizer_alias }});
    console.log("Authorized and disconnected. Next: run --import-acs ./acs-snapshot.gz --begin-offset <positive_offset> once exported.");
    return;
  }}

  const importIdx = args.indexOf("--import-acs");
  if (importIdx !== -1) {{
    const file = args[importIdx + 1];
    if (!file) throw new Error("Missing path after --import-acs");
    if (!/^[0-9a-f]{{64}}$/i.test(EXPECTED_ACS_SNAPSHOT_SHA256)) {{
      throw new Error(
        "Refusing --import-acs: EXPECTED_ACS_SNAPSHOT_SHA256 is unset or invalid. " +
        "Run `cloud-agent hosting export-acs` to pin the 64-hex SHA-256 into join-hosting.ts first."
      );
    }}
    const data = fs.readFileSync(file);
    const actualSha = crypto.createHash("sha256").update(data).digest("hex");
    if (actualSha !== EXPECTED_ACS_SNAPSHOT_SHA256.toLowerCase()) {{
      throw new Error(`ACS snapshot SHA-256 mismatch: actual=${{actualSha}}, expected=${{EXPECTED_ACS_SNAPSHOT_SHA256}}`);
    }}
    const beginOffsetIdx = args.indexOf("--begin-offset");
    if (beginOffsetIdx === -1 || !args[beginOffsetIdx + 1]) {{
      throw new Error("Missing required --begin-offset <positive_integer> (Canton ClearPartyOnboardingFlag requires offset > 0)");
    }}
    const beginOffset = Number(args[beginOffsetIdx + 1]);
    if (!Number.isInteger(beginOffset) || beginOffset <= 0) {{
      throw new Error("Invalid --begin-offset (must be a positive integer > 0)");
    }}
    console.log(`Importing ACS snapshot (${{data.length}} bytes, sha256=${{actualSha}}) with VALIDATION...`);
    await new Promise<void>((resolve, reject) => {{
      const call = partyClient.ImportPartyAcs(authMeta(), (err: any) => (err ? reject(err) : resolve()));
      const CHUNK = 256 * 1024;
      if (data.length === 0) {{
        call.write({{
          acs_snapshot: Buffer.alloc(0),
          synchronizer_id: EXPECTED_SYNCHRONIZER_ID,
          workflow_id_prefix: "silvana-hosting-import",
          contract_import_mode: 2,
          party_id: EXPECTED_PARTY_ID,
          force_flags: [1],
        }});
      }} else {{
        for (let off = 0; off < data.length; off += CHUNK) {{
          call.write({{
            acs_snapshot: data.subarray(off, off + CHUNK),
            synchronizer_id: EXPECTED_SYNCHRONIZER_ID,
            workflow_id_prefix: "silvana-hosting-import",
            contract_import_mode: 2,
            party_id: EXPECTED_PARTY_ID,
            force_flags: [1],
          }});
        }}
      }}
      call.end();
    }});
    const aliasPath = path.join(__dirname, ".hosting-sync-alias");
    const savedAlias = fs.existsSync(aliasPath) ? fs.readFileSync(aliasPath, "utf8").trim() : "";
    const syncs = await callUnary(syncClient, "ListConnectedSynchronizers", {{}});
    const alias = process.env.SYNCHRONIZER_ALIAS || savedAlias || (syncs.connected_synchronizers?.[0]?.synchronizer_alias ?? "global");
    await callUnary(syncClient, "ReconnectSynchronizer", {{ synchronizer_alias: alias, retry: true }});
    for (let i = 0; i < 30; i++) {{
      const cleared = await callUnary(partyClient, "ClearPartyOnboardingFlag", {{
        party_id: EXPECTED_PARTY_ID,
        synchronizer_id: EXPECTED_SYNCHRONIZER_ID,
        begin_offset_exclusive: beginOffset,
      }});
      if (cleared.onboarded) {{
        console.log("ACS imported, synchronizer reconnected, and onboarding flag cleared!");
        return;
      }}
      await new Promise((r) => setTimeout(r, 2000));
    }}
    throw new Error("Timed out waiting for ClearPartyOnboardingFlag to report onboarded=true");
  }}

  if (args.includes("--authorize")) {{
    await runAuditChecks(readClient);
    await callUnary(writeClient, "Authorize", {{
      transaction_hash: EXPECTED_PROPOSAL_TX_HASH_HEX,
      must_fully_authorize: false,
      store: {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }},
    }});
    console.log(`Authorized hosting proposal ${{EXPECTED_PROPOSAL_TX_HASH_HEX}} for ${{EXPECTED_PARTY_ID}} (serial ${{EXPECTED_SERIAL}}).`);
    return;
  }}

  console.error("Usage: node --experimental-strip-types join-hosting.ts [--print-uid | --dry-run | --authorize | --prepare-acs-import --confirm-synchronizer-disconnect | --import-acs <file> --begin-offset <positive_offset>]");
  process.exit(1);
}}

main().catch((err) => {{
  console.error("ERROR:", err?.message || err);
  process.exit(1);
}});
"#,
        party_id = js_string(&params.party_id),
        owners = owners_json,
        sync_id = js_string(&params.synchronizer_id),
        serial = params.serial,
        tx_hash = js_string(&params.proposal_tx_hash_hex),
        target_uid = js_string(&params.target_participant_uid),
        target_perm = js_string(&params.target_permission),
        onboarding_flag = if params.target_onboarding_flag { "true" } else { "false" },
        confirm_threshold = params.confirmation_threshold,
        other_hosts = other_hosts_lines,
        op_fps = op_fps_json,
        req_pkgs = req_pkgs_json,
        acs_sha256 = js_string(&params.acs_snapshot_sha256),
    )
}

fn render_readme(params: &HostingBundleParams) -> String {
    let mode_note = if params.target_onboarding_flag {
        "Post-onboarding CONFIRMATION hosting (requires Offline Party Replication ACS import):\n\
         1. `npm install`\n\
         2. `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --dry-run`\n\
         3. `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --prepare-acs-import --confirm-synchronizer-disconnect`\n\
         4. Obtain `acs-snapshot.gz` and the positive `begin_offset_exclusive` from the party owner (`cloud-agent hosting export-acs`) and run:\n\
            `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --import-acs ./acs-snapshot.gz --begin-offset <positive_offset>`"
    } else {
        "Zero-disconnect 1-step hosting (onboarding serial=1 or live OBSERVATION):\n\
         1. `npm install`\n\
         2. `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --dry-run`\n\
         3. `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --authorize`"
    };
    format!(
        "# Canton External Hosting Bundle (serial {serial})\n\n\
         - **Party ID:** `{party_id}`\n\
         - **Synchronizer:** `{sync_id}`\n\
         - **Target Participant UID:** `{target_uid}`\n\
         - **Permission:** `{perm}`\n\
         - **Confirmation Threshold:** `{thresh}`\n\
         - **Proposal Transaction Hash:** `{tx_hash}`\n\n\
         ## Operator Checklist\n\n\
         Inspect the pinned `EXPECTED_*` constants at the top of `join-hosting.ts` before running.\n\
         This folder contains **zero private keys** and depends only on `@grpc/grpc-js` and `@grpc/proto-loader`.\n\n\
         {mode_note}\n\n\
         Set `ADMIN_API_JWT=<bearer_token>` if your local participant Admin API (`:5002`) requires JWT auth.\n",
        serial = params.serial,
        party_id = params.party_id,
        sync_id = params.synchronizer_id,
        target_uid = params.target_participant_uid,
        perm = params.target_permission,
        thresh = params.confirmation_threshold,
        tx_hash = params.proposal_tx_hash_hex,
    )
}

/// Write `join-hosting.ts`, `package.json`, `proto/{topology_admin,participant_admin}.proto`, and `README.md` into `out_dir`.
pub fn write_hosting_bundle(out_dir: &Path, params: &HostingBundleParams) -> Result<()> {
    ensure!(!params.party_id.is_empty(), "party_id must not be empty");
    ensure!(
        params.decentralized_ns_owners.len() == 2,
        "composite party must pin exactly 2 decentralized namespace root owners"
    );
    ensure!(
        params.operational_key_fingerprints.len() == 2,
        "composite party must pin exactly 2 operational signing key fingerprints"
    );
    let proto_dir = out_dir.join("proto");
    std::fs::create_dir_all(&proto_dir)
        .with_context(|| format!("failed to create {}", proto_dir.display()))?;
    std::fs::write(proto_dir.join("topology_admin.proto"), TOPOLOGY_ADMIN_PROTO)
        .context("failed to write proto/topology_admin.proto")?;
    std::fs::write(proto_dir.join("participant_admin.proto"), PARTICIPANT_ADMIN_PROTO)
        .context("failed to write proto/participant_admin.proto")?;
    std::fs::write(out_dir.join("package.json"), PACKAGE_JSON)
        .context("failed to write package.json")?;
    std::fs::write(out_dir.join("join-hosting.ts"), render_join_hosting_ts(params))
        .context("failed to write join-hosting.ts")?;
    std::fs::write(out_dir.join("README.md"), render_readme(params))
        .context("failed to write README.md")?;
    Ok(())
}

/// Update `EXPECTED_ACS_SNAPSHOT_SHA256` inside an existing `join-hosting.ts` after `export-acs`.
pub fn update_acs_snapshot_sha256(out_dir: &Path, sha256_hex: &str) -> Result<()> {
    let script_path = out_dir.join("join-hosting.ts");
    let content = std::fs::read_to_string(&script_path)
        .with_context(|| format!("failed to read {}", script_path.display()))?;
    let mut replaced = false;
    let updated: Vec<String> = content
        .lines()
        .map(|line| {
            if line.starts_with("const EXPECTED_ACS_SNAPSHOT_SHA256 = ") {
                replaced = true;
                format!("const EXPECTED_ACS_SNAPSHOT_SHA256 = {};", js_string(sha256_hex))
            } else {
                line.to_string()
            }
        })
        .collect();
    ensure!(
        replaced,
        "EXPECTED_ACS_SNAPSHOT_SHA256 constant not found in {}",
        script_path.display()
    );
    std::fs::write(&script_path, format!("{}\n", updated.join("\n")))
        .with_context(|| format!("failed to update {}", script_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_complete_zero_secret_hosting_bundle_and_updates_sha256() {
        let dir_path = std::env::temp_dir().join(format!(
            "silvana-hosting-bundle-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir_all(&dir_path).unwrap();
        struct CleanDir(std::path::PathBuf);
        impl Drop for CleanDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        impl CleanDir {
            fn path(&self) -> &Path {
                &self.0
            }
        }
        let dir = CleanDir(dir_path);
        let params = HostingBundleParams {
            party_id: "alice::1220925ab7dcf0c2706348eb1e5750663443d1c1c29a0f4e2972b3588bbbae2007a4"
                .to_string(),
            decentralized_ns_owners: vec![
                "122019a05eb53ccc9a287fb58ef8f40825923934741551478a9473abd09b7a5e6e57".to_string(),
                "122048423c224c3e2ce833d22dc0505fcb6f7a3582a316690a3ea15b4122d7faa979".to_string(),
            ],
            synchronizer_id: "global-domain::1220abcd".to_string(),
            serial: 2,
            proposal_tx_hash_hex: "1220deadbeef".to_string(),
            target_participant_uid: "PAR::external::1220eeee".to_string(),
            target_permission: "PARTICIPANT_PERMISSION_OBSERVATION".to_string(),
            target_onboarding_flag: false,
            confirmation_threshold: 1,
            other_hosts: vec![PinnedHost {
                uid: "PAR::silvana::12201111".to_string(),
                permission: "PARTICIPANT_PERMISSION_CONFIRMATION".to_string(),
            }],
            operational_key_fingerprints: vec![
                "1220aaaa".to_string(),
                "1220bbbb".to_string(),
            ],
            required_package_ids: vec![],
            acs_snapshot_sha256: String::new(),
        };
        write_hosting_bundle(dir.path(), &params).unwrap();
        let script = std::fs::read_to_string(dir.path().join("join-hosting.ts")).unwrap();
        assert!(script.contains("EXPECTED_PROPOSAL_TX_HASH_HEX = \"1220deadbeef\""));
        assert!(script.contains("Check 7 (anti-stealth)"));
        assert!(script.contains("ListSynchronizerTrustCertificate"));
        assert!(!script.contains("PRIVATE_KEY"));
        let topo = std::fs::read_to_string(dir.path().join("proto/topology_admin.proto")).unwrap();
        assert!(topo.contains("AuthorizedStore authorized = 1;"));
        assert!(topo.contains("SynchronizerStore synchronizer = 2;"));
        assert!(topo.contains("repeated Result results = 2;"));
        let part = std::fs::read_to_string(dir.path().join("proto/participant_admin.proto")).unwrap();
        assert!(part.contains("optional int32 contract_import_mode = 4;"));
        assert!(part.contains("optional string party_id = 6;"));

        update_acs_snapshot_sha256(dir.path(), "0123456789abcdef").unwrap();
        let updated = std::fs::read_to_string(dir.path().join("join-hosting.ts")).unwrap();
        assert!(updated.contains("EXPECTED_ACS_SNAPSHOT_SHA256 = \"0123456789abcdef\";"));
    }
}
