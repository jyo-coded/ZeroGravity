# ZeroGravity — Fresh-Eyes Audit (v2)

**Date:** 23 September 2026
**Scope:** everything on the critical path: AI edit pipeline, P2P sync, ledger/provenance, security, engineering hygiene, positioning
**Relationship to `ARCHITECTURE_AUDIT.md`:** that document is mostly right about *symptoms* in section 2 and wrong or unverified on several *remedies* in section 4. Section 1 of this file grades it claim by claim. Everything else here is **new**, and every finding cites `file:line`.
**Status:** findings + plan. Nothing implemented.

---

## 0. The verdict in five lines

1. **The most damaging AI bug isn't in the agent. It's the `✦ Apply` button.** It still runs the old "ask a second model to rewrite the whole file" path, which is capped at 4,096 output tokens, never checks for truncation, and **writes straight to disk and to every peer without review**. It also breaks your own product principle #1 ("no silent whole-file rewrites").
2. **"The models are dumb" is mostly the harness.** The agent never sees its own previous replies. It has a total memory of 24,000 *characters*. It can silently switch to a weaker model partway through a run. Your ghost-text autocomplete spends the same free-tier quota on every pause in typing. And a malformed edit block can turn into "replace the whole file with this fragment".
3. **Sync fails in two layers, and only one of them is networking.** Discovery can't cross your campus Wi-Fi, which is fixable. The bigger problem is that sync only broadcasts *events*: anyone who was offline is never caught up, and merges use the wrong common ancestor. No transport swap fixes that, whether iroh or anything else.
4. **Several paths lose data** (accept-after-teammate-edit, stale CRDT doc, unsolicited `SyncFile`, project switch with live peers). Fix these before any new feature.
5. **The provenance story is currently untrue.** The ledger is encrypted, but it isn't signed, chained, or append-only. It records human typing as written "via Gemini". Fix that, or stop claiming it.

**One-line strategy:** stop building a fourth product. Let the best agents plug in (ACP), use git as your durable history and sync layer, put a *verified + reviewed + signed* gate between "agent proposed" and "it's in the repo", and use iroh for the network, with honest claims about relays.

---

## Table of contents

