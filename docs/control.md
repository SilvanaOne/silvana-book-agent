# Agent control: operator guide

An agent can be governed by **controllers**: passkeys created on the Agent page, or Ed25519 keys
you keep yourself. A controller holds one or more capabilities:

| Capability | What it allows |
| --- | --- |
| `policy` | set the policy the agent follows |
| `direct` | direct one transaction |
| `read` | read the agent's transactions |

Every change to the controllers is an entry in a **control log** that the agent signs with its own
key and chains by hash. The agent keeps the log in its control directory, and the rpc keeps a copy.
Linking is optional: an agent that was never linked behaves as before.

## Before you start

- `CANTON_CHAIN` must be `devnet` or `mainnet`. Control commands refuse any other value.
- The agent's `.env` must be known (the one in the working directory, `--config-dir <DIR>`, or
  `--env-file`). The agent records the head of its control log there as
  `AGENT_CONTROL_HEAD=<network>:<seq>:<hash>`.
- The agent keeps its control store in `control/` in its agent folder, the directory of its `.env`
  (see [Where the state lives](#where-the-state-lives)). Keep that folder on persistent storage.
- The machine's clock must be within 60 seconds of the rpc's. The agent refuses to sign a control
  entry otherwise.

## Where the state lives

The **agent folder** is the directory of the env file the agent loads: `--env-file`, else
`DIR/.env` under `--config-dir DIR`, else the `.env` found in the working directory or its nearest
parent; with no env file it is the working directory. Onboarding writes `./.env`, or the `--env-file` it is given, so the folder is set from
the start. An env file that is a symlink belongs to the folder of its target, where the marker is
written.

| Path | What it holds |
| --- | --- |
| `.env` | the key, the settings and the marker `AGENT_CONTROL_HEAD` |
| `control/` | `log.json`, `head.json`, `pending.json`, `policies/`, `evidence/`, `commands.json`, `counters.json`, their locks, and `moved_from.json` after a move |
| `usdcx/<network>/<party>/` | the burn log, shared by `usdcx burn` and direct burns, and the deposit log |

- One folder holds one agent. A control store whose files name another party or network than the
  agent's is refused, and so is registration evidence of another key.
- `control show` prints the store's path (`storeDir` with `--json`).
- A backup, a copy or a move to another machine must take the **whole agent folder**: the marker
  in `.env` and the store in `control/` belong together. An agent whose marker is ahead of its
  store refuses to start; `control restore` rebuilds the store from the rpc.
- `SILVANA_CONTROL_DIR`, or `control --control-dir`, names another folder to hold `control/`.
  Set it as an absolute path in the agent's `.env` only, not in a shell profile or a service
  unit, so that the daemon, `control` and `key` commands all use the same folder.
  It no longer holds one folder per network and party: if you set it before, move
  `<dir>/<network>/<party>/control` to `<dir>/control` yourself.

### Moving from `~/.silvana-agent`

Earlier versions kept every store in `~/.silvana-agent/<network>/<party>/control/`. When the agent
or a `control` command opens the store, `control/` does not exist yet and the old store does, it
moves the old store once, holding a lock on the agent folder and the old store's lock files:

1. It copies the old store to `control.migrating/` in the agent folder, replacing an unfinished
   copy of an earlier attempt.
2. It checks the copy as at startup: the chain, the head, the pending entry, the policies and,
   when `AGENT_CONTROL_HEAD` is set, the marker. The copy's head must be the marker's, neither
   behind nor ahead of it.
3. It records the old path in `moved_from.json`, renames the copy to `control/` and logs one line
   naming both paths.

A copy that fails a check is removed and nothing starts; the message gives the reason. The old
store is never changed, renamed or deleted. It stays behind as a stale copy, which an older build
refuses once the marker moves past it. Delete `~/.silvana-agent` yourself once every agent has
started from its own folder.

If `control/` exists but was not moved from the old store, and the old store exists too, the agent
refuses and names both paths; it never picks one. Keep the right one and move the other out of both
places. `control restore` moves an old store without the marker check, then rebuilds it from the
rpc.

Agents that shared one folder with one env file each (`--env-file agent1.env`, `--env-file
agent2.env`) need a folder each: move each env file into its own folder before the first start. In
a shared folder the first agent to start moves its store in, and the next one is refused because
`control/` holds another agent's files.

`usdcx` commands move this party's state from `~/.silvana-agent/usdcx/<network>/<party>/` to
`usdcx/<network>/<party>/` in the agent folder in the same way, unless `--state-dir` is given. The
state of other parties there is left alone.

## Timing rules

- Every controller change (link, add, remove, capabilities) takes effect **exactly 1 hour (devnet)
  or 24 hours (mainnet) after the agent signs it**. The network the entry is signed for sets the
  delay; no setting changes it. `control show` lists pending changes with their effective time.
- Before you confirm, a command shows about when the change takes effect. Once the rpc accepts the
  signed entry, it prints the signature time and the exact effective time.
- Withdrawing a grant that has not taken effect yet applies at once, so a mistaken add can be undone.
- A controller with a pending removal keeps its capabilities until the removal takes effect.
- A pending controller can sign nothing.
- A policy's command scopes may name only controllers the log has recorded, which is checked when
  the policy is submitted and accepted rather than on replay, because a scope only restricts.
- From the first link on, the agent checks every transaction against what it asked for, and refuses
  `--force`, `--no-reject` and the `sign` command. Linked or not, it signs only its own hash of a
  transaction, and only when that hash matches the server's.
- These checks read contracts by template name, so they assume genuine packages. Only a policy
  whose packages rule lists the vetted packages, instead of allowing any, or a `[vetted_packages]`
  selection in agent.toml, enforces that.

## Linking

### At onboarding

An invite code from the Agent page can carry a link part: `AGT-<invite>-<link>`. Onboard as usual,
in a terminal:

```bash
cloud-agent onboard --network devnet --agent-name my-agent --invite-code AGT-XXXX-YYYY
```

`--network` is `mainnet` (the default) or `devnet`, and picks that network's rpc; `testnet` is
refused, as it has no rpc yet. No email is sent: the account that owns the invite code has it.

Only `AGT-<invite>` is sent for registration. Once the agent is onboarded, it shows the owner
account and the controllers of the invite, then what to check on the Agent page: under Create
agent, the invite's row shows the same party fingerprint, owner account and passkey fingerprint.
It then asks you to type `link` and waits 15 min. After the link it prints the party fingerprint
again.

The link part is stored while `onboard` registers the agent (not with `--party`, nor when the env
file already records `PARTY_AGENT`), and linking runs only once you type `link`. If onboarding
stops before linking (for example without a terminal or after a timeout), re-running
`cloud-agent onboard` in a terminal resumes the pending invite link while the invite remains valid.
Declining the prompt or letting the code expire clears the pending link; once cleared, link with
`cloud-agent control link --code LNK-…` (below).

### An existing agent

An agent that is already onboarded cannot be linked yet. `control link` needs a link code (`LNK-…`)
that names the agent's party, and the Agent page does not make one: it shows only agents that are
already linked, and makes invite codes for new agents and add codes for linked ones.

```bash
cloud-agent control link --code LNK-XXXX
```

Given such a code, the agent fetches the code's descriptor, checks that it matches the code, that it
names this agent's party and network, and that it has not expired. It shows the owner account and,
for each controller, its type, label, fingerprint, capabilities and, for a passkey, its relying
party, origins and backup policy. Type `link` to sign.

`control link` is refused while any controller is in effect or pending: use `control add` then.

### Platform parties

A linked agent signs a fee payment only to `PARTY_FEE` and a prepaid traffic top-up only to
`PARTY_PREPAID_TRAFFIC`, as its own env names them. While one is unset it refuses those payments
(and, without `PARTY_FEE`, any swap quote with a fee), and the agent logs a warning that says what
it refuses: at startup, or when it becomes linked while running. A running linked agent takes a pin
that is unset from its own env file on its next poller round, and never replaces one that is set.

The ledger service names both parties, when it has them, in the agent config it serves. Each line
of the config is read as the agent reads its env file, so an `export` prefix or quotes still name a
party. Onboarding refuses a config that names one that is not a party id, or names one on a line
that does not read as one value, writes each one only when neither the
process environment nor the env file sets it, and prints how both stand. `control link` and the link
step of onboarding read the agent config for
a party that is still unset, show it before the typed confirmation and write it once the link is
signed and uploaded. A value that is set is never replaced or removed, so a different value served
later is not used: change one only by hand, from a trusted source.

## Adding, removing and changing controllers

```bash
# A controller from an add code made on the Agent page
cloud-agent control add --code LNK-XXXX

# A local Ed25519 key
cloud-agent control add --ed25519 <64 hex> --label "Backup key" --capabilities policy,direct,read

# Remove a controller, by label or by at least 8 hex characters of its id
cloud-agent control remove "Backup key"

# Change its capabilities
cloud-agent control capabilities "Backup key" read
```

Each command shows the change and its effective time and asks for a typed `add`, `remove` or
`change`. `--yes` skips that question.

**The minimum rule.** A change that would leave a capability without any controller, counting every
pending change, is refused. It names the capability and the controllers that would remain. With
`--force` the change is allowed, after a warning that names the policy left in force. You must then
type the phrase it shows, such as `freeze agent-1 default policy`. `--yes` is never accepted with
`--force`. A forced removal of every controller followed by a new link takes at least two delays:
2 hours on devnet, 48 hours on mainnet.

## Inspecting

```bash
cloud-agent control show            # controllers, pending changes, policy, head, marker
cloud-agent control show --offline  # the local copy only, no connection
cloud-agent control show --json
cloud-agent control policy show [--pending] [--json]
```

`control show` also lists `PARTY_FEE` and `PARTY_PREPAID_TRAFFIC` as set in the agent's own
environment, the `[control]`, `[vetted_packages]` and `[verify]` settings, and the passkey relying-party ids
the agent accepts. When either party is unset, no payment is treated as a fee or a traffic purchase,
so a linked agent refuses them (see [Platform parties](#platform-parties)).

## Policies

A `policy` controller signs a policy on the Agent page or with `controller sign`; the rpc holds it
as pending until the agent accepts it into its control log.

```bash
cloud-agent control policy show --pending       # each pending policy, as the agent judges it
cloud-agent control policy accept               # the only pending policy
cloud-agent control policy accept --hash <64 hex>
```

`policy accept` checks the policy against the agent's own verified log: network, party, a signer
holding `policy` now, the next version on the latest policy, its validity, the proof, and that every
command scope names a recorded controller. It shows the rules, what the policy widens against the
rules in force (transfers, trading, other, packages, scopes), the package changes and when it takes
effect, then asks for a typed `accept policy v<N>`. `--yes` skips that question only when nothing
widens. A policy that fails a check is answered with a refusal the agent signs, which the rpc and the
Agent page show.

- Narrowing applies at once and cancels a widening that is still scheduled.
- A widening waits: transfers, trading and other wait the delays of the rules in force; packages and
  command scopes wait the controller delay, 1 hour on devnet and 24 hours on mainnet.
- A packages rule that selects packages must cover every package a transaction's nodes use: each
  template's package and the interface package of each exercise or fetch made through an interface
  (input contracts are not judged). A CC transfer, for one, also uses
  `splice-api-token-transfer-instruction-v1` and `splice-api-token-holding-v1` besides
  `splice-amulet`. A linked agent checks the rule in force before every signature, a direct
  command's or its own, and refuses a transaction outside it with `package_not_allowed` (reason 19
  in a direct command's receipt). A `usdcx_burn` command uses the USDCx bridge's packages and the
  registry and token-standard packages its burn runs through, so a rule that selects packages must
  list them for burns to run.
- An allowlist that lists nothing allows nothing: an empty list of Ethereum destinations refuses
  every burn with `destination_not_allowed` (reason 7). Only `any` allows every destination.
- A burn is judged by the transfers rules (enabled, the Ethereum destinations, and the per-transfer
  and daily caps of USDCx under its admin) and needs the USDCx switch on as well: with USDCx off it
  is refused with `usdcx_disabled` (reason 21).

### The agent's own polling

While the agent runs (`cloud-agent agent`) and is linked, it lists its pending policies and commands
every 60 seconds. It accepts each valid pending policy, or refuses an invalid one, without a prompt.
Pending direct commands are taken one at a time, oldest first, and only in a round that settled
every listed policy: while one waits for `control policy accept` (see below), is issued later than
this clock allows, cannot be read or fails to settle, or more than 8 are listed, the agent runs no
command in that round. `control execute` is not held this way. With `auto_execute_commands = true`
the agent runs each valid one. Otherwise each waits for `cloud-agent control execute`, and only a
command that can never run (malformed, badly signed, expired, for another agent, network or log head,
or from an unknown controller) is answered with a refusal. A `usdcx_burn` command waits and runs like
the others. The agent re-reads its control log before each step, never polls under `--dry-run`, and an
agent that is not linked does nothing here. On MainNet and TestNet the running agent also follows its
USDCx withdrawals every 2 minutes while one is open, as `usdcx track` does (see the README).

### agent.toml

```toml
[control]
auto_execute_commands = false   # run pending direct commands without a prompt (default false)
auto_accept_policies = true     # accept valid pending policies while running (default true)
swap_max_deviation_bps = 100    # largest gap between a swap's price and the reference mid; 0 = off; at most 10000
swap_reference_max_age_secs = 300 # oldest reference mid the guard takes, in seconds; 30 to 3600

[vetted_packages]
mode = "selected"               # or "all", with no packages key (the default)
packages = [
  "<64 lowercase hex package id>", # name version
]

[verify]
mode = "default"                # or "observe" or "enforce"

[trusted_packages]              # package ids package pinning knows besides its release table
packages = [
  { id = "<64 lowercase hex package id>", name = "utility-registry-app-v0", version = "0.11.0" },
]
```

The sections are optional and read strictly: an unknown key, a value out of range, or a key of
`[control]`, `[vetted_packages]`, `[controller]`, `[verify]` or `[trusted_packages]` placed at the
top level of agent.toml,
or below the header of another table such as `[liquidity_provider]` or `[[markets]]` (TOML adds a
key to the table above it), stops the agent with a message naming the section, the key and where it
is. The running agent reads them only when it starts, so restart it after a change; each `control`
command reads them when it runs. With `auto_accept_policies = false`, pending policies wait for
`control policy accept`, as they do when the agent knows no env file to record the marker in.

`[vetted_packages]` takes `all`, or `selected` with 1 to 256 different package ids; the Agent page's
Packages tab copies the section. With `selected`, every agent, linked or not, checks every
transaction before it signs it: each template's package and the interface package of each exercise
or fetch must be listed, or the transaction is refused unsigned with `package_not_allowed`, logged
with the package's name and version when the agent knows them or the rpc lists them (it asks at
most once a minute). A linked
agent also checks the packages rule of the policy in force, so a transaction passes only when both
allow it. The packages are read only off bytes whose hash the agent computed and matched with the
server's, the only bytes it signs. `all` checks nothing.

`[verify]` sets how the verifier's newer checks act while the agent is not linked: `default` takes
each operation's own setting (the newer checks of most operations observe for now), `observe` logs
and counts what enforcing would refuse and signs as before, and `enforce` refuses. These field
checks include routing fields of several operations: the receiver and amount of a traffic top-up
and of a token transfer, a CC split's outputs, the receivers and amounts of a batch payment, and
the legs and outflows of a multicall or an atomic settlement. So under `default`
an agent that is not linked signs such a transaction even when one of these differs from what it
asked for, and only logs and counts the finding; a later release makes them refuse by default,
operation by operation. `--force` signs past such a refusal: the agent verifies the transaction
again with that check only observed. The hash is not one of these checks. In every mode, every agent signs only its own hash of a
transaction, and only when it matches the server's: a hash that does not match or cannot be
computed (an unknown hashing scheme, say) is refused unsigned, and `--force` does not pass it. A
check that refused before refuses in every mode and is not forced either, and so do the structural
checks: every transaction must be one its operation's builder makes, with each node reached from
the roots once, only the operation's node kinds and number of roots, no lookup by key and no
contract key, each input contract listed once, the agent alone in `act_as` and as the root's
controller, and the agent's synchronizer (the network's own on MainNet and TestNet, else
`SYNCHRONIZER_ID`; the network is `AGENT_NETWORK`, else that of a known rpc endpoint, never the
server's configuration); and a multicall must make exactly the calls the agent asked for. Every
operation has an inspector but PayFee, which no
server builds any more: it is refused in every mode and never forced. The checks of the USDCx
operations and of accepting a DvP enforce in every mode and are never forced; and a linked agent
enforces everything whatever the setting and refuses `--force`.

## Package pinning

Every agent, linked or not, checks the package ids of each transaction right after the
structural checks: each node's template package, the interface package of each exercise or fetch
made through an interface, and the package each input contract was created with. A package
declares its own name and version, so only its id, the SHA-256 of its payload, identifies it. The
ids are checked against the effective table:

- the release table compiled into the agent, `crates/tx-verifier/packages.toml`: each entry's
  name, version, id and the DAR file the id was taken from;
- the USDCx bridge packages, whose ids are the pins the USDCx operations already check;
- agent.toml `[trusted_packages]`.

**In this release every rule only reports.** Nothing is refused for a package, in any mode,
linked or not. The findings go to the logs, so that a later release can make the rules that
never fire on honest transactions refuse.

| Rule | What it checks | Findings |
|---|---|---|
| R1, node known | A node's known template id carries the name the node declares (`package_name`); its module, and an interface's, belongs to that name; the operation uses that name | `name-mismatch`, `unexpected-package` |
| R2, DSO anchor | An unknown `splice-amulet` id, in an operation that uses that package, on a Create or Exercise the network's DSO signs, or on a Fetch of a contract the DSO signs right below an exercise that passes R1 or is anchored. Such a node commits only if the DSO's confirmers vet its package. Never an interface or another package | `anchored` (information) |
| R3, inputs | A known input id carries the name its contract declares; an unknown one is told apart by whether the operation uses the name it declares | `name-mismatch`, `input-unknown`, `input-foreign` |
| R4, revoked | An id the release table revokes, even where R2 would anchor it | `revoked` |
| R5, everything else | A template or interface id outside the table | `unknown`, `unknown-interface` |

The DSO party is pinned for MainNet
(`DSO::1220b1431ef217342db44d516bb9befde802be7d8899637d290895fa58880f19accc`) and TestNet
(`DSO::1220f22a8b8f2d813c25b9a684dc4dd52b532a0174d8e73a13cdf2baabfff7518337`), the namespaces of
their synchronizers. On DevNet and a local network it is `DSO::` and the namespace of
`SYNCHRONIZER_ID`; without a known synchronizer nothing is anchored. The signing gate checks
against the release table and the USDCx pins (it reads no agent.toml), and anchors nothing on a
network that pins no synchronizer.

The inspectors still match templates by module and entity. The public `inspect*` and `facts`
functions of `tx-verifier` apply no pinning: only its transaction verification runs the check.

### Reading the logs

The agent adds `package_findings=` to its line of each prepared transaction (`Transaction
prepared: ...` and `Atomic transaction prepared: ...`). The line is a warning when a finding other
than `anchored` is there.

- `package_findings=0`: every id is known and bound to its name.
- `package_findings=unchecked`: the check did not run, because the verification failed first.
- `package_findings=N [finding; finding; ...]`: N findings, the first 16 shown, then `+K more`.

Each finding reads `rule location kind module:entity package-id`, then the package name the node
or input declares and, when the table knows the id, its version, or `(table: name version)` when
the table gives the id another name. An interface has no declared name: a known one shows the
table's name and version, an unknown one nothing. The location is `node <id>` or `input`. For
example:

```
R2 node 7 anchored Splice.Amulet:Amulet <64 hex> splice-amulet
R3 input input-unknown Splice.Amulet:Amulet <64 hex> splice-amulet
R1 node 3 name-mismatch Splice.Amulet:Amulet <64 hex> splice-wallet (table: splice-amulet 0.1.25)
R5 node 4 unknown-interface Splice.Api.Token.HoldingV1:Holding <64 hex>
```

The reference signer (`local-operational-signer`) adds a `packages` field to its `done` and
`refused` lines, with the same text (`-` for a request that is not a transaction), and logs `done`
as a warning when it shows more than anchored packages. The control survey's summary adds
`package_findings=` (transactions with a finding other than `anchored`) and `packages_anchored=`
to an operation kind once one of its transactions had a finding.

### `[trusted_packages]`

```toml
[trusted_packages]
packages = [
  { id = "<64 lowercase hex package id>", name = "utility-registry-app-v0", version = "0.11.0" },
]
```

It takes at most 256 entries, each with an id (64 lowercase hex characters, listed once), a name
the release table knows and a version (numbers separated by dots). An id the release table
already has must carry the table's name and version: an entry may not rename it, nor bring back a
revoked id. A bad entry stops the agent at startup with a message naming it, and the agent logs
the section at startup. When a network moves to a package version the release does not list yet,
add its id here, taken from the DAR file you hold, until a release lists it; the entry may stay
after that, since one equal to the table's entry is accepted. An entry only keeps the check from
reporting the id: in this release the check refuses nothing either way.

## Direct commands

A `direct` controller signs a command on the Agent page or with `controller command`; the rpc holds
it as pending until the agent answers it with a receipt it signs.

```bash
cloud-agent control commands                  # the pending commands, oldest first
cloud-agent control execute --code CMD-<id>   # run one, after a typed confirmation
```

`control commands` lists each pending command with its operation, expiry, signer fingerprint and
local state (`new`, `received`, `executing`, `executed`, `refused` or `failed`), then the commands
whose outcome is not settled yet or whose receipt the rpc has not taken yet.

`control execute` takes the code exactly as the Agent page shows it. It re-reads the control log and
verifies the command against it: network, party, a signer holding `direct` now, the log head the
command names, its validity and proof, and the signer's command scope. It then checks the rules in
force, shows the command (asset, amount and recipient; for a swap, what it sells and buys, the least
it must receive and the fee cap; for a burn, the amount, the Ethereum address, the bridge request id
and a note that Circle takes its fee from the amount; then the signer, expiry and summary) and asks
for a typed phrase:

- a transfer: `transfer <amount> <asset>`, such as `transfer 5 CC` or `transfer 10 USDCx`;
- a swap: `swap <amount> <asset>`, the exact amount and asset it sells, such as `swap 100 CC`;
- a burn: `burn <amount> USDCx`, such as `burn 10.5 USDCx`.

There is no `--yes`, and `--dry-run` is refused. Each command gets at most one signed attempt:

- A transfer is prepared with the command attached. Right before the signature the agent checks the
  transaction against the command, the rules in force and the packages rule.
- A swap trades on the active market whose two instruments are exactly the ones it names. The agent
  first makes sure it can receive the bought instrument. It then requests RFQ V2 quotes at most
  every 10 seconds, from the LPs the signer's scope lists (any LP when it lists none), until one
  settles or the command is about to expire: at most 120 requests and 5 accepted quotes. A quote is
  taken only when it sells exactly the signed amount, charges fees only in CC to `PARTY_FEE` and at
  most `max_fee_cc`, pays at least the minimum (net of the CC fee when buying CC), and is within
  `swap_max_deviation_bps` of the agent's reference mid. The best net amount wins, then the lower
  fee. The settle is one atomic transaction, bound to the command before its signature. Under a
  policy whose trading rule lists markets instead of allowing any, every swap command is refused
  with reason 9 (`market_not_allowed`).
- A burn withdraws the amount from the agent's USDCx to the Ethereum address through the bridge of
  its network (MainNet). The amount is what leaves the agent; Circle takes its fee from it, so less
  arrives. Its bridge request id comes from the network, the agent party and the command id, so a
  retry names the same withdrawal and the bridge never burns it twice; anyone holding the receipt
  can work it out. Before anything is signed the agent checks: at most 6 decimals and not the zero
  address (else 1416); a bridge on the control network that the agent is onboarded to (else 1415);
  the rules in force; no other withdrawal of the agent that may still commit (else 1412); at least
  the agreement's minimum burn (else 1413); enough unlocked USDCx (else 1405); and an amount above
  Circle's fee quote (else 1414; without a quote it goes on, with no expected amount). The burn is
  then prepared with the command attached, checked against it right before the signature, and
  recorded in the burn log, `usdcx/<network>/<party>/burns.json`, before it is signed. A burn
  whose outcome is open has no receipt yet: each later round looks for its transaction, and past
  its expiry plus 10 minutes, and at least 16 minutes after its signature, asks the bridge whether
  the withdrawal committed; then the one receipt is signed. When the burn log has no entry for the
  withdrawal, the bridge not seeing it does not fail the command: it stays executing, with an alert.
- When the outcome is not known after the signature, the command is never signed again. Run the
  same `control execute` later, or let the running agent settle it.

`control execute` exits 0 only when the command executed, now or earlier. It exits 3 when the
command is or may be signed, by this run or an earlier one, and its outcome is still open: run it
again later. Otherwise it exits 1, for example after a refusal, a wrong phrase or an error. An
error, such as no connection or a failed start, does not show what an earlier run did.

### Receipts

The agent signs one receipt for each command and posts it to the rpc. The Agent page and
`controller command show` treat as verified only a receipt the agent key signed. A receipt the rpc
did not take is kept and posted again by the running agent, or by `control execute` with the same
code.

| Outcome | Meaning |
| --- | --- |
| `executed` | The transaction committed. The receipt (version 1) names its update id. An executed swap's receipt is version 2: it adds the accepted quote, the LP, the amounts sold and received, and the CC fee. An executed burn's receipt is version 3: it adds the bridge request id, the withdrawal attestation when the agent read it, the amount burned, the Ethereum address and, when Circle quoted its fee, the USDC expected to arrive. |
| `refused` | A check refused the command and it did not run. The code is the agent's (source `agent`): a command, proof or policy reason code, such as 1106 for an expired command or 1108 for a kind outside the signer's scope. Or it is the ledger service's (source `ledger`), relayed as given. |
| `failed` | The command was valid but could not be carried out, and nothing was transferred. The code is one of the table below. |

| Code | Name | Meaning |
| --- | --- | --- |
| 1400 | `no_acceptable_quote` | No active market trades the pair, or no allowed LP quoted before the time ran out |
| 1401 | `below_minimum` | The quotes paid less than the minimum |
| 1402 | `fee_above_cap` | The quotes charged more than `max_fee_cc`, or a fee that is not CC to `PARTY_FEE` |
| 1403 | `inexact_size` | The quotes did not sell exactly the signed amount |
| 1404 | `lp_rejected` | The LP refused or did not complete the accepted quote |
| 1405 | `insufficient_holdings` | The agent's holdings could not cover the sold amount, or its unlocked USDCx the burned amount |
| 1406 | `preapproval_unavailable` | The agent could not set up receiving the bought instrument |
| 1407 | `content_refused` | The prepared transaction is not the one the command directs, so it was not signed |
| 1408 | `window_closed` | A quote's signed window, or the command's validity, ended before the settle |
| 1409 | `submit_failed` | The attempt stopped before its signature, or its transaction was not on the ledger 10 minutes after the command expired |
| 1410 | `no_reference_price` | The price guard is on and no reference mid at most `swap_reference_max_age_secs` old (300 seconds by default) was available |
| 1411 | `price_deviation` | The price was worse than the reference mid by more than `swap_max_deviation_bps` |
| 1412 | `withdrawal_open` | Another USDCx withdrawal of the agent may still commit |
| 1413 | `below_bridge_minimum` | The amount is below the minimum burn of the agent's bridge agreement |
| 1414 | `fee_not_covered` | The amount does not exceed Circle's fee quote |
| 1415 | `bridge_unavailable` | The agent has no USDCx bridge on the control network, is not onboarded to it, or its ledger service does not run it |
| 1416 | `invalid_burn_terms` | The amount has more than 6 decimals, or the address is the zero address |

A signed burn whose withdrawal never committed is answered with the code its submission got: the
ledger service's (refused, source `ledger`), 1412 when the bridge named another open withdrawal, or
1415 when the ledger service had no bridge; else it fails with 1409. When the quotes of a swap failed
for different reasons, the receipt names the one that came closest to settling. An agent older than
burns refuses a `usdcx_burn` command with 1407, and an older ledger service with 4123.

## Keeping the copies in step

Before every change the agent compares its log with the rpc's copy:

- if the rpc's copy is behind, the agent uploads the missing entries;
- if the rpc's copy is ahead or differs, the agent refuses, prints both heads and reports the
  problem. Find out which copy is genuine before doing anything else.

```bash
cloud-agent control sync
```

`control sync` runs the same comparison on its own and settles a pending entry.

### Pending entries

The agent signs an entry, records it as pending, uploads it, and appends it only once the rpc
accepts it. If the reply is lost, `control sync` finds the entry on the rpc and appends it. If the
rpc refuses it, the entry is kept and its sequence number is not signed again automatically.

```bash
cloud-agent control discard-pending
```

releases such an entry after you type `discard <seq>`. A copy is kept under `evidence/`. If anyone
kept the refused entry, signing a different one at the same sequence number later shows two
signatures at one position, which reads as a fork. Discard only an entry the rpc does not hold.

## Recovery

The agent refuses to start when `AGENT_CONTROL_HEAD` is set and the control store is missing,
does not verify, or is behind the marker. Without the marker, the agent starts as before when the
rpc cannot be read; it refuses only when the rpc holds a log signed by this agent's key that the
local copy lacks.

```bash
cloud-agent control restore
```

rebuilds the local copy from the rpc's log after checking every signature and policy document.
It refuses a log that is behind the marker or differs from it, or from the local copy. Type the
phrase it shows, `restore <seq>:<first 8 hex of the head>`, to confirm the head being restored.

## Confirming over pipes

A supervisor without a terminal can answer the typed confirmations of `control` commands; other
commands still ask on the terminal. It starts `cloud-agent` with `CLOUD_AGENT_PROMPT_FDS=Q,A`, the
numbers (3 or above) of the write end of one pipe and the read end of another. A wrong value stops
the start with exit code 1, and no env file, stored config or child process sees or sets it.

- **Question:** one line on `Q`, such as `{"phrase":"transfer 5 CC","seconds":900,"skip":false}`:
  the exact text to type, the time limit, and whether `skip` is accepted too. Everything printed so
  far, the question's own text included, is in the output by then; log lines may still follow.
- **Answer:** one line of UTF-8 on `A`, at most 256 bytes with its newline. A line sent before the
  question, any other text, the end of the pipe or no line in time confirms nothing.

## Ed25519 controller keys

`cloud-agent controller keygen` and `controller sign` need no agent configuration and no network.
The online commands below sign in to the rpc with the same key.

```bash
# A new key in its own directory (0700, key file 0600); prints the public key and fingerprint
cloud-agent controller keygen --dir ~/controller-keys/backup

# Sign a policy, command or read-session document for a network
cloud-agent controller sign --key ~/controller-keys/backup/controller.key \
    --payload <base64url> --network devnet
cloud-agent controller sign --key ~/controller-keys/backup/controller.key \
    --file policy.txt --network mainnet --current-policy current.txt
```

`sign` decodes the document and refuses anything but a policy, a command or a read session for
the given network. It shows the policy's rules (and, with `--current-policy`, the categories it
widens, packages and command scopes included, and its package changes), the command's operation
and summary, or the read session's agents and expiry. After you type `sign`, it
prints the Ed25519 signature over the full document as 128 lowercase hex characters.

### Controlling an agent over the rpc

A machine that holds an Ed25519 controller key, and no agent key, can read and control the agent
the key was added to. It signs in by signing a challenge the rpc issues for this key, this agent,
the network and the rpc's host; the session lasts at most 10 minutes and lives only in memory.
Every policy and command still carries the key's own signature, which the agent checks again.

```toml
# agent.toml on the controller's machine
[controller]
key_file = "controller/controller.key"   # relative to agent.toml
agent_party = "<agent party id>"
# network = "devnet"                     # else CANTON_CHAIN
```

```bash
cloud-agent controller status            # the log verified here, this key's standing, the policy
cloud-agent controller log --json
cloud-agent controller holdings          # also traffic, activity, ledger, packages, commands
cloud-agent controller policy show [--rules]
cloud-agent controller policy set --pause
cloud-agent controller policy set --scope <fingerprint> --scope-commands swap \
    --scope-pair cc,USDCx@<admin>,0.2,1000 --scope-lp <lp party>
cloud-agent controller policy set --rules rules.txt --base scheduled
cloud-agent controller command transfer-cc --to <party> --amount 5 --wait
cloud-agent controller command transfer-token --to <party> --instrument-admin <party> \
    --instrument-id USDCx --amount 10
cloud-agent controller command swap --sell-admin <party> --sell-id Amulet --sell-amount 100 \
    --buy-admin <party> --buy-id USDCx --min-receive 15 --max-fee-cc 0.5
cloud-agent controller command usdcx-burn --amount 10.5 --to 0x<40 hex> --wait
cloud-agent controller command show --code CMD-<id> --wait
```

- `--agent`, `--key` and `--network` override the section; the network falls back to
  `CANTON_CHAIN`. The rpc is the network's own; another one must be https (plain http only on
  loopback).
- Controller mode reads only `[controller]`. It never loads an agent key, refuses `--party`,
  `--private-key`, `--quote-private-key`, `--force` and `--confirm`, and refuses the agent named by
  this machine's `PARTY_AGENT`.
- `status`, `log`, `policy` and `command` page the whole log and verify it here: the agent's
  signatures, the chain and every policy document. `holdings`, `traffic`, `activity`, `ledger`,
  `packages` and `commands` show what the rpc reports, without that check. `status` lists any point
  where the rpc's account differs from the log.
- `seen-heads.json`, beside the key file, keeps the longest head this key has verified per agent.
  A shorter log, or another entry at that seq, refuses every signature until the rpc serves the
  log seen before.
- Drafts come from the verified log: a policy is the latest version plus one, chained to its hash,
  valid 1 h by default (`--validity`, at most 24 h); a command names the verified head and is
  valid 10 min (at most 15). Amounts are plain decimals. Each draft is checked as the agent will
  check it before it is signed, and nothing is signed when this clock and the rpc's differ by more
  than 60 s.
- Type `sign policy v<N>` to sign a policy; `--yes` skips it only when the policy widens nothing.
  A command needs `transfer <amount> <asset>`, `swap <amount> <sold> for <minimum> <bought>` or
  `burn <amount> USDCx` typed, and never takes `--yes`. A burn's amount has at most 6 decimals; its
  address is `0x` and 40 hex digits (a mixed-case one must carry a valid checksum).
- `command show` shows what an executed burn's verified receipt says: the amount burned, the
  address, the bridge request id, the USDC expected after Circle's fee and the attestation.
- `--dry-run` shows the draft and its document and signs and sends nothing (the sign-in still
  signs its challenge). `--wait` follows the policy or command until the agent answers; it exits 3
  while it is still pending. A receipt counts only when the agent key signed it for that command:
  a command's wait exits 0 only on such a receipt saying it executed, and 1 on one with any other
  outcome. Without one it exits 3, even when the rpc reports the command expired or settled.
- A scope instrument is `cc` or `ID@ADMIN`. A swap names its instruments by admin and id; the
  agent judges Canton Coin by its own DSO.

## Capturing transactions for tests

Set `SILVANA_CAPTURE_DIR` to a directory to keep a copy of each transaction the agent signs. Right
before each signature the agent appends one JSON line to `<dir>/<YYYYMMDD>.jsonl` (the UTC day):

- `kind`, `path` (`ledger` or `atomic`), `party`, `command_id` and `at` (the time);
- `expectation`, what the agent expects the transaction to do, and `request`, the request it sent
  (protobuf, base64, named by `request_type`), without its signature, a controller's proof or a
  swap quote's signature;
- `prepared_transaction`, the bytes exactly as the ledger service sent them (base64);
- `server_hash_base64` and `server_hash_hex`, `hashing_scheme_version`, `computed_hash_hex` (null
  when none was computed), `hash_check`, `coverage` and `fees_json`.

The agent reads the variable once, at its first signature; unset or blank, nothing is written.
Capturing never delays or refuses a signature: its own thread writes the lines, and a record that
cannot be queued or written is dropped with one warning in the log. A day's file stops growing at
1 GiB. The directory is created with mode 0700 and the files with 0600. The records hold none of
the agent's keys, tokens or signatures, but they do hold party ids, amounts and contract ids, so
keep them private.

Every 10 minutes the agent also logs one `control survey since start:` line with, per operation,
its counters (hash checks, coverage, stub hits, inspector warnings, `inspector_would_refuse`,
`hash_would_refuse`) and the packages its transactions used, by name and
version when the rpc lists them, else by id.
