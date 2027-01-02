# Atomic DVP Liquidity Provider — Setup Guide (devnet & mainnet)

This guide takes you, step by step, from nothing to a **running Atomic DVP liquidity provider (LP)**.
You do **not** need to know how to code — you just download a ready‑made program and run a few
commands.

A liquidity provider answers price requests ("quotes") from traders and completes each swap in a
single transaction. This guide sets up **only** the Atomic DVP swap flow — it does **not** place
order‑book orders, and it does **not** use the older RFQ V1 flow.

> **The binary is `cloud-agent`.** Some example configs carry an old
> `cargo run -p orderbook-cloud-agent …` comment — ignore it; the tool you run is `cloud-agent`.
>
> **There is no `atomic start` command.** The provisioning commands are `atomic setup` and
> `atomic status`; you then **start the long‑running agent with `cloud-agent agent`**.

## What you need before you start

- A machine: **macOS (Apple Silicon)**, **Linux x86_64**, or **Linux ARM64**.
- An **invite code** to onboard. For **devnet**, use the public code `INVITE1`. For **mainnet**,
  request a code from Silvana.
- Funds to quote with:
  - **devnet** — free, auto‑requested from the faucet during onboarding.
  - **mainnet** — you must fund the party yourself (no faucet).
- One working directory that will hold your `.env` and `agent.toml`. **Run every command from
  that directory** — the agent auto‑loads `.env` and `agent.toml` from the current directory.

## The two keys (important)

An Atomic DVP LP uses **two different keys**. Keep both secret; neither ever leaves your machine.

| Key           | Env var                    | What it is                                                                                                                  | How you get it                                                                |
| ------------- | -------------------------- | --------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| **Party key** | `PARTY_AGENT_PRIVATE_KEY`  | Ed25519 or NIST P-384 (server-advertised default, or `--key-spec ed25519` / `--key-spec p384`) — your Canton party identity | **Created automatically** by `cloud-agent onboard`                            |
| **Quote key** | `ATOMIC_QUOTE_PRIVATE_KEY` | secp256k1 — signs every Atomic DVP quote                                                                                    | **You generate it** with `cloud-agent atomic keygen` and paste it into `.env` |

The quote key is **only** needed for Atomic DVP. If `[liquidity_provider.rfq_v2].enabled = true` but
`ATOMIC_QUOTE_PRIVATE_KEY` is missing from `.env`, the agent refuses to start. The key can also be
passed on the command line as `cloud-agent --quote-private-key <HEX> agent` instead of `.env`.

**Back up both keys** and keep the copies private: only the party key can act as your party, and
it cannot be recovered from the server. A party key that onboarding generates is written to `.env`,
which is then readable by its owner only (mode 0600). The party key formats:

- **Ed25519** (`--key-spec ed25519`, and the default unless the server advertises P-384): Base58, the 64-byte keypair as generated or the 32-byte seed. Tokens
  are signed EdDSA (RFC 8037) and requests `ed25519-sha256-v1`.
- **NIST P-384** (`cloud-agent onboard --key-spec p384`): unencrypted PKCS#8 as Base64 (as
  generated), PEM or Base58. Tokens are signed ES384 (RFC 7518) and requests `ecdsa-p384-sha256-v1`.

---

# PART A — DEVNET

Work inside a fresh directory, e.g. `mkdir lp-devnet && cd lp-devnet`.

## A1. Install the `cloud-agent` program

Copy‑paste this line into a terminal. It works on macOS (Apple Silicon) and Linux (x86_64 and ARM64),
and needs no administrator password and no Rust:

```bash
curl -fsSL https://github.com/SilvanaOne/silvana-book-agent/releases/latest/download/install.sh | sh
```

It puts `cloud-agent` into `~/.local/bin` and, when that folder is not on your PATH yet, adds it to
your shell profile. Open a new terminal window and `cd` back into your folder (or, in this window, run
the `export PATH=…` line it prints), then check:

