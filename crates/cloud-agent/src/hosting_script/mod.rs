//! Auditable, zero-secret TypeScript bundle generator (`join-hosting.ts`) for adding an
//! external Canton validator/participant node as a `CONFIRMATION` or `OBSERVATION` host
//! for a composite 2-of-2 (`P-384 + ML-DSA-65`) Silvana party.
//!
//! Security properties:
//! - Contains ZERO party private keys, ZERO Silvana SDKs, and ZERO cloud dependencies.
//! - Depends ONLY on `@grpc/grpc-js` and `@grpc/proto-loader`.
//! - Uses native `@grpc/proto-loader` service stubs with exact Canton 3.7.7 (`v30`/`v31`) tags.
//! - Pins all audit invariants at the top of `join-hosting.ts` so the external node operator
//!   can read the entire script in ~2 minutes (requires Node.js `>= 22.6.0` for
//!   `--experimental-strip-types`), run `--dry-run` (enforcing all 8 invariance checks +
//!   anti-stealth-proposal check), and then run `--authorize` (or `--prepare-acs-import` +
//!   `--import-acs` when `EXPECTED_MY_ONBOARDING_FLAG === true`).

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

message PublicKey {
  oneof key {
    SigningPublicKey signing_public_key = 1;
    bytes encryption_public_key = 2;
  }
}

