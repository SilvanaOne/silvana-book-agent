# Remote operational signer

With a remote signer, the agent holds no private key. A separate signer process holds the
party's operational keys and signs only what the party's record allows: its markets, caps and
fee parties. The root keys stay on an offline machine and sign only key changes, in
**ceremonies**. The agent reaches the signer over a Unix socket; `local-operational-signer` in
this repository is a reference signer.

Only composite parties (`PARTY_AGENT_KEY_SPEC=composite`: P-384 and ML-DSA-65) can use a remote
signer.

## Configuration

Set these in the agent's `.env`:

| Variable | Value |
| --- | --- |
| `SIGNER_MODE` | `remote` (the default is `local`) |
| `SIGNER_SOCKET` | Absolute path of the signer's socket (default `/run/silvana-signer/signer.sock`) |
| `PARTY_AGENT_ROOT_P384_PUBLIC_KEY`, `PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY` | The party's root public keys. The agent accepts the signer's keys only when these roots certify them |
| `CANTON_CHAIN` | `devnet` or `mainnet` |
| `PARTY_FEE`, `PARTY_PREPAID_TRAFFIC`, `PARTY_TRAFFIC_FEE` | The platform parties. With a remote signer every fee is checked against them, so the agent refuses to start while any is unset |

The agent refuses to start while any private key is set in `.env`. On the command line,
`--private-key` and `--quote-private-key` are refused too.

## Running commands as the agent

If you run commands as the agent's user from another directory (for example with `sudo -u`),
pass `--config-dir <agent folder>`. Without it, the CLI looks for `.env` in the working directory
and its parents.

- Commands that sign, such as `info`, `buy`, `sell`, `transfer` and `atomic`, sign through the
  signer. The signer applies the party's rules and counts its caps across the agent and the CLI
  together.
- `key`, `hosting` and `onboard` need the keys in `.env`, so they are refused in remote mode. Use
  `ceremony` instead.
- Each command that reaches the rpc opens a session, and the signer limits how many sessions it
  certifies an hour. `ceremony status` opens none.

## Ceremonies

The signer's record names the ceremony that is due: an operational key rotation, a recovery of
lost operational keys, a root rotation, a hosting change, or the genesis of the agent's control
log.

| Command | What it does |
| --- | --- |
| `cloud-agent ceremony status` | Shows the record's state, the ceremony it orders, the serials and any pending keys |
| `cloud-agent ceremony run` | Prepares the ordered ceremony and keeps the request under `ceremonies/` in the agent folder. It then hands the request to the signer, waits for the roots (`--wait-hours`, 24 by default, at most 168) and finishes it |
| `cloud-agent ceremony finish --request <file>` | Finishes a kept request once the roots have answered. Without `--response`, the answer is taken from the signer |

`run` takes `--remove-host <UID>` and `--threshold <N>` for hosting changes, and `--code <LNK-…>`
for a genesis. If the roots have already answered a kept request for the ceremony that is due,
`run` finishes that request instead of preparing a new one. A dropped terminal session loses
nothing: the request is kept before the wait, and `ceremony finish --request <file>` finishes it
later.

After the finish step, close the ceremony in the signer's record. Then start the agent, which
signs with the new keys and serials.

## The offline machine

The `airgap` commands never use the network:

| Command | What it does |
| --- | --- |
| `cloud-agent airgap init-root --dir <folder>` | Makes a root pair in a private folder and shows its paper sheet once. `--next` makes the pair that a root rotation moves to. `--from-sheet` restores a pair from its sheet |
| `cloud-agent airgap sign --in <request> --root <seed> --out <response>` | Shows what the request changes and signs it once you type `sign serial <N>`, or `sign owner <account>` for a genesis. A root rotation also takes `--next-root <seed>` |
| `cloud-agent airgap print-sheet --root <seed>` | Shows a seed file's paper sheet again once you type `print sheet` |
| `cloud-agent airgap verify-bundle --bundle <op-cert.json>` | Checks an op-cert's chain from the party's namespace to its roots; `--root-pub` names the roots it must come from |

Files written there are never replaced.

## The agent beside a ceremony

- **One agent per folder.** While it runs, the agent holds `agent.lock` in its folder, or in
  signer mode the `agent` lease. A second agent started from the same folder refuses to start.
