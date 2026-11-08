# ZeroGravity — Architecture Audit & Change Plan

**Date:** 23 September 2026
**Scope:** product positioning, the AI edit pipeline, the P2P sync layer
**Status:** findings + recommended changes. Nothing in here has been implemented yet.

---

## How to read this

Three problems were raised:

1. The market moved from code editors to code-hidden agent tools. What justifies an editor?
2. The AI models feel dumb, inconsistent, and produce broken `APPLY` hunks.
3. UDP discovery and peer sync work sometimes on one laptop and never across two.

Each gets its own section below. Every code flaw is cited with `file:line` so it can be
verified rather than taken on faith. Section 4 is the researched target architecture for
sync. Section 6 is the order I'd do the work in.

**One-line summary:** the models are not the problem — our harness contradicts itself in
six places. The sync is not buggy — it is built on a transport that physically cannot
cross a normal WiFi network. Both are fixable, and the fix for sync already exists as
shipped, stable, open-source Rust.

---

## Table of contents

- [1. Positioning — the editor is not the product](#1-positioning--the-editor-is-not-the-product)
- [2. The AI edit pipeline — 6 concrete flaws](#2-the-ai-edit-pipeline--6-concrete-flaws)
- [3. The P2P sync layer — 7 concrete flaws](#3-the-p2p-sync-layer--7-concrete-flaws)
- [4. Target sync architecture (researched)](#4-target-sync-architecture-researched)
- [5. Frontier / watch list](#5-frontier--watch-list)
- [6. Migration sequencing](#6-migration-sequencing)
- [7. Sources](#7-sources)

---

# 1. Positioning — the editor is not the product

## 1.1 The problem, stated fairly

The market split into two camps:

| Camp | Examples | What it is |
|---|---|---|
| Editor + AI | Cursor, Windsurf | You still read code. AI assists in a sidebar. |
| Agent-first | Claude Code, Codex, Antigravity | You state intent. Code is mostly hidden. |

If 0G's pitch is *"a code editor, but AI-native"*, we sit in camp 1 and lose — we are four
students shipping a worse Cursor. That concern is correct and worth taking seriously.

## 1.2 The reframe

Look at what actually got built. The valuable machinery is:

- `src/store/changeSetStore.ts` — nothing reaches disk without a human accepting it hunk by hunk
- `src-tauri/src/changelog.rs` — encrypted, attributed ledger of every change
- `src-tauri/src/orchestrator.rs` — the single write-gatekeeper

Monaco and the file tree are **substrate**, not product. We have been marketing the substrate.

**The insight:** agents made code review *more* valuable, not less.

> **Analogy.** When you cook your own meal, the kitchen is for *cooking*. When a robot chef
> cooks, the kitchen becomes the place you *taste, inspect and decide whether to serve it*.
> The room didn't become useless — its job changed. Everyone is selling better robot chefs.
> Nobody is selling the tasting station.

When you write code by hand, the editor is for **authoring**. When an agent writes it, the
editor becomes where you **review, verify and take responsibility for** code you did not
write. Nobody has built that for a *team*:

- **Cursor / Windsurf** — one person, one machine, accept/reject in a sidebar, no record of who approved what.
- **Claude Code / Codex** — terminal agent, no team surface, no provenance.
- **GitHub PR review** — too late, too coarse, and the "an AI wrote this" signal is gone by then.

The unserved gap is **the moment between "agent proposed" and "it's in the repo", for more
than one person, with an auditable record.** Our ledger already does this.

## 1.3 The concrete product change: Bring Your Own Agent

Today we compete with Claude Code. We should **sit on top of it** instead.

**Implementation idea.** Add an ingest path so an external agent's diff enters our review
gate as a normal change set:

```
0g ingest --from-diff changes.patch --author "claude-code" --intent "fix auth retry"
```

Mechanically this is small — it reuses `changeSetStore.proposeEdits()`, just fed from a
unified diff or a git worktree watcher instead of from `parseEditBlocks()`. Three ways in:

1. **CLI shim** — `0g ingest` reads a patch on stdin.
2. **Git worktree watcher** — point 0G at a worktree an agent is editing; every save lands as a proposal.
3. **MCP server** — expose 0G's review gate as a tool any agent can call to submit work.

**What that buys us.** "Bring your own model" becomes **"bring your own agent."** We stop
being a worse Cursor and become *the thing that makes agent output safe for a team to ship*.
It survives the next model release, because it doesn't depend on our agent being the best one.
It also lines up with the compliance/provenance angle the earlier market research pointed at.

---

# 2. The AI edit pipeline — 6 concrete flaws

**Verdict: the models are fine. The harness is fighting itself.** Each of these is a real
bug with a line number.

---

## Flaw 2.1 — Two contradictory output formats in every request

**Severity: critical. This is the single biggest cause of bad `APPLY` hunks.**

`src-tauri/src/model.rs:148` defines a global system prompt that says:

> "Format: Wrap all code changes inside standard markdown code blocks with the correct language tag"

…and then demonstrates it with a few-shot example emitting a plain ` ```rust ` block that
rewrites a whole function. That system prompt is attached to **every** call —
`model.rs:299`, `model.rs:361`, `model.rs:430`.

Meanwhile `src/store/agentStore.ts:119` appends `EDIT_PROTOCOL_PROMPT`, which demands
` ```edit ` blocks with `<<<<<<< SEARCH` / `>>>>>>> REPLACE` markers.

So every request tells the model two incompatible things, and **only the wrong one comes
with a worked example.** Few-shot examples dominate instructions — that's well established.

> **Analogy.** Handing someone two different recipes for the same cake, where one is
> written out step-by-step with photos and the other is a bullet list of rules, then being
> surprised when they follow the one with photos.

**Downstream damage.** The parser at `src/lib/editProtocol.ts:40` only matches ` ```edit `
or ` ```diff `. When the model obeys the system prompt instead:

- A plain ` ```rust ` block is **invisible to the parser** → `edits.length === 0` → the run
  silently reports "Answered" instead of proposing a change. *This is why the agent
  sometimes just talks at you instead of editing.*
- When it half-obeys both, you get malformed hunks — the wrong-`APPLY` symptom.

**Bonus bug:** that system prompt literally opens with `"You are Antigravity"`. We are
telling the model it is a competitor's product.

**Fix.**
- Bypass `SYSTEM_PROMPT` entirely for agent calls. `invoke_inner` already takes a `system`
  parameter (`model.rs:524`) — add an `ai_raw` path that passes the agent's own contract.
- Delete the format rule and the few-shot from the global prompt; it should describe *role
  and quality bar only*, never output format.
- Fix the identity string.

---

## Flaw 2.2 — Temperature is never set, so we sample code edits at 1.0

**Severity: critical. This is "inconsistent with edits", exactly.**

There is no `temperature` field in `ChatRequest` (`model.rs:22`), `AnthropicRequest`
(`model.rs:93`), or `OllamaChatRequest` (`model.rs:76`). `grep -rn "temperature" src-tauri/`
returns **nothing**.

Every provider therefore applies its default — **1.0** for Gemini and OpenAI. That is full
creative sampling.

> **Analogy.** Temperature is a dice roll on every token. At 1.0 you are asking a surgeon to
> improvise. For prose that's charm; for a `SEARCH` block that must match a file
> byte-for-byte, it's fatal — one improvised space and the match fails.

**Fix.** Add `temperature` to all three request structs and thread it through `invoke_inner`:

- **0.0 – 0.2** for edit generation and tool calls (deterministic).
- **0.7** for chat/explanations, where variety is fine.

This is a ~20-line change and probably the highest value-per-hour fix in the whole document.

---

## Flaw 2.3 — We number the lines, then ask the model to copy them verbatim

**Severity: high.**

`src/lib/fileWindow.ts:16` (`numberLines`) renders every line as:

```
12\tconst x = 1
```

Then `src/lib/editProtocol.ts:178` instructs:

> "SEARCH must match the current file exactly, including indentation. Copy it; do not retype it."

**The model cannot do both.** What it is shown is not what is in the file. It either copies
the numbers in (never matches) or strips them by hand (drifts on whitespace).

> **Analogy.** Asking someone to transcribe a page word-for-word, but handing them a copy
> with the line number printed inside every line. They must edit while copying — and editing
> while copying is exactly what "copy verbatim" was supposed to prevent.

This is a known incompatibility. **Aider and Cline deliberately do not number lines they
expect echoed back.** We have built both halves of the conflict.

**Fix.** Two options:
- **Simple:** stop numbering in `read_file` observations. Keep numbers only in `grep` and
  `find_related` results, where they're used for navigation, not copying.
- **Better:** keep numbers but switch the edit protocol to *line-anchored* edits
  (`replace lines 40-48 with:`). Removes the verbatim-copy requirement entirely.

I'd start with the simple one.

---

## Flaw 2.4 — Most files never fully reach the model

**Severity: high.**

`src/lib/agentTools.ts:26`:

```ts
const MAX_FILE_CHARS = 6_000
```

That is roughly **150 lines of real code**. For scale, our own `commands.rs` is 2,526 lines
and `network.rs` is 1,100.

So `windowFile()` cuts the middle out of nearly every file the agent reads, shows head +
tail, and prints a warning asking the model not to write `SEARCH` blocks for the hidden
range. **Prompt instructions don't hold** — the model writes them anyway, and the edit fails
with "couldn't find the text to change."

The `windowFile` docstring even anticipates this risk. The mitigation chosen was a prompt
instruction, which is the weakest possible enforcement.

**Fix.**
- Raise `MAX_FILE_CHARS` to **~40,000** (still ~10k tokens; modern context windows are 200k+).
- For genuinely large files, chunk on **structural boundaries** (functions/classes) using the
  existing `src-tauri/src/parser.rs` tree-sitter work, not on a character count.
- Make the agent's first move on a big file a *structural outline* (symbol list), then
  targeted `read_file` with ranges — same as `semindex.rs` already enables.

---

## Flaw 2.5 — One flat string prompt: no roles, no native tools, no caching

**Severity: high. Biggest quality lever after 2.1 and 2.2.**

`src-tauri/src/agent.rs:28`:

```rust
pub async fn ai_raw(prompt: String, ...) -> Result<RawResponse, String>
```

A single `String`. The entire system contract, tool definitions, and the whole accumulated
transcript get flattened into **one user message**, then resent in full on every one of up
to 12 steps (`agentStore.ts:133`).

This costs three things at once:

| Cost | Why it hurts |
|---|---|
| **Instruction following** | Models are markedly worse at obeying a contract buried in a user turn than one in a `system` role. They are trained on the role split. |
| **Price + rate limits** | No prompt caching. Every step pays full price for the whole transcript. This — not request frequency — is what trips the TPM ceilings we keep hitting. |
| **Tool reliability** | We parse ` ```tool ` fenced JSON (`agentTools.ts:62`). Gemini, Claude and GPT all expose **native function calling** and are explicitly trained for it. Hand-rolled fence parsing is strictly worse. |

> **Analogy.** Native tool calling is a form with labelled fields. Our fenced-JSON approach
> is asking someone to write their answer on a napkin in a format we then try to parse.
> Same person, much worse accuracy.

**Fix.** Change `ai_raw` to take a structured message array:

```rust
pub struct Msg { role: String, content: String }

pub async fn ai_chat(
    system: String,
    messages: Vec<Msg>,
    tools: Option<Vec<ToolDef>>,
    temperature: f32,
) -> Result<RawResponse, String>
```

Then:
- Put the contract in `system`.
- Keep `transcript` as real `user` / `assistant` / `tool` turns instead of joined strings.
- Add `cache_control` breakpoints for Anthropic; Gemini and OpenAI cache automatically on prefix.
- Declare the six tools natively; keep the fence parser only as a fallback for Ollama models
  that lack tool support.

This is the largest change in section 2 (maybe a day), but it compounds with everything else.

---

## Flaw 2.6 — Self-repair almost never fires

**Severity: medium.**

`src/store/agentStore.ts:175`:

```ts
if (files.length > 0 && failed.length === files.length && repairs < MAX_REPAIRS)
```

Repair only triggers when **every** file failed. Three files, two broken → no retry, and the
user gets a half-broken change set with no explanation.

**Fix.** Trigger on `failed.length > 0`, and feed back only the failed files so the model
re-reads and corrects just those. Keep `MAX_REPAIRS = 2`.

---

## 2.7 — Summary table

| # | Flaw | File | Severity | Effort |
|---|---|---|---|---|
| 2.1 | Contradictory output formats + wrong identity | `model.rs:148` vs `agentStore.ts:119` | Critical | S |
| 2.2 | Temperature never set (defaults to 1.0) | `model.rs:22,76,93` | Critical | S |
| 2.3 | Line numbers vs verbatim-copy requirement | `fileWindow.ts:16` vs `editProtocol.ts:178` | High | S |
| 2.4 | 6k char file budget truncates everything | `agentTools.ts:26` | High | M |
| 2.5 | Flat prompt: no roles, no native tools, no caching | `agent.rs:28` | High | L |
| 2.6 | Repair only on total failure | `agentStore.ts:175` | Medium | S |

Expected outcome: wrong-`APPLY` rate goes from routine to rare. Sections 2.1–2.3 and 2.6
are roughly one day combined.

---

# 3. The P2P sync layer — 7 concrete flaws

**Verdict: this is not a bug hunt. The transport cannot do the job it was given.**

Single-laptop testing has been hiding all of this, because loopback has no NAT, no firewall
and no access point.

---

## Flaw 3.1 — UDP broadcast to 255.255.255.255 is the wrong primitive

**Severity: fatal. This alone explains "two laptops always give an empty tree."**

`src-tauri/src/network.rs:485`:

```rust
let broadcast_addr = SocketAddr::V4(SocketAddrV4::new(
    Ipv4Addr::new(255, 255, 255, 255), DISCOVERY_PORT,
));
```

Two independent killers:

1. **Limited broadcast is not routed.** It never leaves the local segment. Different subnet = invisible.
2. **Client isolation.** Essentially every college, office and café WiFi enables AP/client
   isolation, which drops station-to-station frames outright. Two laptops on the same campus
   SSID will *never* see each other's packets.

> **Analogy.** Broadcast discovery is shouting your name down a hallway and waiting for a
> reply. Client isolation means the building soundproofed every room. You can shout forever.

---

## Flaw 3.2 — Windows Firewall blocks the inbound listener

**Severity: high.**

`network.rs:523` binds UDP `0.0.0.0:47000` for inbound discovery. On Windows, inbound UDP to
an unsigned binary is blocked by default. The prompt often defaults to private-networks-only,
or is dismissed, or never appears.

Note the code handles bind failure *gracefully* (`network.rs:586` logs an error and moves on)
— so the app looks healthy while being deaf.

---

## Flaw 3.3 — Multi-homed laptops broadcast out the wrong adapter

**Severity: high.**

One socket bound to `0.0.0.0` sending to `255.255.255.255` goes out the **default-route
interface only**. Any dev laptop with WSL, Hyper-V, VirtualBox, Docker or a VPN adapter
routinely wins that race, and the broadcast goes into a virtual network with nobody in it.

**This is very likely happening on our own machines.**

---

## Flaw 3.4 — The dial tie-break is a 50/50 coin flip

**Severity: fatal. This is precisely "sometimes works, many times doesn't."**

`network.rs:543`:

```rust
let should_dial = node_udp_rx.peer_id.as_str() < packet.id.as_str();
```

The tie-break is *correct* when both sides can hear each other — it prevents duplicate links.

But when only **one** side's UDP listener works (bind failure from 3.2, firewall, or the
second instance on one machine failing to bind port 47000), and that working side happens to
be the one the rule tells **not** to dial — **nothing ever connects.**

Peer IDs are random UUIDv4. So it is a literal coin flip.

> **Analogy.** Two people agree "whoever has the lower phone number makes the call." Fine —
> until one person's phone can receive but not dial, and they drew the higher number. Both
> sit waiting forever.

---

## Flaw 3.5 — Dead links are never detected, and block reconnection

**Severity: high. This is "it worked, then silently stopped."**

The reader sits in `read_exact` (`network.rs:665`) with **no timeout**, and there is **no
keepalive/heartbeat** anywhere in the protocol.

When a laptop sleeps or WiFi drops, the TCP socket half-opens. The reader blocks forever. The
peer therefore stays in `node.connections` — and discovery then *refuses to re-dial* because
of the `is_known` check at `network.rs:546`:

```rust
let is_known = node_udp_rx.connections.read().await.contains_key(&packet.id);
if !is_known { /* dial */ }
```

Result: a zombie peer in the roster, a dead session, and only an app restart fixes it.

> **Analogy.** The phone is off the hook. Nobody hangs up, so the line reads "busy" forever
> and no new call can come through.

---

## Flaw 3.6 — Snapshot sync fires once and can be missed permanently

**Severity: high. This is the "empty file tree with a healthy connection" symptom.**

`request_sync_if_empty` (`network.rs:235`) runs **only inside the two handshake arms**
(`network.rs:751`, `network.rs:803`). Its first line:

```rust
let Some(root) = project_root(app).await else { return };
```

If no project is open at that exact instant, it returns — and **nothing ever retries.** The
connection looks perfectly healthy, `sync_pulled` stays false, and the tree stays empty forever.

Secondary trap: sync only fires if `project_is_empty()` is true. Any stray file in the folder
(a README, a stray `.gitignore`) permanently disables the pull.

---

## Flaw 3.7 — Cross-network is simply impossible

**Severity: fatal by design.**

There is no STUN, no hole punching, no relay, no NAT traversal of any kind. `connect_to`
(`network.rs:1078`) is a raw `TcpStream::connect` — it only works on the same LAN or with
manual port forwarding.

Two laptops on different WiFi networks **cannot** reach each other. No amount of debugging
changes this; the capability was never built.

---

## 3.8 — Summary table

| # | Flaw | File | Severity |
|---|---|---|---|
| 3.1 | 255.255.255.255 broadcast — not routed, killed by AP isolation | `network.rs:485` | Fatal |
| 3.2 | Windows Firewall blocks inbound UDP 47000 | `network.rs:523` | High |
| 3.3 | Multi-homed: broadcasts out the wrong adapter | `network.rs:483` | High |
| 3.4 | Dial tie-break deadlocks 50% of one-way-visibility cases | `network.rs:543` | Fatal |
| 3.5 | No keepalive/timeout; zombie peers block re-dial | `network.rs:665`, `:546` | High |
| 3.6 | Sync requested once; permanently missed if project not yet open | `network.rs:235` | High |
| 3.7 | No NAT traversal at all — cross-network impossible | `network.rs:1078` | Fatal |

---

# 4. Target sync architecture (researched)

## 4.1 The one hard boundary, stated exactly

Two laptops behind different NATs **cannot** find each other from nothing. Someone has to
tell A where B is. That is information theory, not an engineering gap — you cannot learn an
address you were never told.

**But "someone" does not have to be a server we run, or a server at all.** That distinction
is where the entire solution lives.

---

## 4.2 Layer 1 — Serverless discovery: Pkarr on the BitTorrent Mainline DHT

**This is the missing piece.**

**Pkarr** (Public Key Addressable Resource Records) publishes signed, DNS-style records keyed
to an Ed25519 public key onto the **BitTorrent Mainline DHT**, using BEP44 mutable items.

That DHT has **10+ million active nodes and 15 years of continuous uptime.** Nobody owns it.
There is nothing to run, nothing to pay for, nothing to take down.

> **Analogy.** A public noticeboard that has stood in the town square for 15 years,
> maintained by everyone and owned by no one. You pin a signed note saying "peer `<pubkey>`
> is reachable at these addresses." Anyone who knows your public key can read it. No
> landlord, no rent.

**Flow for us:**

1. Laptop signs a record: *"peer `<pubkey>` is at `<ip:port>` / `<ipv6>`."*
2. Publishes it to Mainline.
3. Any other laptop resolves it **by public key** from anywhere in the world.

Two practical constraints, both fine for us:

- Records are **ephemeral** — the DHT drops them after hours, so republish periodically.
- **1000-byte limit** — it is for discovery, not storage.

**Why this matters most:** **iroh does Pkarr-over-Mainline-DHT discovery by default as of
2026.** We get it without building it. Self-hosted DNS/relay is an optional advanced path,
not the default.

The other mature option is **HyperDHT** (Kademlia, powers Hyperswarm and the Pear runtime).
Holepunch's **Keet** is a real, shipping, fully-P2P messaging/video app with no servers —
the existence proof that this works at consumer scale. But it's JS/Bare, a worse fit for our
Rust backend than iroh.

---

## 4.3 Layer 2 — Crossing the NAT: real measured numbers

From the **ACM IMC '26** paper *Large-Scale Measurement of NAT Traversal for the
Decentralized Web* — **4.4 million traversal attempts, 85,000+ networks, 167 countries**:

| Finding | Number |
|---|---|
| Hole-punch success rate | **70% ± 7.1%** |
| Successful connections established on first attempt | **97.6%** |
| TCP vs QUIC success | **statistically identical (~70%)** |

That last one empirically demolishes the long-standing folklore that UDP is required for NAT
traversal. Worth knowing before anyone argues for a UDP-only design again.

The failing ~30% is almost entirely **Endpoint-Dependent Mapping** (symmetric) NAT — typically
carrier-grade NAT, which allocates a fresh external port per destination.

### Two mitigations for that 30%

**(a) Birthday-paradox port prediction.** Fire N sockets from one side, probe M ports from the
other. Collision probability:

```
P ≈ 1 - e^(-N*M / 65536)
```

256 × 256 gives ~**64%**. Applied to the mixed-NAT cases, the IMC paper estimates ~**+12.5%**
on overall success. Caveat: when *both* sides are EDM, it collapses to ~0.01%. A strong patch,
not a cure.

**(b) Peer relays — the one that actually matters for us.**

Tailscale shipped **Peer Relays to GA on 18 February 2026**: when a direct connection is
impossible, traffic relays through **another device already in your own network**, not through
vendor infrastructure. Measured throughput approached direct-connection speed — orders of
magnitude better than their managed DERP fleet.

**Translated to 0G:** when Jyothir and Lakshya cannot hole-punch directly, their traffic routes
through **Archanaa's laptop**, which is already running 0G and already in the session. No
server. Nothing we operate. And because the payload is end-to-end encrypted, the relaying peer
forwards **ciphertext it cannot read** — same property as Tailscale's DERP and Veilid.

> **Analogy.** You can't get a direct line to a friend, so you route through a mutual friend
> already on the call. They pass the message along, but it's in a sealed envelope — they hear
> only static.

**This is how we say "serverless" without lying:** direct when possible, teammate-relayed when
not, and **no machine in the path can read your code.**

---

## 4.4 Layer 3 — The sync model: Loro's Movable Tree CRDT

The transport got all the attention, but our **sync model is also wrong for a file tree.**

**Loro** exposes a **Movable Tree CRDT** — hierarchical data with move operations that converge
without creating cycles. **Neither Yjs nor Automerge handles this natively.**

A file tree is exactly a movable tree: create, delete, rename, move-between-folders,
concurrently, from multiple peers.

> **Analogy.** Two people move the same folder at the same time — one into `src/`, one into
> `lib/`. A naive system either loses one move or creates an impossible loop where a folder
> contains itself. A movable-tree CRDT guarantees a single sane outcome both peers agree on.

Today we handle that operation set with three separate ad-hoc messages (`FileDelete`,
`FileRename`, plus a one-shot snapshot) that **cannot converge** — see Flaw 3.6.

Loro also is:

- **Rust-native** (matches our backend; Yjs forced the hand-rolled Monaco↔Y.Text binding in `src/lib/crdt.ts`)
- Fastest in current CRDT benchmarks
- **2–5× smaller encoding** than Yjs or Automerge for the same content

**Adopting it collapses the two parallel sync mechanisms into one converging document** — the
CRDT relay path (`crdt.ts`) and the full-file `FileUpdate` path (`network.rs:825`). That is the
root fix for "edits sync but the tree doesn't."

Note also `crdt.ts:266`: CRDT updates for files **not currently open** on the receiving peer
are silently dropped. A single Loro doc for the whole project removes that failure class.

---

## 4.5 Our unfair advantage: India is the best country on earth for this

**On IPv6 there is no NAT to traverse.** Every device has a globally routable address. Hole
punching reduces to a firewall formality.

> **Analogy.** IPv4 + NAT is a giant apartment block with one shared front door and a
> receptionist who forgets who lives where. IPv6 gives every device its own street address.

And **India leads the world in IPv6 adoption**:

| Measure | Value |
|---|---|
| India IPv6 adoption (Internet Society) | ~60% |
| Indian networks IPv6-capable (APNIC) | **79.85%** |
| Reliance Jio IPv6 deployment | **100%** |
| Global average | ~42% |
| Google's global IPv6 traffic (Apr 2026) | just crossed 50% |

**The demo we keep failing to give — two laptops, different networks, instant sync — is more
likely to work in Bangalore than almost anywhere on earth.**

**And our code is IPv4-only:** `Ipv4Addr::new(255,255,255,255)`, `SocketAddrV4`,
`Ipv4Addr::new(0,0,0,0)` — all of `network.rs`. We are voluntarily discarding our single
biggest structural advantage.

**Action: try IPv6 direct connection first, before any hole-punching logic runs.**

---

## 4.6 The recommended stack

```
Discovery    Pkarr -> BitTorrent Mainline DHT      (no server, ever)
             + mDNS for the same-LAN fast path
Connect      IPv6 direct  ->  QUIC hole punch  ->  peer relay via a teammate
Transport    iroh 1.0 (QUIC, E2E encrypted, dial-by-public-key)
Sync         Loro Movable Tree (file tree) + Loro text (file contents)
Identity     the invite code becomes the keypair / iroh ticket
Unchanged    encrypted ledger, orchestrator, review gate, BYOM, conflict resolution
```

**Why iroh specifically:** it hit **1.0 on 15 June 2026** with a committed **stable wire
protocol** (any two v1 endpoints interoperate regardless of minor version or language). It
does QUIC + hole punching + relay fallback + dial-by-public-key, and Mainline-DHT discovery
by default.

**Critically, this is a bottom-layer swap, not a rewrite.** The `NetworkMessage` enum, the
encrypted ledger, the orchestrator, the review gate and BYOM all stay exactly as they are. We
replace discovery and the socket, not the protocol.

QUIC gives TLS end-to-end encryption, so the existing XChaCha20-Poly1305 frame layer
(`network.rs:372`) becomes belt-and-braces rather than load-bearing. **Keep it** — the
passphrase gate is still our access control. And connection liveness comes free with QUIC,
which kills Flaw 3.5 outright.

### Expected reachability

| Scenario | Expectation |
|---|---|
| Same LAN | ~100% |
| Different networks, arbitrary | ~70% direct |
| Different networks, India / IPv6 | materially higher |
| Remainder | covered by teammate peer relay |

**On latency:** a direct connection is *faster* than Canva or Figma, because there is no
server round trip. Canva is centralized because it is the easy path, not the fast one. Our
hard problem was never speed — it was **reachability**.

### The claim we earn

> **Your source code never touches a machine you don't control, and no server — not even a
> relay — can read a byte of it.**

None of our competitors can say that.

---

# 5. Frontier / watch list

Genuinely bleeding-edge work in this space. **Watch, don't ship** — none of it is production-ready.

### Keyhive (Ink & Switch, 2024–2026)

The closest thing to "a lab publishing its research notebook in public."

- **BeeKEM** — a concurrency-friendly continuous group key agreement (CGKA) that tolerates arbitrary replica divergence.
- **Beelay** — a sync protocol that synchronizes **end-to-end encrypted payloads a server cannot decrypt**, with "convergent capabilities" designed for Automerge- and Git-shaped data.

This is *precisely* our compliance/provenance story expressed as cryptography.
**Caveat: pre-alpha, and explicitly not security audited.**

### Willow + 3d range-based set reconciliation

(worm-blossom / Earthstar / p2panda.) Recursively compare range summaries, transfer only the
mismatches — the right algorithm for "diff two file trees over a slow link." There's a 2026
paper on doing it with range-summarizable order-statistics stores. Elegant, still pre-1.0.

### Ditto

Commercial proof that ambitious mesh sync works in production — CRDT sync over Bluetooth LE,
peer-to-peer WiFi and LAN, with the server **optional**. Devices sync with **no internet at
all**. Not open source, but it settles whether this class of thing is production-viable.

### Veilid

From Cult of the Dead Cow. Fully decentralized, Rust, every node equal, encrypted traffic
relayed through nodes that cannot read it. Tor-like privacy properties. Heavier than we need,
but the reference design for peer relaying.

### Standards note

**QUIC NAT traversal** (the `PUNCH_ME_NOW` frame draft, `draft-seemann-quic-nat-traversal`) is
**still not an RFC** as of September 2026 — IANA considerations and amplification mitigations
are marked incomplete. iroh already implements its own variant, which is another reason to use
iroh rather than wait for the standard.

---

## 5.1 A note on the "secret technique" framing

There isn't one, and nobody is gatekeeping anything. Every piece above is public, documented,
and mostly Rust.

The reason it *feels* hidden is that the pieces live in communities that don't talk to each
other: the BitTorrent/DHT world, the local-first/CRDT world, and the mesh-networking world.
A collaborative **code editor** with a **provenance ledger** on this stack does not exist.

That is not a warning. That is the opening.

---

# 6. Migration sequencing

### Phase 1 — AI harness fixes (~1 day)

Highest value per hour. Fixes the thing that makes demos embarrassing.

- [ ] Bypass `SYSTEM_PROMPT` for agent calls; strip format rules + few-shot; fix "Antigravity" identity **(2.1)**
- [ ] Add `temperature` to all request structs; 0.1 for edits, 0.7 for chat **(2.2)**
- [ ] Stop numbering lines in `read_file` observations **(2.3)**
- [ ] Trigger repair on any failure, not total failure **(2.6)**
- [ ] Raise `MAX_FILE_CHARS` to ~40k **(2.4, quick version)**

### Phase 2 — AI harness, structural (~1 day)

- [ ] Convert `ai_raw` → `ai_chat` with roles, native tool calling, prompt caching **(2.5)**
- [ ] Structural chunking for large files via `parser.rs` **(2.4, full version)**

### Phase 3 — Transport swap (~2–3 days)

Makes the product actually do what it claims. Testable between two real laptops on day one.

- [ ] Add iroh; replace UDP discovery + raw TCP with iroh `Endpoint`
- [ ] Invite code → keypair / iroh ticket
- [ ] **Try IPv6 direct first** — our biggest free win **(4.5)**
- [ ] Enable Pkarr/Mainline discovery (default in iroh) **(4.2)**
- [ ] Keep `NetworkMessage`, ledger, orchestrator, XChaCha frame layer unchanged
- [ ] Delete the dial tie-break; QUIC handles duplicate links **(3.4)**
- [ ] Verify keepalive kills zombie peers **(3.5)**

### Phase 4 — Sync model (~2–3 days)

- [ ] Adopt Loro; one project document with Movable Tree for the file tree **(4.4)**
- [ ] Retire the one-shot snapshot path and `FileDelete`/`FileRename` ad-hoc messages **(3.6)**
- [ ] Retire the hand-rolled Yjs↔Monaco binding in `crdt.ts`
- [ ] Fix "updates dropped for files not open" (`crdt.ts:266`)

### Phase 5 — Positioning (ongoing)

- [ ] Bring-Your-Own-Agent ingest: CLI shim → git worktree watcher → MCP server **(1.3)**
- [ ] Reframe all pitch material around the review gate + provenance, not the editor

**Note:** Phases 1 and 3 together also fix the pitch problem. Right now the demo cannot
survive contact with a second laptop, and that is the first thing any judge will ask to see.

---

# 7. Sources

**Transport & NAT traversal**

- iroh — https://github.com/n0-computer/iroh
- iroh discovery concepts — https://docs.iroh.computer/concepts/discovery
- iroh 1.0 release coverage — https://www.techtimes.com/articles/318490/20260616/peer-peer-library-iroh-10-ships-dial-devices-key-not-ip-address.htm
- *Large-Scale Measurement of NAT Traversal for the Decentralized Web* (ACM IMC '26) — https://arxiv.org/abs/2510.27500
- NAT birthday paradox calculator — https://github.com/danderson/nat-birthday-paradox
- Tailscale Peer Relays GA — https://tailscale.com/blog/peer-relays-ga
- Tailscale DERP reference — https://tailscale.com/docs/reference/derp-servers
- `draft-seemann-quic-nat-traversal` — https://datatracker.ietf.org/doc/html/draft-seemann-quic-nat-traversal

**Discovery**

- Pkarr — https://github.com/pubky/pkarr
- HyperDHT — https://github.com/holepunchto/hyperdht
- Holepunch / Pear / Keet — https://holepunch.to/

**Sync & CRDTs**

- Loro — https://github.com/loro-dev/loro
- Loro benchmarks — https://www.loro.dev/docs/performance
- Willow 3d range-based set reconciliation — https://willowprotocol.org/specs/rbsr/index.html
- RBSR via range-summarizable order-statistics stores (2026) — https://arxiv.org/html/2603.19820
- Keyhive (Ink & Switch) — https://www.inkandswitch.com/project/keyhive/
- Ditto — https://docs.ditto.live/home/about-ditto
- Veilid networking — https://veilid.com/how-it-works/networking/

**IPv6**

- Four of the World's Top 10 Populous Countries Driving IPv6 Adoption — https://pulse.internetsociety.org/blog/four-of-the-worlds-top-10-populous-countries-driving-ipv6-adoption
- Google hits 50% IPv6 (APNIC, Apr 2026) — https://blog.apnic.net/2026/04/28/google-hits-50-ipv6/
