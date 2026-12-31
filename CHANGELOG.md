# Changelog

## 0.6.8

- Split oversized modules and test files so every maintained Rust file stays
  within the 450-line `source_layout` gate.

## 0.6.7

- Satisfy Rust 1.100 `clippy::chunks_exact_to_as_chunks` in
  `src/release_auth.rs` so GitHub CI and release builds pass.

## 0.6.6

- Upgrade `slurm_doctor` with actionable agent diagnostics (no extra RPCs):
  top-level `healthy`/`status`/`summary`/`version`/`capabilities`, per-cluster
  `latency_ms`, `active_jobs` (state counts, pending reasons, partitions),
  `recent_1h` accounting outcomes, `capacity` (partitions, default/drained,
  node states, CPU breakdown, GRES), real daemon error details, separate
  `config_notes` vs real probe failures, and structured `insights`.

## 0.6.5

- Fix orphaned/duplicate `auto-monitor` daemons and zombie reaping; add RAII
  `SessionGuard` on workspace open; use dynamic `#{session_name}` in global
  tmux bindings; clean up failed detail-pane splits and close detail panes on
  auto-close; add per-session reconcile locking and incremental tiling.
- Fix popup corruption on cancel decline, sanitize warnings/errors and search
  query formatting, fix Unicode-width truncation, allow manual refresh while
  paused in details view, and surface picker refresh/cancel errors.
- Fix accounting cache key mismatch (`recent-v2-`/`archive-v2-`), scope
  `ssh_retry` to SSH transport errors (exit 255), reap daemon children, stop
  caching query error replies, prevent force-refresh stampedes, use unique temp
  file names, preserve larger cached log windows, and validate identity in
  `final_details`.
- Make `slurm_wait_job` unbounded by default (no 40s cap) and exit immediately
  on `completion`, `state_change`, `log_change`, `target_state`, or
  `log_pattern` with cooperative cancellation and a dedicated `wait_work` pool;
  fix literal `\\n` catalog generation hash, default partition `*` handling, and
  `bank`/`setup` resource cleanup.

## 0.6.4

- Forward job pending reason when spawning tmux follower panes via `--reason`.
- Fix pending job metadata resolution on accounting-enabled clusters: bypass
  `sacct` for pending jobs and query live `scontrol` metadata so pending reason
  tags (`Resources`, `Priority`, `Rate Limit`, etc.) are always rendered.

## 0.6.3

- Include categorized pending reason in log follower wait messages:
  e.g. `[cispa] job 3241528 is pending (Resources); waiting for its log file…`
  (Resources, Priority, Rate Limit, Quota Limit, Dependency, etc.).

## 0.6.2

- Fix `sstat` live process metrics sampling: remove unsupported `AllocTRES`
  field from the `sstat` format specification so queries succeed on Slurm 22+.

## 0.6.1

- Fix GPU count and model extraction in details view when Slurm clusters omit
  GRES from `AllocTRES`/`ReqTRES`: fall back to `TresPerNode`, `TresPerJob`, `Gres`,
  and colon-delimited GRES syntax (`gres/gpu:1`, `gres/gpu:a40:1`, `gpu:a100:2`).
- Fix non-stdout and interactive monitor exit: closing the monitor pane now marks
  the job opened instead of blacklisting it into `dismissed`, keeping active
  and blocked jobs visible in the picker list.

## 0.6.0

- Replace the `PENDING` label in the list-view STATE column with the
  categorized pending reason (Resources, Rate Limit, Quota Limit, Dependency,
  Held, etc.). Falls back to `PENDING` only when no reason is available.
- Installer downloads the release public key from the release channel instead
  of embedding it; reinstates the one-line `curl | bash` install command.

## 0.5.0

- Add state filter toggling in the list view (`f` key) cycling through
  `ALL` → `RUNNING` → `PENDING` → `FAILED` → `COMPLETED` with header indicator badges.
- Surface categorized pending reasons in job listings and detailed reason explanations
  in the monitor/details frame for blocked or waiting jobs (Resources, Rate Limit,
  Quota Limit, Dependency, License, Bad Constraints, etc.).

## 0.4.0

- Add an interactive action toast system in the picker interface with 1.5-second
  expiring notices for selection toggles (`Space`), bulk selection (`v`), clearing (`c`),
  cluster cycling (`Tab` / `Shift-Tab`), group expanding/collapsing (`→` / `←`),
  scheduler refresh (`r`), search clearing (`Esc`), and auto-add toggles (`A`).
