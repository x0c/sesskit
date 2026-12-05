# Rust core migration

Status: adopted direction, 2026-11-07. Implementation and release acceptance
are tracked below; an unchecked step is not a delivered capability.

## Decision and boundaries

> **Superseded direction (2026-12-04):** The original selective-acceleration scope below was superseded by the owner's decision to rewrite SessKit completely in Rust (`sesskit-core` + standalone `sesskit` CLI binary) and ultimately retire the Python implementation. See [Full Rust rewrite and Python retirement](#full-rust-rewrite-and-python-retirement-adopted-2026-12-04) for the active roadmap; the historical v0.3.0–v0.3.1 acceptance records below remain intact.

Gradually replace performance-critical SessKit internals with one reusable Rust
core. Extend the existing `crates/sesskit-stats` implementation rather than
starting another runtime parser in a consumer. Keep the public Python API,
normalized models, JSON envelopes, schemas, read-only history access and native
error/completion evidence compatible. The owner requested an implementation,
verification and a new release, not merely this plan.

Rust is not an end in itself. Select migrations using measured end-to-end
benefit and semantic parity, including cold process startup and installed
behavior. The existing statistics speedup combines implementation language,
less decoding, time-window pruning and concurrency; it is not an isolated
language benchmark. Python remains the differential reference during migration,
not a permanently independent second implementation after parity is established.