message OwnerToKeyMapping {
  string member = 1;
  repeated PublicKey public_keys = 2;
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

message ProtoDuration {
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

message TimeRange {
  ProtoTimestamp from = 1;
  ProtoTimestamp until = 2;
}

message BaseQuery {
  StoreId store = 1;
  bool proposals = 2;
  int32 operation = 3;
  oneof time_query {
    EmptyMsg head_state = 6;
    TimeRange range = 7;
  }
  optional string client_version = 10;
}

message BaseResult {
  StoreId store = 1;
  ProtoTimestamp sequenced = 2;
  ProtoTimestamp valid_from = 3;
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

message ListOwnerToKeyMappingRequest {
  BaseQuery base_query = 1;
  string filter_key_owner_type = 2;
  string filter_key_owner_uid = 3;
}

message ListOwnerToKeyMappingResponse {
  message Result {
    BaseResult context = 1;
    OwnerToKeyMapping item = 2;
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
  ProtoDuration wait_to_become_effective = 7;
}

message AuthorizeResponse {
  bytes transaction = 1;
}

service TopologyManagerReadService {
  rpc ListNamespaceDelegation(ListNamespaceDelegationRequest) returns (ListNamespaceDelegationResponse);
  rpc ListDecentralizedNamespaceDefinition(ListDecentralizedNamespaceDefinitionRequest) returns (ListDecentralizedNamespaceDefinitionResponse);
  rpc ListOwnerToKeyMapping(ListOwnerToKeyMappingRequest) returns (ListOwnerToKeyMappingResponse);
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

message ProtoTimestamp {
  int64 seconds = 1;
  int32 nanos = 2;
}

message ProtoDuration {
  int64 seconds = 1;
  int32 nanos = 2;
}

message ParticipantCommonStatus {
  string uid = 1;
}
message ParticipantStatusInfo {
  ParticipantCommonStatus common_status = 1;
}
message ParticipantStatusRequest {}
message ParticipantStatusResponse {
  ParticipantStatusInfo status = 1;
}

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
  ProtoDuration wait_for_activation_timeout = 4;
}
message ClearPartyOnboardingFlagResponse {
  bool onboarded = 1;
  ProtoTimestamp earliest_retry_timestamp = 2;
}

message GetHighestOffsetByTimestampRequest {
  string synchronizer_id = 1;
  ProtoTimestamp timestamp = 2;
  bool force = 3;
}
message GetHighestOffsetByTimestampResponse {
  int64 ledger_offset = 1;
}

service ParticipantStatusService {
  rpc ParticipantStatus(ParticipantStatusRequest) returns (ParticipantStatusResponse);
}

service SynchronizerConnectivityService {
  rpc ListConnectedSynchronizers(ListConnectedSynchronizersRequest) returns (ListConnectedSynchronizersResponse);
  rpc DisconnectSynchronizer(DisconnectSynchronizerRequest) returns (DisconnectSynchronizerResponse);
  rpc ReconnectSynchronizer(ReconnectSynchronizerRequest) returns (ReconnectSynchronizerResponse);
}

service PartyManagementService {
  rpc ImportPartyAcs(stream ImportPartyAcsRequest) returns (ImportPartyAcsResponse);
  rpc ClearPartyOnboardingFlag(ClearPartyOnboardingFlagRequest) returns (ClearPartyOnboardingFlagResponse);
  rpc GetHighestOffsetByTimestamp(GetHighestOffsetByTimestampRequest) returns (GetHighestOffsetByTimestampResponse);
}
"#;

fn render_package_json() -> &'static str {
    r#"{
  "name": "silvana-external-hosting-helper",
  "version": "1.0.0",
  "private": true,
  "type": "module",
  "engines": {
    "node": ">=22.6.0"
  },
  "description": "Zero-secret auditable helper to authorize Canton external party hosting on your own validator node",
  "dependencies": {
    "@grpc/grpc-js": "^1.13.4",
    "@grpc/proto-loader": "^0.7.15"
  }
}
"#
}

fn strip_par_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("PAR::")
        .unwrap_or(trimmed)
        .to_string()
}

fn validate_sha256_hex(raw: &str) -> Result<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    ensure!(
        normalized.len() == 64 && normalized.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid ACS snapshot SHA-256 hex (expected 64 hex characters, got {} chars)",
        normalized.len()
    );
    Ok(normalized)
}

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
    let target_uid = strip_par_prefix(&params.target_participant_uid);
    let tx_hash_lower = params.proposal_tx_hash_hex.trim().to_ascii_lowercase();
    let acs_sha_lower = params.acs_snapshot_sha256.trim().to_ascii_lowercase();
    let mut other_hosts_lines = String::new();
    for h in &params.other_hosts {
        other_hosts_lines.push_str(&format!(
            "  {{ uid: {}, permission: {} }},\n",
            js_string(&strip_par_prefix(&h.uid)),
            js_string(&h.permission)
        ));
    }
    let usage_header = if params.target_onboarding_flag {
        "// Requires Node.js >= 22.6.0. Inspect the pinned constants below, run `--dry-run`,\n\
         // then run `--prepare-acs-import --confirm-synchronizer-disconnect` followed by `--import-acs ./acs-snapshot.gz`."
    } else {
        "// Requires Node.js >= 22.6.0. Inspect the pinned constants below, run `--dry-run`, then run `--authorize`."
    };

    format!(
        r#"#!/usr/bin/env -S node --experimental-strip-types
// Auditable, zero-secret Canton 3.7.7 (Splice 0.10.6) external hosting helper.
{usage_header}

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
  const opts: grpc.ChannelOptions = {{
    "grpc.max_receive_message_length": 64 * 1024 * 1024,
    "grpc.max_send_message_length": 64 * 1024 * 1024,
  }};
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

const callUnary = <T = any>(client: any, method: string, req: any, timeoutMs = 45_000): Promise<T> =>
  new Promise((resolve, reject) =>
    client[method](req, authMeta(), {{ deadline: new Date(Date.now() + timeoutMs) }}, (err: any, res: T) => (err ? reject(err) : resolve(res)))
  );

function isAmbiguousAuthorizeError(err: any): boolean {{
  const code = typeof err?.code === "number" ? err.code : -1;
  // Permanent gRPC errors must fail fast without masking auth/validation failures:
  // INVALID_ARGUMENT=3, NOT_FOUND=5, PERMISSION_DENIED=7, FAILED_PRECONDITION=9,
  // UNIMPLEMENTED=12, UNAUTHENTICATED=16
  if (code === 3 || code === 5 || code === 7 || code === 9 || code === 12 || code === 16) {{
    return false;
  }}
  // Ambiguous/transient gRPC codes: UNKNOWN=2, DEADLINE_EXCEEDED=4, ALREADY_EXISTS=6, ABORTED=10, UNAVAILABLE=14
  if (code === 2 || code === 4 || code === 6 || code === 10 || code === 14) {{
    return true;
  }}
  const msg = String(err?.details || err?.message || err || "").toLowerCase();
  return (
    msg.includes("deadline") ||
    msg.includes("timed out") ||
    msg.includes("timeout") ||
    msg.includes("already exists") ||
    msg.includes("already_exists")
  );
}}

const ED25519_SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");
const ED25519_SPKI_NULL_PREFIX = Buffer.from("302c300706032b65700500032100", "hex");

function cantonFingerprint(spki: Buffer): string {{
  const h = crypto.createHash("sha256").update(Buffer.from([0, 0, 0, 12])).update(spki).digest("hex");
  return `1220${{h}}`;
}}

function signingKeyFingerprint(k: any): string {{
  const fmt = Number(k.format || 0);
  if (fmt !== 2 && fmt !== 3 && fmt !== 4) {{
    throw new Error(`Unexpected SigningPublicKey.format=${{fmt}} (expected 2=DER, 3=RAW, or 4=DER_X509_SPKI)`);
  }}
  const raw = Buffer.from(k.public_key);
  const keySpec = Number(k.key_spec || 0);
  const scheme = Number(k.scheme || 0);
  const isEd25519 = keySpec === 1 || (keySpec === 0 && scheme === 1);
  let keyBytes = raw;
  if (isEd25519 && fmt === 4) {{
    if (raw.length === 44 && raw.subarray(0, 12).equals(ED25519_SPKI_PREFIX)) {{
      keyBytes = raw.subarray(12);
    }} else if (raw.length === 46 && raw.subarray(0, 14).equals(ED25519_SPKI_NULL_PREFIX)) {{
      keyBytes = raw.subarray(14);
    }}
  }}
  return cantonFingerprint(keyBytes);
}}

function parsePositiveInt64Decimal(raw: unknown): string | null {{
  if (typeof raw !== "string" && typeof raw !== "number" && typeof raw !== "bigint") {{
    return null;
  }}
  const s = String(raw).trim();
  if (!/^[1-9][0-9]*$/.test(s)) {{
    return null;
  }}
  try {{
    const v = BigInt(s);
    if (v > 0n && v <= 9223372036854775807n) {{
      return s;
    }}
  }} catch (_e) {{
    return null;
  }}
  return null;
}}

function protoTimestampToMs(ts: any): number | null {{
  if (ts == null) return null;
  return Number(ts.seconds ?? 0) * 1000 + Math.floor(Number(ts.nanos ?? 0) / 1e6);
}}

function formatProtoTimestamp(ts: any): string {{
  if (!ts || ts.seconds == null) return "";
  const sec = Number(ts.seconds);
  if (!Number.isFinite(sec) || sec <= 0) return "";
  return new Date(sec * 1000).toISOString();
}}

function rowPartyOf(r: any): string {{
  return String(r?.v31?.party || r?.v30?.party || "");
}}

function readScopedBeginOffset(beginOffsetPath: string, participantUid: string): string | null {{
  if (!fs.existsSync(beginOffsetPath)) return null;
  try {{
    const saved = JSON.parse(fs.readFileSync(beginOffsetPath, "utf8"));
    if (
      saved?.party === EXPECTED_PARTY_ID &&
      saved?.synchronizer === EXPECTED_SYNCHRONIZER_ID &&
      saved?.participantUid === participantUid &&
      Number(saved?.serial) === EXPECTED_SERIAL &&
      String(saved?.txHash || "").toLowerCase() === EXPECTED_PROPOSAL_TX_HASH_HEX
    ) {{
      return parsePositiveInt64Decimal(saved?.offset);
    }}
  }} catch (_e) {{
    // Ignore malformed or unscoped .hosting-begin-offset.
  }}
  return null;
}}

function writeScopedBeginOffset(beginOffsetPath: string, participantUid: string, offset: string): void {{
  fs.writeFileSync(
    beginOffsetPath,
    JSON.stringify({{
      party: EXPECTED_PARTY_ID,
      synchronizer: EXPECTED_SYNCHRONIZER_ID,
      participantUid,
      serial: EXPECTED_SERIAL,
      txHash: EXPECTED_PROPOSAL_TX_HASH_HEX,
      offset,
    }}, null, 2) + "\n",
    "utf8",
  );
}}

async function resolvePreActivationOffsetFromTopology(
  readClient: any,
  partyClient: any,
  store: any,
  activeRespHint: any,
  retryTimeoutMs: number,
): Promise<string | null> {{
  const deadline = Date.now() + Math.max(0, retryTimeoutMs);
  let attempt = 0;
  let lastRetryLogMs = 0;
  let resolvedRow: any = null;
  while (attempt === 0 || Date.now() < deadline) {{
    try {{
      if (!resolvedRow && attempt === 0 && activeRespHint) {{
        resolvedRow = (activeRespHint.results || []).find(
          (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID && Number(r.context?.serial) === EXPECTED_SERIAL
        ) || null;
      }}
      if (!resolvedRow) {{
        const rangeResp = await callUnary(readClient, "ListPartyToParticipant", {{
          base_query: {{ store, proposals: false, operation: 1, range: {{}}, client_version: "3.7.7" }},
          filter_party: EXPECTED_PARTY_ID,
        }}, 20_000);
        resolvedRow = (rangeResp.results || []).find(
          (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID && Number(r.context?.serial) === EXPECTED_SERIAL
        ) || null;
      }}
      if (resolvedRow) {{
        const ts = resolvedRow?.context?.valid_from || resolvedRow?.context?.sequenced;
        if (ts) {{
          const totalNs = BigInt(ts.seconds ?? 0) * 1_000_000_000n + BigInt(ts.nanos ?? 0) - 1_000n;
          if (totalNs <= 0n) {{
            return null;
          }}
          const sec = totalNs / 1_000_000_000n;
          const nanos = Number(totalNs % 1_000_000_000n);
          const offResp = await callUnary(partyClient, "GetHighestOffsetByTimestamp", {{
            synchronizer_id: EXPECTED_SYNCHRONIZER_ID,
            timestamp: {{ seconds: sec.toString(), nanos }},
            force: true,
          }}, 20_000);
          const resolvedOff = parsePositiveInt64Decimal(offResp?.ledger_offset);
          if (resolvedOff) {{
            return resolvedOff;
          }}
        }} else {{
          resolvedRow = null;
        }}
      }}
    }} catch (e: any) {{
      const code = typeof e?.code === "number" ? e.code : -1;
      if (code === 7 || code === 16) {{
        throw e;
      }}
      if (code === 11 || code === 9 || code === 14 || code === 4) {{
        const now = Date.now();
        if (attempt === 0 || now - lastRetryLogMs >= 10_000) {{
          console.log(`Retrying fallback GetHighestOffsetByTimestamp (code=${{code}}: ${{e?.message || e}})...`);
          lastRetryLogMs = now;
        }}
      }} else {{
        console.warn(`Warning: fallback GetHighestOffsetByTimestamp failed (${{e?.message || e}})`);
        return null;
      }}
    }}
    attempt++;
    if (Date.now() >= deadline) break;
    await new Promise((r) => setTimeout(r, 1500));
  }}
  return null;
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
  const keyFps = (skwt.keys || []).map((k: any) => signingKeyFingerprint(k)).sort();
  return {{
    party: p.party,
    threshold: Number(p.threshold),
    hosts,
    signingThreshold: Number(skwt.threshold),
    signingKeyFps: keyFps,
  }};
}}

function verifyPtpInvariants(
  ptp: any,
  myUid: string,
  opts: {{ allowClearedOnboarding: boolean }},
) {{
  if (ptp.party !== EXPECTED_PARTY_ID) {{
    throw new Error(`Check 2 failed: party mismatch ${{ptp.party}}`);
  }}
  if (ptp.threshold !== EXPECTED_CONFIRMATION_THRESHOLD) {{
    throw new Error(`Check 5 failed: confirmation threshold ${{ptp.threshold}} != ${{EXPECTED_CONFIRMATION_THRESHOLD}}`);
  }}
  const me = ptp.hosts.find((h: any) => h.uid === myUid);
  const myOnboardingOk = !EXPECTED_MY_ONBOARDING_FLAG
    ? !me?.onboarding
    : opts.allowClearedOnboarding
      ? true
      : me?.onboarding === true;
  if (!me || me.permission !== EXPECTED_MY_PERMISSION || !myOnboardingOk) {{
    throw new Error(`Check 4 failed: target participant entry mismatch: ${{JSON.stringify(me)}}`);
  }}
  const otherEntries = ptp.hosts.filter((h: any) => h.uid !== myUid);
  const onboardingOthers = otherEntries.filter((h: any) => Boolean(h.onboarding));
  if (onboardingOthers.length > 0) {{
    throw new Error(
      `Check 5 failed: unexpected onboarding=true on existing host(s): ${{JSON.stringify(onboardingOthers)}}`
    );
  }}
  const others = otherEntries.map((h: any) => ({{ uid: h.uid, permission: h.permission }}));
  const sortHosts = (a: any[]) => [...a].sort((x, y) => x.uid.localeCompare(y.uid));
  if (JSON.stringify(sortHosts(others)) !== JSON.stringify(sortHosts(EXPECTED_OTHER_HOSTS))) {{
    throw new Error(`Check 5 failed: other hosts mismatch: ${{JSON.stringify(others)}}`);
  }}
  const expectedOpFps = [...EXPECTED_SIGNING_KEY_FINGERPRINTS].sort();
  if (ptp.signingThreshold !== 2 || JSON.stringify(ptp.signingKeyFps) !== JSON.stringify(expectedOpFps)) {{
    throw new Error(`Check 6 failed: party_signing_keys invariant mismatch`);
  }}
}}

async function checkVettedPackages(readClient: any, myUid: string) {{
  if (EXPECTED_MY_PERMISSION === "PARTICIPANT_PERMISSION_CONFIRMATION" && EXPECTED_REQUIRED_PACKAGES.length > 0) {{
    const store = {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }};
    const vetted = await callUnary(readClient, "ListVettedPackages", {{
      base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
      filter_participant: myUid,
    }});
    const vettedSet = new Set<string>();
    const nowMs = Date.now();
    for (const r of vetted.results || []) {{
      const rowUid = String(r.item?.participant_uid || "").replace(/^PAR::/, "");
      if (rowUid !== myUid) continue;
      for (const legacyId of r.item?.package_ids || []) vettedSet.add(legacyId);
      for (const p of r.item?.packages || []) {{
        const fromMs = protoTimestampToMs(p.valid_from_inclusive);
        const untilMs = protoTimestampToMs(p.valid_until_exclusive);
        if (fromMs !== null && nowMs < fromMs) continue;
        if (untilMs !== null && nowMs >= untilMs) continue;
        vettedSet.add(p.package_id);
      }}
    }}
    const missing = EXPECTED_REQUIRED_PACKAGES.filter((id) => !vettedSet.has(id));
    if (missing.length > 0) {{
      throw new Error(`Check 8 failed: missing vetted Daml package(s): ${{missing.join(", ")}}`);
    }}
  }}
}}

async function checkConflictingProposals(
  readClient: any,
  store: any,
  myUid: string,
  ptpProposalResults: any[],
) {{
  // Check 7: Anti-stealth-proposal check — hard-fail on conflicting pending proposals for
  // EXPECTED_PARTY_ID, and warn on unrelated parties' pending proposals mentioning myUid
  const conflictingSameParty = ptpProposalResults.filter(
    (r: any) =>
      rowPartyOf(r) === EXPECTED_PARTY_ID &&
      Buffer.from(r.context.transaction_hash).toString("hex").toLowerCase() !== EXPECTED_PROPOSAL_TX_HASH_HEX
  );
  const allProps = await callUnary(readClient, "ListPartyToParticipant", {{
    base_query: {{ store, proposals: true, head_state: {{}}, client_version: "3.7.7" }},
    filter_participant: myUid,
  }});
  const samePartyFromAll = (allProps.results || []).filter((r: any) => {{
    const hashHex = Buffer.from(r.context.transaction_hash).toString("hex").toLowerCase();
    return hashHex !== EXPECTED_PROPOSAL_TX_HASH_HEX && rowPartyOf(r) === EXPECTED_PARTY_ID;
  }});
  const totalConflicting = Math.max(conflictingSameParty.length, samePartyFromAll.length);
  if (totalConflicting > 0) {{
    throw new Error(`Check 7 (anti-stealth) failed: found ${{totalConflicting}} conflicting pending proposal(s) for party ${{EXPECTED_PARTY_ID}}`);
  }}
  const unrelatedProps = (allProps.results || []).filter((r: any) => {{
    const hashHex = Buffer.from(r.context.transaction_hash).toString("hex").toLowerCase();
    return hashHex !== EXPECTED_PROPOSAL_TX_HASH_HEX && rowPartyOf(r) !== EXPECTED_PARTY_ID;
  }});
  if (unrelatedProps.length > 0) {{
    console.warn(
      `WARNING (Check 7): found ${{unrelatedProps.length}} unrelated pending proposal(s) for other parties naming ${{myUid}}; proceeding because none target ${{EXPECTED_PARTY_ID}}.`
    );
  }}
}}

async function discoverMyUid(readClient: any, statusClient: any, syncId = ""): Promise<string> {{
  if (statusClient) {{
    try {{
      const st = await callUnary(statusClient, "ParticipantStatus", {{}});
      const rawUid = String(st?.status?.common_status?.uid || "").trim();
      if (rawUid) {{
        return rawUid.replace(/^PAR::/, "");
      }}
    }} catch (_e) {{
      // Fall back to ListSynchronizerTrustCertificate if ParticipantStatusService is unavailable.
    }}
  }}
  const res = await callUnary(readClient, "ListSynchronizerTrustCertificate", {{
    base_query: {{ store: {{ authorized: {{}} }}, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
    filter_uid: "",
  }});
  const matches = (res.results || []).filter(
    (r: any) => !syncId || r.item?.synchronizer_id === syncId
  );
  if (matches.length === 0) {{
    throw new Error(`No SynchronizerTrustCertificate found on local node for synchronizer ${{syncId || "(any)"}}`);
  }}
  return String(matches[0].item.participant_uid || "").replace(/^PAR::/, "");
}}

async function queryMyAuthorizedFps(
  readClient: any,
  store: any,
  myUid: string,
): Promise<{{ fps: string[]; complete: boolean }}> {{
  const fps = new Set<string>();
  const uidParts = myUid.split("::");
  const myNs = uidParts.length >= 2 ? uidParts[uidParts.length - 1] : "";
  let complete = false;
  if (myNs) {{
    fps.add(myNs);
    try {{
      const nsdResp = await callUnary(readClient, "ListNamespaceDelegation", {{
        base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
        filter_namespace: myNs,
      }});
      for (const r of nsdResp.results || []) {{
        if (r.v30?.namespace === myNs && r.v30?.target_key?.public_key) {{
          fps.add(signingKeyFingerprint(r.v30.target_key));
        }}
      }}
      complete = true;
    }} catch (_e) {{
      // Best-effort namespace delegation fingerprint discovery.
    }}
  }}
  try {{
    const otkResp = await callUnary(readClient, "ListOwnerToKeyMapping", {{
      base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
      filter_key_owner_type: "PAR",
      filter_key_owner_uid: myUid,
    }});
    for (const r of otkResp.results || []) {{
      for (const pk of r.item?.public_keys || []) {{
        if (pk?.signing_public_key?.public_key) {{
          fps.add(signingKeyFingerprint(pk.signing_public_key));
        }}
      }}
    }}
  }} catch (_e) {{
    // Best-effort owner-to-key fingerprint discovery.
  }}
  return {{ fps: Array.from(fps), complete }};
}}

async function runAuditChecks(readClient: any, statusClient: any) {{
  const myUid = await discoverMyUid(readClient, statusClient, EXPECTED_SYNCHRONIZER_ID);
  if (EXPECTED_TARGET_PARTICIPANT_UID && myUid !== EXPECTED_TARGET_PARTICIPANT_UID) {{
    throw new Error(`Participant UID mismatch: local=${{myUid}}, expected=${{EXPECTED_TARGET_PARTICIPANT_UID}}`);
  }}
  const store = {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }};
  const partyParts = EXPECTED_PARTY_ID.split("::");
  const partyNs = partyParts.length === 2 && partyParts[0] && partyParts[1] ? partyParts[1] : "";
  if (!partyNs) {{
    throw new Error(`Check 1 failed: invalid EXPECTED_PARTY_ID (missing "::namespace"): ${{EXPECTED_PARTY_ID}}`);
  }}
  const {{ fps: myAuthorizedFps, complete: myAuthorizedFpsComplete }} = await queryMyAuthorizedFps(readClient, store, myUid);

  // Check 1: DND threshold == 2 over exact owners, and each owner has strictly 1 self-signed NSD (No-OR-Path)
  const dndResp = await callUnary(readClient, "ListDecentralizedNamespaceDefinition", {{
    base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
    filter_namespace: partyNs,
  }});
  const dnds = dndResp.results || [];
  if (dnds.length !== 1) throw new Error(`Check 1 failed: expected 1 DND for ${{partyNs}}, found ${{dnds.length}}`);
  const dnd = dnds[0].item;
  if (dnd?.decentralized_namespace !== partyNs) {{
    throw new Error(`Check 1 failed: DND namespace mismatch (${{dnd?.decentralized_namespace}} != ${{partyNs}})`);
  }}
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
    if (nsd?.namespace !== ownerNs) {{
      throw new Error(`Check 1 (No-OR-Path) failed: NSD namespace mismatch (${{nsd?.namespace}} != ${{ownerNs}})`);
    }}
    if (!nsd?.target_key?.public_key) {{
      throw new Error(`Check 1 (No-OR-Path) failed: owner ${{ownerNs}} NSD missing target_key`);
    }}
    const targetFp = signingKeyFingerprint(nsd.target_key);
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
    base_query: {{ store, proposals: true, head_state: {{}}, client_version: "3.7.7" }},
    filter_party: EXPECTED_PARTY_ID,
  }});
  const ptpPartyResults = (ptpResp.results || []).filter(
    (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID
  );
  const matches = ptpPartyResults.filter(
    (r: any) => Buffer.from(r.context.transaction_hash).toString("hex").toLowerCase() === EXPECTED_PROPOSAL_TX_HASH_HEX
  );
  if (matches.length === 0) {{
    // Idempotency check (Check 4): if the proposal already became effective on the synchronizer
    // (serial >= EXPECTED_SERIAL), verify all PTP invariants, Check 7, and Check 8 before succeeding.
    const activeResp = await callUnary(readClient, "ListPartyToParticipant", {{
      base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
      filter_party: EXPECTED_PARTY_ID,
    }});
    const activeRow = (activeResp.results || []).find(
      (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID && Number(r.context?.serial) >= EXPECTED_SERIAL
    );
    if (activeRow) {{
      const activePtp = unwrapPtp(activeRow);
      verifyPtpInvariants(activePtp, myUid, {{ allowClearedOnboarding: EXPECTED_MY_ONBOARDING_FLAG }});
      await checkConflictingProposals(readClient, store, myUid, ptpPartyResults);
      await checkVettedPackages(readClient, myUid);
      return {{
        myUid,
        ptp: activePtp,
        beforeSigners: [] as string[],
        myAuthorizedFps,
        myAuthorizedFpsComplete,
        alreadyActive: true,
      }};
    }}
    throw new Error(`Check 2/3 failed: expected 1 proposal with hash ${{EXPECTED_PROPOSAL_TX_HASH_HEX}}, found 0`);
  }}
  if (matches.length !== 1) {{
    throw new Error(`Check 2/3 failed: expected 1 proposal with hash ${{EXPECTED_PROPOSAL_TX_HASH_HEX}}, found ${{matches.length}}`);
  }}
  const row = matches[0];
  if (Number(row.context.serial) !== EXPECTED_SERIAL || Number(row.context.operation) !== 1) {{
    throw new Error(`Check 2 failed: serial=${{row.context.serial}} (expected ${{EXPECTED_SERIAL}}), op=${{row.context.operation}}`);
  }}
  const ptp = unwrapPtp(row);
  verifyPtpInvariants(ptp, myUid, {{ allowClearedOnboarding: false }});

  // Check 7: Anti-stealth-proposal check
  await checkConflictingProposals(readClient, store, myUid, ptpPartyResults);

  // Check 8: Vetted DAR check when CONFIRMATION is requested
  await checkVettedPackages(readClient, myUid);

  const beforeSigners: string[] = [...(row.context?.signed_by_fingerprints || [])];
  return {{ myUid, ptp, beforeSigners, myAuthorizedFps, myAuthorizedFpsComplete, alreadyActive: false }};
}}

async function main() {{
  const args = process.argv.slice(2);
  const modeFlags = ["--print-uid", "--dry-run", "--prepare-acs-import", "--import-acs", "--authorize"];
  const activeModes = modeFlags.filter((flag) => args.includes(flag));
  if (activeModes.length > 1) {{
    throw new Error(`Mutually exclusive mode flags specified: ${{activeModes.join(", ")}}. Pass only one mode.`);
  }}
  const {{ target, creds }} = targetAndCreds();
  const opts = clientOptions();
  const readClient = new topoPkg.TopologyManagerReadService(target, creds, opts);
  const writeClient = new topoPkg.TopologyManagerWriteService(target, creds, opts);
  const partStatus = new partPkg.ParticipantStatusService(target, creds, opts);
  const syncClient = new partPkg.SynchronizerConnectivityService(target, creds, opts);
  const partyClient = new partPkg.PartyManagementService(target, creds, opts);

  try {{
    if (args.includes("--print-uid")) {{
      const syncs = await callUnary(syncClient, "ListConnectedSynchronizers", {{}});
      const firstSync = syncs.connected_synchronizers?.[0]?.synchronizer_id || "";
      const uid = await discoverMyUid(readClient, partStatus, firstSync);
      console.log("Participant UID:", uid);
      for (const s of syncs.connected_synchronizers || []) {{
        console.log(`Synchronizer: alias=${{s.synchronizer_alias}} id=${{s.synchronizer_id}}`);
      }}
      return;
    }}

    if (args.includes("--dry-run")) {{
      const res = await runAuditChecks(readClient, partStatus);
      if (res.alreadyActive) {{
        console.log("ALL 8 AUDIT CHECKS PASSED (hosting already ACTIVE on synchronizer; dry-run; nothing signed).");
      }} else {{
        console.log("ALL 8 AUDIT CHECKS PASSED (dry-run; nothing signed).");
      }}
      console.log(JSON.stringify({{ myUid: res.myUid, serial: EXPECTED_SERIAL, alreadyActive: res.alreadyActive, party: res.ptp }}, null, 2));
      return;
    }}

    if (args.includes("--prepare-acs-import")) {{
      if (!EXPECTED_MY_ONBOARDING_FLAG) {{
        throw new Error(
          "Refusing --prepare-acs-import: this bundle pins EXPECTED_MY_ONBOARDING_FLAG=false (zero-disconnect hosting). " +
          "Use --authorize instead."
        );
      }}
      if (!args.includes("--confirm-synchronizer-disconnect")) {{
        throw new Error("Refusing to disconnect synchronizer without --confirm-synchronizer-disconnect");
      }}
      const audit = await runAuditChecks(readClient, partStatus);
      const activeMe = audit.ptp.hosts.find((h: any) => h.uid === audit.myUid);
      if (audit.alreadyActive && activeMe && !activeMe.onboarding) {{
        console.log("Party hosting is already fully ACTIVE (onboarding flag already cleared); nothing to prepare or disconnect.");
        return;
      }}
      const syncs = await callUnary(syncClient, "ListConnectedSynchronizers", {{}});
      const connectedList: any[] = syncs.connected_synchronizers || [];
      const targetSync = connectedList.find((s: any) => s.synchronizer_id === EXPECTED_SYNCHRONIZER_ID);
      if (!targetSync && audit.alreadyActive) {{
        console.log("Onboarding PartyToParticipant mapping is already effective and synchronizer is already disconnected. Next: run --import-acs ./acs-snapshot.gz");
        return;
      }}
      if (!targetSync) throw new Error(`Synchronizer ${{EXPECTED_SYNCHRONIZER_ID}} not connected`);
      if (connectedList.length > 1) {{
        const otherAliases = connectedList
          .filter((s: any) => s.synchronizer_id !== EXPECTED_SYNCHRONIZER_ID)
          .map((s: any) => String(s.synchronizer_alias || s.synchronizer_id));
        throw new Error(
          `Refusing --prepare-acs-import: participant is connected to ${{connectedList.length}} synchronizers ` +
          `(other connected synchronizers: ${{otherAliases.join(", ")}}). Disconnect other synchronizers first before offline ACS import.`
        );
      }}
      const store = {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }};
      const beginOffsetPath = path.join(__dirname, ".hosting-begin-offset");
      if (audit.alreadyActive) {{
        console.log(`Onboarding PartyToParticipant mapping is already effective on synchronizer (serial >= ${{EXPECTED_SERIAL}}); proceeding to disconnect ${{targetSync.synchronizer_alias}}...`);
        if (!readScopedBeginOffset(beginOffsetPath, audit.myUid)) {{
          try {{
            const preOff = await resolvePreActivationOffsetFromTopology(readClient, partyClient, store, null, 10_000);
            if (preOff) {{
              writeScopedBeginOffset(beginOffsetPath, audit.myUid, preOff);
              console.log(`Recorded pre-activation local participant ledger offset ${{preOff}} to .hosting-begin-offset.`);
            }} else {{
              console.warn("Warning: could not pre-record local ledger offset from topology valid_from/sequenced timestamp before disconnect; --import-acs will retry resolution after reconnect.");
            }}
          }} catch (e: any) {{
            console.warn(`Warning: could not pre-record local ledger offset before disconnect (${{e?.message || e}}); --import-acs will retry resolution after reconnect.`);
          }}
        }}
      }} else {{
        try {{
          const offResp = await callUnary(partyClient, "GetHighestOffsetByTimestamp", {{
            synchronizer_id: EXPECTED_SYNCHRONIZER_ID,
            timestamp: {{ seconds: Math.floor(Date.now() / 1000) + 3600, nanos: 0 }},
            force: true,
          }});
          const localOff = parsePositiveInt64Decimal(offResp?.ledger_offset);
          if (localOff) {{
            writeScopedBeginOffset(beginOffsetPath, audit.myUid, localOff);
            console.log(`Recorded pre-activation local participant ledger offset ${{localOff}} to .hosting-begin-offset.`);
          }}
        }} catch (e: any) {{
          console.warn(`Warning: could not pre-record local ledger offset via GetHighestOffsetByTimestamp (${{e?.message || e}}); --import-acs will resolve it from topology valid_from/sequenced timestamp.`);
        }}
        console.log(`Authorizing Onboarding proposal ${{EXPECTED_PROPOSAL_TX_HASH_HEX}} while connected to ${{targetSync.synchronizer_alias}}...`);
        let authErr: any = null;
        try {{
          await callUnary(writeClient, "Authorize", {{
            transaction_hash: EXPECTED_PROPOSAL_TX_HASH_HEX,
            must_fully_authorize: false,
            store,
            wait_to_become_effective: {{ seconds: 30, nanos: 0 }},
          }}, 60_000);
        }} catch (e: any) {{
          if (!isAmbiguousAuthorizeError(e)) {{
            throw e;
          }}
          authErr = e;
          console.log(`Authorize returned an ambiguous/transient error (${{e?.message || e}}); polling HeadState up to 180s to verify whether authorization took effect...`);
        }}
        console.log("Waiting for Onboarding PartyToParticipant mapping to become effective on synchronizer (up to 180s)...");
        let effective = false;
        let lastPollErr: any = null;
        const pollDeadline = Date.now() + 180_000;
        while (Date.now() < pollDeadline) {{
          try {{
            const ptpLive = await callUnary(readClient, "ListPartyToParticipant", {{
              base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
              filter_party: EXPECTED_PARTY_ID,
            }}, 20_000);
            const activeRow = (ptpLive.results || []).find(
              (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID && Number(r.context?.serial) >= EXPECTED_SERIAL
            );
            if (activeRow) {{
              const activePtp = unwrapPtp(activeRow);
              if (activePtp.party === EXPECTED_PARTY_ID && activePtp.hosts.some((h: any) => h.uid === audit.myUid)) {{
                effective = true;
                break;
              }}
            }}
            lastPollErr = null;
          }} catch (e: any) {{
            // Tolerate transient admin API read errors while waiting for synchronizer propagation.
            lastPollErr = e;
          }}
          await new Promise((r) => setTimeout(r, 1000));
        }}
        if (!effective) {{
          const detail = [
            authErr ? `authorizeErr=${{authErr?.message || authErr}}` : "",
            lastPollErr ? `lastPollErr=${{lastPollErr?.message || lastPollErr}}` : "",
          ].filter(Boolean).join("; ");
          throw new Error(
            `Timed out after 180s waiting for Onboarding PartyToParticipant serial ${{EXPECTED_SERIAL}} to become effective` +
            (detail ? ` (${{detail}})` : "")
          );
        }}
      }}
      console.log(`Disconnecting synchronizer alias=${{targetSync.synchronizer_alias}} for offline ACS import...`);
      fs.writeFileSync(
        path.join(__dirname, ".hosting-sync-alias"),
        JSON.stringify({{
          synchronizer: EXPECTED_SYNCHRONIZER_ID,
          participantUid: audit.myUid,
          alias: String(targetSync.synchronizer_alias),
        }}, null, 2) + "\n",
        "utf8",
      );
      await callUnary(syncClient, "DisconnectSynchronizer", {{ synchronizer_alias: targetSync.synchronizer_alias }});
      console.log("Authorized and disconnected. Next: run --import-acs ./acs-snapshot.gz once exported.");
      return;
    }}

    const importIdx = args.indexOf("--import-acs");
    if (importIdx !== -1) {{
      if (!EXPECTED_MY_ONBOARDING_FLAG) {{
        throw new Error(
          "Refusing --import-acs: this bundle pins EXPECTED_MY_ONBOARDING_FLAG=false (zero-disconnect hosting does not require ACS import). " +
          "Use --authorize instead."
        );
      }}
      const file = args[importIdx + 1];
      if (!file || file.startsWith("-")) throw new Error("Missing path after --import-acs");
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
      let explicitBeginOffset: string | null = null;
      const beginOffsetIdx = args.indexOf("--begin-offset");
      if (beginOffsetIdx !== -1) {{
        const rawOffset = args[beginOffsetIdx + 1];
        if (!rawOffset) {{
          throw new Error("Missing value after --begin-offset (must be a positive int64 integer > 0)");
        }}
        const parsed = parsePositiveInt64Decimal(rawOffset);
        if (!parsed) {{
          throw new Error("Invalid --begin-offset (must be a positive int64 integer > 0)");
        }}
        explicitBeginOffset = parsed;
      }}

      const store = {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }};
      const myUid = await discoverMyUid(readClient, partStatus, EXPECTED_SYNCHRONIZER_ID);
      if (EXPECTED_TARGET_PARTICIPANT_UID && myUid !== EXPECTED_TARGET_PARTICIPANT_UID) {{
        throw new Error(`Participant UID mismatch: local=${{myUid}}, expected=${{EXPECTED_TARGET_PARTICIPANT_UID}}`);
      }}
      const syncsResp = await callUnary(syncClient, "ListConnectedSynchronizers", {{}});
      const connectedSyncs: any[] = syncsResp.connected_synchronizers || [];
      let activeResp = await callUnary(readClient, "ListPartyToParticipant", {{
        base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
        filter_party: EXPECTED_PARTY_ID,
      }});
      let activeRow = (activeResp.results || []).find(
        (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID && Number(r.context?.serial) >= EXPECTED_SERIAL
      );
      let activePtp = activeRow ? unwrapPtp(activeRow) : null;
      let verifiedActivePtp = false;
      if (activePtp) {{
        verifyPtpInvariants(activePtp, myUid, {{ allowClearedOnboarding: true }});
        verifiedActivePtp = true;
      }}
      const activeMe = activePtp ? activePtp.hosts.find((h: any) => h.uid === myUid) : null;

      const aliasPath = path.join(__dirname, ".hosting-sync-alias");
      const ensureReconnected = async (connected: any[]) => {{
        if (connected.some((s: any) => s.synchronizer_id === EXPECTED_SYNCHRONIZER_ID)) {{
          return;
        }}
        let savedAlias = "";
        if (fs.existsSync(aliasPath)) {{
          try {{
            const saved = JSON.parse(fs.readFileSync(aliasPath, "utf8"));
            if (
              saved?.synchronizer === EXPECTED_SYNCHRONIZER_ID &&
              saved?.participantUid === myUid &&
              typeof saved?.alias === "string" &&
              saved.alias.trim().length > 0
            ) {{
              savedAlias = saved.alias.trim();
            }}
          }} catch (_e) {{
            savedAlias = "";
          }}
        }}
        const alias = process.env.SYNCHRONIZER_ALIAS?.trim() || savedAlias || "global";
        const reconn = await callUnary(syncClient, "ReconnectSynchronizer", {{ synchronizer_alias: alias, retry: true }});
        if (reconn?.connected_successfully !== true) {{
          throw new Error(`ReconnectSynchronizer failed for alias=${{alias}} (connected_successfully=${{Boolean(reconn?.connected_successfully)}})`);
        }}
      }};

      if (activeMe && !activeMe.onboarding) {{
        await ensureReconnected(connectedSyncs);
        console.log("Party onboarding flag is already cleared and hosting is ACTIVE!");
        return;
      }}

      const importedMarkerPath = path.join(__dirname, ".hosting-acs-imported");
      let alreadyImported = false;
      if (fs.existsSync(importedMarkerPath)) {{
        try {{
          const marker = JSON.parse(fs.readFileSync(importedMarkerPath, "utf8"));
          if (
            marker?.party === EXPECTED_PARTY_ID &&
            marker?.synchronizer === EXPECTED_SYNCHRONIZER_ID &&
            marker?.participantUid === myUid &&
            Number(marker?.serial) === EXPECTED_SERIAL &&
            String(marker?.txHash || "").toLowerCase() === EXPECTED_PROPOSAL_TX_HASH_HEX &&
            String(marker?.sha256 || "").toLowerCase() === actualSha
          ) {{
            alreadyImported = true;
          }}
        }} catch (_e) {{
          alreadyImported = false;
        }}
      }}

      if (alreadyImported) {{
        console.log(`ACS snapshot (sha256=${{actualSha}}) already imported per .hosting-acs-imported; skipping ImportPartyAcs and resuming reconnect/onboarding clearance...`);
      }} else {{
        if (connectedSyncs.length > 0) {{
          const connectedAliases = connectedSyncs.map((s: any) => String(s.synchronizer_alias || s.synchronizer_id));
          throw new Error(
            `Refusing ImportPartyAcs while participant is still connected to synchronizer(s): ${{connectedAliases.join(", ")}}. ` +
            "Run --prepare-acs-import --confirm-synchronizer-disconnect first."
          );
        }}
        await checkVettedPackages(readClient, myUid);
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
        fs.writeFileSync(
          importedMarkerPath,
          JSON.stringify({{
            party: EXPECTED_PARTY_ID,
            synchronizer: EXPECTED_SYNCHRONIZER_ID,
            participantUid: myUid,
            serial: EXPECTED_SERIAL,
            txHash: EXPECTED_PROPOSAL_TX_HASH_HEX,
            sha256: actualSha,
          }}, null, 2) + "\n",
          "utf8",
        );
      }}

      await ensureReconnected(connectedSyncs);

      if (!verifiedActivePtp) {{
        const postReconnResp = await callUnary(readClient, "ListPartyToParticipant", {{
          base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
          filter_party: EXPECTED_PARTY_ID,
        }});
        activeResp = postReconnResp;
        activeRow = (postReconnResp.results || []).find(
          (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID && Number(r.context?.serial) >= EXPECTED_SERIAL
        );
        if (!activeRow) {{
          throw new Error(`No effective PartyToParticipant mapping found for ${{EXPECTED_PARTY_ID}} with serial >= ${{EXPECTED_SERIAL}} after reconnect`);
        }}
        activePtp = unwrapPtp(activeRow);
        verifyPtpInvariants(activePtp, myUid, {{ allowClearedOnboarding: true }});
        verifiedActivePtp = true;
      }}
      await checkVettedPackages(readClient, myUid);

      const beginOffsetPath = path.join(__dirname, ".hosting-begin-offset");
      let beginOffset: string | null = explicitBeginOffset || readScopedBeginOffset(beginOffsetPath, myUid);
      if (!beginOffset) {{
        beginOffset = await resolvePreActivationOffsetFromTopology(
          readClient,
          partyClient,
          store,
          activeRow ? activeResp : null,
          45_000,
        );
        if (beginOffset) {{
          writeScopedBeginOffset(beginOffsetPath, myUid, beginOffset);
          console.log(`Recorded resolved pre-activation local participant ledger offset ${{beginOffset}} to .hosting-begin-offset.`);
        }}
      }}
      if (!beginOffset) {{
        throw new Error(
          "Could not resolve a positive local participant beginOffset from .hosting-begin-offset or GetHighestOffsetByTimestamp; " +
          "pass --begin-offset <local_offset> explicitly."
        );
      }}

      let lastClearErr: any = null;
      let lastEarliestRetry = "";
      const clearDeadline = Date.now() + 240_000;
      let attempt = 0;
      while (Date.now() < clearDeadline) {{
        attempt++;
        try {{
          const cleared = await callUnary(partyClient, "ClearPartyOnboardingFlag", {{
            party_id: EXPECTED_PARTY_ID,
            synchronizer_id: EXPECTED_SYNCHRONIZER_ID,
            begin_offset_exclusive: beginOffset,
            wait_for_activation_timeout: {{ seconds: 15, nanos: 0 }},
          }});
          if (cleared.onboarded) {{
            console.log("ACS imported, synchronizer reconnected, and onboarding flag cleared!");
            return;
          }}
          const retryIso = formatProtoTimestamp(cleared.earliest_retry_timestamp);
          if (retryIso) {{
            lastEarliestRetry = retryIso;
          }}
          if (attempt === 1 || attempt % 5 === 0) {{
            console.log(
              `Waiting for ClearPartyOnboardingFlag (attempt ${{attempt}}, begin_offset_exclusive=${{beginOffset}}` +
              (retryIso ? `, earliest_retry_timestamp=${{retryIso}}` : "") +
              ")..."
            );
          }}
          lastClearErr = null;
        }} catch (e: any) {{
          const code = typeof e?.code === "number" ? e.code : -1;
          if (code === 3 || code === 7 || code === 12 || code === 16) {{
            throw e;
          }}
          lastClearErr = e;
        }}
        if (Date.now() >= clearDeadline) break;
        await new Promise((r) => setTimeout(r, 2000));
      }}
      const clearDetails = [
        lastEarliestRetry ? `earliest_retry_timestamp=${{lastEarliestRetry}}` : "",
        lastClearErr ? `lastErr=${{lastClearErr?.message || lastClearErr}}` : "",
      ].filter(Boolean).join("; ");
      throw new Error(
        "Timed out after 240s waiting for ClearPartyOnboardingFlag to report onboarded=true" +
        (clearDetails ? ` (${{clearDetails}})` : "") +
        ". Re-running --import-acs is safe and will resume without re-importing."
      );
    }}

    if (args.includes("--authorize")) {{
      if (EXPECTED_MY_ONBOARDING_FLAG) {{
        throw new Error(
          "Refusing --authorize: this bundle pins EXPECTED_MY_ONBOARDING_FLAG=true (post-onboarding CONFIRMATION hosting). " +
          "Use --prepare-acs-import --confirm-synchronizer-disconnect followed by --import-acs instead."
        );
      }}
      const {{ myUid, beforeSigners, myAuthorizedFps, myAuthorizedFpsComplete, alreadyActive }} = await runAuditChecks(readClient, partStatus);
      if (alreadyActive) {{
        console.log(`Hosting proposal ${{EXPECTED_PROPOSAL_TX_HASH_HEX}} is already ACTIVE on synchronizer for ${{EXPECTED_PARTY_ID}} (serial >= ${{EXPECTED_SERIAL}}); nothing to sign.`);
        return;
      }}
      const store = {{ synchronizer: {{ id: EXPECTED_SYNCHRONIZER_ID }} }};
      const beforeSet = new Set<string>(beforeSigners);
      let authErr: any = null;
      try {{
        await callUnary(writeClient, "Authorize", {{
          transaction_hash: EXPECTED_PROPOSAL_TX_HASH_HEX,
          must_fully_authorize: false,
          store,
          wait_to_become_effective: {{ seconds: 30, nanos: 0 }},
        }}, 60_000);
      }} catch (e: any) {{
        if (!isAmbiguousAuthorizeError(e)) {{
          throw e;
        }}
        authErr = e;
        console.log(`Authorize returned an ambiguous/transient error (${{e?.message || e}}); polling HeadState up to 180s to verify whether authorization took effect...`);
      }}
      let lastPollErr: any = null;
      const pollDeadline = Date.now() + 180_000;
      while (Date.now() < pollDeadline) {{
        try {{
          const ptpLive = await callUnary(readClient, "ListPartyToParticipant", {{
            base_query: {{ store, proposals: false, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
            filter_party: EXPECTED_PARTY_ID,
          }}, 20_000);
          const activeRow = (ptpLive.results || []).find(
            (r: any) => rowPartyOf(r) === EXPECTED_PARTY_ID && Number(r.context?.serial) >= EXPECTED_SERIAL
          );
          if (activeRow) {{
            const activePtp = unwrapPtp(activeRow);
            if (activePtp.party === EXPECTED_PARTY_ID && activePtp.hosts.some((h: any) => h.uid === myUid)) {{
              console.log(`Authorized hosting proposal ${{EXPECTED_PROPOSAL_TX_HASH_HEX}} — PartyToParticipant serial ${{EXPECTED_SERIAL}} is now ACTIVE on synchronizer for ${{EXPECTED_PARTY_ID}}.`);
              return;
            }}
          }}
          const propResp = await callUnary(readClient, "ListPartyToParticipant", {{
            base_query: {{ store, proposals: true, operation: 1, head_state: {{}}, client_version: "3.7.7" }},
            filter_party: EXPECTED_PARTY_ID,
          }}, 20_000);
          const propRow = (propResp.results || []).find(
            (r: any) =>
              rowPartyOf(r) === EXPECTED_PARTY_ID &&
              Buffer.from(r.context.transaction_hash).toString("hex").toLowerCase() === EXPECTED_PROPOSAL_TX_HASH_HEX
          );
          if (propRow) {{
            const afterSigners: string[] = propRow.context?.signed_by_fingerprints || [];
            const hasNewSigner =
              afterSigners.length > beforeSigners.length ||
              afterSigners.some((fp) => !beforeSet.has(fp));
            const signedByMe = myAuthorizedFps.some((fp) => afterSigners.includes(fp));
            if (signedByMe || (!myAuthorizedFpsComplete && !authErr && hasNewSigner)) {{
              console.log(`Authorized hosting proposal ${{EXPECTED_PROPOSAL_TX_HASH_HEX}} for ${{EXPECTED_PARTY_ID}} (serial ${{EXPECTED_SERIAL}}); awaiting remaining external participant authorization(s).`);
              return;
            }}
          }}
          lastPollErr = null;
        }} catch (e: any) {{
          // Tolerate transient admin API read errors while waiting for synchronizer propagation.
          lastPollErr = e;
        }}
        await new Promise((r) => setTimeout(r, 1000));
      }}
      const detail = [
        authErr ? `authorizeErr=${{authErr?.message || authErr}}` : "",
        lastPollErr ? `lastPollErr=${{lastPollErr?.message || lastPollErr}}` : "",
      ].filter(Boolean).join("; ");
      throw new Error(
        `Timed out after 180s waiting for Authorize of proposal ${{EXPECTED_PROPOSAL_TX_HASH_HEX}} (serial ${{EXPECTED_SERIAL}}) to take effect` +
        (detail ? ` (${{detail}})` : "")
      );
    }}

    console.error("Usage: node --experimental-strip-types join-hosting.ts [--print-uid | --dry-run | --authorize | --prepare-acs-import --confirm-synchronizer-disconnect | --import-acs <file> [--begin-offset <local_offset>]]");
    process.exitCode = 1;
  }} finally {{
    readClient.close();
    writeClient.close();
    partStatus.close();
    syncClient.close();
    partyClient.close();
  }}
}}

main().catch((err) => {{
  console.error("ERROR:", err?.message || err);
  process.exit(1);
}});
"#,
        usage_header = usage_header,
        party_id = js_string(&params.party_id),
        owners = owners_json,
        sync_id = js_string(&params.synchronizer_id),
        serial = params.serial,
        tx_hash = js_string(&tx_hash_lower),
        target_uid = js_string(&target_uid),
        target_perm = js_string(&params.target_permission),
        onboarding_flag = if params.target_onboarding_flag { "true" } else { "false" },
        confirm_threshold = params.confirmation_threshold,
        other_hosts = other_hosts_lines,
        op_fps = op_fps_json,
        req_pkgs = req_pkgs_json,
        acs_sha256 = js_string(&acs_sha_lower),
    )
}

fn render_readme(params: &HostingBundleParams) -> String {
    let mode_note = if params.target_onboarding_flag {
        "Post-onboarding CONFIRMATION hosting (requires Offline Party Replication ACS import):\n\
         1. `npm install`\n\
         2. `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --dry-run`\n\
         3. `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --prepare-acs-import --confirm-synchronizer-disconnect`\n\
         4. Obtain `acs-snapshot.gz` from the party owner (`cloud-agent hosting export-acs`) and run:\n\
            `ADMIN_GRPC_TARGET=127.0.0.1:5002 node --experimental-strip-types join-hosting.ts --import-acs ./acs-snapshot.gz`\n\
            (Re-running `--import-acs` is safe and idempotent: it skips re-importing the ACS snapshot and resumes clearing the onboarding flag.)"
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
    ensure!(
        params
            .party_id
            .split_once("::")
            .is_some_and(|(id, ns)| !id.is_empty() && !ns.is_empty() && !ns.contains("::")),
        "party_id must be in '<hint>::<namespace>' format with non-empty parts and a single '::' separator"
    );
    ensure!(params.serial >= 1, "serial must be >= 1");
    let tx_hash_norm = params.proposal_tx_hash_hex.trim().to_ascii_lowercase();
    ensure!(
        !tx_hash_norm.is_empty()
            && tx_hash_norm.len().is_multiple_of(2)
            && tx_hash_norm.bytes().all(|b| b.is_ascii_hexdigit()),
        "proposal_tx_hash_hex must be non-empty even-length hex without 0x prefix"
    );
    let normalized_owners: Vec<String> = params
        .decentralized_ns_owners
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    ensure!(
        normalized_owners.len() == 2 && normalized_owners.iter().all(|s| !s.is_empty()),
        "composite party must pin exactly 2 non-empty decentralized namespace root owners"
    );
    let normalized_op_fps: Vec<String> = params
        .operational_key_fingerprints
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    ensure!(
        normalized_op_fps.len() == 2 && normalized_op_fps.iter().all(|s| !s.is_empty()),
        "composite party must pin exactly 2 non-empty operational signing key fingerprints"
    );
    let acs_sha = if params.acs_snapshot_sha256.trim().is_empty() {
        String::new()
    } else {
        validate_sha256_hex(&params.acs_snapshot_sha256)?
    };
    let normalized = HostingBundleParams {
        party_id: params.party_id.clone(),
        decentralized_ns_owners: normalized_owners,
        synchronizer_id: params.synchronizer_id.clone(),
        serial: params.serial,
        proposal_tx_hash_hex: tx_hash_norm,
        target_participant_uid: strip_par_prefix(&params.target_participant_uid),
        target_permission: params.target_permission.clone(),
        target_onboarding_flag: params.target_onboarding_flag,
        confirmation_threshold: params.confirmation_threshold,
        other_hosts: params
            .other_hosts
            .iter()
            .map(|h| PinnedHost {
                uid: strip_par_prefix(&h.uid),
                permission: h.permission.clone(),
            })
            .collect(),
        operational_key_fingerprints: normalized_op_fps,
        required_package_ids: params.required_package_ids.clone(),
        acs_snapshot_sha256: acs_sha,
    };
    let proto_dir = out_dir.join("proto");
    std::fs::create_dir_all(&proto_dir)
        .with_context(|| format!("failed to create {}", proto_dir.display()))?;
    std::fs::write(proto_dir.join("topology_admin.proto"), TOPOLOGY_ADMIN_PROTO)
        .context("failed to write proto/topology_admin.proto")?;
    std::fs::write(proto_dir.join("participant_admin.proto"), PARTICIPANT_ADMIN_PROTO)
        .context("failed to write proto/participant_admin.proto")?;
    std::fs::write(out_dir.join("package.json"), render_package_json())
        .context("failed to write package.json")?;
    std::fs::write(out_dir.join("join-hosting.ts"), render_join_hosting_ts(&normalized))
        .context("failed to write join-hosting.ts")?;
    std::fs::write(out_dir.join("README.md"), render_readme(&normalized))
        .context("failed to write README.md")?;
    Ok(())
}

/// Update `EXPECTED_ACS_SNAPSHOT_SHA256` inside an existing `join-hosting.ts` after `export-acs`.
pub fn update_acs_snapshot_sha256(out_dir: &Path, sha256_hex: &str) -> Result<()> {
    let normalized = validate_sha256_hex(sha256_hex)?;
    let script_path = out_dir.join("join-hosting.ts");
    let content = std::fs::read_to_string(&script_path)
        .with_context(|| format!("failed to read {}", script_path.display()))?;
    let mut replaced = false;
    let updated: Vec<String> = content
        .lines()
        .map(|line| {
            if line.starts_with("const EXPECTED_ACS_SNAPSHOT_SHA256 = ") {
                replaced = true;
                format!("const EXPECTED_ACS_SNAPSHOT_SHA256 = {};", js_string(&normalized))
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
            proposal_tx_hash_hex: "1220DEADBEEF".to_string(),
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
        let pkg = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
        assert!(pkg.contains("\"node\": \">=22.6.0\""));
        let script = std::fs::read_to_string(dir.path().join("join-hosting.ts")).unwrap();
        assert!(script.contains("EXPECTED_PROPOSAL_TX_HASH_HEX = \"1220deadbeef\""));
        assert!(script.contains("EXPECTED_TARGET_PARTICIPANT_UID = \"external::1220eeee\""));
        assert!(script.contains("uid: \"silvana::12201111\""));
        assert!(script.contains("grpc.max_receive_message_length"));
        assert!(script.contains("grpc.max_send_message_length"));
        assert!(script.contains("readClient.close()"));
        assert!(script.contains("partStatus.close()"));
        assert!(script.contains("partyClient.close()"));
        assert!(script.contains("isAmbiguousAuthorizeError"));
        assert!(script.contains("queryMyAuthorizedFps"));
        assert!(script.contains("ListOwnerToKeyMapping"));
        assert!(script.contains("Check 7 (anti-stealth)"));
        assert!(script.contains("WARNING (Check 7)"));
        assert!(script.contains("ListSynchronizerTrustCertificate"));
        assert!(script.contains("ParticipantStatusService"));
        assert!(script.contains("ParticipantStatus"));
        assert!(script.contains("ED25519_SPKI_PREFIX"));
        assert!(script.contains("signingKeyFingerprint"));
        assert!(script.contains("fmt !== 2 && fmt !== 3 && fmt !== 4"));
        assert!(script.contains("function rowPartyOf(r: any): string"));
        assert!(script.contains(".hosting-begin-offset"));
        assert!(script.contains(".hosting-acs-imported"));
        assert!(script.contains("GetHighestOffsetByTimestamp"));
        assert!(script.contains("earliest_retry_timestamp"));
        assert!(script.contains("Party hosting is already fully ACTIVE (onboarding flag already cleared); nothing to prepare or disconnect."));
        assert!(script.contains("Onboarding PartyToParticipant mapping is already effective and synchronizer is already disconnected. Next: run --import-acs ./acs-snapshot.gz"));
        assert!(script.contains("Party onboarding flag is already cleared and hosting is ACTIVE!"));
        assert!(script.contains("wait_to_become_effective: { seconds: 30, nanos: 0 }"));
        assert!(script.contains("Date.now() + 180_000"));
        assert!(script.contains(", 60_000)"));
        // H3-1: ReconnectSynchronizer defaults:false check & scoped alias resolution
        assert!(script.contains("reconn?.connected_successfully !== true"));
        assert!(!script.contains("reconn?.connected_successfully === false"));
        assert!(!script.contains("connected[0]?.synchronizer_alias"));
        assert!(script.contains("saved?.synchronizer === EXPECTED_SYNCHRONIZER_ID"));
        assert!(script.contains("saved?.participantUid === myUid"));
        // H3-2: ClearPartyOnboardingFlag wait_for_activation_timeout, wall-clock deadline & permanent error rethrow
        assert!(script.contains("wait_for_activation_timeout: { seconds: 15, nanos: 0 }"));
        assert!(script.contains("const clearDeadline = Date.now() + 240_000;"));
        assert!(script.contains("if (code === 3 || code === 7 || code === 12 || code === 16)"));
        assert!(!script.contains("for (let i = 0; i < 120; i++)"));
        // H3-3: parsePositiveInt64Decimal, scoped JSON state files, exact range:{} serial lookup & valid_from - 1us
        assert!(script.contains("function parsePositiveInt64Decimal(raw: unknown): string | null"));
        assert!(script.contains("9223372036854775807n"));
        assert!(script.contains("txHash: EXPECTED_PROPOSAL_TX_HASH_HEX"));
        assert!(script.contains("base_query: { store, proposals: false, operation: 1, range: {}, client_version: \"3.7.7\" }"));
        assert!(script.contains("resolvedRow?.context?.valid_from || resolvedRow?.context?.sequenced"));
        assert!(script.contains("- 1_000n"));
        // H3-4: verifyPtpInvariants, other_hosts onboarding guard, Check 7 & Check 8 in alreadyActive and --import-acs
        assert!(script.contains("function verifyPtpInvariants("));
        assert!(script.contains("unexpected onboarding=true on existing host(s)"));
        assert!(script.contains("verifyPtpInvariants(activePtp, myUid, { allowClearedOnboarding: EXPECTED_MY_ONBOARDING_FLAG })"));
        assert!(script.contains("verifyPtpInvariants(activePtp, myUid, { allowClearedOnboarding: true })"));
        assert!(script.contains("async function checkConflictingProposals("));
        assert!(script.contains("async function checkVettedPackages(readClient: any, myUid: string)"));
        // H3-5: Check 8 exact participant_uid & ms comparison, Check 1 exact namespace filters
        assert!(script.contains("if (rowUid !== myUid) continue;"));
        assert!(script.contains("function protoTimestampToMs(ts: any): number | null"));
        assert!(script.contains("if (!partyNs)"));
        assert!(script.contains("if (dnd?.decentralized_namespace !== partyNs)"));
        assert!(script.contains("if (nsd?.namespace !== ownerNs)"));
        // H3-6: --authorize post-error poll signer check
        assert!(script.contains("Promise<{ fps: string[]; complete: boolean }>"));
        assert!(script.contains("if (signedByMe || (!myAuthorizedFpsComplete && !authErr && hasNewSigner))"));
        // H3-7: CryptoKeyFormat label & 46-byte Ed25519 SPKI with NULL params
        assert!(script.contains("ED25519_SPKI_NULL_PREFIX"));
        assert!(script.contains("302c300706032b65700500032100"));
        assert!(script.contains("expected 2=DER, 3=RAW, or 4=DER_X509_SPKI"));
        // H3-8: Mutually exclusive CLI modes & --import-acs flag guard
        assert!(script.contains("Mutually exclusive mode flags specified"));
        assert!(script.contains("if (!file || file.startsWith(\"-\"))"));
        assert!(script.contains("Refusing --authorize"));
        assert!(script.contains("Refusing --prepare-acs-import"));
        assert!(script.contains("Refusing --import-acs"));
        assert!(script.contains("then run `--authorize`"));
        assert!(!script.contains("PRIVATE_KEY"));

        // R4-4: resolvePreActivationOffsetFromTopology retry loop (OUT_OF_RANGE code===11) & alreadyActive pre-disconnect recording
        assert!(script.contains("function readScopedBeginOffset(beginOffsetPath: string, participantUid: string): string | null"));
        assert!(script.contains("function writeScopedBeginOffset(beginOffsetPath: string, participantUid: string, offset: string): void"));
        assert!(script.contains("async function resolvePreActivationOffsetFromTopology("));
        assert!(script.contains("if (code === 7 || code === 16)"));
        assert!(script.contains("if (code === 11 || code === 9 || code === 14 || code === 4)"));
        assert!(script.contains("if (!readScopedBeginOffset(beginOffsetPath, audit.myUid))"));
        assert!(script.contains("resolvePreActivationOffsetFromTopology(readClient, partyClient, store, null, 10_000)"));
        assert!(script.contains("activeRow ? activeResp : null,\n          45_000,"));
        assert!(script.contains("writeScopedBeginOffset(beginOffsetPath, myUid, beginOffset);"));
        // R4-8: Exact rowPartyOf post-filtering on all ListPartyToParticipant queries & pre-import checkVettedPackages
        assert!(
            script.matches("rowPartyOf(r) === EXPECTED_PARTY_ID").count() >= 10,
            "expected rowPartyOf(r) === EXPECTED_PARTY_ID across all ListPartyToParticipant queries, found {}",
            script.matches("rowPartyOf(r) === EXPECTED_PARTY_ID").count()
        );
        let pre_vet_idx = script
            .find("await checkVettedPackages(readClient, myUid);\n        console.log(`Importing ACS snapshot")
            .unwrap();
        let import_idx = script.find("partyClient.ImportPartyAcs(").unwrap();
        let post_vet_idx = script
            .get(import_idx..)
            .and_then(|s| s.find("await checkVettedPackages(readClient, myUid);"))
            .map(|i| import_idx + i)
            .unwrap();
        let clear_idx = script.find("\"ClearPartyOnboardingFlag\"").unwrap();
        assert!(pre_vet_idx < import_idx);
        assert!(import_idx < post_vet_idx);
        assert!(post_vet_idx < clear_idx);

        // H2-3 & H2-5: operation: 1 present on ListVettedPackages & ListSynchronizerTrustCertificate,
        // omitted on ptpResp so pending REMOVE proposals are caught by Check 7.
        assert!(script.contains(
            "base_query: { store: { authorized: {} }, operation: 1, head_state: {}, client_version: \"3.7.7\" }"
        ));
        assert!(script.contains(
            "const ptpResp = await callUnary(readClient, \"ListPartyToParticipant\", {\n    base_query: { store, proposals: true, head_state: {}, client_version: \"3.7.7\" },"
        ));
        assert!(script.contains(
            "const vetted = await callUnary(readClient, \"ListVettedPackages\", {\n      base_query: { store, proposals: false, operation: 1, head_state: {}, client_version: \"3.7.7\" },"
        ));

        let topo = std::fs::read_to_string(dir.path().join("proto/topology_admin.proto")).unwrap();
        assert!(topo.contains("AuthorizedStore authorized = 1;"));
        assert!(topo.contains("SynchronizerStore synchronizer = 2;"));
        assert!(topo.contains("message TimeRange {"));
        assert!(topo.contains("ProtoTimestamp from = 1;"));
        assert!(topo.contains("ProtoTimestamp until = 2;"));
        assert!(topo.contains("oneof time_query {"));
        assert!(topo.contains("EmptyMsg head_state = 6;"));
        assert!(topo.contains("TimeRange range = 7;"));
        assert!(!topo.contains("EmptyMsg range = 7;"));
        assert!(topo.contains("ProtoTimestamp sequenced = 2;"));
        assert!(topo.contains("ProtoTimestamp valid_from = 3;"));
        assert!(topo.contains("repeated Result results = 2;"));
        assert!(topo.contains("ProtoDuration wait_to_become_effective = 7;"));
        assert!(topo.contains("rpc ListOwnerToKeyMapping(ListOwnerToKeyMappingRequest) returns (ListOwnerToKeyMappingResponse);"));
        let part = std::fs::read_to_string(dir.path().join("proto/participant_admin.proto")).unwrap();
        assert!(part.contains("optional int32 contract_import_mode = 4;"));
        assert!(part.contains("optional string party_id = 6;"));
        assert!(part.contains("message ProtoTimestamp"));
        assert!(part.contains("message ProtoDuration"));
        assert!(part.contains("ProtoDuration wait_for_activation_timeout = 4;"));
        assert!(part.contains("ProtoTimestamp earliest_retry_timestamp = 2;"));
        assert!(part.contains("message GetHighestOffsetByTimestampRequest"));
        assert!(part.contains("message GetHighestOffsetByTimestampResponse"));
        assert!(part.contains("rpc GetHighestOffsetByTimestamp(GetHighestOffsetByTimestampRequest) returns (GetHighestOffsetByTimestampResponse);"));
        assert!(part.contains("service ParticipantStatusService"));
        assert!(part.contains("rpc ParticipantStatus(ParticipantStatusRequest) returns (ParticipantStatusResponse);"));

        let invalid_sha_err = update_acs_snapshot_sha256(dir.path(), "0123456789abcdef").unwrap_err();
        assert!(invalid_sha_err.to_string().contains("expected 64 hex characters"));
        let non_hex_err = update_acs_snapshot_sha256(dir.path(), &"z".repeat(64)).unwrap_err();
        assert!(non_hex_err.to_string().contains("expected 64 hex characters"));

        let upper_sha = "0123456789ABCDEF".repeat(4);
        let lower_sha = upper_sha.to_ascii_lowercase();
        update_acs_snapshot_sha256(dir.path(), &upper_sha).unwrap();
        let updated = std::fs::read_to_string(dir.path().join("join-hosting.ts")).unwrap();
        assert!(updated.contains(&format!("EXPECTED_ACS_SNAPSHOT_SHA256 = \"{lower_sha}\";")));

        // Verify onboarding=true bundle emits conditional header and README instructions requiring
        // only acs-snapshot.gz (no mandatory --begin-offset).
        let mut onboarding_params = params;
        onboarding_params.target_onboarding_flag = true;
        onboarding_params.target_permission = "PARTICIPANT_PERMISSION_CONFIRMATION".to_string();
        let onboarding_dir = dir.path().join("onboarding");
        write_hosting_bundle(&onboarding_dir, &onboarding_params).unwrap();
        let onboarding_script =
            std::fs::read_to_string(onboarding_dir.join("join-hosting.ts")).unwrap();
        assert!(onboarding_script.contains("EXPECTED_MY_ONBOARDING_FLAG = true;"));
        assert!(onboarding_script.contains("--prepare-acs-import --confirm-synchronizer-disconnect"));
        assert!(onboarding_script.contains("followed by `--import-acs ./acs-snapshot.gz`."));
        assert!(onboarding_script.contains("[--begin-offset <local_offset>]"));
        let readme = std::fs::read_to_string(onboarding_dir.join("README.md")).unwrap();
        assert!(readme.contains("external::1220eeee"));
        assert!(!readme.contains("PAR::external::1220eeee"));
        assert!(readme.contains("--import-acs ./acs-snapshot.gz`"));
        assert!(!readme.contains("--begin-offset <positive_offset>"));
    }

    #[test]
    fn validates_hosting_bundle_params_and_normalizes_hex_fields() {
        let dir_path = std::env::temp_dir().join(format!(
            "silvana-hosting-bundle-validate-test-{}",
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
        let dir = CleanDir(dir_path);

        let base = HostingBundleParams {
            party_id: "alice::1220925ab7dcf0c2706348eb1e5750663443d1c1c29a0f4e2972b3588bbbae2007a4"
                .to_string(),
            decentralized_ns_owners: vec![
                " 1220AAAA ".to_string(),
                "1220BBBB\n".to_string(),
            ],
            synchronizer_id: "global-domain::1220abcd".to_string(),
            serial: 1,
            proposal_tx_hash_hex: "1220DEADBEEF".to_string(),
            target_participant_uid: "PAR::external::1220eeee".to_string(),
            target_permission: "PARTICIPANT_PERMISSION_OBSERVATION".to_string(),
            target_onboarding_flag: false,
            confirmation_threshold: 1,
            other_hosts: vec![],
            operational_key_fingerprints: vec![
                " 1220CCCC ".to_string(),
                "1220DDDD".to_string(),
            ],
            required_package_ids: vec![],
            acs_snapshot_sha256: String::new(),
        };

        // Invalid party_id variants (including multi-"::" rejection)
        for bad_party in [
            "",
            "alice",
            "::1220abcd",
            "alice::",
            "alice::1220abcd::extra",
            "a::b::c",
        ] {
            let mut p = base.clone();
            p.party_id = bad_party.to_string();
            let err = write_hosting_bundle(&dir.0, &p).unwrap_err();
            assert!(
                err.to_string().contains("party_id"),
                "expected party_id error for {bad_party:?}, got {err}"
            );
        }

        // Invalid serial == 0
        {
            let mut p = base.clone();
            p.serial = 0;
            let err = write_hosting_bundle(&dir.0, &p).unwrap_err();
            assert!(err.to_string().contains("serial"));
        }

        // Invalid proposal_tx_hash_hex variants
        for bad_hash in ["", "1220abc", "0x1220dead", "1220zzzz"] {
            let mut p = base.clone();
            p.proposal_tx_hash_hex = bad_hash.to_string();
            let err = write_hosting_bundle(&dir.0, &p).unwrap_err();
            assert!(
                err.to_string().contains("proposal_tx_hash_hex"),
                "expected proposal_tx_hash_hex error for {bad_hash:?}, got {err}"
            );
        }

        // Normalization of decentralized_ns_owners and operational_key_fingerprints
        write_hosting_bundle(&dir.0, &base).unwrap();
        let script = std::fs::read_to_string(dir.0.join("join-hosting.ts")).unwrap();
        assert!(script.contains(
            "EXPECTED_DECENTRALIZED_NS_OWNERS: string[] = [\"1220aaaa\",\"1220bbbb\"];"
        ));
        assert!(script.contains(
            "EXPECTED_SIGNING_KEY_FINGERPRINTS: string[] = [\"1220cccc\",\"1220dddd\"];"
        ));
    }
}