- Implement adaptive keylines in the picker header that dynamically scale with terminal
  width to progressively surface `i details`, `s submit`, `d dismiss`, and navigation controls.
- Add multi-selection action hints to the footer (`(Enter open · c clear)`) and tmux
  workspace shortcut hints to interactive allocation frames (`Ctrl-b i details · Ctrl-b z zoom`).
- Preserve carriage returns (`\r`) and raw terminal ANSI escape sequences in `filter_log`,
  preventing progress bars (`tqdm`, Hugging Face, PyTorch, spinners) from printing
  repeated newlines and staircasing in followed log panes.
- Persist the `[W WARN ON / OFF]` log warning toggle across panel transitions and workspace
  sessions via the tracking ledger on disk.
- Classify interactive interpreters and debuggers (`python`, `ipython`, `julia`, `node`, `R`,
  `gdb`, `cuda-gdb`, `matlab`, etc.) across arbitrary virtualenv, conda, system, and custom
  paths as interactive, placing them in the blocked listing (`b` toggle).
- Distinguish unschedulable dead dependencies (`DependencyNeverSatisfied`) from actionable
  pending jobs (`Priority`, `Resources`, `Dependency`, `QOS`, `ReqNodeNotAvail`, `BeginTime`),
  keeping actionable jobs immediately visible in the default live queue.
- Optimize tmux workspace lifecycle and reconcile operations with batched commands and
  zero-flicker cursor-home in-place rendering.

## 0.3.2
- Fix Slurm job array task identity validation when `scontrol` returns the master
  JobId alongside `ArrayJobId` and `ArrayTaskId`, resolving "scontrol response job ID
  does not match" errors on sub-jobs.
- Classify non-shell interactive allocations (Python, IPython, Julia, Node, R,
  debuggers, etc.) as interactive, correctly placing them in the blocked listing.
- Switch tmux workspace `set-clipboard` to `on` so mouse/copy-mode selections are
  stored in tmux paste buffers (`prefix + ]`) in addition to OSC-52 forwarding.

## 0.3.1

- Add live inline resource usage sparklines (CPU, Memory, GPU) to `Ctrl-b i`
  compact pane and full `slurm-log details` views.
- Compute interval delta CPU efficiency between poll samples for responsive
  instantaneous activity metrics.
- Make `--clusters` argument injection strictly opt-in via explicit controller
  configuration, preventing multi-cluster database errors on standalone and
  differently named local/remote clusters.

## 0.2.4

- Bind remote scheduler operations and mutation results to the configured
  controller, and reject array-wide cancellation through bare master IDs.
- Enforce fresh owner/controller authorization and descriptor-confined log
  and bank access across MCP, daemon, details, and subscription paths.
- Bound MCP frames, concurrent blocking work, command lifetimes, release
  downloads, and archive extraction.
- Authenticate releases with a signed canonical manifest and an immutable
  Ed25519 public key before downloading, extracting, or executing artifacts.
- Split verification, signing, and publishing into separately privileged
  GitHub jobs with protected environment secrets and pinned tooling.

## 0.2.3

- Make long-lived MCP connections discover newly configured sbatch banks and
  added, removed, or changed scripts inside existing nested bank directories.
- Include script and warning counts in the `slurm_list_scripts` text fallback.

## 0.2.2

- Keep verbose picker warnings on one terminal row so they cannot auto-wrap
  the footer and scroll the header off-screen.
- Preserve the actionable blocked-job status ahead of truncated warning text.

## 0.2.1

- Keep completed jobs dismissed on the first attempt by reloading the current
  private state ledger for daemon replies instead of replaying cached state.

## 0.2.0

- Add the client-neutral `slurm-log mcp` stdio server with structured tools,
  resources, templates, subscriptions, and guided client setup.
- Add bounded, generation-aware job-log reads, search, deterministic diagnosis,
  and a shared private-daemon LRU cache.
- Add digest-bound two-phase bank submission, exact name-bound cancellation,
  and private rotating MCP mutation audit records.
- Preserve the existing configuration format, CLI/TUI behavior, daemon wire
  request ordering, caches, lifecycle flow, and installation layout.

## 0.1.8

- Previous CLI/TUI release.