```bash
cloud-agent --help
```

If that prints a help message, you're set: you run the program by typing `cloud-agent`. To install by
hand instead, see [Install](../README.md#install-prebuilt-binary) in the README.

## A2. Onboard — create your account and private key

Run one command (use your own agent name). `--network devnet` picks devnet, and its invite code is
the public `INVITE1`, so the command below works as‑is. It's safe to re‑run if anything goes wrong.
No email is needed: it comes from the account that owns the invite code.

```bash
cloud-agent onboard --network devnet --agent-name my-lp --invite-code INVITE1
```

This can take a minute or two — it waits for the network to set up your account (you'll see it
poll every few seconds). That's normal. It waits up to 30 minutes (`--timeout <SECS>` changes
this); if the time runs out, it stops with your waiting-list id, and re-running the same command
picks up where it left off without using another invite.

When it finishes it creates two files in the current folder for you: **`.env`** (your identity,
private key, and network settings) and a starter **`agent.toml`** (you'll replace it in Step A5).
Your private key stays on your machine.

Optional — confirm it worked: `cloud-agent info party`

## A3. Generate the Atomic DVP quote key

`atomic keygen` prints a new secp256k1 key line to paste into `.env`. It never writes a file.

```bash
cloud-agent atomic keygen
```

Copy the printed line into your `.env`:

```dotenv
ATOMIC_QUOTE_PRIVATE_KEY=<64-hex-character scalar printed by atomic keygen>
```

Re‑running `atomic keygen` once the var is set just prints `ATOMIC_QUOTE_PRIVATE_KEY is set and
valid.` plus the public key — a handy way to confirm `.env` is loaded. (`--quote-private-key <HEX>`
supplies the key from the command line instead; keygen then validates that value.)

## A4. Check your balance (devnet)

On devnet, onboarding already gave you a small amount of each test token (CC, USDC, cETH, CBTC,
HTEST). Just check:

```bash
cloud-agent info balance
```

Optional — get more free test tokens any time:

```bash
cloud-agent faucet get --token CC
cloud-agent faucet get --token USDC
```

The more tokens you hold, the more swaps you can quote at once. These starter amounts are modest,
so the large ladders in Step A5 will only partly fill on a fresh devnet account — that's fine (see
the note in Step A6). You can top up later.

## A5. Configure `agent.toml` (devnet, Atomic DVP only)

Open the `agent.toml` file that onboarding created, delete everything in it, and paste the config
below. It turns on Atomic DVP for 8 markets. You can delete any `[[markets]]` blocks you don't
want — just keep the token amounts (`denominations`) for the tokens your markets use.