Native-extension rules are owned by the [shared Python standard](~/Codes/_standards/python.md#原生扩展rust--pyo3): reduce substantial native input to a
small result, release the interpreter during native work, provide a disable
switch and Python fallback, and ship prebuilt supported-platform wheels plus
source. Do not build a complete intermediate Rust JSON tree merely to recreate
that entire tree as Python dictionaries.

## Delivery stages

1. **Inventory and baseline.** Identify shared expensive paths and their
   existing contracts. Record immutable inputs, environment, end-to-end timing,
   output parity and ownership of pre-existing uncommitted changes.
2. **First replacement.** Migrate only a bounded, measured hot path with compact
   results. Reuse existing native code where its semantics match. The installed
   default path must actually use the accepted Rust implementation; an unused
   helper or a new API alone does not count as replacing the Python path.
3. **Compatibility gates.** Test native-enabled and forced-Python execution,
   invalid/truncated histories, branch ordering, error evidence, concurrent
   writes and unavailable native support. Preserve unsupported cases explicitly
   rather than weakening the public contract to fit the existing stats engine.
4. **Release and installation.** Publish versioned artifacts built only from
   the accepted committed tree, install from a verified download outside the
   checkout, then exercise the public API and CLI. Preserve unrelated working
   edits and do not include them in release artifacts.
5. **Later migration.** Expand runtime coverage and move remaining full
   conversation/activity/usage/incremental interpretation only after
   equivalent evidence exists. Keep Python compatibility wrappers; avoid a
   flag-day rewrite or a second consumer-owned parser.

## First-release scope

The first release replaces full JSON decoding on compact listing projections:

- OpenCode v2 list records: retain only user/assistant text, native finish/error,
  idle outcome and synthetic-goal evidence; do not decode tool inputs, outputs or
  encrypted reasoning into Python objects.
- Claude/Codex bounded excerpt backfill, and Codex activity-clock backfill: retain
  the fields consumed by the existing Python helpers, without widening the
  separate status/completion tail.
- A PyO3 bridge uses the same Rust library as the existing statistics engine.
  Streaming Serde visitors discard unneeded values; selected leaf values retain
  their raw JSON representation. Python still owns all runtime-specific
  interpretation and public models. No history-writing or additional cache is
  introduced.
- Native support is selected automatically when installed and can be disabled
  with `SESSKIT_NATIVE=0`. Missing native support or an unsupported JSON encoding
  uses the existing Python path. No model/account data is sent elsewhere.
- Ship supported-platform native wheels, a pure-Python compatibility wheel and
  source from the same accepted commit. Default installation must select a
  native wheel where available; the compatibility wheel is not advertised as
  accelerated.

Baseline on the current checkout: 1,084 Python tests and 50 subtests passed,
with one existing skip; both native unit tests passed without warnings. A
profiled uncached 100-per-runtime scan took 15.0 s with about 148,000 JSON loads
(3.9 s cumulative decoding); OpenCode v2 list construction was the largest
visible parse path. These are profiling observations, not promised speedups;
frozen-source and installed-path comparisons are still required.

Full six-runtime interpretation, new host policy and unrelated dirty working-tree
features are excluded. Later stages can migrate the remaining work only after
the first replacement's measured gain and compatibility gates pass.

## Measured replacement

A frozen read-only SQLite backup was used for paired OpenCode v2 list-builder
runs (100 sessions, identical full normalized-record hashes). Python took
1.491 s on the first run and 0.726 s warm; native took 0.365 and 0.372 s.
The warm comparison is about 2x for this replaced construction path, not a
claim that all session discovery is now twice as fast. A separate full
1,000-session scan produced identical normalized-record hashes in both modes;
its process/liveness and SQL overhead remain and no overall speedup is claimed.

A 100 MB synthetic tool-heavy projection dropped from 0.099–0.109 s to
0.016–0.017 s after eliminating a repeated JSON scan and borrowing immutable
Python strings while holding strong references across interpreter detachment.
Synthetic throughput is supplementary evidence, not a real-history acceptance
substitute.

## Second replacement (delivered in v0.3.1)

Profiling the published v0.3.0 native path on 100 sessions per runtime took
10.34 s versus 13.09 s with native disabled. OpenCode remained the largest
path: SQLite row transfer and about 82,000 small Python JSON decodes remained
after the first projection. These are cProfile observations on the live sample,
not a promised whole-scan speedup.

The second bounded replacement moves OpenCode v2 batch listing reads into the
existing Rust core:

- Reuse the statistics engine's read-only SQLite connection and mmap setup,
  not its time-window pruning or usage accounting. A prepared per-session
  query reuses the session/seq index; a measured giant `IN (...)` query sorted
  large message bodies into a temporary B-tree and was rejected.
- Reduce each session inside Rust to first/last user text, goal candidates,
  the last non-empty assistant text content, the terminal status tail, error-
  bearing assistant rows, the last assistant anchor and native byte size.
  Tool inputs, tool outputs and encrypted reasoning are not returned to Python.
- Feed that compact record into the existing Python status, error, goal,
  excerpt and public-model helpers. Memo versions and the forced-Python path
  remain in place. A native open/query/encoding failure falls back to the
  existing Python SQL path; it is never an empty successful scan.
- Acceptance requires exact native/Python normalized-record parity on frozen
  real databases, targeted malformed/Unicode/error/status fixtures, concurrent-
  write behavior, unchanged single-session loading, native and fallback suites,
  and a measured comparison on the same installed artifact. No second-release
  claim is made until those gates and downloaded-install acceptance finish.

## Build and installation

- Python 3.10+, Rust 1.88+ for source builds; prebuilt wheels require no compiler.
  Keep both Cargo and Maturin `strip = false`: rustc 1.95's LLVM objcopy produced
  a misaligned Mach-O string pool on macOS 27, and Maturin 1.14's `strip=true`
  delegates to the same rustc option. Larger working wheels are preferable to
  stripped binaries that cannot be loaded; installed `dlopen` is the acceptance
  gate ([rust-lang/rust#157750](https://github.com/rust-lang/rust/issues/157750)).
- Keep the Python binding manifest at repository-root `Cargo.toml`, with its
  Rust source under `crates/sesskit-python/src/`. A nested manifest selected
  implicitly produced a spurious missing-root-manifest diagnostic during sdist
  creation; selecting it explicitly lost the root Python project. Source
  distribution rebuild is an acceptance gate, not just archive membership.
  Internal `TASKBOARD.md` and local `build/` copies are excluded explicitly and
  rejected by the release builder. The CI toolchain installs Clippy explicitly;
  a minimal Rust profile alone does not provide that required diagnostic.
- Native/source backend: Maturin. `scripts/build_release.py --out <directory>
  --pure --sdist` builds the local native wheel, an explicit setuptools-built
  compatibility wheel and the source distribution. Build release artifacts
  from the accepted committed-source archive, not unrelated working edits.
- **The universal2 wheel needs rustup's toolchain (2026-11-15).** A `cargo` /
  `rustc` installed by a system package manager can shadow rustup and cannot see
  the `x86_64-apple-darwin` standard library, so
  `maturin build --target universal2-apple-darwin` fails with
  `error[E0463]: can't find crate for 'core'`. Check
  `rustup target list --installed`, then build with rustup's toolchain first on
  `PATH`; when that is unavailable, publish the wheel the local build actually
  produced and state the covered platforms instead of assuming universal2.
- **Version sync and the local release asset set (2026-11-15).** Besides
  `pyproject.toml`, `src/sesskit/__init__.py`, `README.md`, `README.zh-CN.md`,
  `docs/INTEGRATION_GUIDE.md` and `tests/test_examples.py`, the version also
  lives in `Cargo.toml`, the root `Cargo.lock` (`sesskit-python`) and `uv.lock`.
  `scripts/build_release.py --out dist --pure --sdist` builds the wheels and the
  sdist from the clean archive, `--index-only` rewrites `wheels.html` after a
  wheel built to another `--out` is swapped in, and a GitHub release also carries
  `SHA256SUMS` (the three artifacts) and `source-commit.txt`. When the checkout
  carries another agent's uncommitted work, make the release commit in an
  isolated clone of `HEAD` and push from there; the working checkout stays behind
  and needs a later pull.
- Linux cross-builds use the same command with `--target <triple> --zig` and
  a manylinux_2_17 floor; no local container runtime is needed.
- `.github/workflows/native-wheels.yml` builds and runs installed-wheel tests
  on native macOS/Linux ARM64 and x86_64 runners, at Python 3.10 and 3.15.
  The manual ref is checked out exactly; artifacts include source identity and
  checksums. This is a verification/build helper, not a hidden auto-publisher.
- Use the release's `expanded_assets/v<version>` page for pip `--find-links`,
  not the generated `wheels.html` asset. GitHub returned that asset as
  `application/octet-stream` even after an explicit `text/html` upload, while
  `expanded_assets` returned HTML and pip selected the expected native wheel.
  The generated HTML remains a human-readable asset index. `--no-index` keeps
  installation on the exact GitHub release; pip chooses a compatible native
  wheel, with a universal Python fallback. Existing consumers can still use
  the fixed `py3-none-any` wheel directly, without native acceleration.
  PyPI availability is unchanged.

Reference implementation inspected before coding: Serde's
[`IgnoredAny` visitor](https://github.com/serde-rs/serde/blob/master/serde_core/src/de/ignored_any.rs)
and [discarding-data example](https://serde.rs/ignored-any.html), plus PyO3's
[`word-count` detachment example](https://github.com/PyO3/pyo3/blob/main/examples/word-count/src/lib.rs).
Reuse the streaming visitor/skip and borrowed-data detachment patterns, not
runtime-specific parsing or the reference's word-count behavior. Packaging uses
Maturin's [mixed-project layout](https://www.maturin.rs/project_layout.html).
Runner labels follow the [official hosted-runner table](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).
New workflow action pins were checked at their exact commits for `node24`.

## Acceptance record

- [x] Bounded implementation scope and baseline recorded.
- [x] Native/Python differential tests and complete diagnostics inspected:
  the exact installed release candidate passed 1,109 tests + 42 subtests
  native-enabled and 1,078 tests + 42 subtests with native disabled (32
  native-specific skips and one existing environment skip); Ruff and native
  Clippy/tests are clean.
- [x] Real-history public wiring checked: installed-artifact `sesskit verify
  --sample 30` passed 153/153 session loads and 150 applicable event/reader
  comparisons (three expected unsupported Kimi typed-activity projections).
  Exact installed-artifact native/Python comparisons passed for 12 sessions:
  success and abnormal histories for Claude, Codex, OpenCode, plus Pi success
  and failure, and unchanged Cursor/Kimi wiring. Kimi's native assistant-text
  mapping remains unverified rather than inferred from a substring; it is not
  used as evidence for the new profiles. One new Codex success probe passed;
  Claude controller exited before a history id was available, and OpenCode's
  controller timed out. No fresh success is claimed for those two runtimes;
  their exact persisted success/abnormal histories passed instead.
- [x] Measured improvement on the actual replaced public path, as recorded
  above with frozen sources and identical normalized outputs.
- [x] Migration source isolated, committed and pushed on `main` as `1e0a5ce`;
  unrelated working-tree changes were left outside the commit.
- [x] Supported-platform artifacts and source distribution verified. The
  four-runner `native-wheels` run `42383574777` passed on macOS/Linux ARM64
  and x86_64, including installed-wheel Python 3.10/3.15 tests. Local exact-
  source native/compatibility installs and an sdist rebuild/install passed;
  downloaded CI artifacts matched their source identity and SHA-256 records.
- [x] `v0.3.0` tag and GitHub release published from `c2cca43`. The published
  pure wheel and sdist passed digest/metadata checks and clean installation.
  A fresh environment installed the native macOS wheel through the public
  `expanded_assets` route, then passed `describe`, 153 real-history loads and
  150 applicable consistency checks with no failures.

PyPI remains unpublished: tag run `42448604453` built successfully but its
optional publish job stopped at the external Trusted Publisher prerequisite
(`invalid-publisher`); no files reached PyPI. This does not alter the verified
GitHub release installation route.

## Second-release acceptance

- [x] Frozen-source parity: 796 candidate sessions had identical compact facts;
  a separate 1,000-session public scan produced byte-identical normalized
  records in native and forced-Python modes.
- [x] Working-tree native/fallback suites: 1,127 passed + 1 skipped and 1,094
  passed + 34 skipped, each with 50 subtests. Rust has 12 passing tests and
  clean Clippy; targeted scan/memo/refresh/native integration has 93 passes.
- [x] Exact live OpenCode success and quota-abnormal sessions preserved full
  list records, `status_tag`, `last_agent_msg`, events and conversation in both
  modes. The abnormal path retained its error-bearing assistant event.
- [x] Paired measurement on the exact installed artifact: alternating complete
  1,000-session scans took 1.63–1.64 s native versus 3.83–4.09 s with native
  disabled, with byte-identical public records. Independent cold-process
  timings varied under local build load; no fixed cold-start speedup is claimed.
- [x] Exact committed-source native/fallback suites, four-platform CI, sdist
  rebuild and native `dlopen` acceptance. Local exact-artifact gates passed:
  1,111 native and 1,078 fallback tests + 42 subtests each, an isolated warning-
  free native rerun, sdist rebuild/install, Python 3.10/3.15 imports, and 153
  real-history loads in each mode. CI run `42452147599` passed all four runners;
  its complete log and downloaded artifact hashes were inspected.
- [x] `v0.3.1` GitHub release published from `10c4742`. All downloaded assets
  matched `SHA256SUMS`; the pure wheel passed clean installation, and a fresh
  environment selected the native macOS wheel through `expanded_assets`, then
  passed `describe`, 153 real-history loads and 150 applicable consistency
  checks with no failures or inconclusive reads.

Native statistics interpretation and existing parity evidence remain owned by
[NATIVE_STATS_ENGINE_DESIGN.md](NATIVE_STATS_ENGINE_DESIGN.md); session compatibility
and runtime acceptance remain owned by [CONTRACT.md](CONTRACT.md).

## Third replacement (cross-runtime `loop_count`)

Add `loop_count: int | None` (model-decision iteration count) across all six active
runtimes (`claude`, `codex`, `opencode`, `pi`, `antigravity`, `cursor`) using the shared
Rust core and PyO3 bindings, with exact `SESSKIT_NATIVE=0` Python fallback parity:

- **`crates/sesskit-stats/src/loops.rs`**: streaming/Serde `IgnoredAny` counters for
  `claude`, `codex`, `pi`, `antigravity`, and `cursor` (`store.db` WAL-visible `mode=ro`
  connection, never `immutable=1`). Non-JSON-object/malformed/trailing-partial lines
  are skipped identically to Python; rows containing non-standard Python JSON tokens
  (`NaN`, `Infinity`, lone surrogates) fall back per file to the Python decoder.
  `count_many` runs files/stores in parallel via `rayon`.
- **`crates/sesskit-stats/src/opencode_list.rs`**: adds `loop_count` directly to
  `SessionAggregate` inside the existing single-batch OpenCode v2 SQLite query.
  OpenCode v1 computes the matching `loop_count` subquery in `_SCAN_SELECT` / `_SESSION_SQL`.
- **`crates/sesskit-python/src/lib.rs`**: exposes `count_loops_many(items)` releasing
  the GIL via `py.detach` and bumps `PROTOCOL_VERSION` to `2` so older native binaries
  without `loop_count` fall back cleanly to Python.
- **Listing & cache wiring**: `scan_sessions` in `claude`, `codex`, and `cursor`
  filters to the surviving `<= limit` sessions first and calls `count_loops_many` in one
  parallel batch for uncached entries before writing to `session_cache` (records missing
  `loop_count` or carrying pre-`loop-v1` versions reparse automatically). `refresh_session`
  populates the exact same `loop_count`. `pi` and `antigravity` reuse their already-parsed
  in-memory rows on the Python listing path while sharing exact parity with Rust `loops.rs`
  and `SessionStats.loop_count` (`--full`).

## Full Rust rewrite and Python retirement (adopted 2026-12-04)

Owner direction (2026-12-04): advance SessKit from selective native acceleration to a complete Rust rewrite whose ultimate goal is retiring the Python implementation and runtime dependency (`src/sesskit/`, `pyproject.toml`, `crates/sesskit-python`).

### Target workspace layout

During transition, the repository root `Cargo.toml` acts as both the Cargo workspace manifest and the `sesskit-python` package manifest so existing Maturin/CI/wheel builds stay green until cutover:

- `crates/sesskit-core`: pure-Rust library crate owning normalized models, JSON envelopes, exit codes, safe atomic output paths, time-bound parsing, L2 cache, runtime registry, and all 7 runtime parsers (`claude`, `codex`, `opencode`, `pi`, `antigravity`, `cursor`, `kimi`), plus activity/transcript, usage, performance, stats, skills, and streaming engines.
- `crates/sesskit-cli`: standalone `sesskit` native binary (`clap`-based CLI) matching the existing 14-subcommand surface (`list`, `search`, `show`, `export`, `usage`, `performance`, `stats`, `skills`, `share`, `stream`, `verify`, `version`, `upgrade`, `describe`) and JSON envelopes/exit codes.
- `crates/sesskit-stats`: existing multi-core windowed stats & streaming primitives; gradually consolidated into or re-exported by `sesskit-core` without breaking existing `sesskit-stats` callers.
- `crates/sesskit-python`: transitional PyO3 bridge kept only while Python remains the differential oracle; deleted at final cutover.

### Incremental milestones and parity gates

1. **M1 — Workspace, `sesskit-core` foundation, `sesskit-cli` binary & parity harness:**
   - Establish root Cargo workspace (`sesskit-core`, `sesskit-cli`, `sesskit-stats`, root `sesskit-python`).
   - Implement core envelope/exit-code/error contract, time-bound parser, atomic write safety, and `sesskit-core` stats/interval math (`active_intervals`, `clip_interval_to_window`, `union_seconds`, `summarize_session`, `rollup_projects`).
   - Ship the standalone `sesskit` Rust binary with `version`, `describe`, and `stats` (backed by native `sesskit-stats` collection + parity-checked `sesskit.stats/v1` ledger output), verified by an automated black-box CLI parity harness against Python `sesskit`.
2. **M2 — Runtime parsers & core snapshot commands (`list`, `search`, `show`, `export`):**
   - Port all 7 runtime parsers (`claude`, `codex`, `opencode`, `pi`, `antigravity`, `cursor`, `kimi`) and L2 session cache into `sesskit-core`.
   - Gate each runtime on differential parity against the 78 Python test files plus real-history live verification (`status_tag`, `last_agent_msg`, `load_events`, abnormal endings).
3. **M3 — Typed activity, turns, model evidence, skills & verification (`share`, `skills`, `verify`):**
   - Port unified transcript/activity projection, turn boundaries, model selection evidence, skill invocation normalization, and `verify` conformance checks.
4. **M4 — Usage, performance, streaming & self-upgrade (`usage`, `performance`, `stream`, `upgrade`):**
   - Port native usage/cost, performance/throughput adapters, read-only JSONL streaming with history degradation, and native binary self-upgrade.
5. **M5 — Python retirement & standalone release cutover:**
   - Replace `pip`/wheel distribution with standalone prebuilt Rust binaries (macOS ARM64/x86_64, Linux ARM64/x86_64, Windows) via GitHub Releases / Homebrew / `cargo`.
   - Remove `src/sesskit/`, `pyproject.toml`, `crates/sesskit-python`, and convert root `Cargo.toml` into a pure virtual workspace.

### Non-negotiable invariants during rewrite

- Keep existing Python tests, Maturin native wheel builds, and `cargo test --locked --manifest-path crates/sesskit-stats/Cargo.toml` passing at every milestone until M5.
- Every migrated command must pass black-box JSON envelope, exit code, and error-path parity against the Python CLI before being marked complete.
- Never silently drop abnormal endings or map error-bearing completion markers to `STATUS_DONE`.

### Rewrite progress and parity nuances (verified 2026-12-04)

- [x] **M1 (`654ce09`)**: Root `Cargo.toml` upgraded to a mixed root-package + Cargo workspace (`sesskit-core`, `sesskit-cli`, `sesskit-stats`, root `sesskit-python`); removed redundant `crates/sesskit-stats/Cargo.lock`; implemented `envelope`, `timeutil`, `paths`, `stats`, `describe` and standalone `sesskit` binary (`version`, `describe`, `stats`), plus black-box parity suite `tests/test_rust_cli_parity.py`.
- [x] **M2 (`c148f9e`, `7c25e96`)**: Ported all 7 runtime parsers (`claude`, `codex`, `opencode`, `kimi`, `cursor`, `pi`, `antigravity`) and `list`, `search`, `show`, `export` to `sesskit-core` and `sesskit-cli`. Release cold `list` across all 7 runtimes (101 sessions, no L2 cache) measured 0.969 s.
- [x] **M3 (`8f1082a`)**: Implemented `share` (`sesskit.transcript/v1`), `skills` (`sesskit.skills/v1`), and `verify` in `sesskit-core` and `sesskit-cli`. Verified 37 Rust tests, 0 Clippy warnings (`--workspace --all-targets -- -D warnings`), 17/17 black-box parity tests, and live release `verify --sample 10` (51 sessions, 15,564 events, 63 skills, 0 failures in 1.608 s).
- [x] **M4 (`775067e`)**: Implemented `usage` (`sesskit.usage/v1`), `performance` (`sesskit.performance/v1`), `stream` (`sesskit.message-stream/v1` bare JSONL observer with `--once`, budgets, and cursor resume), and native `upgrade` (`--dry-run` / `--offline`). All 14/14 CLI commands now run natively in Rust (`sesskit-cli`) with 0 Clippy warnings and 18/18 black-box parity tests passing.
- [x] **M5 (2026-12-04)**: Converted repository-root `Cargo.toml` into a pure-Rust virtual workspace (`sesskit-core`, `sesskit-cli`, `sesskit-stats`), removed `src/sesskit/`, `crates/sesskit-python/`, `pyproject.toml`, `uv.lock`, `MANIFEST.in`, legacy Python `tests/`, `examples/`, `scripts/`, and PyPI/wheel workflows; ported end-to-end 14-command CLI tests to `crates/sesskit-cli/tests/cli_integration.rs`; added `.github/workflows/rust-release.yml` for 4-platform standalone binary builds and installed the native `sesskit` binary to `~/.local/bin/sesskit`.

Key format/parity rules confirmed against live histories during M2–M3:

- **OpenCode v2 `session_message`**: User rows carry text directly in `data.text`, while assistant rows carry structured blocks in `data.content`; reading only `parts`/`content` silently drops v2 user messages.
- **Codex `show` error filtering**: `event_msg.task_complete` `payload.error` is excluded from default `show` output and surfaced only with `--include-errors` (matching Python's adapter layer); `turn_aborted`/`error` events stay out of plain conversation output.
- **Antigravity status**: A `PLANNER_RESPONSE` row containing non-empty `tool_calls` indicates an active tool turn (`pending`), not a final reply (`done`).
- **Kimi Code v1.5**: Sessions live under `~/.kimi-code/sessions/<workspace_id>/<session_id>/agents/main/wire.jsonl` with metadata in `<session_dir>/state.json` and flat event types (`turn.prompt`, `context.append_message`, `turn.ended`), alongside legacy `~/.kimi/sessions/.../wire.jsonl`.

### Cutover repair and acceptance

The native CLI must protect runtime history independently of output selection,
retain terminal and tool evidence, account for the selected native usage records,
respect the complete JSONL byte budget, and reset a cursor when its source is
replaced. Empty runtime samples are unverified. Explicit IDs may use a direct
lookup if it preserves missing-cwd and ambiguity behavior; unqualified and
prefix references retain bounded discovery. Listing projections may skip tool
output, but complete transcript and usage readers must retain their evidence.
Test once against deterministic cases and again against the previously released
reader on stable real histories before treating source cutover as release-ready.

The `0.3.20` source build repairs the two confirmed history-overwrite routes,
Codex error-only events, OpenCode/Cursor tool pairs, Antigravity companion
errors, selected usage accounting, bounded history stream writes, and cursor
reset on source replacement. It restores evidence-based liveness for matching
open histories on macOS/Linux and for Pi process-start claims. Codex exact IDs
avoid wide discovery; Codex/Claude history follow remembers a byte boundary
and reads a validated suffix, and the other families skip unchanged snapshots.
The native verifier marks absent samples unverified and compares ordered plain
text against events with a stability check. It does not yet replace the prior
full typed-activity/reader parity gate. On macOS ARM64, the installed build
passed the overwrite, quota-event, usage-selector, byte-budget, and reset
reproductions. Format, strict Clippy, the release build, and 46 Rust tests passed.
The installed `verify --sample 10` read 51 histories across six runtimes with
zero projection failures; Claude had no sample and was marked unverified.

An alternating follow-up benchmark of the previous Rust install and the repair
build measured a full Codex ID at `--limit 200` at 1.81 s / 581 MiB before and
19 ms / 6 MiB after on the same reference, returning one message in both.
A 501-row cross-runtime scan used less CPU (19.22 s to 12.23 s in one run), but
its latency still exceeded the published Python build in that comparison.
The listing results differ in membership and fields, so this is a workload
comparison, not exact parity or a language-only benchmark.

The source build remains distinct from the published Python wheel. Native
host-feed ingestion, complete typed activity and paging parity, and usage
provider/subdivision metadata require further ports. Keep those consumers on
the last published compatible interface while comparing the native output;
passing format, lint, and Rust smoke tests is not a substitute for that check.

### Consumer cutover gates

The [Rust implementation boundary](ABSTRACTION_REDESIGN.md#rust-implementation-boundary)
owns the shared reader design, its first Pi slice and the SQLite/append-source
acceptance sequence. These gates govern dependency handoff, not the shape of
the core API.

The owner approved full downstream cutover followed by retirement of the
Python implementation. Ship the native CLI preview without changing the
Python default release while consumers still need its interfaces. Archive the
Python source and artifacts at the immutable `v0.3.19` tag/release; keep
existing compatible pins until their owners can verify a native replacement.

| Consumer contract | Migration gate |
|---|---|
| Rust statistics crate | Pin the exact reviewed release source and compare normalized card/report values on the same histories, accounting for only deliberate wall-clock fields. |
| CLI listings and transcript intake | Preserve the first real user prompt, history identity, errors, session relationships where used, and transcript origin. A last-message excerpt cannot stand in for first-prompt provenance. |
| Typed session control and rich history | Expose ordered typed activity, native turn outcomes and completion identity, terminal errors, refresh/signatures, message/tool correlation, interaction requests, and page/resume consistency; compare through the installed consumer path. |
| Host-supplied live observations | Consume native feed frames, preserve partial/final event identity, and degrade to historical reads without losing evidence or treating unknown outcomes as complete. |
| Packaging | Verify the immutable native artifact or locked source revision from independent installation paths. Inspect the installed dependency graph, including extras and transitive pins. Remove Python wheel dependencies and legacy setup routes only after the consumer's default path and fixtures pass. |

A read-only integration has passed its fresh-install and default-path gates
with native list/transcript intake and no Python SessKit installed. A separate
bounded sampling integration uses native message and relation evidence and
passes with Python site packages disabled. Its optional execution controller
still installs the archived wheel through a history extra; the sampler result
does not close that transitive packaging gate.

`share` and `stream` v1 cover parts of these contracts. They do not provide the
Python activity/turn/reader interfaces or the host feed normalizer. Preserve
those dependencies rather than synthesizing sequence or terminal evidence in
consumers. See [maintenance](MAINTENANCE.md#python-source-archive) for the
archive and [the published preview](https://github.com/x0c/sesskit/releases/tag/v0.3.20)
for the opt-in native build.

#### Installed-consumer conversation gate

Treat the installed host's plain conversation reader as a separate acceptance
slice. Compare ordered `(role, text)` against the same stable file or SQLite
history and full runtime ID. In a five-session-per-runtime smoke sample,
Codex and Antigravity matched all five; Pi matched three, Cursor one, and
OpenCode resolved only one of five and differed on its text. Claude had no
local samples. The mismatches block a generic replacement of the host reader.

A host holding a trusted history pointer must be able to read that exact
runtime, full ID and path without re-listing sessions or reapplying a cwd or
resume quota. Missing/unreadable history stays an explicit error. The
[source-build read-history route](LISTING_CLI_EXPORT_KNOWLEDGE_BASE.md#read-a-known-history-directly)
separates scan membership gaps from conversation projection gaps: the initial
direct comparison reached all five OpenCode histories, four of which matched.
After restoring Pi skill commands and Cursor's native user-query filtering,
23 of 25 comparisons matched in the installed-host smoke test. The two
remaining differences were Pi's grouping of two assistant items into one and
a one-character OpenCode text difference. The installed Python adapter
projects plain messages from typed activity for both runtimes; comparing
against its legacy parser functions alone would miss this distinction.
The [shared Pi and OpenCode decoders](ABSTRACTION_REDESIGN.md#rust-implementation-boundary)
then closed both text differences: all 25 ordered plain conversations matched
in the installed-host smoke test. The Rust verifier separately passed 51 real
histories across six runtimes; that checks Rust conversation-to-transcript
coverage, not host equivalence. These plain comparisons do not cover typed
activity, completion notifications, or native feeds. Verify the consumer's
actual call path before changing its default.

### Native CLI performance follow-up

Profile the public entry points on the installed baseline before optimizing.
For each targeted operation, compare fresh processes against the same inputs
and report wall time, CPU time, peak RSS, and the output or its digest. Keep
provider/network wait separate from clocked local work. Large histories, WAL
visibility, and the distinction between preview, plain text, and rich events
must survive the performance changes. Preserve output order, file-write
atomicity, and bounded stream output. A faster result that drops evidence or
changes the selected workload does not pass the performance gate.

The follow-up sampled all 14 command entry points in 27 scenarios on macOS
ARM64. The reference was the previous installed Rust binary (`17c051f`), not
Python. Three alternating fresh processes per binary used warm filesystem
caches, fixed statistics time bounds, identical command arguments, and the same
session references. `xcprof` CPU traces on the expensive cases pointed to
Codex listing and full-history stats, JSON string scanning, Cursor reference
resolution, and cloning/encoding large tool results. The 1.36 s online upgrade
check spent about 20 ms in client CPU; the network path was left unchanged.

| Scenario | Baseline | Repaired |
|---|---:|---:|
| List, 100 per runtime | 3.19 s / 498 MiB | 1.86 s / 346 MiB |
| Search, deep miss | 1.55 s | 1.08 s |
| Export to file | 1.37 s | 1.03 s |
| Skills summary | 1.57 s | 1.14 s |
| Verify, 10 per runtime | 1.39 s | 1.03 s |
| Stats, seven days | 264 ms | 208 ms |
| Stats, all available history | 4.10 s / 989 MiB | 3.33 s / 679 MiB |
| Show, exact Cursor reference | 465 ms / 308 MiB | 33 ms / 10 MiB |
| Share, large Codex transcript (~42 MB JSON) | 351 ms / 201 MiB | 313 ms / 122 MiB |
| Usage, Pi records | 188 ms | 129 ms |
| Performance, OpenCode records | 79 ms | 59 ms |
| Stream, bounded Codex snapshot | 289 ms / 161 MiB | 216 ms / 122 MiB |

The working changes skip loop counts when the response does not expose them,
resolve exact Cursor IDs directly, decode only the fields visible to the
operation, and bound conversation fan-out while preserving the input order.
OpenCode stats borrow message bytes from SQLite and keep only compact usage
observations for sequence sorting. Snapshot JSON uses [Serde's writer
interface](https://docs.serde.rs/serde_json/ser/fn.to_writer.html) with buffering;
file output retains `fsync` and atomic rename. Stream event encoding stops at
the remaining byte budget instead of allocating a complete rejected line.

The fixed 31-session fixture preserved content and membership for all tested
snapshot routes; list/search/export already varied between baseline processes
when native timestamps tied, so those comparisons normalize only equal-key
ordering. The previous binary's stream cursor resumed with the same JSONL
records; an unchanged one-second follow remained at 20 ms CPU. The verified
all-history live stats result was also identical. Deep search used 12 MiB more
peak RSS in this comparison, a trade-off of overlapping bounded reads.
`describe`, `version`, offline `upgrade`, and short Kimi timing were around
10–13 ms and showed no material difference. Local formatting, strict Clippy,
release compilation, and all 49 Rust tests passed.

### M5 acceptance review (2026-12-04)

Source retirement and a local native install are complete. Production cutover
is gated on compatibility and distribution. The review compared source
`2cdd786` with the digest-verified public `v0.3.19` native-accelerated Python
wheel. Both report `0.3.19`; the corresponding GitHub release contains wheels
and a source archive, not standalone executables. The [four-platform workflow
for `2cdd786`](https://github.com/x0c/sesskit/actions/runs/47294653282) failed
at Clippy on every runner. The aarch64 macOS release build and 40 workspace
tests passed locally; strict Clippy and `cargo fmt --all --check` failed.

Cutover blockers and regression cases:

- **Protect history independently of selection.** In an isolated home, `export`
  with a time filter that excludes a native history still overwrites that file
  when it is `--out`. `show` can similarly overwrite another session's history.
  Both behaviors predate the rewrite. Check output against runtime-owned
  histories before writing, regardless of runtime, filters, limits, or aliases.
- **Restore abnormal and rich event evidence.** A Codex `task_complete` with a
  quota error is correctly aborted with the proper list excerpt, but `share`
  drops its error-only assistant event. On one completed OpenCode session in a
  read-only SQLite backup, `share` dropped from 565 to 56 events; the 56 plain
  messages were still present. A stable Cursor sample dropped from 316 to 17
  events. A zero-sample Claude run of `verify` reports a pass; the implementation
  checks sequence numbering but does not compare semantic content or incremental
  readers. Restore the [conformance gate](CONTRACT.md#conformance-verifier-contract)
  before using its output as compatibility evidence. All Rust parsers set
  `live: false` and `pid: null`, leaving `list --live` empty; four Pi sessions
  in the paired listing had liveness and PIDs in the prior version.
- **Restore usage and stream semantics.** A Pi fixture with 1,500 tokens returns
  that same amount for a nonexistent `--message-id`; `--detail records` emits
  per-model totals instead of usage records. A stream with a 16 KiB budget
  writes about 33 KiB and reports completion. Resuming after rewriting history
  at the same event position emits no reset because generation and cursor carry
  no source identity. Use the existing schemas and the published wheel as
  independent contract checks, including native-feed input and error cases.

Performance baseline on an 8-core Apple Silicon Mac (warm filesystem, fresh
process per command, alternating binaries): `--version` took 127 ms with Python
and 16 ms with Rust; live `list --limit 100` took 5.32 s and 8.02 s respectively
with both reporting 501 rows, but different normalized output. Peak RSS was
337 MiB and 589 MiB. These are user-path costs, not a same-output language
benchmark. Rust `show` of the same Codex reference rose from 90 ms / 194 MiB at
`--limit 1` to 1.68 s / 619 MiB at `--limit 200` with the same message count.
Resolve qualified exact IDs before scanning and preserve ambiguity rules for
prefixes. CPU sampling attributes about half of all-list cycle weight to the
Codex scan, about 71% of the OpenCode-only sample to JSON deserialization, and
about 37% of the Pi-only sample to loop counting after entries were already
parsed. Reuse the compact OpenCode listing and JSONL projection code in
`sesskit-stats`, skip large tool payloads with [Serde's discarded-data
pattern](https://serde.rs/ignored-any.html), and derive loop counts in the same
pass where rules allow. Reduce candidate and decoded-byte work before tuning
parallelism; lowering Rayon to two threads reduced memory but increased latency
on the same Rust listing workload. In a fixed Codex fixture (40 files, 2 MiB of
tool output each), the same ten projected IDs, statuses, and excerpts took
137–142 ms with Python and 24–26 ms with Rust. An idle two-second stream over
one session at a 100 ms poll interval took 0.17 s CPU in Python and 0.28 s
in Rust; Rust reloads the full snapshot after the initial poll. Restore a
cheap unchanged-source check and append-only reads with reset on replacement.
Keep paired frozen-input and real-history measurements separate; neither the
small fixture's speed nor matching counts certify full compatibility.

### Downstream cutover, Claude model fix & CI split (2026-12-04)

- **Full downstream consumer cutover:** All primary downstream consumers (`Corral`, `AgentSessionControl`, `corral-knowme`, `homebrew-tap`) were migrated off the Python `sesskit` package to the native Rust `sesskit` CLI binary (`v0.3.20` installed at `~/.local/bin/sesskit`). The local `~/.local/bin/corral` pipx venv was switched to the migrated `Corral` and `AgentSessionControl` checkouts with legacy Python `sesskit` (`0.3.19`) removed; `import sesskit` raises `ImportError`, while live `corral list`/`show`/`share`/`context`/`diagnose`, `SessionStore(20).refresh()` (81 sessions across 7 runtimes), `RichReader`/`open_activity_reader`/`derive_turns`/`load_session_model`/`attention_signals`, and OpenCode `RichReader.read_earlier` passed with zero errors across all 5 active local runtimes (`codex`, `cursor`, `kimi`, `opencode`, `pi`; `claude` and `antigravity` had zero local samples). Consumer repo changes are currently local and uncommitted pending release packaging.
- **Claude usage model preservation (`a7a2faf`):** Fixed `claude_usage` in `crates/sesskit-core/src/activity/runtimes.rs` so `model` metadata is retained even when the token `usage` object is absent. Verified locally with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` (0 warnings), `cargo test --workspace --all-features --locked` (64/64 passed), and `sesskit verify --sample 5` (21/21 loaded, 13,281 events, 0 failures; `claude`/`antigravity` unverified with 0 local samples).
- **CI vs. Release workflow split (`a7a2faf`):** Split fast push/PR CI into `.github/workflows/ci.yml` (`paths-ignore` for docs/Markdown, `cancel-in-progress: true`, `Swatinem/rust-cache@v2`, `timeout-minutes: 15`, `lint` on `ubuntu-24.04` + `test` on `ubuntu-24.04`/`macos-15`), narrowed `.github/workflows/rust-release.yml` to `v*` tags and `workflow_dispatch` with `Swatinem/rust-cache@v2` and `timeout-minutes: 25`, added `rust-toolchain.toml` (`stable`, `minimal`, `rustfmt`, `clippy`), and added `.githooks/pre-push` (`core.hooksPath .githooks`) mirroring the CI gate locally. Pushed `a7a2faf` to `main`; online GitHub Actions run status for `a7a2faf` remains unverified from tool output due to expired local `gh` token.

### Persistent `SessionMetaCache` across all six runtimes (`97a4bd7`, 2026-12-05)

- **SQLite metadata cache (`crates/sesskit-core/src/parsers/cache.rs`):** Added `SessionMetaCache` (`~/.cache/sesskit/session-list-v1.sqlite`, WAL mode, `SESSKIT_CACHE=0` opt-out) across all six runtime parsers (`antigravity`, `claude`, `codex`, `cursor`, `opencode`, `pi`), deferring live `cwd_exists`, `display_time`, `cwd_display`, and title overlays to `finalize_session()`.
- **Cursor WAL stamp split (`crates/sesskit-core/src/parsers/cursor.rs`):** List-level `chat_stamp()` continues to omit `store.db-wal` per `docs/CONTRACT.md`, while `loop_count=true` queries use a separate `chat_loop_stamp()` that folds in `store.db-wal` `(mtime, size)` so uncheckpointed WAL appends invalidate cached `loop_count` values without violating the list-level signature contract.
- **Verification & rollout:** `cargo test --workspace` (65 passed), `cargo clippy --workspace --all-targets` (0 warnings), pushed `97a4bd7` to `origin/main`, installed `--release` binary to `~/.local/bin/sesskit`, and updated downstream pins (`AgentSessionControl@cf5b63d`, `Corral/cli@6ba0d73`, `AgentFlex@d17ca03`, `corral-knowme@5f132f2`). Cross-repo Rust cutover invariants are promoted to `~/.config/agentsync/docs/AGENT_SESSION_INTEGRATION_GUIDE.md`.

