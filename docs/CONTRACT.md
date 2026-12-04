# SessKit contract (v1)

## Envelope

Snapshot CLI commands print one JSON object to stdout. The additive `stream`
command instead emits the versioned JSONL event protocol below; existing commands
and their envelopes are unchanged:

```json
{"ok": true, "data": {}, "error": null, "meta": {"version": 1, "tool_version": "0.3.4"}}
```

`meta.version` is the envelope schema version. The additive `meta.tool_version`
is the installed SessKit package version; consumers must not confuse the two.

On failure `ok` is false, `data` is null, and `error` has `code`, `message`, `hint`, `next_commands`.

Exit codes: `0` ok, `1` error, `2` usage, `3` not found, `5` ambiguous.

## Schemas

| File | Purpose |
|---|---|
| `schemas/session.v1.json` | List/search session object |
| `schemas/conversation.v1.json` | Plain-text message in show/export |
| `schemas/transcript.v1.json` | Rich event in share (`schema` field = `sesskit.transcript/v1`) |
| `schemas/usage.v1.json` | Reconciled native token/cost observations and scoped summaries |
| `schemas/performance.v1.json` | Named timing intervals and explicitly paired historical rates |
| `schemas/message-stream.v1.json` | Ordered message observations, mode/reset/upsert/checkpoint/end records |
| `schemas/message-evidence.v1.json` | Visible messages with native provenance, ordered within a read snapshot |
| `schemas/session-relations.v1.json` | One-hop session relationships with direction and native evidence |
| `schemas/activity.v1.json` | Versioned activity snapshot with ordered events and native turn evidence |

Root `schemas/` is authoritative for active Rust builds. The archived `v0.3.19`
Python source and wheels retain their matching bundled schema copies; new Rust
schemas do not modify archived artifacts.

Legacy share payloads from a host may carry that host's own schema id (e.g. `corral.share/v1`). Neutral readers accept only `sesskit.transcript/v1` (`transcript.accepted_schema_ids()` with no arguments); a host that must still read its historical payloads supplies its legacy ids via the host extension (`legacy_schema_ids`) and accepts the union.

## Message streaming

`open_message_stream(session, live_source=None, cursor=None, max_events=200)`
observes an existing session. `NativeEventSource` bridges a caller-owned native
subscription; without usable native input, the stream automatically follows
persisted history. It owns no process, server, authorization or UI.

Records use `sesskit.message-stream/v1`. Apply `upsert` as whole-value replacement
by local `key`, never text append; `reset` replaces the bounded display window on
source/history change, and `remove` evicts a key. Existing `ActivityEvent` fields
and actual native message/turn IDs are reused, not a second history parser or
session hierarchy. Unknown native identity/completion stays null. Kimi uses public
legacy conversation snapshots, positional evidence and unknown turn outcome.

`mode` distinguishes `live` from `history`; `state`, `history_state`, `reason`,
`gap` and `truncated` expose degradation and coverage. Unreadable history is never
an empty success. A source switch reconciles from the selected source and may
lose unpersisted fragments; no lossless volatile replay is promised. Checkpoint
cursors are opaque, bound to session/window and applied after preceding records;
restart rehydrates/reset-reconciles the current tail. `end` is observer lifecycle,
not agent success. Native error/outcome evidence remains separate from observer
`error` and process liveness. No U4 accounting is added.

