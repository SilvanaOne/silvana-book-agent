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
| `SIGNER_JWT` | The agent's token for its signer: an ML-DSA-65 JWT that names its LP (`lp-NN`), the host role that presents it (`lp-host-NN`), and `signing-service.<network>` as its audience. It is sent with every call, and the signer checks its signature |
| `PARTY_AGENT_ROOT_P384_PUBLIC_KEY`, `PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY` | The party's root public keys. The agent accepts the signer's keys only when these roots certify them |
| `CANTON_CHAIN` | `devnet` or `mainnet` |
| `PARTY_FEE`, `PARTY_PREPAID_TRAFFIC`, `PARTY_TRAFFIC_FEE` | The platform parties. With a remote signer every fee is checked against them, so the agent refuses to start while any is unset |

The agent refuses to start while any private key is set in `.env`. On the command line,
`--private-key` and `--quote-private-key` are refused too. It also refuses a `SIGNER_JWT` that is
not such a token, one for another network, and an expired one, and warns when it expires within
30 days.

## Running commands as the agent

If you run commands as the agent's user from another directory (for example with `sudo -u`),
pass `--config-dir <agent folder>`. Without it, the CLI looks for `.env` in the working directory
and its parents.

- Commands that sign, such as `info`, `buy`, `sell`, `transfer` and `atomic`, sign through the
  signer. The signer applies the party's rules and counts its caps across the agent and the CLI
  together. A transfer to somebody else also needs an order ([Payments](#payments)).
- `key`, `hosting` and `onboard` need the keys in `.env`, so they are refused in remote mode. Use
  `ceremony` instead: a new agent onboards by ceremony, as below.
- Each command that reaches the rpc opens a session, and the signer limits how many sessions it
  certifies an hour. `ceremony status` opens none.

## Payments

A remote signer signs a transfer to somebody else only with an **order**: a payment that a person
ordered with a key the party's roots confirmed, and that the service in front of the signer
checked. This holds under every rule, also for a record that only observes (`--observe`): a
transfer without an order is refused with code 7.

- **The transaction is exactly the ordered payment:** one transfer, to that receiver, in that
  instrument and amount, with that text. It was prepared within the last 10 minutes, and the order
  ends within 15 minutes.
- **The record's rules apply in both modes:** its receivers, caps, packages and pause. No approval
  overrides them. The order stands in for `directed_only`.
- **An order signs one transaction.** A second one is refused with code 3.
- **No order is needed** to merge the party's own tokens, to buy traffic, for fees to the
  platform's parties, for preapprovals and for trades.
- A transfer that a controller directs is refused, with and without an order.

**The reference signer has no way to get an order,** so it refuses every transfer to somebody else.
A signer built on the `signing-gate` crate passes the order it checked to `Gate::sign_ordered`.

### The keys that may order

The party's roots sign a statement of these keys, and the record keeps it as `owner_keys`:

```
scheme=silvana.party-owner-keys.v1
network=<devnet|mainnet>
party_id=<party id>
dnd_serial=<the namespace's serial>
number=<1, 2, 3 …>
key=<the key's SHA-256, 64 hex digits in lower case>
```

It has 1 to 16 `key` lines, sorted and without repeats, and no line end after the last one. Both
halves of the current roots sign it. `number` goes up by one with each statement and starts at 1
again after a root rotation, which ends the last statement's effect: confirm the keys anew then. A
new statement takes the place of the last one, so a key it leaves out orders nothing more.

The statement is signed in an `owner_keys` ceremony, on the offline machine: the signer's operator
makes the request from the record, and `airgap sign` shows the party, the number and each key in
8 groups of 8 digits, then asks for `sign owner keys <number>`. Compare all 64 digits of every key
with what its owner's own machine shows. The agent has no part in it and goes on trading:
`ceremony run` says so and does nothing.

### How a transfer ends

`transfer send-cc` and `transfer send-cip56` end in one of three ways, with a local signer too:

| Exit code | Meaning |
| --- | --- |
| 0 | Done: the transfer is on the ledger. An offer is paid once its receiver accepts it |
| 1 | Nothing was paid; the output says why |
| 3 | Open: it may be paid. The ledger service did not say how the transfer ended, or the signer refused with code 3 because the order had signed before. Look at `info balance` and ask the receiver before you send it again |

A command line that is not understood ends with 2, and nothing was paid. If the output of a transfer
that ended with 0 says `Outcome not confirmed`, it may be an offer: look at `info balance`.

With a remote signer both commands try once, whatever `MAX_RETRIES` says.

## Ceremonies

The signer's record names the ceremony that is due: the onboarding of a new agent, an operational
key rotation, a recovery of lost operational keys, a root rotation, a hosting change, the genesis
of the agent's control log, or the confirmation of the keys that may order payments.

| Command | What it does |
| --- | --- |
| `cloud-agent ceremony status` | Shows the record's state, the ceremony it orders, the serials and any pending keys |
| `cloud-agent ceremony run` | Prepares the ordered ceremony and keeps the request under `ceremonies/` in the agent folder (in signer mode, in its store). It then hands the request to the signer, waits for the roots (`--wait-hours`, 24 by default, at most 168) and finishes it |
| `cloud-agent ceremony finish --request <SHA-256>` | Finishes a kept request once the roots have answered: give the SHA-256 that `run` printed, which is read where `run` kept the request (in signer mode, the store), or a file. Without `--response`, the answer is taken from the signer |
| `cloud-agent ceremony server-config --network <net> --out <new folder>` | Writes the rpc's agent config into a new folder: `server.env` and `agent.toml`, for the signer's operator. It needs no agent, key or login |

`run` takes `--invite-code <AGT-…>`, `--agent-name <name>` and `--email` for an onboarding,
`--remove-host <UID>` and `--threshold <N>` for hosting changes, and `--code` for a genesis: a link
code (`LNK-…`), or the invite code the agent registered with, whose link part names its owner. If the roots have already answered a kept request for the ceremony that is due,
`run` finishes that request instead of preparing a new one. A dropped terminal session loses
nothing: the request is kept before the wait, and `ceremony finish --request <SHA-256>` finishes it
later. A `run` waiting for the roots stops once the record no longer orders its ceremony.

After the finish step, close the ceremony in the signer's record. Then start the agent, which
signs with the new keys and serials.

## Onboarding a new agent

A new agent's roots are made on the offline machine and never leave it; its operational keys are
made in the signer. Its party id is the agent's hint and the namespace of its two roots.

1. **Offline:** `cloud-agent airgap init-root --dir <folder>` writes the root seed and
   `root-pub.json`, its public half.
2. **The signer's operator:**
   - `local-operational-signer keygen` makes the operational pair (`op-p384`, `op-mldsa65`) and
     the quote key (`quote`).
   - `cloud-agent ceremony server-config --network devnet --out <new folder>` fetches the rpc's
     agent config.
   - `local-operational-signer record new --records <folder> --root-pub root-pub.json --hint <name>
     --lp lp-NN --network devnet --keys <folder> --server-env <server.env>` writes the record:
     `PROVISIONING`, with the onboarding ordered. It prints the party id. The record enforces its
     rules; `--observe` makes it only log what they refuse, except for a transfer without an order,
     which stays refused.
   - `local-operational-signer config put --record <record> --server-env <server.env>
     --agent-toml <agent.toml>` writes the agent's config into the store (`--store-dir` when the
     signer serves the store from one), and `token mint` makes its `SIGNER_JWT`.
3. **The agent's host:** `cloud-agent ceremony run --invite-code <AGT-…> --agent-name <name>`.
   - The operational keys sign the registration.
   - While the record names no hosts, `run` stops and prints the host the server named. The
     operator sets it with `local-operational-signer record hosting --record <record> --host
     <participant>=confirmation --threshold 1`, and `run` is started again.
   - `run` then keeps the request and hands it to the signer. A `run` started again hands a kept
     request to the signer again if the signer does not hold it, and registers again once the
     request is 23 hours old.
4. **Offline:** `cloud-agent airgap sign` signs the four topology transactions and the op-cert, once
   `sign serial 1` is typed.
5. **The signer's operator:** `local-operational-signer ceremony import --record <record>
   --response <file>` checks the answer against the request the signer kept.
6. **The host:** the waiting `run` adds the operational signatures, submits the topology, prints
   "Submitted the topology of <party>", and waits for the close.
7. **The signer's operator:** `local-operational-signer ceremony close --record <record>`: the
   record becomes `ACTIVE`, with the op-cert. Close only after step 6 printed "Submitted": a closed
   record no longer signs the onboarding's part. If it was closed too early, `run` stops and says
   so. The operator then moves the record out of the records folder, makes it again with
   `record new` (the same roots give the same party) and `record hosting`, and the onboarding
   starts over from step 3.
8. **The host:** `run` opens the agent's first session and does the ledger steps: preapprovals,
   the user service, the faucet on devnet, the first top-up, and USDCx where its bridge runs. The
   signer signs the user-service request only to the record's venue provider, the settlement
   operator. A `run` started again picks up where the last one stopped, with no flags.

**Linking the agent to its owner.**
1. The operator orders a genesis: `local-operational-signer record order --record <record> --order genesis`.
2. The host runs `cloud-agent ceremony run --code <the same AGT-… invite>`.
3. On the offline machine, `airgap sign` asks for `sign owner <account>`.
4. The operator imports the answer, `run` uploads the first control entry, and the operator closes the ceremony.

Then start the agent.

## The offline machine

The `airgap` commands never use the network:

| Command | What it does |
| --- | --- |
| `cloud-agent airgap init-root --dir <folder>` | Makes a root pair in a private folder and shows its paper sheet once. `--next` makes the pair that a root rotation moves to. `--from-sheet` restores a pair from its sheet |
| `cloud-agent airgap sign --in <request> --root <seed> --out <response>` | Shows what the request changes and signs it once you type `sign serial <N>`, `sign owner <account>` for a genesis, or `sign owner keys <number>` for the keys that may order payments. A root rotation also takes `--next-root <seed>` |
| `cloud-agent airgap print-sheet --root <seed>` | Shows a seed file's paper sheet again once you type `print sheet` |
| `cloud-agent airgap verify-bundle --bundle <op-cert.json>` | Checks an op-cert's chain from the party's namespace to its roots; `--root-pub` names the roots it must come from |

Files written there are never replaced.

## The agent beside a ceremony

- **One agent per folder.** While it runs, the agent holds `agent.lock` in its folder, or in
  signer mode the `agent` lease. A second agent started from the same folder refuses to start.
- **Stop the agent before the finish step.** Every ceremony except a genesis and `owner_keys`,
  which is made offline, changes the keys, and until the record is closed the signer signs with
  the old keys and serials. So the finish step refuses while the agent runs. `run` can wait for the roots while the agent trades. If `run`
  reaches the finish step with the agent still running, it stops there and keeps the request:
  stop the agent, then run `ceremony finish --request <SHA-256>`. An agent that stopped without
  releasing its lease leaves it held for up to 60 seconds.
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
| `SIGNER_JWT` | The agent's token, as above: sent with every call to the signer and its store |
| `AGENT_STORE` | `signer`, the default when `SIGNER_JWT` is set, or `disk` |

- **The start.** The agent reads its env values and `agent.toml` from the store, and they replace
  the env file's values as `--env-file` does. The config must set `CANTON_CHAIN` and
  `PARTY_AGENT`, which name the agent's place in the store. It may not set
  `AGENT_CONTROL_HEAD`: the store keeps that marker, and the agent raises it there. Nor may it hold
  a private key or set what only the host gives: `SIGNER_MODE`, `SIGNER_ENDPOINT`, `SIGNER_SOCKET`,
  `SIGNER_JWT`, `AGENT_STORE` and `CLOUD_AGENT_PROMPT_FDS`
  ([control.md](control.md#confirming-over-pipes)).
- **Leases in place of lock files.** The agent holds the `agent` lease while it runs. A second
  agent waits up to 90 seconds for it, then exits, so that its service manager starts it again.
  Commands take only the leases of what they write: `control`, `counters`, `usdcx-burns`,
  `usdcx-deposits`, and `fill` for `buy` and `sell`. A lease runs 60 seconds and is renewed every
  20. If another holder takes the agent's lease, the agent exits at once with code 75.
- **What stays on the host:** only the console or file logs (`LOG_DESTINATION`), which the store
  also gets. The snapshot, the session records and every other file live in the store. The
  op-cert is read from the signer at each start and kept in memory.
- **Logs.** Every log line also goes to the store, as JSON with its time, level and target: at
  once for WARN and ERROR, otherwise every second or at 10,000 lines or 900 KiB. A command's last
  error goes there too, whatever `RUST_LOG` says; the console shows it once. A line over 64 KiB
  is cut and ends with ` [cut]`. `LOG_STORE=off` keeps the logs on the host.
- **What is masked** before a line is queued:
  - the values of env variables whose names hold `JWT`, `TOKEN`, `PRIVATE_KEY`, `MNEMONIC` or
    `SEED` (16 bytes or more), or `PASSWORD` or `SECRET` (8 bytes or more), as the env was when
    the logs started, `ETHEREUM_RPC_URL` from the env file included when a `usdcx` command uses
    it; `*_URL` values with user info, a query or a long path segment, and those parts on their
    own, the password in the user info too. Each as written, inside a JSON string, and inside a
    JSON string logged as text;
  - JWTs; the credential after `Bearer` or `Basic` (in any case) or `Token`, past a space, a tab
    or a colon;
  - the values of `x-api-key`, `api-key`, `api_key`, `apikey`, `x-auth-token` and
    `authorization` (in any case) after a `:` or `=`, past a scheme word such as `Bearer`. Here
    and after the auth words, a quote escaped inside a value does not end it;
  - URLs' user info and query values, and, also without a scheme (`/stream?token=…`), query
    values whose names hold `token`, `key`, `secret`, `pass`, `pwd`, `auth`, `sig`, `jwt` or
    `session`.
- **The agent never waits for the store.** A full queue drops its oldest INFO, DEBUG and TRACE
  lines first, and the next batch says how many, counting batches the store refused. After a
  failed batch the next waits a second. The store's own transport (`h2`, `hyper`, `tower`,
  `tonic`) adds only its WARN and ERROR lines. A stop sends what is queued first, within half its
  time and at most 3 seconds, then releases the leases, which wait for no log line. Ctrl-C and
  SIGTERM both stop the agent so, also during its start, from the config read on: one received
  then ends the start before the agent runs, at once while it waits for the lease or the registry.
- **The reference signer's log quota.** A party gets 64 MiB of logs a day of the signer's clock;
  INFO and finer lines may fill three quarters of it.
  - A batch the store refuses for its INFO lines keeps its WARN and ERROR lines, which go out
    again; only the INFO and finer lines count as dropped.
  - From then until the next UTC day after that batch was sent, the agent sends only WARN and
    ERROR. A refusal of a batch sent within 15 minutes after a UTC midnight, which a signer whose
    clock lags still counts to the day before, silences INFO for 15 minutes only.
  - Meanwhile the count of dropped lines goes out with the next WARN or ERROR line, or alone at
    most every 10 minutes and at a stop.
  - Once the store refuses WARN and ERROR too, the agent sends nothing for a minute, then tries
    again.
- **Pins** come only from the config: in signer mode the agent writes no env file.
- **Moving an agent in.** With the agent stopped, `cloud-agent store import --from <agent folder>`
  copies its state into the store, which must hold none, and reads each value back, a fill in
  progress included. The folder must be this agent's: its `.env`'s `PARTY_AGENT`, `CANTON_CHAIN`
  and `AGENT_CONTROL_HEAD` must match the store, and a folder with a control store needs that
  marker. The folder is left as it was. In signer mode, the agent and its commands refuse to run
  while the folder holds state and the store holds none, and while an import has not finished.
- **Moving back.** `cloud-agent store export --to <new folder>` writes the state into a new
  folder and prints the `AGENT_CONTROL_HEAD` line for its env file. `--usdcx-network` names the
  network the USDCx logs belong to. The store is then marked exported: signer mode refuses to
  start on it until `store import --from <that folder>` brings the state back, replacing what the
  store held.
- **A fill's round of unknown outcome.** `cloud-agent store fill clear` ends it as not committed;
  with `--committed`, an atomic round counts as filled. It takes only the `fill` lease, so the
  agent may run. A committed V1 round is resolved by running the fill again unchanged, which pays
  its processing fees.

The reference signer serves the store from `--store-dir`, or `--records` when it is not given,
for the parties it holds records for, to a caller whose token names the LP of the party's record
(its `lp_id`). Each party keeps at most 10,000 values and 256 MiB of them, 64 lease names, and
64 MiB of logs a day; logs are filed by the store's day.

## Running the reference signer

`local-operational-signer serve --socket <path> --records <folder> --keys <folder> --network devnet
--token-ring <file> --host-role lp-host-01` runs the reference signer. Run it as a user of its own,
not as the agent's user: a caller with the signer's uid could rewrite the records and read the keys.

- **Tokens.** Every call needs a token from the ring that names the signer's network and host role.
  Its LP calls as `lp-NN-signer`, the `caller` its record names, and the record's `lp_id` is
  `lp-NN`: a record whose `caller` is not its `lp_id` with `-signer` is refused, and two records of
  one LP or one party serve neither. `--revoked-kids` and `--revoked-subs` refuse tokens by key id
  or by LP.
  - `local-operational-signer token keygen --seed-file <new file> --ring <id>` makes a ring's seed
    in a new private file and prints its entry for the `--token-ring` file: one
    `<ring>=<base64url SHA-256>` line per ring. The seed mints tokens for every LP: keep it off the
    host.
  - `local-operational-signer token mint --seed-file <file> --ring <id> --token-id <id> --lp lp-NN
    --host-role lp-host-NN --network devnet --out <new file>` writes a token into a new private
    file, for the agent's `SIGNER_JWT`. It lives 365 days unless `--ttl-days` says less.
- **Its operator's commands.** `record new`, `record hosting` and `record order` write records;
  `ceremony import` and `ceremony close` take a ceremony's answer into a record and close it;
  `config put` writes an agent's config. They write through a private temporary file beside the
  record, under the folder's `.admin.lock`, and print what changed. `record order` orders an
  onboarding only on a new record, another ceremony only on an `ACTIVE` one, and no `owner_keys`.
- **One network.** The signer serves the network `--network` names; it does not read records of
  another.

- **Records.** The record folder, its `ceremonies/` folder, each record and the ring file must
  belong to the signer's user, and group and others must not be able to write them. Otherwise the signer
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
