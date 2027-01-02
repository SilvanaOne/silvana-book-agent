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
8 groups of 8 digits, then asks for `sign owner keys <number>` and the root key. Compare all 64
digits of every key with what its owner's own machine shows. The agent has no part in it and goes on
trading: `ceremony run` says so and does nothing.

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
| `cloud-agent ceremony find-party --network <net> (--root-pub <file> \| --party-start <start>) --out <file>` | Finds the party of a root key, for a recovery (see [below](#finding-the-party-of-a-root-key)). It needs no agent, key or login |

`run` takes `--invite-code <AGT-…>`, `--agent-name <name>` and `--email` for an onboarding,
`--remove-host <UID>` and `--threshold <N>` for hosting changes, and `--code` for a genesis: a link
code (`LNK-…`), or the invite code the agent registered with, whose link part names its owner. If the roots have already answered a kept request for the ceremony that is due,
`run` finishes that request instead of preparing a new one, unless it changes the keys of an agent
that is linked by now and lacks the entry for its control log. A dropped terminal session loses
nothing: the request is kept before the wait, and `ceremony finish --request <SHA-256>` finishes it
later. A `run` waiting for the roots stops once the record no longer orders its ceremony.

After the finish step, close the ceremony in the signer's record. Then start the agent, which
signs with the new keys and serials.

### Finding the party of a root key

When the operational keys and the signer's record are lost, `ceremony find-party` asks the venue's
server which party the root key belongs to. Name the party in one of two ways:
- `--root-pub root-pub.json`: the root key's public file.
- `--party-start '<name>::<12 characters>'`: the start of the party id. Both parts are in the name of
  the root key's entry in the password manager, `<name> root key <12 characters>`. A key that a root
  rotation brought in has other characters there: use its public file.

The command checks that the server runs on the network's synchronizer, and that the returned root
keys own the party's namespace. If the roots were rotated, the signed root links must lead from the
namespace to them. The serials, the operational keys and the hosts are as the server gives them.
All of it goes to the `--out` file, from which the signer's recovery record is made.

It exits with 0 when the party is found and with 3 when there is none. Roots that a rotation replaced
find none. If several parties fit, it lists them and exits with 1: name one with `--party-start`.

### All keys but the root key are lost

The root key alone brings the party back, with a new operational pair:
1. Find the party (above) and make the signer's record from the `--out` file: state `ROTATING_OP`,
   order `op_recovery`, no op-cert, and the file's serials, hosts and root links. Its current
   operational keys are the lost pair, with public keys and empty key references: they sign nothing.
   The new pair is the pending one. `local-operational-signer` has no command for this record: the
   operator of another signer makes it with that signer's own tool.
2. Run `ceremony run` with the agent stopped. It asks the roots twice: for the op-cert of the new
   pair, then for the change itself. One `airgap session` can answer both.
3. For a linked agent, the run first takes the control log from the venue's server over the new pair's
   session and checks that it ends under the lost pair. The second request then holds the log's
   rotation to the new pair. An agent that is not linked has no log: the run says that the server holds
   none and goes on. It stops when `AGENT_CONTROL_HEAD` says that the agent is linked, or when the
   server's log does not verify, or is gone although the server knows the agent as linked.
4. The run says that the new keys are active only when the ledger shows them. Then close the record
   and start the agent.

Keep this deployment and its new pair from the first answer of the roots until the ledger shows the
change. The control log may already end under the new pair by then, and only a record that names that
pair as the pending one can finish.

Only the party, its keys and its control log come back. The rest of the record, such as the limits and
the keys that may order, and the agent's config are made anew.

## Onboarding a new agent

A new agent's root key is made on the offline machine and kept in a password manager there, never in
a file; its operational keys are made in the signer. Its party id is the agent's hint and the
namespace of its two roots.

1. **Offline:** `cloud-agent airgap init-root --dir <folder> --name <name>` makes the root key and has
   you save it in the password manager ([The offline machine](#the-offline-machine)). `<name>` is the
   agent's hint, the same as in `record new` below. Once you have pasted the key back, the command
   writes `root-pub.json`, its public half. `cloud-agent airgap session --dir <folder> --new <name>`
   does the same and then also signs the request of step 4 ([One session for several
   requests](#one-session-for-several-requests)).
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
   `sign serial 1` is typed and the root key is pasted.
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
3. On the offline machine, `airgap sign` asks for `sign owner <account>` and the root key.
4. The operator imports the answer, `run` uploads the first control entry, and the operator closes the ceremony.

Then start the agent.

## The offline machine

The `airgap` commands never use the network. A root key passes between them and a password manager on
the same machine through the clipboard only: none takes it from a file, a pipe, an argument or a
variable, and none writes it anywhere.

| Command | What it does |
| --- | --- |
| `cloud-agent airgap init-root --dir <folder> --name <name>` | Makes a root key, has you save it in the password manager, and writes `root-pub.json` into the folder. `<name>` is the part of the party id before `::`. `--next` makes the key that a root rotation moves to and writes `next-root-pub.json` |
| `cloud-agent airgap sign --in <request> --out <response>` | Shows what the request changes, asks you to type `sign serial <N>`, `sign owner <account>` for a genesis, or `sign owner keys <number>` for the keys that may order payments, and then asks for the root key. A root rotation asks for the new root key after it |
| `cloud-agent airgap session --dir <folder>` | Asks for the root key once and signs, as `sign` does, each request that comes to the folder. `--new <name>` first makes the key, as `init-root` does ([below](#one-session-for-several-requests)) |
| `cloud-agent airgap root-pub --dir <folder>` | Asks for a root key, writes its `root-pub.json` into the folder, and shows its fingerprints. `--party <id>` also says whether this key founded that party |
| `cloud-agent airgap verify-bundle --bundle <op-cert.json>` | Checks an op-cert's chain from the party's namespace to its roots; `--root-pub` names the roots it must come from |
| `cloud-agent airgap ledger-key --network <network>` | For whoever runs a ledger service: makes its proof key and the certificate for it ([below](#the-proof-key-of-a-ledger-service)) |

Files written there are never replaced. They can be written straight to a USB stick, also one with FAT
or ExFAT; eject it before you pull it out.

**The key's entry** in the password manager is named `<name> root key <first 12 characters of the
key's namespace>`. `init-root` says the name, and `sign` works it out from the request and asks for the
key by it.

A seed file (`root.sr01`) or a paper sheet that version 0.8.3 or older made holds the same key. Save
it in one line in an entry of that name: the file's 88 bytes as 176 hex digits, or the sheet's digits
without its line numbers and check bytes. `airgap root-pub` checks the key and shows the 12 characters.

**Every request's summary says** whether its root key founded the party, that is, whether the party's
id carries this key's namespace. If not, the party's roots were rotated since, or it is another
party's key.

**Making a key** takes these steps:
1. `init-root` names the entry and asks whether you are ready to save the key; type `yes`.
2. It copies the key to the clipboard and shows its first and last 2 characters.
3. Save the key under that name and press Return. The clipboard is emptied.
4. Copy the key from its entry and paste it at the prompt. `again` in its place starts over from the
   question, with the same key. After 3 wrong pastes the key is void.
5. The clipboard is emptied again, and the public file is written. A key that was not pasted back is
   void: delete its entry if you saved it, and start again. A key that was pasted back stays good when
   its public file cannot be written: `airgap root-pub` writes it later.

**Signing with a key:** copy it from the entry that `sign` names and paste it. It must be the key of
the request's public keys, or nothing is signed. After 3 wrong pastes the command stops.

- **A terminal is required,** and what you paste is not shown. Each prompt waits at most 15 minutes.
- **A clipboard is required:** the one of macOS, or `xclip` on a Linux desktop with `DISPLAY` set.
  Without one, no key is made and none is asked for.
- **The clipboard is emptied on every way out,** also after a refusal, a timeout or Ctrl-C. Ctrl-Z
  ends the command as Ctrl-C does. On macOS the copied key stays on that Mac and is marked for
  clipboard managers to leave out.

### One session for several requests

`cloud-agent airgap session --dir <folder>` asks for the root key once and keeps it, encrypted in
memory, while a USB stick carries the requests and the answers.

- **The files.** The folder holds `root-pub.json`, requests named `request-<anything>.json`, and the
  answer to each under the same name with `response-` in place of `request-`. Files over 1 MiB and
  names that begin with a dot are ignored.
- **The start.** The prompt names the key's entry as far as `root-pub.json` or a request in the folder
  tells it, and then only that key is taken. `root-pub.json` is written if it is missing; one of
  another key ends the command. With `--new <name>`, there may be none yet.
- **While it waits,** the command looks at the folder every second; the stick may be out meanwhile.
  Requests without an answer are shown in the order of their names, each asks for its phrase, and the
  answer is written beside it. The command then says that the stick may be carried back.
- **An answer is not made** for a request of another party, network or root key than the first one
  confirmed (with `--new`, than the new key and its party), nor for a root rotation, which needs a
  second key: use `sign`. The command says why and goes on.
- **A wrong phrase** is asked for again, 3 times in all. The request is then left without an answer
  until the stick has been out and is back.
- **The end.** Enter ends the session while it waits; at a phrase, Enter is a wrong answer. Ctrl-C ends
  it at any time. By itself it ends 4 hours after the paste, also if the machine slept meanwhile. The
  key is then gone from memory, and the answers written before stay.

### The proof key of a ledger service

A ledger service vouches for its rpc with a proof key, and agents check this before they send anything
to the rpc. A root key certifies the proof key for 365 days. Agents have the fingerprints of these root
keys built in, per network; they are not the root keys of a party.

Run `cloud-agent airgap ledger-key --network <network>` once a year, before the certificate ends, and
at once when a proof key may have leaked:
1. The command shows what it will sign and asks you to type `sign ledger key <network>`. The times come
   from this machine's clock, so it must be right.
2. Copy the root key from its entry and paste it. Only a root key that this release knows for the
   network is taken. The clipboard is emptied.
3. The new proof key and its certificate are now on the clipboard as one line, `LEDGER_PROOF=...`. In the
   ledger service's env file, put it in place of the old `LEDGER_PROOF` line, save the file, and press
   Return. The line is then taken from the clipboard, unless you have copied something else since.
4. Start the ledger service again with this env file.

The line holds a private key: keep it in the env file only. A line that did not get into the file is
void; run the command again.

**Never put an older env file back.** Of two certificates the later one counts: an agent that has seen
it refuses the older one until the agent is restarted.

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