Shared cache-validity reasoning and the deterministic reproducer are in
[availability recovery](~/.config/agentsync/docs/AGENT_SESSION_INTEGRATION_GUIDE.md#availability-recovery-is-not-content-version-continuity).
SessKit specifically requires a fresh reader generation after an unavailable
source becomes readable, even for identical identity/stamps. This applies to
Pi, Claude/Codex/Antigravity, Cursor and OpenCode readers, unavailable-cursor reopens and the
stream's degraded history view.

`sesskit stream` emits one bare JSON record per line, including failure `end`
records before startup. Default observation budgets are 60 s, 1000 total records
and 256 KiB; `--unbounded` explicitly lifts them. Budget expiry is a truncated
normal `end`, not agent completion; error ends retain structured code/message/
hint/next_commands and nonzero exit. Native input framing is NDJSON or SSE,
borrowed from its owner, never an implicit launch or competing writer. Callback
bridge close sends no abort; a child pipe's own native shutdown behavior remains
the transport owner's responsibility. See the [integration guide](MESSAGE_STREAMING_GUIDE.md).

## Public conversation load

- **Session-dict entry (CLI + library):** `sesskit.load_session_conversation(session)` / `RuntimeParser.load_conversation(session)`.
- **Parser modules stay path-based** (OpenCode: `db_path` + `session_id`). Do not pass a whole session dict into `parsers.*.load_conversation`.
- **Missing history is an error** for the SessKit CLI (`ConversationLoadError` → envelope `ok: false`). Do not disguise “file gone / unreadable” as a successful empty transcript.
- **Corral soft-fails** on the same adapter (`sesskit_bridge.load_runtime_conversation` returns `[]`) so the TUI never crashes on one bad file. Do not “unify” that into raising inside Corral.
- **Conversation is an activity projection (Stage F, 2026-09-30):** for `claude`, `codex`, `opencode`, `cursor`, `pi`, and `antigravity`, adapters project `load_activity` snapshots through `sesskit.conversation_from_activity`; Kimi stays on its legacy parser by scope decision. Per-runtime `parsers.*.load_conversation` functions are retained as the path-based compatibility entry, not the interpretation source.
- **Unified error policy:** an assistant turn whose text only surfaces a native error is hidden from the default chat view and returned with `include_errors=True` (`sesskit show/export --include-errors`) on every runtime that marks such turns. Assistant text carrying error evidence alongside genuine reply content is always shown. Injected (non-human) user rows are skipped, mirroring the v1 projection.
- **Intended behavior changes vs the retired per-runtime interpretation** (real-history differential, 2026-09-30; live histories, counts are snapshots): error-only turns newly hidden by default (codex 81/200 sessions, opencode 26/200, claude 1/31; all restored with the flag); OpenCode v2 keeps native whitespace instead of stripping (23/200, cosmetic); OpenCode conversation follows native row order like the transcript instead of the legacy append-plus-timestamp re-sort (18/200); repeated identical error texts are preserved per turn instead of collapsed by text equality (6–11/200 across runs); same-text repeats separated by non-text rows are preserved per event instead of collapsed across message adjacency (1/200 codex); Pi `include_errors=True` does not resurface error text for turns whose error rides with tool/thinking parts (63/188 — still visible via `status_tag`, outcome, and `load_events`). Cursor is byte-equal (200/200 both modes); Pi default is equal (188/188); claude/codex flag-on restores every hidden turn (codex except the single repeat-collapse session above).
- **List previews and status tags are not projections:** `first/last_user_msg`, `last_agent_msg`, `status_tag`, and `completion_id` stay on the scanners' separate bounded-tail reads (scan speed; full-history loads would regress list timing). They are not derived from the activity snapshot.

### Native skill invocations (2026-11-16; structured extraction 2026-11-19)

Skill instructions are runtime context, not a second human request. Normalize each runtime's native representation before clipping excerpts, and reuse it for conversation, transcript, typed activity and incremental readers. Do not apply Pi's XML grammar to the other runtimes or rewrite original history files. Preserve real task arguments and command-only invocations; malformed lookalikes, quoted examples and ordinary user text remain intact.

Structured skill invocations are modeled separately from plain user text via `SkillInvocation` (`name`, `trigger`: `explicit` | `auto` | `unknown`, `detection`: `command` | `attached` | `skill_tool` | `file_read` | `unknown`, `evidence`, optional `arguments`, `path`, `call_id`, `seq`, `ts`, `turn_id`) on `ActivityEvent.skills`, `UserMessage.skills`, `ToolCall.skills`, `Turn.skills`, `ActivitySnapshot.skill_invocations`, and `load_skills(session)` / `sesskit skills` (`sesskit.skills/v1`). `ActivitySnapshot.skill_invocations` correlates and deduplicates within each turn so an explicit user invocation plus its expansion block or redundant `Skill`/`file_read` of the same skill counts once as `explicit` rather than twice. Read-only `SKILL.md` file accesses carry `trigger="auto"`, `detection="file_read"`, `evidence="inferred"`; `edit`/`write`/`search`/mutating shell operations and catalog listings (`skill_listing`, `host_skills`, `<available_skills>`, `<agent_skills>`) never count as skill invocations. `classify_tool` maps `Skill`, `skill`, `load_skill`, and `use_skill` to kind `"skill"`. Typed-only skill fields and `SkillInvocation` metadata do not alter `to_v1_dicts()` or plain `ConversationMessage` text.

| Runtime | Native representation and interpretation |
|---|---|
| Claude | A matched `<command-message>name</command-message>` + `<command-name>/name</command-name>` + `<command-args>…</command-args>` user record (including `/plugin:skill` suffix matches) yields its arguments, or `/name` without arguments; a `<command-name>/name</command-name>` wrapper carrying non-empty `<command-args>…</command-args>` without `<command-message>` also preserves its arguments as user text (without emitting a skill invocation); isolated `<command-args>` without leading command tags stays verbatim. `isMeta` skill instruction rows (`Base directory for this skill:`) stay excluded from list excerpts, plain conversation and v1 transcript. Ordinary human user rows carry `origin="human"`. Built-in CLI commands (`/cost`, `/model`, `/clear`, `/compact`, etc.) without skill expansion/`Skill` tool/`skill_listing` evidence are not emitted as skill invocations; `Skill` `tool_use` without a preceding explicit command is `auto` (`skill_tool`, `native`). `attachment.type == "skill_listing"` supplies catalog context only. |
| Codex | Human `$name` and Markdown skill link `[$name](…/SKILL.md)` requests stay visible (`[$name](…/SKILL.md)` normalizes to `$name` in excerpts/conversation so local paths do not leak into titles). A separate `response_item` (or `event_msg`) `<skill><name>…</name><path>…</path>…</skill>` is injected context (`origin="injected"` in typed activity, excluded from list excerpts, plain conversation, v1 transcript, and `sesskit-stats` user-prompt checks) carrying `explicit` `attached` `native` skill evidence correlated with the turn. `event_msg` `item_completed` `UserMessage` `{"type": "skill", ...}` parts also attach `explicit` `attached` `native` skill invocations to the preceding human user message (covering mid-turn `$skill` steering when no `<skill>` block is written) and deduplicate with companion `<skill>` blocks in the same round. `exec_command`/`exec` read-only `SKILL.md` reads not paired with an active `<skill>` block emit `auto` `file_read` `inferred`; `apply_patch`/writes/searches and `world_state.host_skills` stay excluded. Native reference: [Codex contextual-message test](https://github.com/openai/codex/blob/main/codex-rs/core/src/event_mapping_tests.rs). |
| OpenCode | v2 `type="skill"` message rows and `user.data.skills[]` attachments emit `explicit` `native` skill invocations (and `type="skill"` / `shell` / `*-switched` rows never break v2 outcome inference). The `skill` tool (`input.name`, `input.id`, `state.metadata.name`) and its returned `<skill_content>` instructions stay tool activity (`auto` `skill_tool` `native` unless correlated with an explicit user trigger in the same turn). Cover both v1 `part` and v2 `session_message` schemas; `type="synthetic"` messages and `edit`/`write` on `SKILL.md` stay excluded. |
| Cursor | Extract `<user_query>` and ignore `<manually_attached_skills>` context in current user blobs; never extract `<user_query>` or `<manually_attached_skills>` from `[Previous conversation summary]:` replay blobs (kept as `origin="injected"`). `<manually_attached_skills>` inside a current user turn emits `explicit` `attached` `native` invocations (supporting multi-skill attachments and non-slash prompts); `<agent_skills>` supplies catalog lookup only; `Read`/`ReadFile` on `SKILL.md` emits `auto` `file_read` `inferred`. Prompt-history fallback preserves the original `/name` request. |
| Pi | Complete `<skill name="…" location="…">…</skill>` block(s) (non-greedy match aligned with Pi's `parseSkillBlock`, supporting any valid loaded name) followed by arguments yield those arguments, or `/skill:name` without arguments, and emit `explicit` `command` `native` invocations; assistant examples and malformed lookalikes remain verbatim. System `sections.skills` (`<available_skills>`) supplies path-to-name catalog lookup only; `read` / read-only `bash` on `SKILL.md` emits `auto` `file_read` `inferred` while `edit`/`write`/mutating `bash` stay excluded. |
| Antigravity | Extract `<USER_REQUEST>` and exclude `<ADDITIONAL_METADATA>` containing `[Slash Command]:` / `<SKILL>The user has explicitly invoked the (…) skill…</SKILL>` from human text while emitting `explicit` `command` `native` invocations. Bare `/name` mentions without `<SKILL>` metadata stay plain user text unless the model subsequently invokes `read_file`/`view_file` on `SKILL.md` (`auto` `file_read` `inferred`). |
| Kimi | `state.json` reads `cwd` falling back to `workDir`. `origin.kind == "skill_activation"` with `trigger == "user-slash"` unwraps `<skill-loaded …>` to `arguments` or `/skill:name` and emits `explicit` `command` `native`; `trigger in {"model-tool", "nested-skill"}` stays `injected` (excluded from human excerpts/conversation) and pairs with the `Skill` `tool.call` as `auto` `skill_tool` `native`. `origin.kind == "user"` with `origin.skillActivations[]` unwraps `<skill-loaded>` parts and emits `explicit` `attached` `native`. `ReadFile` on `SKILL.md` emits `auto` `file_read` `inferred`; `llm.tools_snapshot` stays excluded. Kimi remains `typed_activity=False` (`load_activity` returns `unsupported`) while `load_skills` supports Kimi directly. |

Real-history sampling and fixture coverage are different evidence: a runtime with no local histories is unverified on live data, not passed by a fixture. Each consumer must invalidate its derived message/list caches after adopting changed interpretation.

## Listing modes

- **Codex activity clock (2026-10-07).** List time, ordering and date grouping follow native conversation/turn activity. Resume-time `thread_settings_applied`, token accounting and context/session metadata must not promote an old conversation to today or change its displayed activity time. Keep raw `file_mtime` for history/cache invalidation. A metadata-only tail may require a bounded backward time lookup; that lookup must never widen status/completion evidence. Genuine new user/assistant/tool/turn activity still advances the clock. Fault evidence: an ended Codex turn was followed nine days later only by a settings record; the activity clock must retain its terminal timestamp. Thirteen regressions cover settings/accounting/context appends, a short append across midnight, bounded-tail eviction without widening terminal evidence, genuine continuation and public scan ordering. Verification: 549 tests and 22 subtests passed; the exact historical quota-ending record retained its activity time and interrupted status, and a fresh native Codex one-shot retained today and successful completion. Five stable Codex history copies passed the maintained verification gate after one concurrently written live sample was reported inconclusive; the other four active runtimes passed five live-history samples each. No live history was modified. Upstream [session restoration](https://github.com/openai/codex/blob/main/codex-rs/core/src/session/mod.rs) writes applied settings independently of a new turn; [rollout policy](https://github.com/openai/codex/blob/main/codex-rs/rollout/src/policy.rs) also persists accounting/context metadata.

- Claude user prompts that begin with a rendered image marker such as `[Image #1]` and continue with human text are real sessions. Strip only leading image markers when choosing a fallback title; keep the original prompt in conversation/history. Do not classify that marker as a JSON-array title or drop the session from scan results. Reparse cached Claude metadata with this formerly rejected shape, so an unchanged history file recovers immediately after update. Corral needs the scanned history path to replace its hosted placeholder and populate Your prompts. Bracketed JSON/array fragments still remain low-value title candidates.
- Cursor sessions whose `store.db` is missing, unreadable, or contains no parseable message events can still have `prompt_history.json`. `load_events` must emit those prompts oldest-first as `user_message` events, matching `load_conversation`; do not append the fallback to a non-empty store event stream or duplicate users.
- Cursor sessions with no `meta.json` title and no `prompt_history.json` still list when `store.db` exists and holds at least one message blob (newer CLI `--print` one-shots write exactly this shape; verified 2026-09-30). The list path reads only the `meta`-table single row (store `name`, ignoring the generic `"New Agent"` placeholder) plus one blob-existence probe — never a blob scan. Such sessions list with `STATUS_NONE`, empty excerpts, and empty completion id; title and excerpts are backfilled by consumers from the preview conversation, never fabricated at list time.
- List `first_user_msg` / `last_user_msg` / `last_agent_msg` stay at most 300 characters. When the text is a host handoff wrapper, the host's extension transform extracts the inherited `Task:` line and the conversation digest **before** clipping; core clipping only truncates, otherwise the 300-char window is consumed by pickup boilerplate and title generation never sees the real request. Nested pickups flatten an earlier wrapper into `[Original request]` / `【原始需求】` on one line — peel inward (inner task wins) and drop leftover `You are picking up` on that line. Do not raise the raw slice to recover those bytes.
- **List excerpts must not go blank in long tool-heavy turns.** Claude (64 KB) and Codex (8 KB) read a bounded tail for status; when that window holds no assistant text — or, for Codex, no user prompt while the first reply is still pending — backfill `last_user_msg` / `last_agent_msg` from a wider backward read (bounded to 4 MB). Phone and TUI previews fall back from assistant reply to user prompt, so a running Codex turn with neither shows a blank row. Status, `status_tag` and `completion_id` stay computed from the original window only — widening them would turn a mid-turn assistant sentence into a false `STATUS_DONE` and a false completion notification.
- **Single-session refresh (`refresh_session`, 0.2.7).** `sesskit.refresh_session(session, host=...)` (also `RuntimeParser.refresh_session` and each parser module's `refresh_session`) re-derives one already listed session from its native history with the same builder and derived cache as `scan_sessions`, so `status_tag`, `completion_id` and excerpts equal what the next scan lists for the same history bytes. It exists so consumers can follow hot sessions between list scans (turn end, notifications) without rescanning every runtime. List membership filters and liveness are not applied — the caller already listed the session and owns `live`/`pid`. Unknown runtime, missing history, or a history that no longer yields a session returns None; callers keep their last scan result. OpenCode reads only that session's row (v1 table first, then v2-only rows). Cursor keeps its list-level evidence limits (no completion identity).
- **Warm list scans rebuild only changed sessions (0.2.19; persisted across processes 0.3.12).** Long-lived consumers call `scan_sessions` again whenever any session of a runtime changes. Pi keeps each built record in an in-process `ListRecordMemo` keyed by path and versioned by inode, size, and mtime/ctime nanoseconds; Antigravity adds both `ListRecordMemo` (L1) and host/default `session_cache` (L2) persistence plus stat-stamped caches for `conversation_summaries.db` and `history.jsonl` while keeping presence/liveness outside cached payloads; OpenCode v2 keys by database and session id, versioned by the session row plus a per-session message aggregate (count, max and sum of `time_updated`, sum of `seq`, sum of body byte lengths). Both versions include the host's cache tag and persistable-transform guard (`excerpt_preprocess` with anonymous local callables stays L1-only). Multi-session DB stores (OpenCode v2) persist across processes through optional `get_versioned_session(runtime, key, version, source_path=...)` / `put_versioned_session(...)` hooks on the host cache (defaulting to no-op on `NullSessionCache`), while Pi, Antigravity, Codex, and Cursor persist built (including filtered/empty) file-backed records via `get_session` / `put_session` so cold starts and worker recycles skip re-parsing unchanged histories and filtered-out files. OpenCode `scan_sessions` scans v2 rows in bounded chunks with early stopping once `limit` non-filtered sessions qualify and skips the legacy v1 SQL scan whenever `len(db_v2_results) >= limit` and `MAX(session.time_updated) < min_kept_v2_time_updated` (since `mtime == time_updated / 1000` for both tables). A version mismatch always rebuilds, versions are read before the build so a racing write only causes another rebuild, `None` results are memoized, records are safely copied in and out, and a failed version query builds without the memo. List filters and liveness still run on every scan. Fault evidence (2026-10-25): with five live OpenCode TUIs, a consumer's background scanner held about 50% CPU while every pass decoded all 470 OpenCode v2 transcripts and reread all 210 Pi files.
- **Single-session refresh shares list memo work and Pi prefix reuse (0.2.20).** `refresh_session` returns the same record as `scan_sessions` for the same native bytes, but it now goes through the same in-process memo and incremental readers instead of always rebuilding:
  - **OpenCode v2:** refresh reads the session row plus the existing per-session message aggregate before the memo lookup (`_v2_session_versions`), then reuses the list memo exactly like a scan. An unrelated session's WAL write therefore does not rebuild an untouched hot session. A version-query failure still builds directly; a changed row/message version still rebuilds. The documented body-rewrite tradeoff above is unchanged: a rewrite that preserves both `time_updated` and body byte length is not fingerprinted.
  - **Pi:** the JSONL entry reader keeps a bounded in-process cache of parsed, compacted entries per path. An append on the same inode consumes only the new complete lines; the cached prefix is verified by file identity, its frozen head checksum and the last committed line checksum before reuse. Replacement, truncation, same-size stamp changes, checksum mismatches and unsupported line endings rebuild or fall back to the exact legacy reader; malformed records are skipped exactly like the legacy reader. The trailing non-newline line is parsed as a candidate on every read but only committed after its newline arrives. After every append the active branch is recomputed from the complete entry list with the existing last-appended-leaf `parentId` walk, so branch switches, compaction records and native `session_info` titles keep the same interpretation as the uncached builder. The cache is an LRU bounded by 64 MiB of source bytes and 64 files, evicts whole readers, and never stores a file larger than the byte budget.
  - Both caches are process-local and lock-protected; `refresh_session` still applies no list filters or liveness, and status, completion identity, excerpts, timestamps and branch evidence come from the same builder as the next scan. A stat/version read that races a writer can only cause a later rebuild.
- **Antigravity retained IDs (2026-11-14).** `keep_ids` augments the recent-session quota; it is never a whitelist. `None`, an empty set, and stale or host-provisional IDs must not hide current native histories. Eligible retained sessions survive beyond `limit`, do not consume the recent quota, and remain subject to subagent, ephemeral-workspace and title-job filters. A retained ID past the ordinary overfetch boundary must still be inspected. Missing retained IDs are not fabricated. This corrects a scan that returned one remembered history instead of 24 native histories, leaving downstream hosted cards without titles, activity times or handoff paths.
- **Antigravity side questions (2026-11-27).** A `/btw` question can write both JSONL and a per-conversation SQLite database that otherwise look like a standalone successful session. Antigravity CLI 1.5.18 recorded `TRAJECTORY_TYPE_SIDE_QUESTION` (`trajectory_meta.trajectory_type = 22`), even though the fork had no row in `conversation_summaries.db`. Exclude a matching side-question `cascade_id` from list discovery and single-session record rebuilds, including retained IDs and SQLite-only records. Preserve native files and explicit path-based history reads. Parent references, prompt text, and missing summary rows do not independently identify side questions; leave ordinary conversations and histories without the native type evidence eligible. See [Antigravity's side question behavior](https://antigravity.google/docs/commands/btw).
- Default scan drops sessions whose project `cwd` no longer exists (resume-oriented; **Corral must keep this default**).
- Pass `--include-missing-cwd` (or `include_missing_cwd=True` on scanners) for archive/search when history files still exist.
- Never turn `include_missing_cwd` on inside Corral’s recover / sidebar path.
- **Disposable automation workspaces never list.** A `cwd` is ephemeral when any path segment starts with a host-declared automation prefix (e.g. one automation family's `oc-manager-`, supplied via the host extension) **or** the `cwd` or any ancestor directory contains a `.sesskit-ignore` file. Scanners drop these sessions regardless of `include_missing_cwd`. The marker is opt-in: automation that launches real agent sessions may drop it in its workspace root when its sessions should stay out of listings; without it those sessions list normally. The owning automation may set `SESSKIT_INCLUDE_EPHEMERAL=1` in its own process to observe its sessions; never set it globally. Do not hide sessions by a temp-directory prefix alone: people also run real sessions from `/tmp`.
- Claude mid-turn human prompts are stored as `attachment` entries with `attachment.type == "queued_command"` (human `origin.kind` / `humanTurn`), not as `type == "user"` rows. Treat their `prompt` text as real user messages in `load_conversation`, `load_events`, and list tail state (`last_user_msg`), in file order; ignore the companion `queue-operation` rows so each prompt appears once. This is what populates Corral Your prompts when the user types while the agent is working.

### Agent loop count (`loop_count`, 2026-11-18)

`SessionInfo` and `session.v1.json` expose an optional `loop_count: int | None` (`>= 0` when known, `None`/`null` when unavailable or unreliable). It counts **assistant model-decision iterations** across the session's active history: one assistant decision/response round = 1 loop, merging parallel tool calls and fragmented streaming rows of the same response into 1 loop, and excluding system, metadata, compaction, and synthetic/empty error placeholder rows.

| Runtime | Counting rule | `0` vs `None` boundary |
|---|---|---|
| `claude` | Non-meta, non-sidechain `type == "assistant"` rows excluding `isApiErrorMessage == true`, `message.model == "<synthetic>"`, and empty `message.content`. Rows sharing a non-empty `message.id` collapse to 1 loop; id-less rows count 1 each. | Readable file with 0 qualifying rows -> `0`; unreadable file -> `None`. |
| `codex` | Contiguous assistant-output `response_item` groups (`reasoning`, `message` with `role == "assistant"`, `function_call`, `custom_tool_call`, `web_search_call`, `local_shell_call`; interleaved `item_completed` / `world_state` / `turn_context` do not split a group) closed by `token_usage_record`, `event_msg.token_count`, `user_message`/user `response_item`, tool output, `task_started`, `task_complete`, `turn_aborted`, or `compacted`. When a file has 0 assistant `response_item` loops (legacy `event_msg`-only format), fall back to non-empty `event_msg.agent_message` (or `task_complete.last_agent_message` when no `agent_message` occurred in that turn). | Readable file with 0 model loops -> `0`; unreadable file -> `None`. |
| `opencode` | **v2 (`session_message`):** `type == "assistant"` rows with non-empty `content` array or non-empty non-`"error"` `finish` when `error` is falsy. **v1 (`message`/`part`):** `role == "assistant"` rows having at least one non-synthetic `part` or non-empty non-`"error"` `finish` with null `error`. Never counts `user`, `system`, `synthetic`, `compaction`, `idle`, or empty error shells. | Valid DB query with 0 qualifying rows -> `0`; query/DB failure -> `None`. |
| `pi` | On the reconstructed `active_messages` branch (walking `parentId` from the last id-bearing entry, or flat order for v1 files), count `role == "assistant"` messages with non-empty model output (non-empty string `content`, or a `list` containing a `toolCall` or non-empty `text`/`thinking`/non-empty typed part). Empty `content: []` transport/abort error stubs are excluded. | Valid session with 0 qualifying rows -> `0`; invalid/unreadable session -> `None`. |
| `antigravity` | On `transcript_full.jsonl` / `transcript.jsonl`, count `type == "PLANNER_RESPONSE"` rows with at least one model output (`content` non-empty and not `"None"`, non-empty `thinking`, non-empty `tool_calls`, or non-empty `media`). Parallel `tool_calls` in one row count as 1 loop; `USER_INPUT`, `SYSTEM_MESSAGE`, `CHECKPOINT`, `ERROR_MESSAGE`, and tool-result rows are excluded. | Transcript-backed session with 0 qualifying rows -> `0`; SQLite-only sessions without transcript -> `None` (never fabricated from summary `step_count`). |
| `cursor` | In `store.db` `blobs` (`substr(data, 1, 1) = X'7B'`, read-only WAL-visible), count JSON object blobs with `role == "assistant"` and non-empty `content` (non-empty string or non-empty list). | Readable `store.db` with >= 1 valid JSON message blob and 0 assistant blobs -> `0`; missing/unreadable `store.db`, zero JSON message blobs, or `prompt_history.json`-only sessions -> `None`. |
| `kimi` / others | Out of active scope / unverified. | Always `None` (omitted or `null`). |

Native Rust counting (`sesskit._native`) and the pure-Python fallback (`SESSKIT_NATIVE=0`) must produce identical `loop_count` values on all valid, malformed-tail, and edge histories, and both `scan_sessions` and `refresh_session` must populate the same `loop_count`. Derived caches (`ListRecordMemo`, `PerformanceCache`) retain `loop_count` and treat cached records missing `loop_count` (or from an older cache version) as stale.

### Latest message speaker (`last_msg_role`, 2026-11-24)

`SessionInfo` includes `last_msg_role: Literal["user", "assistant"] | None` (populated by `make_session_info` on every parsed session, `None` when unknown or empty; optional in `session.v1.json` for wire compatibility) indicating which of `last_user_msg` vs `last_agent_msg` occurred more recently in native history.

- Updated only when real user text sets `last_user_msg` or real assistant text / unsuperseded terminal failure evidence sets `last_agent_msg`; tool-only, thinking-only, and metadata rows must not flip `last_msg_role`.
- Respects bounded-tail vs wider-backfill ordering: a user prompt present in the bounded status tail is strictly newer than an older assistant reply recovered via wider backward backfill.
- Respects superseded-error fallback: when an empty-body failure excerpt is superseded by newer branch activity, `last_msg_role` reflects the surviving `last_user_msg` vs `last_agent_msg`.
- `make_session_info` normalizes `last_msg_role` against the clipped excerpts so it never points to an empty `last_user_msg` or `last_agent_msg` when the other excerpt is non-empty. List caches treat missing `last_msg_role` or older cache tags as stale.

## Export / share writes

- Refuse writing onto a session history path (or its symlink); see `sesskit.paths.assert_not_history_path`.
- Write JSON via same-directory temp file + `os.replace` (`atomic_write_json`). Do not truncate the destination in place.

## Runtime-specific restore semantics

- **Codex liveness:** use the shared process snapshot before inspecting open rollout files. On macOS, an executable with a long path can be missed by `pgrep -x codex` while its PID and open history file are present. A missing pgrep match alone is not evidence that the task ended.
- **Pi:** when reconstructing the active branch from a v2+ tree, start from the **last appended file entry**, then walk `parentId` (matches pi-mono `buildSessionPath`). Do not pick the leaf by max wall-clock timestamp — clock skew selects the wrong branch.
- **Cursor:** list-level `scan_signature` must **not** include `store.db-wal` (streaming writes would invalidate the whole list every few seconds). Per-session conversation / `extra_version` **must** still include the WAL so previews see uncheckpointed tails. Do not collapse these two version keys into one.
- **OpenCode:** list-level `scan_signature` must **not** embed `opencode.db-wal` mtime (streaming writes rewrite the WAL every few seconds without changing the list's session/message rows). Its per-database content fingerprint is read-only and hashes every row, in stable key order, of the list-driving `session`, `session_v2`, `message`, and `session_message` columns; counts and extrema alone are insufficient because tied/older timestamps and edits or deletions of non-maximum rows can change the selected list tail without changing aggregates. Message bodies (`data`) contribute their byte length (`octet_length`, `length` before SQLite 3.43), never their content: hashing bodies read the whole store on every WAL change (measured 26 s CPU per fingerprint on a 1 GB live database), while OpenCode bumps `time_updated` on every row update. When the native `sesskit._native` module is active and `connect_ro` is unpatched, Rust `opencode_content_fingerprint` computes the exact typed-column SHA-256 digest over the four tables in one read-only SQLite connection without Python per-row `repr()` allocation; Python retains the fallback path when native execution is disabled or `connect_ro` is patched. A body rewrite that keeps both `time_updated` and byte length is therefore not fingerprinted, the same bounded freshness tradeoff as part-only writes. The live-process snapshot stays in the signature as before. The fingerprint uses a `mode=ro` connection with a short timeout and no explicit write transaction; busy/locked databases or schemas missing any tracked table fall back to file mtimes, conservatively allowing extra scans. Per-session conversation / `extra_version` and incremental row readers keep seeing WAL tails (never `immutable=1`). **Part-only writes are intentionally not fingerprinted** to avoid rescans for streaming churn; a part-only preview change may therefore remain cached until a tracked row or process change causes a rescan. This is a bounded freshness tradeoff, not a claim that every list-visible byte is covered. Live typed-v1 parity checks must select native session IDs and run both projections against one temporary snapshot made with `sqlite3.Connection.backup()` from a read-only source; sequential reads of a changing live database cannot establish parity ([Python API](https://docs.python.org/3/library/sqlite3.html#sqlite3.Connection.backup), [SQLite Online Backup API](https://www.sqlite.org/backup.html)).

## Supported runtimes

`claude`, `codex`, `opencode`, `kimi`, `cursor`, `pi`, `antigravity`

## Language-agnostic access

1. Shell out to `sesskit` and parse the envelope.
2. Or reimplement parsers against the JSON Schema; Python under `src/sesskit` is the reference implementation.

## Install

Not on PyPI yet. Documented install is GitHub (`pip install "sesskit @ git+https://github.com/x0c/sesskit.git"`) or editable source. Corral Homebrew vendors the GitHub Release **sdist** (`scripts/sesskit_dep.py` / formula resource) — do not switch Corral’s runtime dep to a git URL.

## CLI version and installation lifecycle

- `sesskit --version` and `sesskit -V` print `sesskit X.Y.Z` and exit 0 without
  scanning history or accessing the network. `sesskit version` is the equivalent
  snapshot-envelope command. `describe` and root `--help` also expose the package
  version.
- The documented fixed-release install uses the release's `expanded_assets/vX.Y.Z`
  HTML page with an **unpinned** `sesskit` requirement. Release tags retain the
  `v` prefix; package versions never do. Consumers no longer assemble that split
  themselves for upgrades.
- `sesskit upgrade --dry-run` discovers the latest release and compares versions
  without installing or invoking pip. Discovery follows GitHub's official
  `releases/latest` redirect, validates a numeric `vX.Y.Z` tag, and uses that tag's
  `expanded_assets` page. A direct `releases/latest/download/wheels.html` URL is
  not a supported pip page: GitHub serves the asset as `application/octet-stream`,
  which pip rejects (verified 2026-11-11).
- `sesskit upgrade` is forward-only. It reports `unchanged` at the same version,
  `ahead` when the local package is newer, and upgrades an older pip-managed
  virtualenv/pipx/uv-tool or pip-user installation with the normalized package
  pin `sesskit==X.Y.Z`. It captures pip output, then verifies the installed
  metadata version in a fresh Python process. Repeated runs converge to
  `unchanged`; downgrades are never implicit.
- Installations owned by another package manager (including Homebrew) or a
  non-writable environment return a structured error instead of writing through
  the owner. The upgrade command writes only SessKit's own Python installation;
  every session/history command remains read-only and no command launches an
  agent or writes native history.
- For local same-version artifact acceptance, install the **exact wheel path**,
  not `--find-links` on its parent build directory. The generated `wheels.html`
  intentionally links to the public release; pip reads that page too and may
  select the older published wheel with the same filename instead of the local
  candidate (verified 2026-11-11). After installation, compare the imported
  module's content hash with the wheel and verify real CLI behavior.

## Status tags and abnormal endings

List `status_tag` values come from `sesskit.titles` (`STATUS_DONE` / `STATUS_PENDING` / `STATUS_ABORTED` / `STATUS_NONE`). They are **history-tail inferences**, not liveness and not a substitute for Corral’s working/waiting/idle phase.

### Required semantics (product rule)

Shared terminal-evidence semantics: [Agent Session Integration Guide](~/.config/agentsync/docs/AGENT_SESSION_INTEGRATION_GUIDE.md#terminal-evidence-and-errors). SessKit requires native abnormal endings to remain visible at minimum via `status_tag`, and ideally via retained detail in list fields and/or `load_events`.

| Outcome | Expected `status_tag` | Detail consumers need |
|---|---|---|
| Normal turn finished with assistant reply | `STATUS_DONE` | `last_agent_msg` / trailing `assistant_message` in `load_events` |
| Waiting on user | `STATUS_PENDING` | last turn is user-owned |
| Rate limit, quota, provider error, abort, interrupt | `STATUS_ABORTED` (or a future dedicated failure tag) | Human-readable error summary must not be dropped |
| Truly unknown | `STATUS_NONE` | Prefer unknown over false `DONE` |

Error-bearing terminal records map to `STATUS_ABORTED` per the table above; error-only assistant turns stay in `load_events` — plain conversation views may hide them behind `include_errors` (see Public conversation load).

### Terminal error evidence (`terminal_error_kind` / `terminal_error_retryable`)

`status_tag == STATUS_ABORTED` rows may additionally carry the closed error
classification of the evidence that produced the verdict:

- `terminal_error_kind`: one of `sesskit.models.ERROR_KINDS`
  (`rate_limited`, `quota_exhausted`, `auth`, `context_length`,
  `provider_overloaded`, `provider_error`, `policy_blocked`, `tool_error`,
  `user_interrupt`, `timeout`, `runtime_crash`, `unknown`).
- `terminal_error_retryable`: `True` / `False` / `None` (unknown), from
  `sesskit.errors.classify_error`.

Rules:

- Both fields are derived from the same bounded terminal evidence that decides
  `STATUS_ABORTED`, through the shared classifier; parsers must not invent a
  second text heuristic. Omit both fields for non-aborted rows and when a
  runtime has no native failure evidence (bare `STATUS_NONE`/`ABORTED` without a
  message stays `unknown`/`None` rather than guessed).
- The classification is advisory evidence, never a change to `status_tag` or
  `completion_id`. Consumers own the notification policy (for example,
  separating automatically retryable failures from terminal ones). Retry
  exhaustion ("after N retry attempts") and deterministic request-validation
  failures (`bad_request` / `invalid_request` / `invalid_output`) are
  terminal: `terminal_error_retryable=False`, even though the underlying
  provider class would otherwise be retryable.
- Filling these fields must not widen the status read window and must not turn
  metadata appends, file timestamps or titles into error evidence.
- Older consumers ignore the fields; older SessKit builds omit them, which reads
  as unknown. Absent fields are not an error.

### Native signals (reference)

Use these when implementing or reviewing parsers (not an event-bus API — SessKit stays pull/snapshot):

| Runtime | Success signal | Abnormal signal (examples) |
|---|---|---|
| Codex | `event_msg` / `task_complete` **without** `error` | Same event with `error` (e.g. `codex_error_info: usage_limit_exceeded`); `turn_aborted` |
| Pi | assistant `stopReason` in `{stop, …}` with content | `stopReason` in `{error, aborted, …}` plus `errorMessage` (e.g. weekly 429) |
| OpenCode | assistant `finish=stop`, no `error` | Non-empty message `error` → aborted (existing parser rule) |
| Cursor | Prefer transcript / store tail; list `status_tag` is weak today | Prefer unknown over false done when terminal reason is unclear |
| Claude | Stop / transcript end without interrupt markers | `system` entries with `error` (`formatted` human text + `status` HTTP code; 2.1+ live shape) → aborted; `[Request interrupted by user]` and its tool-use variant `[Request interrupted by user for tool use]` → aborted (neither is human input); final assistant text beginning `You've hit your session limit` → aborted |
| Kimi | Stable `step.end` / assistant tail | Cancel / failure markers in wire history |
| Antigravity | Terminal `PLANNER_RESPONSE` with `status == "DONE"`, empty `tool_calls`, non-empty `content`/media, zero open calls, zero non-daemon `pending_async`, and DB idle (`not CASCADE_RUN_STATUS_RUNNING` / `not_fully_idle`; thinking-only rows, tool calls/results, mid-turn tool `ERROR`/`INVALID`, `SYSTEM_MESSAGE`, `USER_INPUT` stay `pending`) | `ERROR_MESSAGE` turn rows (e.g. quota/rate-limit/API errors), non-tool `ERROR`/`CANCELED`/`CANCELLED`, or DB `killed` → aborted |

### Antigravity SQLite-backed turn errors

Antigravity CLI 1.5.18 displayed `Individual quota reached` (HTTP 429) in two live sessions. Read-only queries found the missing terminal steps in `conversations/<id>.db`: `steps.step_type = 17`, `status = 3`, and the error text in the binary `step_payload`, with `error_details` null. The corresponding step indices were absent from both JSONL transcripts and their chunk exports. The installed history reader still emitted the ordinary JSONL tool errors, but emitted no quota error and left both sessions pending.

Merge those records into the matched conversation by native step index, preserving the JSONL record order and emitting one error per step even when the export also includes it. Use the protobuf's user-facing error text, creation time and HTTP status; never expose its raw transport details. A newer user or agent step supersedes earlier errors for the current outcome without erasing their history. Ordinary tool failures remain tool results. Incremental readers observe DB/WAL-only changes, without rebuilding the transcript for changes that leave native error evidence untouched. Do not infer session attribution from shared CLI log timestamps.

### Verified gaps closed (2026-09-15 live Mac runs)

Previously confirmed failures, now covered by parser fixes + `tests/test_abnormal_endings.py` and re-checked on the original live history files:

1. **Codex usage limit:** `task_complete` + `error.usage_limit_exceeded` → `STATUS_ABORTED`; error message fills `last_agent_msg` / `load_events` when `last_agent_message` is null. Same path covers 401 / provider `other` errors (non-empty `error.message`).
2. **OpenCode provider/abort errors:** `message.error` (`APIError` with `data.message` + `statusCode`, `MessageAbortedError`) → `STATUS_ABORTED`; error text fills `last_agent_msg` / `load_conversation` / `load_events` even when the turn has zero text parts (previously the turn was user-only on mobile).
3. **Claude 2.1+ upstream errors:** `system`-type entries carrying `error.formatted` / `error.status` (401, ECONNRESET connection drops — reproduced live 2026-09-23 with a dummy key, no account needed) → `STATUS_ABORTED`; retry bursts collapse to one trailing assistant error; titles still use the real prompt, never the error text.
4. **Pi weekly rate limit:** `stopReason=error` + `errorMessage` → `STATUS_ABORTED`; error text retained in list fields and `load_events` (no longer user-only). Plain conversation hides error-only turns by default (chat view shows only real user/assistant text); pass `include_errors=True` (`sesskit show/export --include-errors`) to bring them back.
5. **Pi / OpenCode success paths** remain `STATUS_DONE` with the assistant reply.

**A failure excerpt is only the preview while it is still the newest evidence (2026-11-15, owner report).** Codex `task_complete`+error and Pi empty-body `stopReason=error` fill `last_agent_msg` so an error-only turn is visible; that text must stop owning the excerpt as soon as the branch moves on — a later user prompt, a later assistant entry, or (Codex) newer turn activity. Otherwise a session that already recovered shows the old quota/abort error as its latest message in every list while it is actually working. On supersede, fall back to the most recent real assistant text, then to the wider-read backfill, and finally to the client's user-prompt preview; `status_tag`, `terminal_error_*`, `load_events` and completion identity keep their own evidence rules (`PiAbnormalEndingTests`, `CodexAbnormalEndingTests`).

Until consumers migrate, prefer `status_tag` + `last_agent_msg` together: do not treat `STATUS_DONE` alone as “notify job finished” without confirming the sample is not an older SessKit build.

## Completion identity (native-finality + metadata-invariant)

Post-install acceptance rejection (2026-10-01, provider 0.2.4):
modern Codex `event_msg/item_completed` records for `AgentMessage` and
`CommandExecution` are individual activity completions, not turn completion.
A final-answer item followed by further native command/message activity must
not leave `STATUS_DONE` or a notifiable completion id; missing modern message
phase must not activate legacy assistant-text completion fallback. A stable
232 KB live history had one `task_started`, 57 completed items (31 messages,
25 commands, one user item), and no `task_complete`/`turn_aborted`; further
messages and commands followed the one final-answer item, yet the installed
consumer projected DONE and accepted multiple completion pushes. Preserve
bounded status/id reads; absent terminal evidence stays unknown. Official
reference: [Codex turn collector](https://github.com/openai/codex/blob/main/sdk/python/src/openai_codex/_run.py)
collects individual items and returns only after the matching completed turn;
[native items](https://github.com/openai/codex/blob/main/codex-rs/protocol/src/items.rs)
carry optional message phases. Physical phone reception is not inferred from
APNs acceptance.

A newer modern `task_started` or `item_completed` record also invalidates an
earlier terminal verdict: the new running turn must not inherit DONE,
ABORTED, or the previous turn's completion identity. Coordinator acceptance
of the first candidate reproduced all three failures through the public scan
API: an earlier `task_complete` followed by a new turn and command item;
an earlier `task_complete` followed by a new turn and message item; and an
earlier `turn_aborted` followed by a new turn and command item. All returned
the old terminal state and nonempty identity. Process native activity in
order; a later genuine terminal event can close the new turn. Token counts
and other metadata alone must preserve the completed turn's identity.

The correction is published in 0.2.5: ordered modern activity invalidates the
earlier terminal state and identity, and standalone modern assistant text stays
nonterminal. Coordinator verification passed 516 tests plus the public scan to
an isolated real notification-consumer path: ongoing work/restart added zero,
a genuine later terminal event added one, metadata/rescan/finished restart added
zero. Bounded evidence remains a limit: if every modern framing marker is
outside both head/tail windows, legacy assistant-text fallback can still apply;
a structural probe reproduced that case, with no matching live failure observed.

Further acceptance requirement (2026-10-01, framing-eviction rejection): the
bounded legacy display fallback must not create a notification identity without
native turn-end evidence. A synthetic 42 KB started-turn history with its modern
markers outside both read windows returned DONE plus an identity on installed
0.2.5 and emitted one captured false completion. Preserve legacy text/display
compatibility, but return an empty `completion_id` for assistant-text-only
terminal inference. Explicit native completion/abort remains notifiable using
the anchored terminal event's own stable identity; distinct genuine turns must
stay distinct even when the final text is identical. Metadata must not rekey a
genuine terminal event. Do not add full-history reads to the status scan.

Native-terminal identity acceptance rejection (2026-10-01): the candidate
clears weak assistant-only identities correctly, but genuine `task_complete`
events without `payload.id` still collide when final text is identical.
A stable read-only sample found 174 native terminal rows, all carrying
`turn_id` and an outer event timestamp, none carrying `payload.id`. An
isolated public scan plus real notification-consumer reproduction completed
two distinct native turns and captured only one send. Terminal identity must
use the actual native turn/event evidence, including `turn_id` and a terminal
event timestamp when needed, never assume missing `id` means static legacy
history. Completion, abort and error terminals must be distinct between
genuine turns and stable across metadata appends/restarts; display text and
aggregate file timestamps are not sufficient identity anchors.
When a native terminal row has no event id, no turn id and no terminal event
timestamp, terminal text alone must not mint an identity: retain its display
status/excerpt and return an empty `completion_id`. Candidate acceptance
reproduced this remaining text-only fallback; it is not a compatibility
exception to the native identity requirement.

`completion_id` identifies one genuine native completion within a session. It is the notification dedupe key, so false stability (same id for distinct completions) and false churn (new id without a new completion) both cause user-visible harm — missed notifications or notification floods.

- **Strict native finality (Claude stop semantics):** a reply is terminal only on native end-of-turn evidence. Per the [Claude stop-reason reference](https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons), `tool_use` means the turn continues executing — progress text followed by tool calls, or a tool-only tail after earlier assistant text, is mid-turn, never `STATUS_DONE`, even when assistant text is present in the tail window. Unresolved tool calls, retries, and truncation markers are likewise nonterminal. A real user reply may end a native turn; never invent a semantic task-completion classifier on top of text content.
- **Status and id share one bounded evidence read:** `status_tag` and `completion_id` are computed from the same bounded tail window (list-scan speed; no full-history load per scan). Excerpt backfill from a wider window must never widen the status/id window.
- **Metadata-invariant identity:** the id derives only from stable native completion/turn/message evidence (terminal record identity, turn/message ids, native stop/finish markers, final text hash) — never from file/DB aggregate `mtime`, byte size, titles, or queued/scheduling metadata. Metadata-only appends, touches, queue records, or title updates must not change the id of an unchanged completion. Identical answer text in different genuine turns must still yield different ids (the turn/message anchor differs). When no exact final anchor is available, return an empty id (`unknown`) rather than fabricating success; Corral treats empty-id `DONE` as non-notifiable.
- **Context attachments do not continue a Claude turn (0.2.8).** After the final `end_turn` reply only assistant/user rows or a `queued_command` attachment continue the turn. Context-metadata attachments (`prompt_snapshot`, `date`, `deferred_tools_record`, and future kinds) are not activity. Verified failure 2026-10-06 on Claude Code 2.1.291: a finished turn wrote `prompt_snapshot` then `system`/`turn_duration` after the final reply; 0.2.7 returned an empty status and identity, so the consumer never saw the completion. The identity stays anchored to the final reply, so the snapshot does not change it.
- **Late same-turn item completions do not reopen a finished Codex turn (2026-10-07).** A Codex background command can keep running after its turn ends and write `item_completed` with the same `turn_id` after `task_complete` / `turn_aborted`. That row closes an item of the finished turn; it is not new turn activity and must not clear the terminal status or identity. `task_started`, and item activity carrying a different (or missing) `turn_id`, still invalidate an earlier terminal verdict. Verified failure: a quota `task_complete` (error, turn `01a115a7…`) followed two minutes later by that turn's `CommandExecution` completion returned an empty status, and the consumer kept showing Working for an exhausted session.
- **Window-stable identity inputs (2026-10-01 acceptance rejection):** changing availability of user/list excerpts within a rolling scan window must never change the id of the same native final event. Both the anchor AND the tail material hashed into `completion_id` must be deterministic functions of the anchored terminal evidence (the terminal record/message identity plus its own text) — never of whether an excerpt happens to sit inside the bounded tail. Verified failure on installed 0.2.3: a Claude history (20 KB user text + final assistant event `a-final`, `stop_reason=end_turn`) parsed `STATUS_DONE`; after 90 metadata rows pushed the user text out of the 64 KB tail, the rescan was still `STATUS_DONE` with the identical terminal event and text, but `completion_id` changed and the consumer sent two pushes for one genuine completion. The stable-anchor guarantee therefore covers arbitrary metadata appends and window-boundary shifts, not only tiny appended rows. Display excerpts (`last_user_msg` wider-window backfill and friends) may keep using wider reads; identity inputs may not.
- **Same rule in every runtime adapter:** when fixing one adapter's id source, audit every runtime adapter for the same aggregate-mtime/size/metadata pattern and correct each in scope. Abnormal endings keep their own identity path (`STATUS_ABORTED` with retained error evidence); waiting, device preferences, and per-device receipt dedupe are consumer-side and unchanged.
- **Antigravity finality & window invariance:** Antigravity intermediate tool steps (`PLANNER_RESPONSE` with `tool_calls`) and mid-turn parking steps before non-daemon async tasks/subagents (`run_command` background tasks, `schedule` timers, `invoke_subagent`, `run_workflow`) are non-terminal (`STATUS_PENDING` with empty `completion_id`), and `thinking` is never emitted as assistant text or `tail_reply`. `STATUS_DONE` requires DB summary idle (`not CASCADE_RUN_STATUS_RUNNING` and `not not_fully_idle`), `open_tool_calls == 0`, empty non-daemon `pending_async`, and a terminal no-tool `PLANNER_RESPONSE` (`status == "DONE"`) whose own `content`/media supplies `tail_text` for `completion_id_for`. Mid-turn tool-result `ERROR`/`INVALID` rows remain `STATUS_PENDING`; `ERROR_MESSAGE` rows, non-tool abort statuses, and DB `killed` produce `STATUS_ABORTED`. An ordinary `USER_EXPLICIT` follow-up prompt does not clear earlier uncompleted `pending_async` tasks/subagents/timers across turns — only `<SYSTEM_MESSAGE>` delivery, explicit `manage_task`/`manage_subagents` cancel/kill (including `ConversationIds` lists and case-insensitive action names), or an aborted `USER_INPUT` settles them (`0.3.4`). Subagent/workflow async tracking extracts embedded JSON IDs (e.g. `Created the following subagent:\n{...}` `conversationId`) cleanly via `raw_decode` scanning, recognizes truthy string/bool `IsDaemon`, and skips background `Cron:` jobs (`0.3.15`). `scan_signature()` passes a `list[str]` covering `conversation_summaries.db` (+ `-wal`), `history.jsonl`, `presence/*.lock`, transcripts, and per-conversation `.db` (+ `-wal`) plus `live_pid_snapshot("agy")` to `stat_signature` (never a bare `str` path, which iterates characters and freezes cache invalidation).

## Cross-runtime model evolution contract

This contract governs additive refactoring of sessions, plain conversations, rich activity events, errors, and tool calls. It does not authorize changing the v1 JSON schemas or Corral/iOS wire behavior as the first step.

### Ownership and outcome semantics

- SessKit owns historical session identity and metadata, raw-format interpretation and incremental history reads for all seven runtimes, plus normalized conversation and activity evidence. Corral owns hosting, current process liveness, attention, and the phone-facing message/transport projection; it must not maintain a second raw-history parser.
- Historical outcome is separate from live phase. Keep the outcome distinction `done`, `pending`, `aborted`, and `unknown`; it describes history-tail evidence, not whether a process is currently running. Uncertain evidence must remain `unknown`, never default to success. Existing `status_tag` remains a compatibility projection during migration.
- A structured agent error is distinct from assistant-authored text. Its additive representation has `kind`, optional `code`, human-readable `message`, and `evidence`. `kind` identifies the broad failure class; `code` is populated only when native history provides one; `evidence` identifies the native record or explicit inference that supports the error. Do not manufacture native codes. Existing v1 text and status fields remain available and retain their current meanings for old consumers.
- Tool calls and results retain their correlation identifier when native history provides one. A result outcome is `ok`, `error`, or `unknown`; record whether that outcome is native or inferred. Missing or ambiguous evidence stays `unknown` and must not be silently represented as `ok`.
- A normalized activity event may carry `message_id` to identify one native message within a session. Events with the same `message_id` preserve the native part order. This identifier is not a cross-session identity. The Pi projection uses this grouping when one native message contains multiple parts.
- Loading distinguishes an available, valid empty history from history that is missing, unreadable, or unsupported. Preserve the legacy list-returning APIs as compatibility adapters while introducing any richer load result additively. Corral continues to soft-fail missing history to an empty conversation.

### Capability inventory and evidence boundary

The normalized model should be able to represent the union of capabilities encountered across runtimes: session create/resume/fork/compaction; message text, thinking, and media; tool calls/results, progress, and background work; structured questions, permission and plan approval, and MCP elicitation; child-agent work; turn/session outcomes and failures; and session metadata. This is a modeling inventory, not a claim that every runtime, version, host, or persisted format supports every capability.

Current documentation illustrates different surfaces: [Codex App Server](https://developers.openai.com/codex/app-server) documents `ThreadItem`, thread lifecycle/fork/compaction, runtime status, approvals, and elicitation; [Cursor CLI ACP](https://prod.cursor.com/docs/cli/acp) documents question, plan approval, todo, subagent, and permission requests; [Kimi sessions](https://github.com/MoonshotAI/kimi-code/blob/main/docs/en/guides/sessions.md) and [tools](https://github.com/MoonshotAI/kimi-code/blob/main/docs/en/reference/tools.md) cover persisted/resumable sessions, tool/media, and background work; [OpenCode v2 tools](https://opencode.ai/v2/docs/tools/) document questions, subagents, and background execution; [Pi session format](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/session-format.md) documents persisted message trees, branches, compaction, and metadata; [Claude tools reference](https://code.claude.com/docs/en/tools-reference) documents available tool and interaction surfaces, not the raw history schema. Apart from sources that explicitly describe persisted sessions (Kimi and Pi), these references do not establish raw-history formats; those mappings remain unverified. The sources are not a shared persistence contract. Adapters report only capabilities supported by observed native evidence; unobserved or unverified capabilities remain `unknown`, not `false`.

Stage G normalizes four of these behind capability flags (`subagent_linkage`, `usage_data`, `compaction_markers`, `message_origin`; Kimi deferred): `SessionRelation` via `session_relations()` (fork needs fork fields, bare parents stay `unknown`, Claude forward pointers yield `continuation`), per-message/turn `Usage` with native evidence only, `compaction` boundaries (standalone typed events only for never-projected rows; otherwise a `CompactionInfo` marker on the projected event), and `origin` (human/injected/system/unknown) on user-message events. v1 projection skips typed-only rows and renumbers densely, keeping bytes identical.

Each runtime exposes one adapter (`src/sesskit/adapters/`, `get_adapter` / `list_adapters`): `id`, `display_name`, frozen `Capabilities`, `scan`, `load_conversation`, `load_activity`, `load_events`, `open_reader`, and `signature`. Public entry points (`load_session_conversation`, `load_activity`, `load_events`, `RuntimeParser`, CLI) dispatch through the adapter registry only. Truthful declarations as implemented: incremental reading covers Pi (JSONL tree), Claude and Codex (JSONL byte offsets), plus Cursor and OpenCode (SQLite row cursors); typed activity covers all runtimes except Kimi (deferred); structured questions are normalized for Claude, Codex, Cursor, and OpenCode; native tool-result status holds for Pi, Claude, and OpenCode; explicit native turn markers drive outcome inference except on Cursor and Kimi (tail-role only); permission records, subagent linkage, and usage data are unexposed everywhere; the `include_errors` conversation flag is declared by every typed-activity runtime (loader support is Pi-first, widening with the activity-projection work).

### Structured interaction requests

The following are confirmed by current runtime documentation, not claims about what every installed version persists in native history:

- Claude documents `AskUserQuestion` as a multiple-choice request with an `Other`/notes path; questions remain open by default, while a configured timeout can close the dialog. [Tools reference](https://code.claude.com/docs/en/tools-reference)
- Codex App Server documents experimental `tool/requestUserInput` for user input, but the same mechanism can request approval for side-effecting MCP app calls with Accept/Decline/Cancel. It separately documents `item/permissions/requestApproval` and `mcpServer/elicitation/request` for form or URL elicitation. `serverRequest/resolved` may mean answered or cleared during turn cleanup, so the notification alone does not prove an answer. [App Server](https://developers.openai.com/codex/app-server)
- OpenCode v2 documents a `question` tool with grouped questions, multi-select, free-text answers, and dismissal as cancellation. Keep its permission action separate from question outcomes. [Tools](https://opencode.ai/v2/docs/tools/)
- Kimi documents `AskUserQuestion` with option selection, optional multi-select, free-form input, and background execution that returns a task id and later delivers the answer. [Tools reference](https://github.com/MoonshotAI/kimi-code/blob/main/docs/en/reference/tools.md)
- Cursor documents two distinct surfaces: CLI ACP `cursor/ask_question` is a blocking multiple-choice request with a `toolCallId`, grouped questions, and optional multi-select; the Agent overview describes asynchronous clarification while the agent continues other work. These are separate interaction paths, and the cited docs do not establish the native history format. [CLI ACP](https://prod.cursor.com/docs/cli/acp), [Agent overview](https://cursor.com/docs/agent/overview)
- Pi extensions can supply dialogs and custom UI; the example `question` tool records a selected/custom answer or cancellation. This is extension-provided behavior, not a guaranteed built-in request in every Pi session or host mode. [Extensions](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/extensions.md), [question example](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/examples/extensions/question.ts)

These facts motivate, but do not prove native persistence for, a normalized interaction model. Classify by request purpose and associated item/approval evidence, never by tool name or protocol method alone. Keep user questions, permission approvals, and MCP form/URL elicitation distinct; ordinary natural-language questions remain conversation text. Preserve a call id when present; represent grouped questions, option choices, free-text answers, and multi-select capability without flattening their structure. Track question resolution as `pending`, `answered`, `dismissed`, `expired`, or `unknown`, and retain asynchronous answers against the original request. A resolution/cleanup notice alone is not an answer. Use `pending` only when native evidence explicitly shows an unresolved request; a missing tool result alone is insufficient and must remain `unknown`. Until a runtime's native history shape is verified, mark its parse capability as unknown rather than inferring fields from its UI or protocol documentation.

### Current implementation and verified gaps

This is the implementation baseline, not the target contract above:

- Transcript v1 (`src/sesskit/transcript.py`) exposes only `user_message`, `assistant_message`, `thinking`, `tool_call`, and `tool_result`. `load_activity` (`src/sesskit/activity.py`) is the single raw-history interpretation source for the migrated runtimes (**Pi, Claude, and Codex**): it returns an `ActivitySnapshot` (`available`/`empty`/`unavailable`, never a bare `[]`), typed `ActivityEvent`s with native evidence and session-local `message_id` grouping, `ToolResultOutcome` with native-vs-inferred evidence (an evidence-free result stays `unknown` in the typed layer), structured `AgentError` on error-only turns alongside the legacy assistant text, a tail `SessionOutcome`, and `to_v1_dicts` projection. `load_events` for Pi/Claude/Codex is now generated from that snapshot (verified byte-identical to the retired duplicated parsers on 47/47 real Claude and 199/199 real Codex histories plus fixtures); the other three runtimes keep their dedicated transcript parsers and report `unsupported` from `load_activity`. Full-snapshot `ActivitySnapshot.cursor` stays `None` (never inferred from mtime); incremental reads use the separate `open_activity_reader` protocol below. `load_events` serialization is unchanged. The **Claude** branch normalizes `AskUserQuestion` inputs to grouped `InteractionRequest` questions (prompt/title/options/multi-select; free-text `Other` path per docs), answers link only for single-question calls with a non-error string result, resolution is `answered` only on such results (missing/failed results stay `unknown`, never `pending`), and the tail `SessionOutcome` mirrors the Claude `status_tag` rules (upstream system error with native `error.status` code, user interrupt, session-limit prefix, user-tail pending, assistant-tail done). Verified by fixtures plus v1 parity over recent real Claude histories (a re-scan found 12 `AskUserQuestion` calls across 6 of 47 sessions, all with results; multi-question and `multiSelect` variants present). Two evidence corrections landed after that baseline: (1) a missing `is_error` key on Claude tool results is **not** native success — real answered `AskUserQuestion` results omit the key entirely (11/12 sampled; only the rejected one sets `is_error: True`), so the typed layer records explicit booleans as `native`, empty outputs as `unknown`, and non-empty outputs via the text heuristic as `inferred` (v1 projection stays `"ok"`); (2) tool calls without matching results are not completion — Pi and Claude tails with unmatched calls report `unknown` instead of `done` (17/187 real Pi sessions move from list-level done to typed `unknown`; one pre-existing list-aborted/activity-done divergence on `3794e1f8` is unrelated and still open). Pure tool-call turns count as assistant-side tail so the outcome cannot fall back to an earlier user text.
- Claude mid-turn `attachment`/`queued_command` prompts are real user messages **only with explicit human evidence** (`origin.kind` in `human`/`user`, or `humanTurn: true`). Hook-injected `<task-notification>` blocks reuse the same channel — 18 with `origin.kind: task-notification`, 8 with no origin at all, versus 51 genuine human prompts — so a missing origin must never default to human, and the notification shape is excluded as defense in depth. `load_conversation`, `load_events`, and list tail state all share `queued_command_text`, so the rule applies once.
- The **Codex** branch mirrors `_parse_codex` emission (user/assistant dedup, reasoning, function/custom calls, heuristic outputs, `task_complete` fallback to error text) and the list tail rules (`turn_aborted`/`task_complete`+error → aborted with native code; user tail → pending; `task_complete`/assistant text → done; else unknown; unmatched calls in the terminal turn downgrade done → unknown). Tool outputs carry no native flag: empty → `unknown`, otherwise heuristic `inferred` (v1 values unchanged; switched after 199/199 real-history parity). `request_user_input(_async)` inputs normalize to grouped questions (sync items carry id/header/question/label-description options; async items carry title/plain-string options); only sync `{"answers": {...}}` outputs mark `answered` with per-id linkage — async `{"accepted":true}` is acceptance, not an answer, and stays `unknown` (verified: all 19 sampled async results are bare acceptance, the agent just keeps working). 200 real sessions: 126 done/done, 61 aborted/aborted, 4 list-done → typed-unknown (open calls, intended), 2 list-blank → typed-aborted (bounded 8 KB list tail missed the error).
- `classify_tool` in `src/sesskit/parsers/common.py` recognizes selected question tool names, and transcript v1 stores their input as generic tool-call data. It does not normalize question groups/options, resolution, async answer linkage, permission/plan approval, elicitation, progress/background work, child agents, or media. Also, `_Sink.add` currently defaults a missing tool-result status to `ok`; this does not preserve the contract's required `unknown` when outcome evidence is absent.
- `AgentError`, `ToolResultOutcome`, and `SessionOutcome` exist in `src/sesskit/models.py` and are consumed by `load_activity` for the migrated runtimes (Pi, Claude, Codex); kimi/cursor/opencode still go through transcript-only parsing without typed models. Existing session dictionaries, conversation lists, and v1 event dictionaries remain the active external interfaces.
- A bounded local sample on 2026-09-29 found native question/result pairs in Claude (7 calls across 4 of 47 sampled sessions), Codex (22 of 200; 4 `request_user_input`, 18 `request_user_input_async`), Cursor (5 of 200), and OpenCode (23 across 17 of 200; 3 results marked error). All sampled calls had result records. Cursor records exposed question/title/id/prompt/options; OpenCode records varied in `multiple`; both Codex sync and async question tool names are now recognized by `classify_tool` as `kind="question"` (verified against the same 22-call sample; v1 still carries the raw input without normalized groups/options/resolution). No real Kimi question sample was found. The Pi sample (186 sessions) had no confirmed user-facing structured question; singular `ask_parent` is not evidence of one. These bounded observations do not establish runtime-wide prevalence or absence, and finding no explicit approval call does not prove native history has no approval evidence.
- Stage C (2026-09-30) adds turns, the error taxonomy, and the typed event union additively: `Turn`/`TurnOutcome` derived per user-delimited span (`derive_turns` in `src/sesskit/turns.py`; mid-turn errors followed by clean content count as recovered, only terminal errors fail/interrupt a turn), closed `ErrorKind` classification from native codes/messages (`classify_error` in `src/sesskit/errors.py`; legacy `AgentError.kind` strings such as `provider`/`aborted`/`APIError` stay untouched, unclassifiable stays `unknown`), per-kind views (`UserMessage`/`AssistantMessage`/`Thinking`/`ToolCall`/`ToolResult`/`ErrorEvent`/`InteractionEvent` plus `as_typed`), and `ToolInvocation` pairing (native id, adjacency-inferred, or unknown) exposed as lazy `ActivitySnapshot.turns`/`invocations` with `turn_id` stamped via `with_turn_ids`. Real-history parity on 819 available snapshots: session outcome derived from the last turn agrees with the producer tail outcome on all Claude/Pi done+aborted tails except 1 Claude, 14 Codex, 25 OpenCode, and 11 Pi residuals (bare `turn_aborted`/`task_complete`-error markers and empty tail rows leave no event; unresolved-call scope is per-turn vs whole-history) plus 200 Cursor snapshots whose outcome is newly resolved from always-`unknown`. Error-kind distribution is dominated by Codex `quota_exhausted` (112), Pi `rate_limited` (459) / `provider_error` (1280, incl. mid-history retry bursts) / `quota_exhausted` (78), and OpenCode `user_interrupt` (76). Producer `turn_id` stamping and terminal-marker events are deferred to stage G; v1 output is unchanged.
- Research alignment + stage G remainder (2026-10-01): taxonomy extended (`policy_blocked`, `timeout`; `scope` tool/turn/session; native-only `http_status`; refusals/denials never errors), `TurnOutcome` now `completed`/`awaiting_input`/`interrupted`/`failed`/`rejected`/`in_progress`/`unknown` with verbatim `stop_reason` (bare trailing user → `in_progress`, never `awaiting_input`; legacy `pending` still accepted), invocation status now `proposed`/`succeeded`/`failed`/`denied`/`awaiting_approval`/`timed_out`/`unknown` plus separate `pairing`, interaction polarity (`approved`/`denied`/`declined`, `decided_by`, `is_secret`/`is_blocking`; `elicitation_form`/`elicitation_url`, legacy `elicitation` still accepted). Producers stamp native Codex turn ids (99.8% event coverage) and typed-only `lifecycle` terminal markers; Pi keeps verbatim `stopReason` and text-riding errors; Codex `verified_answer` rows link answers with `decided_by=human`. No local native evidence observed for Codex `ReviewDecision`, OpenCode permission replies / question rejections, or Claude `permission_denials` — those stay `unknown`/unmapped per the evidence rule. One shared `visibility.py` predicate now serves both conversation and v1 projections. Residual outcome disagreements on 820 available snapshots: 2 Claude (error-collapse ordering), 2 OpenCode (v1 flush-order artifact), 11 call-scope (10 Pi + 1 OpenCode; per-turn vs whole-history pairing, intended), 200 Cursor newly resolved from always-`unknown`; `sesskit verify --sample 50` passes with 0 parity failures and v1 byte-identical.

The ownership and capability sections describe the intended boundary; typed snapshot and v1-projection support currently covers Pi, Claude, Codex, Cursor, OpenCode, and Antigravity, with structured interaction normalization only where evidenced. Kimi remains unchanged by explicit scope decision. Incremental reading is implemented for Pi, Claude, Codex, Cursor, OpenCode, and Antigravity; only Kimi reports it as unsupported and consumers can fall back to snapshots.

### Typed activity and incremental reader API (additive)

These additive contracts do not change transcript v1 or require every runtime to supply every field:

- `ActivitySnapshot`: `state` is `available`, `empty`, `unavailable`, or `unsupported`; include `events`, a `SessionOutcome` (use `unknown` with unknown evidence when history gives no outcome), and optional opaque `cursor` and `generation`. `empty` means a supported, readable history with zero normalized events; `unavailable` means expected history could not be read; `unsupported` means this parser cannot interpret the format. `cursor` is only a resume position when that runtime provides a safe incremental boundary; `generation` identifies the source version when available. Never infer a cursor from a file timestamp alone. Keep `load_events(session) -> list[dict]` behavior and serialization unchanged as the v1 compatibility projection.
- Incremental reads use the separate `open_activity_reader(session, cursor=None)` API. A supported reader's `poll()` returns typed events, `reset`, a `generation`, and a new opaque cursor; unsupported runtimes report `unsupported` so consumers can fall back to `load_activity()`. `page(before=None, limit=...)` returns an older page of typed events, an opaque next `before` token, and `has_more`. The cursor and page token are JSON-safe, versioned, self-validating values; callers persist and return them without interpreting their contents. A reset means the returned events replace the previous generation, not append to it. This protocol is separate from `ActivitySnapshot.cursor`, which remains `None` for the full-snapshot `load_activity()` API.
- `ActivityEvent`: retain ordered `seq`, optional `ts` and session-local `message_id`, event `type`, and `Evidence`. For tool events preserve native tool name, call id, raw arguments/input, and raw output/result when present; attach optional `ToolResultOutcome` and `AgentError` independently of assistant-authored text. Keep these optional/raw fields additive so parsers do not fabricate structure or discard unfamiliar native payloads. A missing result status is `unknown`, never an implicit `ok`.
- Claude `thinking` events carry the same per-message native `Usage` as the assistant text on that API message; `usage.model` is the model that produced the block (an official `claude-*` id or a third-party id such as `deepseek-flash`). Consumers that decide whether to display thinking must gate on that evidence; SessKit supplies the model and does not make presentation policy. The v1 projection still omits usage, so v1 bytes are unchanged.
- `InteractionRequest`: optional on an event and independently typed, with `purpose`=`question`/`permission`/`plan_approval`/`elicitation`/`unknown`; optional request id and tool call id; ordered question groups/items with optional prompt, title, options, multi-select/free-text capability; optional answer records linked to their question; `resolution`=`pending`/`answered`/`dismissed`/`expired`/`unknown`; and evidence for purpose and resolution. Preserve native item/call linkage where present. Classify by request content and surrounding approval/item evidence, not a tool name or method alone: Codex `tool/requestUserInput` may be either user input or MCP side-effect approval, so absent discriminating evidence its purpose remains `unknown`. A missing tool result alone never makes resolution `pending`.

Each typed field that a runtime cannot provide stays absent or `unknown` with evidence; partial question structure and raw native payloads are valid. The Pi reader uses the file's native tree: it advances only when file identity, size, the saved boundary checksum, and the appended `parentId` chain continue from the known leaf. A no-change poll checks file metadata without reading or parsing history; incomplete trailing lines wait for a newline. A branch switch, truncation, replacement, or invalid cursor creates a new generation and returns only the reconstructed active branch. Incremental event `seq` values remain stable within a generation, and native entry IDs remain the `message_id` grouping key. Pi event normalization is shared with `load_activity()`; v1 event bytes stay unchanged. Kimi behavior is unchanged.

The Cursor and OpenCode readers use SQLite row cursors over read-only connections that keep WAL-visible tails (never `immutable=1`): the cursor holds an opaque versioned fingerprint (file identity plus WAL state plus a SQLite `data_version`), the last committed row position (`rowid` window for Cursor blobs; per-session `(time_created, id)` / `(seq, id)` ordering keys for OpenCode v1/v2), the boundary-row checksum plus event count, and compact interpreter aux state (pending tool results/calls, emitted call ids, open-turn tail flags, with bounded overflow) so a resumed reader continues the same row-sequence interpretation. A no-change poll stats the main file and its `-wal` sidecar only and never opens the database. An append poll reads only rows after the committed row position (plus a bounded recheck window over the trailing rows to catch in-place content updates via a cheap per-row length/checksum signature); it never re-reads or rebuilds the whole per-store/per-session window. Appends are accepted only when the fingerprint continues and the recheck window still matches the cached boundary; a vacuum, rowid reuse, checkpoint reshuffle that moves the boundary, in-place edit inside the recheck window that changes interpreted events, file replacement, or invalid cursor starts a new generation with a full bounded re-read whose events replace the prior generation — reset only on such evidence, never speculatively. Deltas feed the same row-sequence builders as `load_activity()` (no second interpreter) with carried state, so `seq` stays stable within a generation and `to_v1_dicts` parity holds; `page(before, limit)` walks the current generation backward with an opaque token, preserving call/result pairing across page edges. Local measurement after the change (2026-09-30, temp copies, counts only): largest Cursor store (134 MB, 952 JSON blobs → 1500 events) append poll ~0.7–0.8 ms fetching 1 row (was ~186 ms rebuilding 952 rows), no-change poll ~0.02 ms; largest OpenCode v2 session (396 rows → 1172 events) append ~1.0 ms fetching 1 row (was ~31 ms), largest v1 session (370 messages / 1353 parts → 855 events) append ~1.0 ms fetching 1 row, no-change ~0.05 ms stat-only. The Cursor reader additionally shares exactly the snapshot's `prompt_history.json` fallback through one code path (empty store rows fall back to prompts oldest-first, never appended to a non-empty store stream): its fingerprint also carries the prompt-file stat plus prompt event count and boundary, a no-change poll stats the prompt file alongside the main file and `-wal` sidecar, a prompt append extends the generation without reset, and store rows appearing later switch from fallback to store with a new generation.

The Claude and Codex readers use JSONL byte-offset cursors over the same row-sequence builders as `load_activity()` (no second interpreter). The cursor is opaque, versioned, and JSON-safe, carrying a content fingerprint (head checksum over a frozen prefix length plus device/inode identity, never inode alone), the committed byte offset of the next unread complete line, the boundary-line checksum, the materialized event total, and compact interpreter aux state (Claude: pending upstream error; Codex: open native turn; both: dedup tail hash, unresolved call ids with bounded overflow, outcome summary). A half-written trailing line is never consumed. A no-change poll stats the file only and parses nothing; a same-size newer-mtime poll re-verifies head plus boundary with two bounded reads before reporting no change. Truncation, replacement, fingerprint mismatch, or a corrupt/foreign/old cursor rebuilds with `reset=true` and a new generation, never continuing silently. Cold open builds the full interpretation in one pass but returns only a tail window (default last 200 events, caller-tunable), keeping the response bounded while `seq` stays snapshot-global: the window always equals the matching suffix of the snapshot with identical seq, content, and pairing. (Local measurement: the largest histories, 91 MB Codex / 63 MB Claude, are dominated by a few huge tool-output lines and parse in ~0.15 s into hundreds of events, so one full build per open is cheap while steady-state polls parse only appended bytes; parsed rows are freed after each build.) `page(before, limit)` slices the materialized generation with opaque `before` tokens, so backward pages reassembled always equal the full snapshot and pairing is global: a tool call and its result on different pages still pair by `call_id`, and the call event carries the resolved interaction wherever the result row has materialized. Reader outcome always equals the snapshot outcome function over the same materialized bytes, and turns derive identically. Two documented stream-vs-snapshot edges: a trailing upstream error (Claude) is emitted optimistically at poll end — if the agent later recovers with reply text the delivered stream keeps both while a later snapshot shows only the text; and linkage that arrives late (a result/usage/verified row after its call/message event was already delivered) enriches only the materialized list, never re-emitted polls — consumers join call/result by `call_id` exactly like the v1 pairing rule. The v1 projection of the materialized window is field-for-field compatible with `load_events`. Opening with a cursor validates the fingerprint without a full parse while the file is unchanged (full materialization is deferred to the next change or page); a grown file rebuilds with `reset=true` like the Pi reader. Kimi behavior is unchanged.

**JSONL rebuild transient buffers (unreleased).** Cold open, reset, and explicit materialization parse a JSONL history in fixed-size read batches (1 MiB) instead of loading the whole file into one `bytes` object and then materializing every split line and every parsed row at once. Each batch holds only its own read bytes, its complete lines, and its parsed rows, and feeds the shared `_ClaudeFeed` / `_CodexFeed` and outcome accumulator before the batch is dropped; the steady-state append path already consumed only appended bytes and keeps doing so. The committed contract is unchanged: a complete line still consumes exactly one 1-based line number even when it is malformed JSON or not an object (evidence `line:N` matches the snapshot), an incomplete trailing record is never consumed, the saved head/boundary checksums and committed offset/boundary line are computed from the same bytes as before, and events, `seq`, outcome, generation/reset and page pairing equal the previous implementation for the same bytes. The batch splitter reproduces `bytes.splitlines(keepends=True)` plus the old end-of-file hold-back rule exactly, including histories whose last record ends with `\r` or another non-`\n` line break recognized by `splitlines`. Pi keeps its native entry map, `parentId` tree and branch keys (append/branch semantics need them) but no longer keeps the whole-file bytes or all split lines during a cold rebuild; a file larger than the read batch is still fully interpreted, so this is a transient-buffer change, not a bounded native tail. Cursor and page-token formats, retained materialized events, and public reader APIs are unchanged; no second interpreter or dependency is introduced. Local measurement (2026-10-25, immutable 60.8/63.1/38.0 MiB Claude/Codex/Pi copies, cold open plus an 80-event page, `tracemalloc` started after imports): traced peak fell 195.7→36.3 MiB (Claude) and 238.4→54.8 MiB (Codex) while retained allocations stayed 29.8/47.7 MiB because the materialized events remain the contract; Pi's traced peak fell 125.4→63.9 MiB with its 41.2 MiB native entry tree retained. Cold-open CPU time also fell (median of three alternating runs: 0.251→0.195 s, 0.423→0.378 s, 0.096→0.077 s). Counts and timings only; fixture and probe measurements are not live-service memory.

### Compatibility and migration gates

Keep the current v1 schemas and Corral behavior working throughout the additive migration. Preserve bounded mobile tail/page behavior; do not change the iOS wire format in the first step. Root and packaged v1 schemas remain byte-identical unless a separately reviewed schema-version change is made.

Use this migration order, starting with Pi as the pilot runtime:

1. Integrate the typed outcome, error, and tool-result models already present (done for Pi, Claude, Codex; remaining runtimes follow the same additive pattern); design any load-state/cursor API additively without changing v1 serialization.
2. Adapt the six runtime parsers to those models while retaining native evidence and keeping plain conversation separate from rich activity; add structured interaction and incremental-load support only where native evidence supports it.
3. Add compatibility projections for existing session dictionaries, `ConversationMessage`, transcript v1, and Corral's existing wire behavior; migrate one consumer at a time only after parity is shown.
4. Consider a new external schema or iOS wire version only in a separate compatibility review after all current consumers are accounted for.

Before each migration slice is accepted, verify the six supported runtimes (`claude`, `codex`, `opencode`, `kimi`, `cursor`, `pi`) against these cases where native history permits: normal completion, pending user turn, aborted/error ending, unknown or incomplete tail, tool call/result success, tool call/result error, missing correlation or status evidence, valid empty history, and unavailable history. Assert that native evidence is distinguished from inference, the new typed model distinguishes structured errors from assistant-authored text while the legacy v1 projection remains unchanged, unknown never becomes success, legacy payloads remain equivalent, and Corral still soft-fails missing history and respects bounded mobile reads. Measure cold full-history load and warm incremental-tail load for each migrated runtime; preserve bounded tail/page reads and establish a per-runtime latency and memory baseline before extending the migration beyond the Pi pilot. For parser or load-wiring changes, also follow the live-runtime checks below.

Rollback is additive: disable the new typed-model adapter and return to the existing v1 projections while retaining source history. Do not roll back by deleting or rewriting history, silently changing v1 fields, or leaving Corral pointed at a partially migrated representation.

OpenTelemetry GenAI event conventions are a design influence for naming and separating evidence only ([agent spans](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/docs/gen-ai/gen-ai-agent-spans.md), [general events](https://opentelemetry.io/docs/specs/semconv/general/events/)). SessKit does not copy or adopt the telemetry schema; its models remain focused on durable native session history and compatibility with current consumers.

Release compatibility: `0.2.1` is the minimum artifact version for consumers relying on thinking-only Pi error lifecycle events and the added incremental readers. Installing the published `0.2.0` artifact does not provide those later fixes. Validation: 390 tests passed (1 skipped; 20 subtests), plus `verify --sample 20` passed for 100 local histories across Claude, Codex, OpenCode, Cursor and Pi with zero parity, reader or invariant failures. No local Kimi history was available; this check does not claim a fresh live Agent execution.

## Portable source-observation and fixture limits

Metadata-only no-change checks require an observable source-stamp change. On a
Linux ext4 validation host (2026-10-26), five consecutive same-size rewrites
returned identical nanosecond mtime/ctime values. A reader cannot detect those
rewrites from stat alone; a later visible stamp change or reopening/reloading is
needed. This is not a lossless filesystem event subscription. It preserves the
existing no-change fast path rather than promising detection without evidence.
Integration guidance must disclose this boundary. Follow-up: evaluate an explicit
opt-in periodic content recheck if a consumer needs same-stamp rewrite detection;
do not silently replace the metadata-only contract with unconditional reads.

Reader fixtures that exercise the *changed-stamp* fingerprint/recheck path must
explicitly advance their owned source's mtime after same-size writes; depending
on consecutive wall-clock ticks made Linux tests nondeterministic. Keep the same
reset, event-content, pairing, and bounded-read assertions. OpenCode row-fingerprint/cache
fixtures control their source revisions while hashing real SQLite rows:
read-only SQLite opens were observed to change the WAL's ctime during the first
fingerprint, making the documented unstable-source fallback legitimate. A
separate native-stamp test exercises actual main/WAL metadata changes; cache-hit,
concurrent-change rejection, and fallback assertions remain intact.
A live-history test with existing but empty history directories is unverified
(skipped), not a product failure or a pass; scan errors must still fail.

## Verification (mandatory when changing parsers or load wiring)

Unit regressions must use deterministic native-history fixtures rather than requiring a particular compaction, relation or origin distribution in a developer's recent sessions. Keep the same semantic assertions and real loader path. The separate `sesskit verify` gate and exact-file live checks below remain required; a fixture pass is never real-history evidence.

Exact native regression fixtures must be resolved with `refresh_session` by id,
not searched only within a recent top-N list: an older but readable success/error
fixture is still valid after newer sessions arrive. Process-snapshot comparisons
must bracket the snapshot and compare stable PIDs; processes started after a
snapshot cannot establish that it omitted a process. Replacement fixtures create
the replacement while the old inode still exists, rather than relying on unlink /
recreate to defeat inode reuse or coarse filesystem clocks. Concurrent interpreter
checks use separate pytest `--basetemp` directories to avoid shared cleanup races.

Single-file helper checkout tests assert actual file selection, not one Git
version\'s exit code: Git 2.34 may accept a cone-mode file argument while selecting
sibling files, whereas newer Git rejects it. The maintained workflow uses
`--no-cone`; its regression must prove both helper execution and sibling exclusion
([Git directory-only cone contract](https://git-scm.com/docs/git-sparse-checkout#_internals_cone_pattern_set)).
Initialize the requested cone mode explicitly on older Git rather than relying on
`set` to change configuration. Source archives include the publishing helper and
workflow referenced by their shipped tests; wheels continue to ship only the
library, CLI and schemas.

### Conformance verifier contract

`sesskit verify` is an internal-consistency check across SessKit's own views, not an independent semantic oracle for what an agent said or whether its outcome is correct. Keep the v1 envelope and event schema unchanged; additive report fields are compatible.

- A scan, conversation load, activity/event load, supported reader, or applicable reader probe error is a verification failure and must prevent `passed: true`. Do not turn exceptions into empty successful views or hide `load_failed` / `unavailable` counts. An actually absent runtime history is a skipped/unverified sample, distinct from a failed read of history the scan claims exists. A scan yielding no samples is explicitly unverified/skipped, never a verified pass.
- Kimi's lack of typed activity and incremental-reader support is an expected capability boundary. Its legacy conversation and v1 event checks remain applicable and must run; the unsupported typed/reader paths are not failures. For runtimes that declare support, an unavailable snapshot or failed reader is a failure.
- Compare normalized events by their complete content, not only sequence and type: include text, timestamps, message/turn and tool-call correlation, tool names and raw input/output, result status/evidence, structured question and answer linkage, errors, and outcome. A cold incremental-reader result may be either the exact full snapshot or an exact suffix window with the same global sequence numbers. Reassembled pages must equal the full snapshot, including all normalized fields and outcome. Do not accept renumbered or content-altered events.
- Conversation/event consistency must catch missing and empty role projections even when either side has no matching rows. Respect the shared intentional-visibility rules: only content intentionally hidden from one projection is excluded; an empty opposite view is not itself proof that all content was intentionally hidden.
- For typed-activity runtimes, compare conversation turns to the exact ordered `(role, text)` projection selected by the shared visibility predicate; do not accept arbitrary substring matches, duplicates, omissions, or reordering. Kimi remains on its legacy reader, which groups assistant text chunks within a user-delimited span with `\n\n`; its v1 comparison must preserve that documented grouping rather than invent typed support.
- Independent reads can observe live history changing. Use stable source evidence to compare views, or report the comparison as inconclusive; an inconclusive comparison cannot support `passed: true`. Do not turn a changing source into a false failure or treat it as a pass. Verification must never write to live history.
- Reader-probe exceptions and failed probe checks are failures when that probe is applicable. A probe that cannot be run because its source history is absent is unverified/skipped, not passed. Reports remain content- and path-free.
- `sesskit verify --sample N` accepts nonnegative limits: `0` performs no scan and reports the selected runtimes as unverified; a negative value is a usage error. Never coerce zero to the default sample or to one session.

Unit tests that **mock** `load_conversation` can stay green while the real registry wiring is broken. After any change to parsers, registry adapters, transcript parsing, status inference, or CLI show/export/share:

1. Run the fixture wiring tests (`tests/test_registry_load.py`) — they must exercise the **real** adapter, not a session-dict stub that hides path wiring.
2. Run the shared conformance suite (`tests/test_conformance.py`) — every runtime adapter passes the same invariants on synthetic fixtures (seq order, tool pairing, evidence, unknown-stays-unknown, v1 parity, conversation consistency; Kimi on v1/load paths only).
3. On a machine with local history, run `sesskit verify` (options `--runtime` repeatable, `--sample N`, `--json`) as the required real-history consistency gate instead of ad-hoc scripts. It reports load success/failure counts, typed-vs-v1 parity, invariant violations, event-type/evidence/outcome distributions, median/p95 timings for scan, snapshot load, and incremental reader open/poll, plus per-runtime largest-history reader timings (cold open, no-change poll, backward page, append poll with append-vs-snapshot-suffix parity on a temp copy — never mutating history) — counts and timings only, never content or paths. Scan/load/event/reader/probe failures prevent `passed: true`; runtimes with no samples are explicitly unverified/skipped and also prevent an overall pass. Kimi's unsupported typed activity and reader paths are expected; its legacy checks still run. Parity is internal consistency, not an independent semantic oracle.
   - `load_session_conversation` / registry load succeeds (no `TypeError` from passing a dict as a path).
   - Roles are only `user` / `assistant`; no empty text; no literal `"None"`.
   - Strong system / injection markers must not appear in plain user turns (e.g. `system reminder`, `<system`, `task-notification`, `<ide_opened_file`, `<agent_skills>`, `<mcp_file_system>`, `<function_calls>`).
   - Every plain user text appears in `load_events` `user_message` texts (allow substring match when share splits more finely).
4. **Fine-grained live runtime checks (required for SessKit maintenance, not optional polish):**
   - Prefer **fresh one-shot prompts** per installed runtime (install the CLI if missing; skip only when policy forbids install — e.g. removed Claude Code — or when auth/quota truly blocks, and record the skip).
   - For each runtime, verify **at least one success path** and, when reproducible, **one abnormal path** (usage limit, rate limit, forced error). Compare **native history** → SessKit `status_tag` / `last_agent_msg` / `load_events` on the **exact** session path (do not trust “matched N of scan window” without path/id equality).
   - Official docs / web search inform expected native fields; they do **not** replace a live run on this machine.
   - Hooks / notify / SSE are Corral integration concerns; SessKit verification still owns correct **parse of whatever landed on disk** after those runs.
5. If Corral consumes the same change: confirm Corral’s `sesskit_bridge` path and SessKit registry path return the **same** `(role, text)` sequences for the sampled sessions.
6. Do not claim “data correctness OK” from fixture-only runs when real history is available. Do not claim “abnormal endings OK” without a live failure sample (or a checked-in fixture cloned from one).
7. **No armchair modeling.** Every parser or inference change must be confronted with that runtime's real history files before merge: report sampled session counts, event-type totals, and the exact evidence behind each new rule (e.g. all 11 answered Claude questions omit `is_error`; hook `<task-notification>` reuses the `queued_command` channel with non-human or missing origin). When replacing a parser with a projection of the new model, prove byte-identical output on real histories first (47/47 Claude files on 2026-09-29), then delete the old code — never the reverse. Missing native evidence (a flag, an origin, a result) must stay `unknown`/excluded, never default to the convenient reading. Skipped live runs must name the blocker: on 2026-09-29 fresh one-shot probes were blocked by Claude session limit (`You've hit your session limit`) and Pi insufficient credits (`BAD_REQUEST`), so the changed runtimes were verified by real-history parity plus fixtures instead; codex/cursor/opencode/kimi parsers were untouched and covered by 20-session real-history conversation/event sampling each (kimi: zero local sessions, unverifiable).

<!-- 该文档整理/压缩于 2026-09-29 -->


## Claude assistant API failure records (2026-10-20)

Claude Code 2.1.304 can persist a terminal API failure as an assistant record
with `isApiErrorMessage: true`, `error: authentication_failed` and
`apiErrorStatus: 401`, rather than a system error record. This is positive
native failure evidence. Listing status and typed session/turn outcomes must be
aborted, structured error HTTP/category evidence retained, and transcript error
text preserved. Default plain chat hides error-only turns unless requested. A
synthetic error's `<synthetic>` model is not an observed inference model. Ordinary
assistant prose mentioning an API error without the native flag stays ordinary
reply content; later genuine user/assistant content supersedes an earlier error.
The same rules apply to snapshot and incremental reads.

Evidence: exact fresh native history from a failed 401 request, not a guessed
text match. Historical success paths and native system-error handling remain
covered. No private service endpoint or downstream product policy is introduced.

The same native fields are independently reported in the upstream project's
[authentication failure issue](https://github.com/anthropics/claude-code/issues/70958).
This is an observed native-file format, not a vendor stability guarantee.


The live-history gate also exposed a verifier mismatch after native Codex
question-reply envelopes were retained as typed evidence. Plain chat intentionally
projects those envelopes to readable answers. Conformance compares that documented
readable projection, preserving ordered and exact text checks; it must not
require raw envelope bytes in plain chat or suppress the user-coverage invariant.


The 0.2.15 distribution migrates the legacy license table to the SPDX `MIT`
expression and explicit LICENSE file using Setuptools 77+, which supports this
metadata. This removes build-time license deprecation diagnostics without
changing runtime dependencies or suppressing warnings.


Verification for this native-error slice: 559 tests and 25 subtests passed; Ruff
passed. The maintained five-active-runtime gate checked 25 exact native histories
with zero load, parity, reader or invariant failures after correcting the Codex
readable-answer verifier. The newly captured 401 file independently yielded
list `STATUS_ABORTED`, snapshot `aborted`, turn `failed`, native HTTP 401 and no
synthetic usage model. Existing success histories for the other runtimes passed
the same gate. Fresh successful Claude inference was blocked by quota on one
host and invalid saved credentials on another; this is not claimed as a success.

## Session model and reasoning effort (`load_session_model`, 2026-12-02)

`sesskit.load_session_model(session)` returns a frozen `SessionModelInfo` with native `model`, `reasoning_level` and optional `provider`, `model_record_id` and `reasoning_record_id`. For Pi, the model is the active branch's explicit selection when recorded; otherwise it is the latest assistant model. These fields do not prove that a provider later accepted a request.

- Only native records populate these fields; absent or synthetic (`<synthetic>`) values stay `None` and are never estimated or fabricated.
- **Pi selection and provider:** Pi's `model_change` and assistant messages can carry both provider and model ID. Distinct providers may expose the same model ID, so consumers cannot establish which selection was recorded from the model ID alone. Preserve the model ID and expose the native provider separately when present; missing provider remains unknown. Expose the native model/thinking change record IDs when present so consumers can distinguish a newly applied selection from an unrelated append. Select only the active branch, and prefer its explicit selection over the physical model in a later assistant response (virtual models can resolve to another provider). A native change record confirms a persisted selection, not that a later inference request succeeded.
- **Real-history verification prerequisite:** an assistant API-error record can contain synthetic, zeroed usage. It must not satisfy the successful-message usage coverage threshold. When a local sample contains only errors and no eligible successful assistant messages, report the coverage as unverified; do not count synthetic usage or infer successful inference. Adapter signature delegation must be tested against one controlled scanner result: independently sampling a live history twice can legitimately yield different signatures as an agent writes.
- **Antigravity conformance boundary (2026-12-03):** a 10-session sample and the unchanged parent reported one `unknown_stays_unknown` violation for an unmatched tool call before later user and assistant turns. Antigravity's native row tracker explicitly resets its foreground call sets on each non-system `USER_INPUT` with content; conformance must use that same boundary for Antigravity when turn IDs are absent. An unmatched call after the latest such boundary still prevents `done`; system messages do not reset it. Synthetic regressions cover stale and terminal-turn calls plus system inputs; a fresh 10-session Antigravity parity check passed after this correction. Claude's local sample had no eligible sessions, so its real-history acceptance was unverified.
- Per-runtime native sources:
  - **Claude**: latest non-synthetic assistant `message.model` and native effort/thinking-level field when recorded.
  - **Codex**: latest `turn_context.payload.model` and `turn_context.payload.effort` (or `reasoning_effort`).
  - **OpenCode**: latest assistant row `modelID` (or `model.modelID`) and `variant` / `reasoning` level from SQLite (`message` / `session_message`).
  - **Pi**: active-branch `model_change` (including provider and record ID), with assistant `message.model` as a fallback, and `thinking_level_change` (`thinkingLevel` and record ID).
  - **Cursor**: latest native blob/transcript model attribution (`modelName` / `model`); `reasoning_level` stays `None` unless natively recorded.
  - **Antigravity**: latest native model attribution (`model_name_from_user_input` / `activity_antigravity`); `reasoning_level` stays `None` when already embedded in the model label or absent.
- Unreadable or missing history returns `SessionModelInfo(None, None)` without raising; list scans stay unaffected.