```toml
# ── agent.toml — DEVNET, Atomic DVP only (no grid orders, no RFQ V1) ──────────────
# Markets: CC-USDC, CBTC-USDC, CC-CBTC, cETH-USDC, cETH-CC, EDELx-USDC, EDELx-CC, EDELx-cETH
# Run with: ./cloud-agent agent

auto_settle = true
poll_interval_secs = 7
role = "trader"
token_ttl_secs = 3600
connection_timeout_secs = 30

# Atomic DVP ONLY, enforced: the V1 LP settlement stream is never opened (no
# V1 registration/quotes) and grid orders are never placed. Without this flag,
# omitting bid/offer levels only removed the grid — the agent still quoted
# RFQ V1. Env override: RFQ_V2_ONLY.
rfq_v2_only = true

# Liquidity-provider identity (its presence enables RFQ handling)
[liquidity_provider]
name = "My LP"
# For Atomic DVP this is NOT a hard concurrency cap — concurrency is bounded by the
# number of ready ladder holdings (below). 120 aligns the status display with a
# ladder sized for ~100 concurrent $10-20 swaps + 20% headroom.
max_concurrent_rfqs = 120
default_quote_valid_secs = 60
# Refuse RFQ V1 requests whose USD value is below this ($10). V1 ONLY since
# 2026-08-05: Atomic DVP (V2) ignores this floor — the user pays every V2 fee
# (3x below the server's min_order_value_usd), the LP pays none, so the LP
# quotes any size (per-market min_quantity still bounds the base amount).
min_notional_usd = 10

# Atomic DVP — one-transaction atomic settles with secp256k1-signed
# quotes. Requires ATOMIC_QUOTE_PRIVATE_KEY in .env.
[liquidity_provider.rfq_v2]
enabled = true
# Quotes at/above this USD notional consume a single-use SettlementTicket;
# smaller quotes are ticketless.
ticket_threshold_usd = 50

# GLOBAL per-instrument denomination ladders ("AMOUNTxCOUNT"), shared by every
# market that pays that instrument. Each in-flight quote hard-reserves ONE
# holding of the leg the LP pays, so effective concurrency = ready holdings per
# instrument. Devnet prices: CC ~$0.14, USDC $1, EDELx ~$0.0136, CBTC ~$80k,
# cETH ~$1760.
[liquidity_provider.rfq_v2.denominations]
CC    = ["150x120"]      # 150 CC   ~= $21
USDC  = ["20x120"]       # $20      — quote leg of most markets
cETH  = ["0.012x120"]    # ~= $21
EDELx = ["1500x120"]     # ~= $20
CBTC  = ["0.00025x120"]  # ~= $20

# ── Markets ───────────────────────────────────────────────────────────────────
# Each market needs [markets.rfq] (enabled + min/max quantity) AND
# [markets.rfq.v2] enabled = true. Grid orders are off via rfq_v2_only above
# (bid/offer levels are ignored, so none are configured here).

[[markets]]
market_id = "CC-USDC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "5"
max_quantity = "1000"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "CBTC-USDC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "0.00001"
max_quantity = "0.01"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "CC-CBTC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "5"
max_quantity = "1000"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "cETH-USDC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "0.0001"
max_quantity = "0.1"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "cETH-CC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "0.0001"
max_quantity = "0.1"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "EDELx-USDC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "50"
max_quantity = "10000"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "EDELx-CC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "50"
max_quantity = "10000"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "EDELx-cETH"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "50"
max_quantity = "10000"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true
```