- **Stop the agent before the finish step.** Every ceremony except a genesis changes the keys, and
  until the record is closed the signer signs with the old keys and serials. So the finish step
  refuses while the agent runs. `run` can wait for the roots while the agent trades. If `run`
  reaches the finish step with the agent still running, it stops there and keeps the request:
  stop the agent, then run `ceremony finish --request <file>`.
- **A recovery** keeps the agent stopped from its second stage, when the new keys open their
  recovery session, until the record is closed.
- **The start check.** The agent starts only when the ledger shows the signer's keys at its
  serials. Otherwise, for example when the ledger already shows a change that the record has not
  closed, the agent waits and checks the record every minute. Once the record changes, the agent
  exits, so that a service manager starts it again and the check runs anew.
- **Keys that change while the agent runs.** If the signer's keys change, the agent stops signing
  and exits with an error. Its next start runs the start check.

Under a service manager, restart the agent on failure with a delay of a few minutes, since each
start opens a session.

## The agent's state in the signer's store

With `SIGNER_JWT` set, the agent keeps its config and its state in the signer's store, not in its
folder, so its host can be replaced without moving files. This is signer mode; `AGENT_STORE=disk`
keeps the folder.

| Variable | Value |
| --- | --- |
| `SIGNER_ENDPOINT` | In place of `SIGNER_SOCKET`: `unix:<path>`, `https://host[:port]`, or `http://` to `127.0.0.1` or `[::1]` only |
| `SIGNER_JWT` | The agent's token, sent with every call to the signer and its store |
| `AGENT_STORE` | `signer`, the default when `SIGNER_JWT` is set, or `disk` |

- **The start.** The agent reads its env values and `agent.toml` from the store, and they replace
  the env file's values as `--env-file` does. The config must set `CANTON_CHAIN` and
  `PARTY_AGENT`, which name the agent's place in the store. It may not set
  `AGENT_CONTROL_HEAD`: the store keeps that marker, and the agent raises it there.
- **Leases in place of lock files.** The agent holds the `agent` lease while it runs. A second
  agent waits up to 90 seconds for it, then exits, so that its service manager starts it again.
  Commands take only the leases of what they write: `control`, `counters`, `usdcx-burns`,
  `usdcx-deposits`, and `fill` for `buy` and `sell`. A lease runs 60 seconds and is renewed every
  20. If another holder takes the agent's lease, the agent exits at once with code 75.
- **What stays on the host:** the logs. The snapshot, the session records and every other file
  live in the store. The op-cert is read from the signer at each start and kept in memory.
- **Pins** come only from the config: in signer mode the agent writes no env file.
- **Moving an agent in.** With the agent stopped, `cloud-agent store import --from <agent folder>`
  copies its state into the store, which must hold none, and reads each value back. The folder is
  left as it was. In signer mode, the agent and its commands refuse to run while the folder holds
  state and the store holds none, and while an import has not finished.
- **Moving back.** `cloud-agent store export --to <new folder>` writes the state into a new
  folder and prints the `AGENT_CONTROL_HEAD` line for its env file. `--usdcx-network` names the
  network the USDCx logs belong to.

The reference signer serves the store from `--records`, for the parties it holds records for, to
callers whose token it lists under `store-tokens/`.

## Running the reference signer

`local-operational-signer serve --socket <path> --records <folder> --keys <folder>` runs the
reference signer. Run it as a user of its own, not as the agent's user: a caller with the
signer's uid could rewrite the records and read the keys.

- **Records.** The record folder, its `ceremonies/` folder and each record must belong to the
  signer's user, and group and others must not be able to write them. Otherwise the signer
  refuses to start, or refuses the calls that need that record. Ceremony requests are written to
  `ceremonies/` with mode 0600.
- **Keys.** The key folder has mode 0700 and its files 0600. `local-operational-signer keygen`
  writes them.
- **Callers.** `--allow-uid <uid>` names the agent's uid (repeatable). The socket then has mode
  0660, so the agent's user must be in the socket's group. Connections from any other uid are
  closed before anything is read. Without `--allow-uid`, only the signer's own uid may connect,
  and the signer refuses to start unless `--allow-own-uid` is given. Use that flag only in
  tests.
- **The socket's folder** must belong to the signer's user, and no one else may write to it. The
  agent's user needs to be able to enter it, for example with mode 0750 and the shared group.