- [1. Grading the previous audit](#1-grading-the-previous-audit)
- [2. What I actually measured on this laptop](#2-what-i-actually-measured-on-this-laptop)
- [3. Problem 1 — Positioning: why an editor, now?](#3-problem-1--positioning-why-an-editor-now)
- [4. Problem 2 — The AI pipeline (A1–A24)](#4-problem-2--the-ai-pipeline-a1a24)
- [5. Problem 3 — Sync (S0–S16)](#5-problem-3--sync-s0s16)
- [6. Trust, provenance & security (P1–P9)](#6-trust-provenance--security-p1p9)
- [7. Engineering hygiene (E1–E4)](#7-engineering-hygiene-e1e4)
- [8. Target architecture](#8-target-architecture)
- [9. Sequencing](#9-sequencing)
- [10. The 60-second two-laptop diagnostic](#10-the-60-second-two-laptop-diagnostic)
- [11. Sources](#11-sources)

---

# 1. Grading the previous audit

Every line number it cites checks out. The problems are in what it prescribes.

| Claim in `ARCHITECTURE_AUDIT.md` | Verdict | Why |
|---|---|---|
| 2.1 Contradictory output formats + "You are Antigravity" | ✅ Correct | `model.rs:148-173`. It also affects the **chat** path, not just the agent (`orchestrator.rs:73` puts the edit protocol in the user turn, `SYSTEM_PROMPT` in the system turn). |
| 2.2 Temperature never set → set 0.0–0.2 | ⚠️ Right bug, wrong fix | A global low temperature **breaks** OpenAI reasoning models (your preset list includes `o3-mini`, which rejects non-default temperature), and Google's Gemini 3 guidance is to leave temperature at 1.0 (going lower can cause looping). This needs a per-model policy, not one number. |
| 2.3 Numbered lines vs verbatim copy | ✅ Correct | `fileWindow.ts:463`, `agentTools.ts:112,123`. |
| 2.4 Raise `MAX_FILE_CHARS` to 40k | ⚠️ Would make things worse on its own | `TRANSCRIPT_BUDGET = 24_000` chars (`agentBudget.ts:15`). A single 40k read is bigger than the whole budget, so `trimTranscript` evicts every other observation. Both budgets have to move together and be counted in tokens (A8). |
| 2.5 Flat prompt, no roles/tools/caching | ✅ Correct | And worse than described: see A7 (the agent's own turns are never recorded). |
| 2.6 Repair only on total failure | ✅ Correct | `agentStore.ts:175`. |
| 3.1 / 3.3 / 3.4 / 3.5 / 3.7 | ✅ Correct | 3.4 is "sometimes" because peer IDs are regenerated on **every launch** (`network.rs:417`), so the coin gets re-flipped each time. |
| 3.2 Windows Firewall is the blocker | ⚠️ Unverified | On *this* laptop the Public-profile firewall is **disabled** (section 2). Your teammates' default-on firewalls, plus the campus AP policy, are the likelier blockers. Measure before fixing (section 10). |
| 3.6 Sync missed because no project is open at that instant | ⚠️ Mostly not the real trigger | In the real flow the project is always open before `start_network` (`Workspace.tsx:50-64`). The real bug is S1: **nobody is ever caught up unless their folder is completely empty.** |
| 4.2 "iroh does Pkarr-over-Mainline-DHT discovery **by default**" | ❌ False | iroh's docs: default discovery is DNS/Pkarr through **n0-operated** `dns.iroh.link`. The Mainline DHT is **disabled by default** and opt-in. Relays default to n0's public relays. |
| 4.3(b) "Relay through Archanaa's laptop" | ❌ Doesn't hold on your network | Tailscale's docs: a peer relay needs a UDP port *reachable by the other devices*. If all three laptops sit on the same client-isolated campus Wi-Fi, none of them qualifies. |
| 4.3 NAT paper numbers | ⚠️ Numbers real, citation off | The 70% ± 7.1% and TCP ≈ QUIC figures are real, but the paper is arXiv 2510.27500, *"Challenging Tribal Knowledge — Large Scale Measurement Campaign on Decentralized NAT Traversal"*, measuring libp2p DCUtR. I could not verify the "ACM IMC '26" venue. |
| 4.4 One Loro doc as the project's source of truth | ⚠️ Risky | It fights git and every tool that edits files outside the app (`git pull`, formatters, codegen, `npm install` rewriting lockfiles). Use a CRDT for **live buffers**; use git for **durable state** (section 8). |
| 4.5 "India's IPv6 is our unfair advantage" | ❌ Not on your network | Your campus Wi-Fi reports **IPv6: NoTraffic**. And IPv6 does nothing about AP client isolation or host firewalls. |
| 4.6 "No server, not even a relay" | ⚠️ Half true | Relays can't read iroh traffic (it's end-to-end encrypted). But iroh's default path *does* use n0's servers. The honest claim is **"no server can read your code"**, not "no server exists". |
| 1.3 Bring Your Own Agent via `0g ingest --from-diff` | ⚠️ Right idea, weak mechanism | The **Agent Client Protocol (ACP)** already exists: Gemini CLI speaks it natively, and Claude Code and Codex have adapters. It lets the *editor* own file writes (`fs/write_text_file`). That turns your orchestrator into the agent's gatekeeper without any patch parsing. |
| iroh 1.0 (15 Jun 2026), Tailscale Peer Relays GA (18 Feb 2026) | ✅ Real | Verified. |

---

# 2. What I actually measured on this laptop

| Fact | Value | What it means |
|---|---|---|
| Network | `Amrita_CHN2` (campus Wi-Fi) | Enterprise AP. Client isolation is common on these, so check it (section 10). |
| Windows network category | **Public** | On machines where the firewall is on (the default), Public means inbound is blocked unless an app rule exists. |
| Public firewall on *this* laptop | **Disabled** | Your laptop isn't the blocker. Your teammates' laptops probably are. |
| Firewall rules for `zerogravity.exe` | **None** | Nothing ever asked for or installed an exception. |
| IPv6 connectivity | **NoTraffic** | The IPv6 plan in the old audit doesn't apply here. |
| Address | `11.12.23.172/19` | An 8,190-host broadcast domain. `255.255.255.255` is flooding a huge shared segment, which is exactly the kind of network where admins turn on isolation. |

**Most important non-code finding: every past "success" was an invalid test.** Two instances on one laptop, reading the same folder: the "sync" you saw was the file watcher in instance B picking up instance A's writes to the shared disk. See S0.

---

# 3. Problem 1 — Positioning: why an editor, now?

## 3.1 Where I agree with the previous take

The editor isn't the product. Competing with Claude Code / Codex / Antigravity on *agent quality* is a fight four students can't win: each of those harnesses is years of lab work, and yours is 225 lines (`agentStore.ts`).

## 3.2 Where I disagree

The previous plan still has you building **four products**: a custom editor, a custom agent, a custom version-control ledger, and a custom sync engine. Each is a company's worth of work. A small team needs **one wedge** and should reuse industry standards for everything else.

> **Analogy.** Don't build planes (agents) and don't build a new kind of runway (a VCS). Build the **control tower**: it lets any plane land, sequences and checks each landing, and keeps a flight recorder nobody can edit. Airlines choose the airport with the best tower, whichever planes they fly.

## 3.3 The product, stated precisely

> **0G is where a team lands agent-written code: any agent proposes, 0G verifies it, a human approves it hunk by hunk, and the result is committed with a signature saying who, and which model, wrote each line. Live, together, with no vendor server able to read the code.**

Three concrete moves make that true:

1. **Host agents instead of out-competing them: ACP client.**
   - Implement the client side of the Agent Client Protocol. The user picks Claude Code, Codex, Gemini CLI, or your built-in BYOM agent for free/offline use.
   - ACP routes the agent's file reads and writes through the **client** (`fs/read_text_file`, `fs/write_text_file`, including unsaved buffers). Every agent write lands in `orchestrator` → change set → review. No diff ingestion, no worktree watcher, no parsing.
   - *Example:* a teammate runs Claude Code inside 0G, and its 14-file refactor shows up as a reviewable change set for everyone in the session, attributed to "claude-code / <model>".
2. **Verify before review** (A20). Reviewers shouldn't be reading code no machine has compiled. Apply the change set in a shadow git worktree, run the project's check (`tsc --noEmit`, `cargo check`, `pytest -x`, LSP diagnostics), feed failures back to the agent, and show ✓/✗ badges on the review.
3. **Provenance you can prove** (P1, P2). Signed git commits with AI trailers, and `git blame` for line-level "human vs model". It interoperates with GitHub, which is where the code ends up anyway. A trust product that exports nothing verifiable isn't a trust product.

**Why this survives the next model release:** better agents make 0G *more* useful, because more code needs landing, and nothing in 0G depends on having the best agent.

---

# 4. Problem 2 — The AI pipeline (A1–A24)

Severity: **Critical** = corrupts code or data, or makes the feature unusable; **High** = routinely wrong output; **Medium** = intermittent or costly; **Low** = polish.

## A1 — `✦ Apply` is an unreviewed whole-file LLM rewrite · **Critical**

**Where:** `MissionControl.tsx:120` → `appStore.ts:1027-1119` → `commands.rs:1161-1350`.

**The causal chain behind "abruptly wrong APPLY":**
1. `SYSTEM_PROMPT` (`model.rs:148-173`) tells the model to answer in plain ` ```rust ` fences, and shows it an example.
2. Every plain fence in chat gets an **Apply** button.
3. `apply_code` sends the *entire current file + snippet* to a second model call with `max_tokens = 4096` (`model.rs:176,479`). That's about 400–500 lines of output, less for thinking models (A2).
4. `extract_code_from_fences` (`commands.rs:2499`) keeps the first fence and **stops at the first inner ` ``` `**. If no fence is found, **the entire prose reply becomes the file** (`commands.rs:2520-2522`). The prose check only looks at the first line (`commands.rs:1295-1304`).
5. `intercept_write` writes to disk and **broadcasts to every peer**. No diff, no review.
6. Bonus: "Smart Apply" (`appStore.ts:1057-1064`). If the snippet's language doesn't match the open file and no filename in the chat matches, it applies to **the first file in the tree with that extension** (`anyMatch`). A Python snippet can land in `demo/whatever.py`.

**Fix:** delete `apply_code`. **Apply** should create a change-set proposal: if the snippet is already an edit block, parse it; otherwise ask the model for edit blocks against the target file, never for a whole file. Nothing reaches disk except through `DiffReview`. Drop the `anyMatch` fallback and ask the user which file instead.

## A2 — 4,096-token output ceiling, and truncation is never detected · **Critical**

**Where:** `model.rs:176`, `:303`, `:360`. No path reads `finish_reason` (OpenAI/Gemini) or `stop_reason` (Anthropic).

**Why it hurts:**
- An agent reply with several edit blocks, or a new file, gets cut off. The last ` ```edit ` never closes, `FENCE` (`editProtocol.ts:304`) doesn't match it, and the edit is **dropped silently**. You get a partial change set with no error.
- Gemini 2.5/3 are thinking models. Through the OpenAI-compatible endpoint, reasoning tokens count against the cap, so a big prompt means more thinking, which leaves a truncated or empty answer.

**Fix:** set the output limit per model (16k–64k, whatever the model allows). Read `finish_reason` / `stop_reason`, and on `length` / `max_tokens` either continue the generation or fail loudly with "response truncated". Never treat a cut-off reply as complete.

## A3 — `content: null` becomes an "API error" that depends on prompt size · **High**

**Where:** `model.rs:61-64` declares `content: String`. When a provider returns `null` (safety block, reasoning used up the whole budget, tool-call-only reply), parsing fails with *"Failed to parse API response"*. That's classified **Fatal** and triggers failover.

This is one concrete mechanism behind "API errors even though it was working": small prompts work, larger ones make the model think longer, it hits the cap, and you get `null`.

**Fix:** use `Option<String>`, inspect `finish_reason`, and report *why* the reply was empty.

## A4 — OpenAI reasoning models reject your request outright · **High**

**Where:** `modelPresets.ts` offers `o3-mini`. Every request sends `max_tokens` (`model.rs:303,625`). o-series and gpt-5-class models require `max_completion_tokens` and don't accept a custom temperature, so they return a **400 on every call**.

**Fix:** a small per-model capability table: `{ tokenParam, supportsTemperature, contextWindow, maxOutput, supportsTools }`. You already have `list_models` to discover models, so enrich it with this.

## A5 — Ghost-text autocomplete burns the same quota as the agent · **Critical** (for "it worked, then errors")

**Where:** `settingsStore.ts:51-52` turns inline completion **on by default, firing 350 ms after you stop typing**. `completion.rs` calls `invoke_with_failover` with the **same primary + rotation + usage** as chat and the agent. Each completion also carries the ~200-token `SYSTEM_PROMPT` and reserves `max_tokens: 4096`.

The code's own premise is also wrong. It says Gemini's free tier is limited per *day* (`rotation.rs:43-45`, `modelPresets.ts` hint). In fact it has **per-minute request and token limits** as well.

**What happens:** you type for a minute, completions spend the per-minute budget, and then an agent run or chat hits a 429 and fails over to a weaker model, or fails entirely.

**Fix:** turn completion off by default, or run it on a **separate** cheap/local model (an Ollama FIM model) with its own quota bucket, `max_tokens` around 64–128, no failover, and a minimal system prompt.

## A6 — Failover silently swaps models partway through an agent run · **High**

**Where:** each agent step is a separate `ai_raw` → `invoke_with_failover` (`agent.rs:41-47`). Failover is decided per request (`rotation.rs:169-262`).

**What happens:** step 3 is answered by Gemini, step 4 by `llama-3.1-8b-instant`, step 5 by `openrouter/free`, which **picks a random free model on every request**. On a 429, the *next* step retries the rate-limited primary again (no cooldown, `Retry-After` ignored), wasting another request. **A run is only as good as the weakest model in the chain**, and the UI doesn't tell you which model wrote which step.

> **Analogy.** A relay race where the baton gets handed to a random spectator whenever the runner is out of breath, and nobody is told.

**Fix:** pin one model per run. If it fails, stop and offer "restart the run on model X", and never swap in the middle. Keep a per-candidate cooldown that honours `Retry-After`. Remove `openrouter/free` from agent use.

## A7 — The agent never sees its own previous replies · **High**

**Where:** `agentStore.ts:213-214` records only `[TOOL] …` and `[RESULT] …`. Whatever the model wrote (its plan, its reasoning, its edit blocks) is **thrown away every step**. On repair (`:179-184`) the model is told "your edit blocks could not be applied" but never sees the blocks it wrote.

**Why it hurts:** each step, the model rebuilds its plan from scratch based only on tool output. That looks exactly like "dumb and inconsistent".

**Fix:** real `assistant` turns in a message array. This is part of the old audit's 2.5, but it's the single most important piece of it.

## A8 — Total working memory: 24,000 characters · **High**

**Where:** `agentBudget.ts:15` (`TRANSCRIPT_BUDGET = 24_000`), `agentTools.ts:26` (`MAX_FILE_CHARS = 6_000`), `agentStore.ts:30` (`MAX_STEPS = 12`).

About 6k tokens, for models with 200k–1M token windows. Three file reads and the oldest gets evicted, the agent re-reads it, and the 12-step cap runs out before any edit.

**Fix:** budget in **tokens**, as a fraction of the actual model's window (for example 50%), plus prompt caching. Raise both budgets together (see the grading table on 2.4). Allow parallel tool calls once you switch to native tool calling.

## A9 — Several SEARCH/REPLACE pairs in one fence: only the first is applied · **High**

**Where:** `editProtocol.ts:305,316`. `MARKERS` is a non-global regex run with `exec`, so it returns the first pair only. The Aider format, which models learned from, often stacks several pairs under one file fence. **The second and later hunks vanish without an error.**

**Fix:** loop over every marker pair in the body.

## A10 — Malformed markers become "replace the whole file with this" · **Critical**

**Where:** `editProtocol.ts:319-322`. If the markers don't match, the body (marker lines included) is treated as whole-file content. `applyEditBlock` with an empty search returns `block.replace` as the entire new file (`:349-351`).

**Triggers:** `<<<<<<< SEARCH:` (with a colon), Cline-style `------- SEARCH` / `+++++++ REPLACE`, Aider's older `ORIGINAL/UPDATED`, or a model using an **empty SEARCH to "append"** to an existing file. The review then shows the whole file deleted except a fragment.

**Fix:** markers not found is an **error**, never a whole-file write. Allow empty SEARCH only when the file doesn't exist, or with an explicit `create` / `overwrite` flag that the review UI shows loudly.

## A11 — Any ` ``` ` inside the edited content ends the block early · **High**

**Where:** `editProtocol.ts:304`. The non-greedy match stops at the first triple backtick. Editing `README.md`, any Markdown file, or code with fenced strings truncates the hunk. Your own `agentTools.ts:38-40` contains one.

**Fix:** accept 4-backtick fences (` ````edit `), and parse line by line with a state machine rather than a regex.

## A12 — Fuzzy passes don't check uniqueness, so edits land at the first lookalike · **High** (worst on Windows)

**Where:** pass 1 checks uniqueness (`:356`). **Passes 2 and 3 don't** (`:365-373`, `:380-399`). On Windows, a checkout with `core.autocrlf=true` has CRLF line endings, so **every multi-line edit fails pass 1 and goes to pass 2**, which silently patches the first match. Repeated patterns like `}\n return x;` get edited at the wrong place.

**Fix:** count matches in every pass. If there's more than one, error out and ask for more context.

## A13 — `String.replace` interprets `$` in replacement code · **Medium**

**Where:** `editProtocol.ts:362,371`. In JavaScript, `'a'.replace('a', '$$')` gives `'$'`, and `$&`, `` $` ``, `$'` insert parts of the matched text. This corrupts shell scripts (`$$`), Makefiles, PHP, and regex-heavy code.

**Fix:** `original.slice(0, i) + block.replace + original.slice(i + block.search.length)`, or a function replacer.

## A14 — Streaming corrupts characters split across network chunks · **Medium**

**Where:** `model.rs:323,393,454` call `String::from_utf8_lossy(&bytes)` **per network chunk**. A multi-byte character split across two chunks (`—`, `→`, emoji, Indic text) becomes `�`. The chat's edit blocks then contain text the file doesn't, and the SEARCH never matches. Your codebase is full of `—`.

**Fix:** buffer raw bytes and decode only complete lines.

## A15 — Mid-stream errors are reported as success · **Medium**

**Where:** `model.rs:321-346,391-414`. Anthropic `event: error` (for example overloaded) and truncated streams are ignored. If *any* text arrived, the partial reply is returned as `Ok`.

**Fix:** handle `error` events, require the terminal event (`message_stop` / `[DONE]` + `finish_reason`), and otherwise return an error.

## A16 — Local models silently lose the instructions · **High** (Ollama users)

**Where:** `num_ctx: 8192` is hard-coded (`model.rs:304,434,790`). Agent and chat prompts routinely exceed it. **Ollama truncates from the front**, so the system contract and edit protocol are the first things cut, and the local model "gets dumb".

**Fix:** read the model's real context from `/api/show`, count prompt tokens, and refuse or trim deliberately.

## A17 — Chat prompts are bloated on every message · **Medium**

**Where:** `orchestrator.rs:249-263,301-312,372-386`. Every chat message carries the full current file (uncapped), the **full previous version** of that file, up to three whole referenced files (uncapped), and retrieved code. That can be 2–5× more tokens than needed, which is the other half of the TPM 429s.

**Fix:** a token budget per section, drop `[PREVIOUS FILE CONTENT]` unless the user asks to undo, and send outlines instead of whole files.

## A18 — Model aliases drift underneath you · **Medium**

**Where:** `modelPresets.ts` uses `gemini-flash-latest` / `gemini-pro-latest`. When Google repoints an alias, behaviour, thinking defaults and limits change overnight: "it worked yesterday".

**Fix:** resolve the alias at run time, **show and record the concrete model version** in the run log and ledger, and pin per project with an explicit "upgrade model" action.

## A19 — Errors are classified by substring · **Medium**

**Where:** `rotation.rs:109-129`. Any body containing `"500"`, `"connection"`, or `"quota"` is misclassified. A 400 complaining about a 15,000-token prompt matches `"500"` and gets retried as "transient".

**Fix:** carry the HTTP status code in a typed error and classify on that.

## A20 — No verification loop · **High** (product-level)

**Where:** the run ends at "Ready for review" (`agentStore.ts:188`). Nothing type-checks or tests the proposed result. Claude Code, Codex and Aider all run edit → check → fix before handing over.

**Fix:** use a shadow `git worktree`. Apply the change set there, run the project's check command (auto-detected: `tsc --noEmit`, `cargo check`, `pytest -x`, or LSP diagnostics), feed failures back to the agent up to N times, and put the result on each file in `DiffReview`.

## A21 — Accepting a change set can erase a teammate's concurrent edit · **Critical** (data loss)

**Where:** `changeSetStore.ts:159-183` applies hunks to `file.original`, which was captured **when the change was proposed**, then writes the full file. Nothing checks that the disk still matches `original`.

**Scenario:** the agent proposes a change to `auth.ts`. The reviewer takes five minutes. A teammate edits `auth.ts` meanwhile. The reviewer clicks Accept, and the teammate's edit is overwritten and **broadcast**. Peers fast-forward (their disk equals the entry's `previous_content`), so the loss spreads to everyone.

**Fix:** compare-and-swap. Send `base_hash` with `commit_write`. The orchestrator rejects if the disk differs, and the UI rebases the hunks with `merge3.ts` and asks again.

## A22 — "Accept all" isn't atomic · **Medium**

**Where:** `changeSetStore.ts:203-209` applies file by file. A failure on file 3 of 5 leaves a half-applied change (a broken build), and each file is broadcast separately, so peers see the in-between states.

**Fix:** a transaction. Validate all files, write all, append one grouped ledger entry, then do one broadcast.

## A23 — `run` tool output is hard for the model to use · **Low–Medium**

**Where:** `agentTools.ts:228-263`. Raw PTY output with ANSI colour codes and prompt echo, **no exit code**, and a 60 s cap. `cargo build` and `npm test` routinely take longer, so the model reads "timed out" as failure.

**Fix:** use a plain `std::process::Command` with captured stdout/stderr and the exit code, and a timeout the user can configure.

## A24 — The agent's directory view is inverted · **Medium**

**Where:** `list_dir` uses `get_file_tree`, which **includes** `node_modules/` and `target/` but **excludes** every dot-file (`commands.rs:507`). The agent sees 200 lines of dependency junk and never sees `.github/`, `.env.example` or `.eslintrc`.

**Fix:** one ignore engine everywhere (`.gitignore` + defaults, via the `ignore` crate). See S15.

---

# 5. Problem 3 — Sync (S0–S16)

## S0 — Your tests couldn't have caught any of this · **Critical** (process)

Two instances on one laptop, **same folder**: instance B's file watcher saw A's writes on the shared disk. The mesh never carried a file. Loopback also has no NAT, no firewall and no access point.

**Fix:** an integration test that starts two `NetworkNode`s on loopback with **two different temp roots** and checks that files, deletes and renames arrive. Before any demo, run a real two-laptop check on the demo network (section 10).

## S1 — Nobody who was offline is ever caught up · **Fatal** for months-long projects

**Where:** files move only as live `FileUpdate` broadcasts to peers connected **at that moment** (`network.rs:1029-1035`). On reconnect, nothing reconciles unless the folder is **completely empty** (`network.rs:244`). Ledgers are per-peer and never exchanged, so a late joiner has no history at all.

**Scenario:** Alice is offline Tuesday while Bob edits 30 files. Wednesday they reconnect and nothing happens; Alice's tree is stale. When Bob next edits any of those files, his update arrives with a base Alice doesn't have, so every one becomes a conflict.

> **Analogy.** A group chat with no history. If you weren't in the room when it was said, it's gone. Real sync is a shared notebook you catch up on when you walk back in.

**Fix:** state-based sync: on connect, compare what each side has and exchange the difference. Git already does exactly this (section 8).

## S2 — Merges use the wrong common ancestor and drop edits · **High**

**Where:** the merge base is the *sender's* `previous_content` (`orchestrator.rs:190`), and a newer conflict for the same file **replaces** the older one (`network.rs:859-868`).

**Scenario:** you've diverged. Bob saves twice (B1, then B2). The held conflict now uses base = B1. The three-way merge sees B1's change missing from your copy and concludes *you deleted it*, so **B1's edit is lost**.

**Fix:** a real history (a DAG), so the merge base is the true common ancestor. That's git's merge-base (section 8).

## S3 — An unsolicited `SyncFile` overwrites any file · **Critical** (data loss + security)

**Where:** `network.rs:960-979` writes any `SyncFile` it receives, at any time, straight to disk. No "did I ask for this?", no conflict check, no ledger entry. The orchestrator is bypassed, contradicting "every write passes the gatekeeper".

**Also:** in a three-person team, a joiner's `SyncRequest` can be answered by **two** peers with **different** trees, and the two snapshots interleave.

**Fix:** accept `SyncFile` only while a pull *you* started is in progress, only from the peer you asked, and only into a folder that was empty. Everything else goes through `apply_remote_update`.

## S4 — The snapshot leaves out what a project needs to build · **High**

**Where:** the snapshot reuses `should_ignore` (`context_scanner.rs:14-27`), which drops **every dot-file**, `dist/`, `*.lock`, `*.png` and `*.jpg`. Non-UTF-8 files are skipped too (`network.rs:76`).

**Lost:** `.gitignore`, `.env.example`, `.github/`, `.vscode/`, `.eslintrc`, `.prettierrc`, `Cargo.lock`, `poetry.lock`, fonts, icons and wasm. For your own repo, `src-tauri/icons/*.png` is missing, so **`tauri build` fails on the joiner**.

**Also:** hitting the 3,000-file / 64 MB cap sends a partial tree silently (`:65-67`), and `SyncDone` still latches `sync_pulled` (`:983`), so it never retries.

**Fix:** follow `.gitignore` semantics (the `ignore` crate), send binaries, and report "partial: N files skipped" to the user.

## S5 — Switching projects keeps old peers and writes their edits into the new project · **Critical**

**Where:** `start()` refreshes keys and returns early (`network.rs:440-458`). Existing connections keep the **old** cipher and stay in `connections`. The `FileUpdate` handler writes into **whatever project is open now**, by relative path (`:825-838`).

A teammate's edit to `src/main.rs` in project A lands in project B's `src/main.rs`.

Also, `sync_pulled` is never reset, so a second joined project never pulls.

**Fix:** a per-project session object. On switch, disconnect everyone, reset all state, and put a project ID in the handshake and every frame.

## S6 — Cleanup of an old connection can evict its replacement · **High** ("worked, then silently died")

**Where:** writer cleanup (`network.rs:648-654`) and reader cleanup (`:1019-1025`) remove `connections[pid]` without checking it's still *their* entry.

**Scenario:** a quick reconnect. The old task finishes late and removes the **new** link's entry. Broadcasts no longer reach that peer and the UI shows them gone. Discovery re-dials, and the other side rejects it as a duplicate. The link stays a zombie until restart.

**Fix:** tag each connection with a generation ID, and remove the entry only if the stored one matches.

## S7 — One slow peer stalls everyone; a cross-peer deadlock is possible · **High**

**Where:**
- every `broadcast_*` holds `connections.read()` while awaiting `send` on a 100-slot channel (`network.rs:1029-1035`);
- `commit_write` holds the **changelog mutex** while broadcasting (`commands.rs:742-751`);
- the reader needs that same mutex to apply an incoming `FileUpdate` (`network.rs:839`).

**Deadlock:** A and B both save under heavy traffic, such as CRDT updates plus a snapshot. A holds A's changelog lock and waits on a full channel to B. B does the same toward A. Each side's reader is stuck waiting for its own changelog lock, so nobody drains TCP, and nobody ever proceeds.

One slow peer also blocks broadcasts to all the others, and blocks new handshakes, which need `connections.write()`.

**Fix:** release locks before any network I/O. Per peer, use `try_send` with a drop-or-disconnect policy. Apply remote writes on a worker task, not inside the reader.

## S8 — A dial with no timeout blocks discovery · **Medium**

**Where:** `TcpStream::connect` is awaited **inside the UDP receive loop** (`network.rs:570`). A firewalled target holds the loop for about 21 s of SYN retries on Windows, and no other peer is discovered meanwhile. `connect_to` (`:1078-1082`) has the same problem.

**Fix:** `tokio::time::timeout(3 s, …)` and `spawn` the dial.

## S9 — Failures are silent · **High** (debuggability)

- **Wrong passphrase:** decryption fails, the app logs a warning (`network.rs:679-684`), the UI shows **nothing**, and discovery re-dials every 2 s forever.
- **Unknown message variants are dropped silently** (`:687`), and there's **no protocol version** in the handshake. Two teammates on different builds silently lose messages.
- **UDP bind failure** is only logged (`:586`).

**Fix:** a "Connection doctor" panel that shows your addresses, reachability, the last handshake error ("peer X rejected: wrong passphrase"), the protocol version, and firewall state. Put the version in the handshake and refuse incompatible peers loudly.

## S10 — Remote delete and rename don't check for divergence · **High**

**Where:** `network.rs:884-931` delete and rename unconditionally. If you had edited that file locally, your version is gone. The ledger entry holds the **sender's** previous content, not yours, so you can't revert it.

**Fix:** the same diverged-or-not check as `apply_remote_update`. If diverged, keep a local copy and raise a conflict.

## S11 — A stale CRDT doc reverts newer disk content · **Critical** (data loss)

**Where:** `crdt.ts`. Y.Docs are never deleted on `unbind` (`:240-255`). Rebinding reuses the old text (`:120`) and calls `model.setValue(stale)` (`:156-159`).

**Scenario:** you're bound to `auth.ts` with a peer online. You switch tabs. You accept an agent change to `auth.ts`, or receive a `FileUpdate`, or `git pull`. You switch back: the editor shows the **old** text, marked dirty, and autosave writes it back and broadcasts it.

**Fix:** destroy the doc on unbind. When rebinding, if the disk hash differs from the doc's base hash, re-seed from an agreed source.

## S12 — Double seeding duplicates the whole file · **High**

**Where:** `crdt.ts:108-130`. Both peers can insert the disk content independently (500 ms / 1500 ms timers). That happens when the `state` reply is delayed, for example queued behind a snapshot on the same channel, or when `request` went out before the link existed. Yjs merges the two inserts and **the file content appears twice**. Autosave then writes it and broadcasts it.

This is the best-known Yjs pitfall: **never let two peers seed text independently.**

**Fix:** one authority seeds; everyone else waits for its state. Bind only when both sides agree on the base blob hash (section 8).

## S13 — Remote keystrokes go onto your undo stack · **Medium**

**Where:** `crdt.ts:187-199` uses `model.applyEdits`. Ctrl+Z undoes your *teammate's* typing.

**Fix:** use `Y.UndoManager` scoped to local origins (this is what y-monaco does).

## S14 — File watchers leak and cross-contaminate projects · **High**

**Where:** `start_scanner` runs from `create_project`, from `join_project` (`commands.rs:371-378,419-426`), **and on every Workspace mount** (`Workspace.tsx:50` calls `createProject`). The watcher thread never exits (`context_scanner.rs:99-174`).

**Results:**
- A joiner has **two** watchers from the first minute.
- After a project switch, the old watcher keeps writing old files into the shared `project_context` by relative path, and fires `fs_external_change` for same-named files in the new project.
- Each watcher occupies a blocking-pool thread forever.

**Fix:** keep the watcher handle in `AppState`, drop it on switch, and start it exactly once per project.

## S15 — The file tree walks `node_modules` and `target` · **High** (performance)

**Where:** `build_file_tree` skips only names starting with `.` (`commands.rs:492-535`).

**Measured on this repo:** 13,934 files in `node_modules`, 1,131 in `target` and 109 in `dist` get walked and serialized to show **106 source files**. That happens on every save and every remote entry: `loadFileTree` is called from about 20 places. Real Next.js or Rust projects have 50k–200k such files, and the UI freezes.

**Fix:** apply the same `.gitignore`-aware walker as S4, and load directories lazily as they're expanded.

## S16 — Peer identity changes on every launch · **Medium**

**Where:** `network.rs:417` generates a new UUID each launch. There's no stable device identity, so no stable attribution and no way to recognise "the same teammate as yesterday", and the dial tie-break (old audit 3.4) is re-rolled every launch.

**Fix:** a persistent device keypair in the OS keychain. That key *is* the identity (section 8).

---

# 6. Trust, provenance & security (P1–P9)

## P1 — The ledger isn't an audit trail · **Critical** (for the pitch)

- It's an **encrypted JSON array** (`changelog.rs:175-193`). No hash chain, no signatures.
- **Anyone with the passphrase, meaning every teammate, can rewrite history** and re-encrypt it.
- **Not append-only:** entries past 5,000 are deleted (`:78-82`), and snapshots are stripped (`:83-89`).
- **Remote entries are accepted verbatim** (`orchestrator.rs:161-165,207-210`). `changed_by` and `model` are strings the sender typed.

Encryption gives **confidentiality**, not **integrity** or **attribution**.

> **Analogy.** A diary in a locked box that every housemate has a key to, with pages anyone can swap. The lock stops outsiders reading it. It proves nothing about who wrote what.

**Fix:** each device signs its commits (Ed25519/SSH signing), commits are hash-chained (that's git), and AI metadata goes in trailers. Verification is `git log --show-signature`, and anyone can run it.

## P2 — The ledger attributes human typing to the AI model · **Critical**

**Where:** every write path takes `model_config.label` as the author model (`commands.rs:705-709`, and likewise `:628`, `:1311`, `:1503`, `:1585`, `:1721`).

- A "Manual save" is recorded as written *via Gemini*.
- Without a model configured, you **can't save a file at all** ("Identity or model not configured").
- Accepted AI changes record the *configured* primary, not the model that actually answered after failover. `cs.model` only goes into the summary text (`changeSetStore.ts:175`).

**Fix:** add `author_kind: human | agent` and `agent: {name, model_version, run_id}` to the entry. Human saves need no model at all.

## P3 — Recorded traffic can be replayed · **High**

**Where:** the key is static per invite + passphrase (`network.rs:358-369`), with random nonces and no sequence numbers or session keys. Anyone on the LAN who recorded yesterday's traffic can **replay a `FileDelete` or `SyncFile` today**. There's no forward secrecy, and frames can be reflected back to their sender.

**Fix:** per-session keys (QUIC/TLS in iroh gives you this) plus monotonic sequence numbers.

## P4 — The invite code is broadcast in brute-forceable form · **Medium**

**Where:** `SHA-256(6-char code)` goes out in cleartext UDP every 2 s (`network.rs:436-438,507-516`). There are 32⁶ ≈ 1.07 billion codes, which a GPU searches in seconds. Security therefore rests entirely on the passphrase (minimum 8 characters, `OnboardingProject.tsx:20`).

**Fix:** use a ticket or capability-based invite (section 8), and don't broadcast anything derived from the secret.

## P5 — Secrets sit in plaintext `localStorage` · **High**

**Where:** the project passphrase (`appStore.ts:318,336`) and provider API keys (`:272,:279`) are in WebView2 `localStorage`, stored on disk. The key protecting the "encrypted at rest" ledger lives unencrypted next to it.

**Fix:** the OS keychain (Windows Credential Manager via the `keyring` crate).

## P6 — One fixed Argon2 salt for every ledger · **Medium**

**Where:** `changelog.rs:20`. The same passphrase gives the same key in every 0G project in the world, which invites precomputed attacks. The comment says the salt is "stored in manifest"; it isn't.

**Fix:** a random per-project salt stored in `.0g/`.

## P7 — Permissions are decorative · **Medium**

**Where:** checked locally, against a self-chosen username (`commands.rs:720-731`). Remote writes are never checked. A joiner becomes **Owner** if the manifest is missing (`:428-444`).

**Fix:** tie permissions to device public keys and enforce them on *receive*.

## P8 — Entry IDs can collide · **Low**

**Where:** `chg_YYYYMMDD_HHMMSS_{u16}` (`changelog.rs:251-255`). Two writes in the same second have a 1-in-65,536 collision chance, so revert/undo can hit the wrong entry.

**Fix:** UUIDv7 or ULID.

## P9 — Every save rewrites the whole ledger · **Medium** (long-term)

**Where:** `flush` re-serializes and re-encrypts every entry, including up to 80 full-file snapshots, on every append (`changelog.rs:175-193`). That's O(history) per autosave, which degrades over months.

**Fix:** git's object store, or at least an append-only segmented log.

---

# 7. Engineering hygiene (E1–E4)

## E1 — Tests don't cover the parts that break
Zero frontend tests and no test runner in `package.json`. The Rust side has 28 tests, and **none** cover two-node networking, the handshake, the tie-break, the agent loop, or edit parsing, which are exactly the areas failing in the field.
**Fix:** add Vitest for `editProtocol`, `merge3`, `agentBudget` and `fileWindow` (A9–A13 are each a 5-line test). Add a Rust integration test with two nodes and two roots (S0). Add GitHub Actions running both on Windows and Linux.

## E2 — Not shippable yet
No signed installer, no firewall exception at install time, no auto-updater, no crash or diagnostic log a user can send you.
**Fix:** Tauri updater, code signing, an NSIS installer hook that adds an inbound firewall rule for the app (Private + Public), and "Export diagnostics" in Settings.

## E3 — Commits are too big to bisect
22 commits. `7a6853f` alone touches 76 files (+7,495 lines). "It worked previously" can't be tracked down with `git bisect` when one commit changes everything.
**Fix:** one behaviour per commit, run tests on every commit.

## E4 — The docs promise things the code doesn't do
README: "Serverless… no cloud", "cryptographic audit trail", "Apply-merge… not a blind overwrite". PRODUCT.md: "No silent whole-file rewrites". A1, P1 and P2 contradict all of these. Judges who read code will find it in minutes.
**Fix:** make the code true, or make the docs true, before the next demo.

---

# 8. Target architecture

## 8.1 Layers

```
┌───────────────────────────────────────────────────────────────────┐
│ AGENTS    Claude Code · Codex · Gemini CLI  (via ACP)             │
│           + built-in BYOM agent (free / offline)                  │
├───────────────────────────────────────────────────────────────────┤
│ GATE      orchestrator = ACP fs/write_text_file handler           │
│           → change set → verify (shadow worktree + checks)        │
│           → human review per hunk → CAS write                     │
├───────────────────────────────────────────────────────────────────┤
│ HISTORY   git. Accepted change = signed commit with trailers:     │
│   (durable)  Agent: claude-code   Model: <exact version>          │
│              Run: <id>   Reviewed-by: <device key>                │
│           Line-level provenance = git blame. Ledger UI = a view.  │
├───────────────────────────────────────────────────────────────────┤
│ SYNC      between commits: autosave → WIP commit on               │
│  (async)  refs/0g/wip/<device> (Jujutsu-style working-copy-as-    │
│           commit). On connect, peers exchange missing objects.    │
│           Merges use git's real merge-base. Offline catch-up is   │
│           built in.                                               │
├───────────────────────────────────────────────────────────────────┤
│ LIVE      Yjs only for buffers open in a session. Bind only when  │
│ (session) both sides agree on the base blob hash. One seeder.     │
│           Y.UndoManager.                                          │
├───────────────────────────────────────────────────────────────────┤
│ TRANSPORT iroh 1.0 endpoint per device (key in OS keychain).      │
│           Invite = ticket / QR (EndpointId + addrs + relay).      │
│           mDNS on LAN · direct QUIC · hole punch · relay fallback │
│           Relays: n0 public by default (E2E, can't read),         │
│           self-hostable, or "LAN-only" mode for air-gapped use.   │
└───────────────────────────────────────────────────────────────────┘
```

## 8.2 Why git for the durable layer

| Need | Today | With git |
|---|---|---|
| Offline catch-up (S1) | none | fetch the missing objects |
| Correct merge base (S2) | sender's previous content | `git merge-base` |
| Tamper-evident history (P1) | editable encrypted JSON | hash chain + signatures |
| Line-level human-vs-AI (P2) | impossible | `git blame` + trailers |
| Works with GitHub, CI, code review | no | natively |
| Scales to years of history (P9) | full rewrite per save | content-addressed objects |

You already shell out to `git` (`git.rs:21-34`). Moving objects over iroh is just `git bundle create --since=<their refs>` over a stream and `git fetch <bundle>` on the other side. Later you can switch to the `gix` crate.

> **Analogy.** Right now each laptop keeps its own diary and shouts new entries across the room. Git is a shared notebook where every page is numbered and signed, and whoever walks in late reads the pages they missed.

## 8.3 Why iroh, and the honest version of the claim

- It fixes 3.1, 3.3, 3.4, 3.5, 3.7, S8, S16, P3 and P4 in one move. QUIC gives per-session keys, keepalive, and one connection per peer. Invites become dial-by-key tickets.
- **But on client-isolated Wi-Fi, bytes have to leave the building.** Physics, not code: if the access point drops traffic between laptops, only a relay reachable from both can carry it. The iroh default is n0's public relays, which only ever see ciphertext.
- **The claim you can defend:** *"No server can read your code. Relays, when needed, forward encrypted bytes. You can self-host the relay or run LAN-only."*
- **Demo-day fallback that needs no relay:** a phone hotspot (clients on it can usually reach each other), plus the installer's firewall rule.

## 8.4 Invites and identity

- A device keypair is created on first run and stored in the OS keychain. It's the device's identity and its commit-signing key.
- An invite is an iroh ticket plus a **capability signed by an existing member**, instead of a broadcast hash. The passphrase can remain as a second factor for opening the local store.
- Membership = a signed list of device keys, committed in the repo (`.0g/members`), enforced on receive (fixes P7).

---

# 9. Sequencing

### Phase 0 — Stop the data loss and the bad Apply (2–3 days)

**Day 1 — AI correctness**
- [ ] Remove `apply_code`; **Apply** creates a change-set proposal (A1)
- [ ] Strip format rules, few-shot and "Antigravity" from `SYSTEM_PROMPT` (old 2.1)
- [ ] Per-model output limits, truncation detection, `Option` content, `max_completion_tokens` (A2, A3, A4)
- [ ] Inline completion off by default / separate model and quota (A5)
- [ ] Pin the model per agent run, and add cooldowns (A6)
- [ ] Parser: loop over every marker pair, no whole-file fallback, uniqueness in every pass, `$`-safe replace, 4-backtick fences (A9–A13), each with a test
- [ ] Stop numbering `read_file` lines; token-based budgets; record the assistant's turns (old 2.3, A7, A8)

**Day 2 — Data safety**
- [ ] Compare-and-swap on accept, and atomic accept-all (A21, A22)
- [ ] CRDT: destroy the doc on unbind, one seeder, UndoManager (S11–S13)
- [ ] Guard `SyncFile`; check divergence on delete/rename (S3, S10)
- [ ] Project switch drops peers and resets state; generation-ID cleanup (S5, S6)
- [ ] Release locks before broadcasting; `try_send`; dial timeouts (S7, S8)
- [ ] One watcher per project; `.gitignore`-aware tree and snapshot (S14, S15, S4)

**Day 3 — Visibility**
- [ ] Connection doctor, protocol version in the handshake, surfaced errors (S9)
- [ ] Separate `author_kind` for human saves; saving without a model works (P2)
- [ ] Secrets in the keychain (P5)
- [ ] Two-node integration test with two roots, plus Vitest (S0, E1)

### Phase 1 — Transport (week 1–2)
- [ ] iroh endpoint, ticket invites with QR, device keys (8.3, 8.4)
- [ ] Keep `NetworkMessage`, and version it
- [ ] Run a real two-laptop test on campus Wi-Fi, a phone hotspot, and across networks, and record the numbers

### Phase 2 — Durable history and sync (week 2–3)
- [ ] Auto-init git; each accepted change set = a signed commit with trailers (8.2)
- [ ] WIP refs + object exchange on connect; merges via git merge-base (S1, S2)
- [ ] Ledger panel becomes a view over `git log` / `git blame`; retire `changelog.enc` (P1, P9)

### Phase 3 — The wedge (week 3–4)
- [ ] ACP client; orchestrator handles `fs/write_text_file` (3.3)
- [ ] Verification worktree + check badges in `DiffReview` (A20)
- [ ] Pitch rewritten around "any agent → verified → reviewed → signed"

### Phase 4 — Ship it
- [ ] Signed installer with firewall rule, auto-update, "Export diagnostics", CI on Windows + Linux (E2)

---

# 10. The 60-second two-laptop diagnostic

Run this before touching network code; it tells you *which* wall you're hitting.

1. On **both** laptops, in PowerShell:
   ```powershell
   Get-NetConnectionProfile | Select Name, NetworkCategory
   Get-NetFirewallProfile -Name Public | Select Enabled
   ```
2. Open 0G on laptop **B** and note its IP and TCP port from the Team panel.
3. On laptop **A**:
   ```powershell
   Test-NetConnection <B-ip> -Port <B-tcp-port>
   ```

| Result | Meaning | Action |
|---|---|---|
| `TcpTestSucceeded : True` | The network is fine; the bug is in the app (tie-break / discovery) | Use manual connect; ship the Phase 0 fixes |
| False, and B is Public with the firewall on | B's firewall | Add an inbound rule for the app on B (admin), retest. Long term: the installer adds it (E2) |
| Still false with B's firewall allowing the app | The AP is isolating clients | No LAN-only design works on this network. Use a phone hotspot now, relays long term (8.3) |

---

# 11. Sources

- iroh discovery defaults (DNS/Pkarr via n0, DHT disabled by default): https://docs.iroh.computer/concepts/discovery
- iroh 1.0 release: https://www.iroh.computer/blog/v1
- iroh relays: https://docs.iroh.computer/concepts/relays
- Tailscale Peer Relays GA: https://tailscale.com/blog/peer-relays-ga
- Tailscale peer relay requirements (UDP port reachable by peers): https://tailscale.com/docs/features/peer-relay
- NAT traversal measurement (70% ± 7.1%, TCP ≈ QUIC): https://arxiv.org/abs/2510.27500
- Agent Client Protocol, client file-system methods: https://agentclientprotocol.com/protocol/file-system
- ACP agents list: https://agentclientprotocol.com/get-started/agents
- Zed external agents via ACP: https://zed.dev/docs/ai/external-agents