**Trim it if you want fewer markets.** You only need the markets you intend to quote. Keep at
least one `[markets.rfq.v2] enabled = true` market, and keep a ladder entry for **each token that
appears** in your markets. See the [field reference](#agenttoml-field-reference) below.

## A6. Provision the venues — `atomic setup`

First, download the devnet service file into this folder — `atomic setup` needs it (it ships in
the repo at `examples/atomic-dvp/devnet/atomic-dvp-service.json`):

```bash
curl -LO https://raw.githubusercontent.com/SilvanaOne/silvana-book-agent/dev/examples/atomic-dvp/devnet/atomic-dvp-service.json
```

Then run the setup — this one command does all the on‑chain setup for you:

```bash
cloud-agent atomic setup
```

It prints a 6‑step progress log and finishes with `Setup complete.`:

```
=== Atomic (RFQ V2) setup for <your-party> ===
[1/6] Quote key (from ATOMIC_QUOTE_PRIVATE_KEY): <public key>
[2/6] ...
[6/6] denomination splits …
Setup complete. Run `atomic status` to verify, then restart the agent.
```

You don't need to understand each step. A few things worth knowing:

- It's safe to **run this again any time** — for example after you fund a new token or add a
  market.
- For tokens you're light on, you'll see yellow `WARN` lines like `Split for cETH failed:
insufficient holdings` or `partial split — balance … covers … of … ladder total`. **These are
  expected and safe** — setup still finishes with `Setup complete.` Those markets just start with
  fewer (or no) ready quotes until you fund those tokens and re‑run.

## A7. Verify — `atomic status`

This shows your current status and changes nothing. Run it:

```bash
cloud-agent atomic status
```

Check that:

- Each of your markets is listed, and its quote key says **`MATCHES local keyfile`**. If it says
  **DOES NOT MATCH**, see [Troubleshooting](#troubleshooting).
- Your funded tokens show some entries under holdings.

## A8. Start the agent — `cloud-agent agent`

This starts your liquidity provider. Leave it running (press Ctrl‑C to stop).

```bash
cloud-agent agent
```

You're live once you see this line in the output:

```
LP atomic stream connected, listening for atomic RFQ requests
```

Leave the program running to keep quoting. To keep it running after you close the terminal, use a
tool like `tmux` or run it as a service.

---

# PART B — MAINNET

Same eight steps, in a **separate directory** (e.g. `mkdir lp-mainnet && cd lp-mainnet`) with its
own `.env` and `agent.toml`. The differences from devnet are called out at each step.

## B1. Download the `cloud-agent` program

Exactly the same as [Step A1](#a1-download-the-cloud-agent-program) — the same program works on
every network. If you already downloaded it, you can reuse it (just work in this new folder).

## B2. Onboard on mainnet

Same command as devnet, with `--network mainnet` (also the default when `--network` is left out)
and your own invite code:

```bash
cloud-agent onboard --network mainnet --agent-name my-lp --invite-code YOUR_INVITE_CODE
```

Onboarding stops before writing the server's settings if that rpc serves another network than the
one you chose. `--network testnet` is refused: testnet has no rpc yet.

On mainnet, onboarding ends by requesting your party's USDCx bridge agreement with Digital Asset,
with pre-approval: USDC you deposit from Ethereum then arrives as USDCx by itself. `--no-usdcx`
leaves this step out, and `cloud-agent usdcx onboard` can request the agreement later. The `usdcx`
commands reach Ethereum and Circle through the orderbook rpc to follow deposits and payouts; set
`ETHEREUM_RPC_URL` in `.env` to read Ethereum through your own node instead, for example Alchemy.

As before, this creates your `.env` and starter `agent.toml`. Optional check:
`cloud-agent info party`

## B3. Generate the Atomic DVP quote key

Same as [Step A3](#a3-generate-the-atomic-dvp-quote-key) — generate a **fresh** key for mainnet
and paste the printed line into this folder's `.env`:

```bash
cloud-agent atomic keygen
```

## B4. Fund the party (mainnet — no faucet)

There is **no free faucet on mainnet**. Before you can quote, send real tokens to your account
(run `cloud-agent info party` to see your account ID to send to). Fund every token used by your
markets. As a rough guide for a full‑size setup:

| Token | Suggested amount to hold |
| ----- | ------------------------ |
| CC    | ~18,000                  |
| USDCx | ~2,400                   |
| cETH  | ~1.44                    |
| CBTC  | ~0.03                    |
| EDELx | ~180,000                 |

You don't need all of it — with less, you simply quote fewer swaps at once. Check what you hold:

```bash
cloud-agent info balance
```

## B5. Configure `agent.toml` (mainnet, Atomic DVP only)

Same shape as devnet, but the **quote token is `USDCx`** and the market IDs differ. This mirrors
the production mainnet LP config, with grid orders removed.

```toml
# ── agent.toml — MAINNET, Atomic DVP only (no grid orders, no RFQ V1) ─────────────
# Markets: CC-USDCx, CBTC-USDCx, CBTC-CC, cETH-USDCx, cETH-CC, EDELx-USDCx, EDELx-CC, EDELx-cETH
# Run with: ./cloud-agent agent

auto_settle = true
poll_interval_secs = 7
role = "trader"
token_ttl_secs = 3600
connection_timeout_secs = 30

# Atomic DVP ONLY, enforced: no V1 LP stream registration/quotes, no grid
# orders (bid/offer levels ignored). Env override: RFQ_V2_ONLY.
rfq_v2_only = true

[liquidity_provider]
name = "My LP"
max_concurrent_rfqs = 120
default_quote_valid_secs = 60
min_notional_usd = 10

[liquidity_provider.rfq_v2]
enabled = true
ticket_threshold_usd = 50

# GLOBAL per-instrument ladders. Mainnet prices: CC ~$0.134, USDCx $1,
# EDELx ~$0.0136, CBTC ~$80k, cETH ~$1760.
[liquidity_provider.rfq_v2.denominations]
CC    = ["150x120"]      # 150 CC ~= $20
USDCx = ["20x120"]       # $20 — quote leg of most markets
cETH  = ["0.012x120"]    # ~= $21
EDELx = ["1500x120"]     # ~= $20
CBTC  = ["0.00025x120"]  # ~= $20

# ── Markets ───────────────────────────────────────────────────────────────────

[[markets]]
market_id = "CC-USDCx"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "5"
max_quantity = "1000"
bid_spread_percent = 1
offer_spread_percent = 1
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "CBTC-USDCx"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "0.00001"
max_quantity = "0.01"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "CBTC-CC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "0.00001"
max_quantity = "0.01"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "cETH-USDCx"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "0.0001"
max_quantity = "0.1"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "cETH-CC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "0.0001"
max_quantity = "0.1"
bid_spread_percent = 0.5
offer_spread_percent = 0.5
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "EDELx-USDCx"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "50"
max_quantity = "10000"
bid_spread_percent = 2.5
offer_spread_percent = 0.0
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "EDELx-CC"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "50"
max_quantity = "10000"
bid_spread_percent = 3.0
offer_spread_percent = 0.0
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true

[[markets]]
market_id = "EDELx-cETH"
enabled = true
[markets.rfq]
enabled = true
min_quantity = "50"
max_quantity = "10000"
bid_spread_percent = 2.5
offer_spread_percent = -2.4
# Keep the firm spread under ALL conditions: never widen for sequencer load or
# one-sided liquidity depletion.
disable_overload_spread_widening = true
disable_depletion_spread_widening = true
quote_valid_secs = 60
allocate_before_secs = 900
settle_before_secs = 1800
[markets.rfq.v2]
enabled = true
```

## B6. Provision the venues — `atomic setup`

Same as [Step A6](#a6-provision-the-venues--atomic-setup), but use the **mainnet** service file:
request `atomic-dvp-service.json` for mainnet from Silvana and place it in this folder first (the
repo only ships the devnet one).

```bash
cloud-agent atomic setup
```

It only sets up the tokens you actually funded in Step B4, so fund first, then run this.

## B7. Verify — `atomic status`

Identical to [A7](#a7-verify--atomic-status):

```bash
cloud-agent atomic status
```

Confirm each mainnet market has a venue whose `quote key: MATCHES local keyfile`, and that your
funded tokens show ladder rungs.

## B8. Start the agent — `cloud-agent agent`

```bash
cloud-agent agent
```

You're live once you see `LP atomic stream connected, listening for atomic RFQ requests`. Leave it
running (use `tmux` or run it as a service to keep it up after closing the terminal).

---

# `agent.toml` field reference

Only four keys have **no default** and must be present: `liquidity_provider.name`, each
`markets[].market_id`, and each market's `markets.rfq.min_quantity` / `max_quantity`. Everything
else falls back to the defaults shown. A value outside its stated range stops startup with an error.

### Top level

| Key                       | Default    | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| ------------------------- | ---------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `auto_settle`             | `true`     | Settle accepted trades automatically                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `poll_interval_secs`      | `5`        | Main loop poll interval                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `role`                    | `"trader"` | Agent role                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `token_ttl_secs`          | `3600`     | Auth token lifetime, 60–86400                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `connection_timeout_secs` | `30`       | gRPC connect timeout, 1–300                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `rfq_v2_only`             | `false`    | **Atomic DVP only, enforced**: never open the V1 LP settlement stream (no V1 registration/quotes) and never place grid orders (bid/offer levels ignored). In‑flight V1 settlements still needing this agent's steps are actively cancelled on encounter (already‑allocated ones are left to settle). Requires `[liquidity_provider.rfq_v2].enabled = true` and ≥ 1 enabled market with `[markets.rfq.v2].enabled = true`; conflicts with `--orders-only`. Env override: `RFQ_V2_ONLY` |

### `[liquidity_provider]`

| Key                        | Default          | Meaning                                                                                                                                                                                         |
| -------------------------- | ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`                     | — (**required**) | Display name used in the RFQ stream handshake                                                                                                                                                   |
| `max_concurrent_rfqs`      | `10`             | For Atomic DVP, aligns the status display; **not** a hard cap (inventory bounds concurrency)                                                                                                    |
| `default_quote_valid_secs` | `30`             | Fallback quote validity                                                                                                                                                                         |
| `min_notional_usd`         | `0` (off)        | Reject **RFQ V1** requests below this USD value. V1-only since 2026-08-05: Atomic DVP (V2) quotes any size — the user pays all V2 fees (3x below the server's dust threshold), the LP pays none |

### `[liquidity_provider.rfq_v2]` (the Atomic DVP master switch)

| Key                       | Default | Meaning                                                                                    |
| ------------------------- | ------- | ------------------------------------------------------------------------------------------ |
| `enabled`                 | `false` | **Set `true` to turn on Atomic DVP** (requires `ATOMIC_QUOTE_PRIVATE_KEY`)                 |
| `ticket_threshold_usd`    | none    | At/above this USD notional a quote consumes a single‑use ticket; unset = always ticketless |
| `atomic_quote_valid_secs` | `120`   | Signed‑quote validity window, 1–3600                                                       |
| `settle_grace_secs`       | `30`    | Reservation TTL beyond the signed validity, 0–3600                                         |
| `ticket_batch_size`       | `50`    | Tickets issued per batch, 1–1000                                                           |
| `ticket_low_water`        | `50`    | Re‑issue tickets when live count drops below this                                          |

### `[liquidity_provider.rfq_v2.denominations]`

Map of **token symbol → list of `"AMOUNTxCOUNT"` rungs**, e.g. `CC = ["150x120"]`. The split worker
keeps `COUNT` holdings sized in `[AMOUNT, 2×AMOUNT)`. Each in‑flight quote reserves one holding of
the token the LP pays, so **your concurrency per token = its ready rungs**. Provide one entry for
every token that appears in your markets. `AMOUNT` is at most 10^15 with at most 10 decimal places,
and `COUNT` is 1–10000; a rung outside these bounds is rejected and its ladder is not split.

Canton caps a split at ~100 outputs per transaction (Canton Coin rejects more with
`maximum-outputs-exceeded`). Ladders that need more — e.g. `150x120` — are filled across multiple
transactions automatically, both by `atomic setup` and by the runtime split worker.

With `MERGE_THRESHOLD` set in `.env`, the agent also merges holdings that no rung needs. It merges
at most one batch per token and poll (`MERGE_POLL_INTERVAL_SEC`), the smallest holdings first:

- holdings below the smallest rung, when there are more than `MERGE_THRESHOLD`;
- a rung with more than twice its `COUNT`, down to 1.5 × `COUNT`, if at least 10 holdings can go;
- holdings too large for every rung, when there are more than `MERGE_THRESHOLD`.

Holdings that are reserved for quotes, fit two rungs or lie between two rungs are neither counted
nor merged, so a merge never brings a rung below its `COUNT`.

### `[[markets]]` and `[markets.rfq]` / `[markets.rfq.v2]`

| Key                                             | Default          | Meaning                                                 |
| ----------------------------------------------- | ---------------- | ------------------------------------------------------- |
| `markets.market_id`                             | — (**required**) | e.g. `CC-USDC` (devnet) / `CC-USDCx` (mainnet)          |
| `markets.enabled`                               | `true`           | Enable this market                                      |
| `markets.rfq.enabled`                           | `true`           | Enable RFQ on this market (**required for Atomic DVP**) |
| `markets.rfq.min_quantity`                      | — (**required**) | Smallest base quantity you'll quote                     |
| `markets.rfq.max_quantity`                      | — (**required**) | Largest base quantity you'll quote; a positive number   |
| `markets.rfq.bid_spread_percent`                | `0.5`            | Spread when the user sells / LP buys                    |
| `markets.rfq.offer_spread_percent`              | `0.5`            | Spread when the user buys / LP sells                    |
| `markets.rfq.disable_overload_spread_widening`  | `false`          | Pin spread — ignore sequencer‑load widening             |
| `markets.rfq.disable_depletion_spread_widening` | `false`          | Pin spread — ignore one‑sided depletion widening        |
| `markets.rfq.allocate_before_secs`              | `900`            | Allocation deadline; must be `> 0` and `<` settle       |
| `markets.rfq.settle_before_secs`                | `1800`           | Settlement deadline; must be `>` allocate               |
| `markets.rfq.v2.enabled`                        | `false`          | **Set `true` to serve Atomic DVP on this market**       |

> **`rfq_v2_only = true` is what enforces "Atomic DVP only".** It disables both grid orders
> (bid/offer levels are ignored even if present) and RFQ V1 (the V1 stream is never opened).
> Merely omitting `bid_levels` / `offer_levels` — the old recipe — removed the grid but the
> agent still quoted RFQ V1.

### `[control]` and `[vetted_packages]` (agents linked to controllers)

Both sections are optional and only matter once the agent is linked to its owner's controllers
(see [control.md](control.md)). They are read strictly: an unknown key or a value out of range
stops startup with a message naming the section and the key. Both are logged at startup and read
only then: restart a running agent after a change.

| Key                              | Default | Meaning                                                                                                         |
| -------------------------------- | ------- | --------------------------------------------------------------------------------------------------------------- |
| `control.auto_execute_commands`  | `false` | Run pending direct commands without a prompt; otherwise they wait for `cloud-agent control execute`             |
| `control.auto_accept_policies`   | `true`  | Accept valid pending policies while the agent runs; otherwise they wait for `cloud-agent control policy accept` |
| `control.swap_max_deviation_bps` | `100`   | Largest gap between a swap command's price and the agent's reference mid, 0–10000; `0` turns the guard off      |
| `vetted_packages.mode`           | `"all"` | `"all"` (no `packages` key), or `"selected"`                                                                    |
| `vetted_packages.packages`       | —       | With `"selected"`: 1 to 256 different package ids, 64 lowercase hex characters each                             |

A controller change, and a policy that widens packages or command scopes, takes effect 1 hour after
the agent signs it on devnet and 24 hours after on mainnet; a narrower policy applies at once. The
agent does not enforce `[vetted_packages]` yet: the packages rule of its signed policy does.

---

# Troubleshooting

- **`ATOMIC_QUOTE_PRIVATE_KEY` missing / invalid.** The agent won't start with
  `[liquidity_provider.rfq_v2].enabled = true` unless a valid secp256k1 key is in `.env` (or passed
  as `--quote-private-key`). Run
  `cloud-agent atomic keygen` and paste the printed line. Confirm it's loaded by re‑running
  `atomic keygen` (it should say "is set and valid") — and make sure you're in the directory that
  contains `.env`.

- **Onboarding stops with a key error.** If the rpc refuses a P-384 key that this run generated,
  `onboard` comments out the new `PARTY_AGENT_PRIVATE_KEY` and `PARTY_AGENT_PUBLIC_KEY` lines (the
  key was never registered): rerun with `--key-spec ed25519`. If a registered key in `.env` reaches
  status `REFUSED` on the server, rerun `cloud-agent onboard --replace-refused-key` (add
  `--key-spec ed25519` to switch to Ed25519) to back up the refused key under a commented timestamp
  and generate a fresh one. To start over with a new Ed25519 key when you passed `--private-key` or
  want a separate file, keep a copy of the current `.env`, then run
  `cloud-agent onboard --key-spec ed25519 --env-file <new file>` with your other flags. If the
  server already took the invite, a new invite may be needed.

- **Onboarding stops after 30 minutes, still waiting.** Re-run the same command: it resumes with
  the same key and waiting-list entry, without using another invite.

- **`atomic status` says a venue's key DOES NOT MATCH.** Your local quote key differs from the one
  the venue was created with. Point the venue at your current key:

  ```bash
  cloud-agent atomic venue rotate-key --market CC-USDC
  ```

  ⚠ This invalidates all live signed envelopes for that market. Then re‑run `atomic status`.

- **A token shows no ladder rungs / low concurrency.** That token is underfunded. Fund the party
  (devnet: `faucet get`; mainnet: transfer in) and re‑run `cloud-agent atomic setup` — the split
  worker fills the ladder. This is a silent no‑op when unfunded, never an error.

- **`atomic setup` skips venues ("No `[markets.rfq.v2]`-enabled markets").** A market only counts
  for Atomic DVP when **both** `[markets.rfq] enabled = true` **and** `[markets.rfq.v2] enabled = true`,
  and `[liquidity_provider.rfq_v2] enabled = true`. Check all three.

- **Startup error about deadlines.** Each market requires
  `0 < allocate_before_secs < settle_before_secs`. The defaults (`900` / `1800`) satisfy this.

- **`atomic setup` can't read `atomic-dvp-service.json`.** This file is **required** by
  `atomic setup`. For devnet, download it as shown in Step A6 (it's in the repo at
  `examples/atomic-dvp/devnet/atomic-dvp-service.json`); for mainnet, get it from Silvana. Put it
  in the folder you run `atomic setup` from. (`atomic status` does not need it.)

- **About RFQ V1.** With `rfq_v2_only = true` (the recipes above) the V1 settlement stream is
  never opened: the agent does not register as a V1 LP, quotes no V1 RFQs, and does not appear in
  `GetConnectedLiquidityProviders`. Without the flag, an LP config opens the V1 stream and quotes
  V1 even when no grid levels are configured. **V1 transition behavior:** an in‑flight V1 DVP that
  still needs this agent's fee or allocation steps is actively cancelled server‑side on encounter
  (reservations released, counterparty notified within one poll cycle) instead of stranding until
  deadline expiry; one this agent already allocated for is left to settle via the operator.
  Leftover on‑chain DvpProposals are reaped by the DvpProposal GC; already‑paid fees are not
  refunded — still prefer flipping during a quiet V1 window.

---

# Command cheat sheet

```bash
# 1. Install or upgrade (macOS Apple Silicon, Linux x86_64 or ARM64), then open a new terminal
curl -fsSL https://github.com/SilvanaOne/silvana-book-agent/releases/latest/download/install.sh | sh

# 2. Onboard   (devnet code INVITE1 shown; mainnet: --network mainnet and your own code)
cloud-agent onboard --network devnet --agent-name my-lp --invite-code INVITE1

# 3. Atomic DVP quote key → paste ATOMIC_QUOTE_PRIVATE_KEY into .env
cloud-agent atomic keygen

# 4. Check balance (devnet is pre-funded; mainnet = send tokens in yourself)
cloud-agent info balance

# 5. Edit agent.toml  (paste the full example from Step A5 / B5)

# 6-7. Set up + check
cloud-agent atomic setup
cloud-agent atomic status

# 8. Run
cloud-agent agent
```
