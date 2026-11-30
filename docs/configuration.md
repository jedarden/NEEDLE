# NEEDLE Configuration Guide

NEEDLE reads configuration from multiple sources in order of precedence (highest last):

1. Built-in defaults
2. Global config file (`~/.config/needle/config.yaml`)
3. Workspace config file (`.needle.yaml` in workspace root)
4. Environment variables (`NEEDLE_*` prefix)
5. CLI arguments

This guide covers the most commonly used configuration options.

---

## Configuration Reload Tiers

**Every configuration key has a reload tier** that determines how changes take effect. The authoritative tier table is implemented in [`src/config/tiers.rs`](../src/config/tiers.rs) — this is the single source of truth for which keys are in which tier.

| Tier | Behavior | Applies When |
|------|----------|--------------|
| **A (Live)** | Takes effect immediately on the next worker cycle | Change the config file; no restart needed |
| **B (Rebuild)** | Component rebuilt at cycle boundary | Change the config file; no restart needed |
| **C (Restart Required)** | Requires full process restart | **Must restart workers** to apply |

**Critical:** Editing a **Tier-C** key without restarting produces a **silent no-op** — the worker continues running with the old value and emits `config.reload.restart_required`. This is the same failure mode that let a `.needle.yaml` enable OTLP for days while doing nothing.

### Tier A (Live) — Most Common Operations

**These keys take effect immediately on the next cycle.** No restart, no component rebuild.

**Agent settings:**
- `agent.default` — Default agent CLI
- `agent.timeout` — Agent process timeout
- `agent.args` — Extra arguments passed to agent
- `agent.routing.*` — Model-to-adapter routing rules

**Worker runtime behavior:**
- `worker.idle_timeout` — Seconds to wait between queue polls when idle
- `worker.idle_action` — What to do when queue is empty (`wait` or `exit`)
- `worker.allow_exit_without_supervisor` — Opt-in to exit without supervisor
- `worker.enforce_shipped_work` — Require pushed work (or an explanatory bead note) before accepting a closure
- `worker.max_claim_retries` — Maximum claim retry attempts
- `worker.cpu_load_warn` — CPU load warning threshold
- `worker.memory_free_warn_mb` — Memory warning threshold
- `worker.building_timeout` — Timeout for building prompts
- `worker.freshness_check_interval_secs` — Interval for checking fresh beads

**Budget and pricing:**
- `budget.warn_usd` — Warning threshold in USD
- `budget.stop_usd` — Stop threshold in USD
- `pricing` — Provider pricing table, in USD per million tokens. Entries overlay the built-in default table per model (config wins per key); a partial section extends the defaults rather than replacing them

**Strand thresholds:**
- `strands.pluck.exclude_labels` — Labels to exclude from plucking
- `strands.pluck.lanes` — Reserved lanes binding named workers to a required label (see [Pluck (Reserved Lanes)](#pluck-reserved-lanes))
- `strands.mend.stuck_threshold_secs` — Time before a claimed in-progress bead is considered stale and becomes a release candidate. `strands.mend.stale_claim_ttl` is an accepted alias of the same key (the name used in the original plan); both spellings are live-reloadable
- `strands.mend.lock_ttl_secs` — Lock file TTL. `strands.mend.lock_ttl` is an accepted alias of the same key
- `strands.explore.workspaces` — Pinned workspace list
- `strands.weave.*` — Weave bead creation limits
- `strands.unravel.*` — Unravel alternative limits
- `strands.pulse.*` — Pulse scanner settings
- `strands.reflect.*` — Learning and skill capture limits
- `strands.splice.*` — Live loop detection thresholds
- `strands.knot.*` — Exhaustion recovery settings
- `strands.resolve.enabled` — Run post-Pluck decision analysis when the
  completed dispatch still owns its claim
- `strands.resolve.timeout_secs` — Maximum seconds for the Resolve agent
- `strands.resolve.custom_template_path` — Optional custom Resolve prompt
  template; `~` is expanded relative to `HOME`
- `strands.resolve.use_default_template` — Use the built-in Resolve prompt
  when no custom template is configured
- `strands.mitosis.enabled` — Enable/disable mitosis
- `strands.mitosis.first_failure_only` — Split only on first failure
- `strands.mitosis.max_depth` / `strands.mitosis.max_children` — Split-tree caps; together they bound the worst case at `1 + C + C² + … + C^max_depth` beads per parent (73 at the shipped 8 × 2)

**Outcome handling:**
- `outcome.quarantine_after_failures` — Quarantine bead after N failures
- `outcome.resolve_attempts_in_backend` — Record each resolved attempt in the
  bead-rs attempt ledger (`bead resolve --action none`); the backend's
  failure-tier scheduling reads it

**Stop command:**
- `stop.grace_period_secs` — Grace period for killed processes to exit
- `loom.serve_strands` — Live-reloadable strand-to-adapter/model assignments for a Weft worker

### LOOM (Weft) Configuration

> **Retired 2026-11-30.** LOOM was retired by operator decision the same day
> this rollout was documented: the deployment, database, attachments bucket,
> Authentik client, and CI are removed from `declarative-config` (LOOM bead
> `loom-3235cb97`), and LOOM will be rebuilt as the operator decision inbox
> (`jedarden/research` → `operator-decision-inbox/`). The `loom:` block below
> still parses in this binary's config — the Weft code ships — but there is no
> LOOM server to poll. Leave `enabled: false` (the default).

The `loom:` block may appear in the global config or a workspace `.needle.yaml`;
workspace values override matching global fields. The default is disabled. Set
the token file to mode `0600` and provision it through the operator's secret
workflow. Config loading stores and expands the path only. A client reads the
file when authenticating, and token contents must never be logged.

See [`docs/examples/loom.yaml`](examples/loom.yaml) for a complete example.

For the first dedicated LOOM worker on **codinghome** (the host that replaced
ex44), use this `loom:` block in its worker config:

```yaml
loom:
  enabled: true
  base_url: https://loom.ardenone.com
  token_file: ~/.config/needle/loom.token
  worker_name: "" # Empty uses the NEEDLE worker name.
  position: before_pluck
  poll_interval_secs: 2
  lease_secs: 120
  heartbeat_secs: 30
  workspace_root: /home/coding
  scratch_dir: ~/.cache/needle/weft
  serve_strands:
    advisor: { adapter: claude-print, model: claude-sonnet-5 }
    scribe: { adapter: claude-print, model: claude-sonnet-5 }
    reflect: { adapter: claude-print, model: claude-opus-5 }
    courier: { adapter: none }
```

Keep `position: after_pluck` on **lab and every other host** until the operator
promotes one; it is also the fleet default. `before_pluck` polls LOOM at the
start of each waterfall cycle, ahead of bead selection. `after_pluck` polls
only after Pluck finds no bead, before Mend. The target for an `advisor` reply
to appear within **90 seconds** depends on the dedicated codinghome
`before_pluck` worker being up, polling every 2 seconds, and serving `advisor`
through `claude-print` with Sonnet 5. Other `after_pluck` workers are
best-effort capacity and are not measured against that target.

For Claude Code turns, map strands to `claude-print`: it drives the interactive
TUI over a PTY and bills the subscription. `claude -p` / `--print` bills the
Agent SDK credit pool and must not be used for LOOM turns. Weft polls the
worker endpoints in LOOM's plan §14.2: it claims a turn, fetches a versioned
Brief with `prompt_markdown`, limits, scope, and a harness-neutral envelope,
then posts a Completion recording the actual `adapter.name` and
`adapter.model`. The worker's `serve_strands` mapping takes precedence over
the Brief's advisory `model_hint`.

Token minting, delivery to the mode-0600 `token_file`, and verification are in
`~/LOOM/docs/notes/worker-onboarding.md`. Never put a token value in this YAML.

When enabled, `serve_strands` must contain at least one mapping. Adapter names
must resolve to a built-in or configured adapter; `adapter: none` is the
adapter-free courier mapping and omits `model`. LOOM transport and server
failures use the bounded retry schedule, emit `weft.unreachable`, then fall
through so local selection continues. The `weft.claimed`, `weft.completed`,
`weft.failed`, and `weft.lease_lost`
events record turn lifecycle transitions without token or prompt contents.

LOOM runtime settings are applied at the next cycle boundary, including
`serve_strands` and `position`. Changing `loom.base_url` or
`loom.token_file` is Tier C and emits `config.reload.restart_required` until
the worker is restarted.

### Tier B (Rebuild) — Component Reconstruction

**These keys trigger component rebuild at the cycle boundary.** No restart needed.

**Telemetry:**
- `telemetry.file_sink.*` — Log file settings (enabled, log_dir, retention_days, rotation)
- `telemetry.stdout_sink.*` — Console output (enabled, format, color)
- `telemetry.hooks` — Webhook configuration
- `telemetry.otlp.enabled` — **OTLP can be toggled on a running worker**
- `telemetry.otlp.endpoint` — Collector endpoint
- `telemetry.otlp.protocol` — gRPC or HTTP
- `telemetry.otlp.headers` — Authorization headers (supports `env:` references)
- `telemetry.otlp.timeout_ms` — Request timeout
- `telemetry.otlp.compression` — Compression (gzip, none, zstd)
- `telemetry.otlp.tls.*` — TLS configuration
- `telemetry.otlp.signals` — Which signals to export
- `telemetry.otlp.resource_attributes` — OTEL resource attributes

**Prompt building:**
- `prompt.context_files` — Context file patterns
- `prompt.instructions` — Agent instructions
- `prompt.templates` — Prompt templates
- `prompt.variants` — Prompt variants

**Agent adapters:**
- `agent.adapters_dir` — Directory containing adapter YAML files

**Rate limiting:**
- `limits.providers` — Provider-level rate limits
- `limits.models` — Model-level rate limits

**Validation gates:**
- `gates` — Gate configuration. Gates resolve from the **bead's** workspace config at outcome time, never from the worker's startup config — a worker homed in a gate-declaring workspace does not carry those gates onto foreign beads, and a workspace that declares no gates runs none (needle-da77b68a)
- `verification` — Legacy gate commands; resolved the same per-workspace way
- `validation.outcome_timeout_seconds` — Gate execution timeout
- `validation.stderr_cap_bytes` — Stderr capture limit
- `validation.fallback_gate` — Host-level default for the built-in fallback gate (default: armed/true); a workspace opts itself out with `validation.fallback_gate: false` in its own `.needle.yaml` (needle-66b015d6 part 3)

**Attempt archive:**
- `attempt_archive.*` — Per-attempt transcript/trace/prompt bundling to the local spool (all keys; default off)

### Tier C (Restart Required) — Process Identity

**These keys cannot be changed without restarting the worker process.** Changes here emit `config.reload.restart_required` and **do not take effect**.

**Worker identity and launch:**
- `worker.max_workers` — **Maximum concurrent workers** (supervisor-only)
- `worker.launch_stagger_seconds` — Delay between worker launches
- `worker.identifier_scheme` — Worker naming scheme
- `worker.worker_binary_path` — Path to worker binary
- `worker.config_reload_check_interval_secs` — **Polling interval for config reloads** (default: 0/disabled)

**Workspace paths:**
- `workspace.home` — legacy NEEDLE home fallback for host state
- `paths.state_dir` — central root for persistent NEEDLE state (restart required)
- `workspace.default` — Default workspace directory

**Bead CLI backend:**
- `bead_cli.backend` — **Bead backend type** (`bead-forge` or `bead-rs`)
- `bead_cli.path` — Explicit path to bead CLI

**Health monitoring:**
- `health.heartbeat_interval` — Heartbeat interval
- `health.heartbeat_ttl` — Heartbeat TTL
- `health.heartbeat_dir` — Heartbeat directory
- `health.peer_check_interval` — Peer discovery check interval

**Process-level configuration:**
- `tsnet` — Tailscale networking configuration
- `self_modification` — Hot-reload and upgrade settings
- `supervisor` — Supervisor configuration

**⚠️ Restart-Required Summary:** The following configuration categories **always require a full process restart** to take effect:

| Category | Why Restart Required | Key Examples |
|----------|---------------------|--------------|
| **Worker identity** | Process name and PID registry | `worker.identifier_scheme`, `worker.max_workers` |
| **Workspace paths** | Bead store and workspace selection | `workspace.home`, `workspace.default` |
| **State paths** | Host-level durable state and isolation root | `paths.state_dir` |
| **Bead CLI backend** | Store-level decision made at process start | `bead_cli.backend`, `bead_cli.path` |
| **Runtime shape** | Tokio runtime and tracing stack | Embedded in process startup (no config key) |
| **Process supervision** | Daemon lifecycle and heartbeat protocol | `supervisor.*`, `health.*` |

**Note:** The tokio runtime and tracing stack are process-level infrastructure with no configuration keys — they are initialized once at process startup and cannot be reconfigured without restarting the process. This is why `telemetry.otlp.*` is Tier B (rebuilds the OTLP layer) but the underlying tracing stack itself is Tier C.

### Common Operations and Their Tiers

| Operation | Tier | How to Apply |
|-----------|------|--------------|
| Change agent timeout | A | Edit config file; applies next cycle |
| Enable OTLP export | B | Edit config file; applies next cycle |
| Adjust memory warning | A | Edit config file; applies next cycle |
| Change worker max_workers | **C** | **Must restart supervisor** |
| Move workspace.home | **C** | **Must restart all workers** |
| Switch bead CLI backend | **C** | **Must restart all workers** |
| Enable config polling | **C** | **Must restart workers** (default: 0/disabled) |
| Change prompt templates | B | Edit config file; PromptBuilder rebuilt next cycle |

### Post-Pluck Resolve

Resolve is an opt-in decision pass for a Pluck dispatch whose agent process has
ended but whose bead is still `in_progress` under the dispatching worker. It
does not run while an agent is active, and a claim-ownership race is treated as
a failed resolution without mutating the new owner's bead.

```yaml
strands:
  resolve:
    enabled: true
    timeout_secs: 60
    custom_template_path: ~/.config/needle/resolve-template.txt
    use_default_template: false
```

With the built-in template, leave `custom_template_path` unset and keep
`use_default_template: true`. A custom template may use `{bead_id}`,
`{bead_title}`, `{bead_body}`, `{exit_code}`, `{duration}`, `{stdout}`,
`{stderr}`, `{exit_status}`, and `{was_interrupted}`. `timeout_secs` bounds
the resolver process; NEEDLE adds a short cleanup margin while applying the
result and releasing a stranded claim if necessary. The current values are
available through `needle config --get strands.resolve.timeout_secs` and
`needle config --dump`.

### Detecting When Restart Is Required

When a Tier-C key is changed in the config file, a running worker:

1. Detects the change on the next config reload check
2. Emits `config.reload.restart_required` telemetry event
3. Continues running with the **old** value
4. Logs a WARN-level message

**This is a silent failure mode** — the config file says one thing, but the worker is doing another. Always check for `config.reload.restart_required` events after editing configuration.

### Enabling Config Reload Polling

By default, config reload polling is **disabled** (`worker.config_reload_check_interval_secs: 0`). To enable hot-reload:

```yaml
# ~/.config/needle/config.yaml
worker:
  config_reload_check_interval_secs: 30  # Check every 30 seconds
```

**This setting is Tier-C (restart required)** — a worker started with the default `0` cannot discover a file change that enables polling. Restart the worker after changing this value.

### Querying the Tier of Any Key

To find out which tier a specific configuration key belongs to, you can:

```bash
# Check the implementation directly
grep '"<key.path>"' src/config/tiers.rs

# Example: check worker.max_workers
# Output: ("worker.max_workers", ReloadTier::RestartRequired)
```

The authoritative tier table is in [`src/config/tiers.rs`](../src/config/tiers.rs) at the `TIER_TABLE` constant. Every configuration key must have an entry in this table — adding a new config key without a tier assignment is a compile-time failure.

### Verification

To check what a running worker is actually using (not just what the config file says):

```bash
# Dump the live config from a running worker
needle config --dump --show-source
```

This shows the **live** config including reload generation, so you can confirm what the worker is actually running rather than what the file says.

---

## Worker Configuration

The `worker` section controls fleet behavior and worker spawning.

### Basic Worker Settings

```yaml
# ~/.config/needle/config.yaml
worker:
  max_workers: 4              # Maximum concurrent workers (default: 4)
  idle_timeout: 60            # Seconds to wait between queue polls when idle (default: 60)
  launch_stagger_seconds: 2   # Delay between worker launches (default: 2)
```

### Idle Action and Supervisor Safety

`worker.idle_action` controls what a worker does when the bead queue is empty:

```yaml
worker:
  idle_action: wait           # What to do when queue is empty: "wait" or "exit" (default: wait)
```

**Default behavior without supervisor:** When no supervisor is detected and `idle_action=exit`, the worker automatically defaults to `wait` and emits a `ConfigWarning` telemetry event. This prevents orphaned beads — without a supervisor to spawn replacement workers, an exiting worker leaves any in-progress beads stranded with no recovery mechanism.

**Opt-in to exit without supervisor:** If you understand the orphaned bead risk and have an external recovery mechanism, you can explicitly opt-in:

```yaml
worker:
  idle_action: exit
  allow_exit_without_supervisor: true  # Explicit opt-in (default: false)
```

**With supervisor present:** When a supervisor is actively managing the fleet (detected via heartbeat files), `idle_action=exit` is safe and no override is needed. The supervisor will spawn replacement workers that can reclaim orphaned beads via heartbeat-based peer discovery.

**Detection failures are treated as "no supervisor":** Supervisor presence is checked via a heartbeat file (with a 2-minute freshness TTL) and, failing that, a supervisor socket. If the heartbeat file is corrupt or unreadable, detection falls through to the socket check; if neither can establish presence, the worker behaves as unsupervised — the guard still runs and the `wait` default still applies. A degraded heartbeat never silently disables the safety check.

**The same rule applies to config reloads:** `worker.idle_action` and `worker.allow_exit_without_supervisor` are hot-reloadable (Tier A), and the reload path enforces the identical guard as startup. A reload that requests `idle_action: exit` while no supervisor is detected is downgraded to `wait` with a `ConfigWarning`; enabling `allow_exit_without_supervisor: true` in the reloaded config is honored without a restart. A reload also re-checks the supervisor even when `exit` is already the running policy — if the supervisor has died since boot, the next reload falls back to `wait` instead of keeping an unguarded exit policy.

### Disposable Scratch Checkout Sweep

At startup, before opening the bead store or claiming work, each worker tries
to sweep stale disposable fleet clones from `$HOME/scratch`. A host-local lock
ensures that only one concurrently starting worker performs the sweep.

```yaml
# ~/.config/needle/config.yaml (host-level; not a workspace override)
worker:
  scratch_sweep:
    enabled: true
    ttl_hours: 48
```

Removal is intentionally fail-closed. An entry must be older than the TTL,
match a known fleet-output prefix (`rota-`, `armor-`, `needle-`, `seam-`,
`tg-pitr-`, `icg-`, or `claude-print-`), and be an independent Git clone with
an `origin`, no stash, and no commits absent from remote refs. Git worktrees,
similarly named non-repositories, and reference checkouts such as
`esphome-source`, `tcb-bisect`, and `openbao-source.*` are not eligible.

The worker checks `/proc` both before auditing and immediately before removal.
It preserves a candidate if any same-user process has a working directory
inside it, if a running `cargo` or `rustc` command references it, or if process
inspection is inconclusive. Structured `scratch_sweep` log events include each
removed path and the total allocated bytes reclaimed. These settings are
restart-required and belong in the global config, not `.needle.yaml`.

### Configuration Hot-Reload Check

`worker.config_reload_check_interval_secs` controls how often a worker checks
for configuration changes at the cycle boundary, between dispatches. A value
of `0` disables the check and is the default until the feature has had fleet
time:

```yaml
worker:
  config_reload_check_interval_secs: 0  # Seconds between checks; 0 disables (default)
```

This setting is Tier C (restart-required) because it gates the reload mechanism
itself. In particular, a worker started with the default `0` cannot discover a
file change that enables polling; restart the worker after changing this value.

### Launch Admission Under Resource Pressure

Before a worker selects work — and before the supervisor spawns one, or the
one-shot launcher forks sessions — CPU and memory are checked against
`worker.cpu_load_warn` (normalized load: 1-minute load average divided by core
count) and `worker.memory_free_warn_mb` (available memory). Above policy, the
worker does **not** exit: a service-managed run enters the
`ADMISSION_BLOCKED` state and holds resident, emitting rate-bounded
`worker.admission_blocked` heartbeats and retrying on a capped jittered
backoff until the host is back inside policy, when it emits
`worker.admission_restored` and resumes selection (plan revision 24 §4.6,
N-T33). It claims no bead while blocked and never relaxes the thresholds to
escape the hold.

A one-shot caller (`needle run` outside a service or tmux inner session)
cannot stay resident, so it receives an explicit temporary-unavailable
outcome — `AdmissionUnavailable`, exit code `75` (`EX_TEMPFAIL`) — with no
sessions forked and no work-failure counted, because no bead was claimed.

Backoff and heartbeat pacing have environment overrides (mainly for tests and
fixtures; defaults are fine in production):

| Environment variable | Default | Meaning |
|----------------------|---------|---------|
| `NEEDLE_ADMISSION_BACKOFF_BASE_MS` | `5000` | First retry delay; doubles with ±25% jitter on each attempt. |
| `NEEDLE_ADMISSION_BACKOFF_CAP_MS` | `30000` | Maximum retry delay. |
| `NEEDLE_ADMISSION_HEARTBEAT_SECS` | `30` | Minimum spacing between `worker.admission_blocked` emissions. |
| `NEEDLE_LAUNCH_RESOURCE_PROBE` | — | Read load/memory from a directory of mock `loadavg`/`meminfo` files instead of `/proc` (test fixtures). |
| `NEEDLE_SKIP_LAUNCH_RESOURCE_CHECK` | — | `1` disables the gate entirely. For test harnesses that must launch onto a busy box; do not set on fleet workers. |

### Worker Binary Path Override

**When to use this:** Set `worker_binary_path` when the running binary's path is deliberately not what should be spawned as workers. This is needed in these cases:

- **Wrapper script deployments:** If you run NEEDLE via a wrapper script (e.g., for environment setup or signal handling), the supervisor would spawn workers that re-execute the wrapper instead of the actual needle binary.
- **PATH conflicts:** If another tool on your system is named `needle` and appears earlier in `$PATH`, workers would spawn the wrong binary without this override.
- **Custom install locations:** If needle is installed at a non-standard path and you want to explicitly control which binary is spawned.

**Default behavior:** When `worker_binary_path` is not set (or `null`), the supervisor resolves the worker binary via `std::env::current_exe()` — this is always correct when supervisor and workers are built from the same binary.

**Example:**

```yaml
# ~/.config/needle/config.yaml
worker:
  # Explicit path to the worker binary
  # Use absolute paths or paths starting with ~ (expanded to $HOME)
  worker_binary_path: /opt/needle/bin/needle

  # Or use tilde expansion for home directory
  # worker_binary_path: ~/local/bin/needle
```

**How it works:**

- The supervisor logs the resolved binary path at startup (check your logs for "worker spawn path resolved to...")
- The path is validated for existence at startup — a typo or missing binary will fail immediately, not silently spawn the wrong process
- Relative paths are resolved relative to the supervisor's current working directory

**Troubleshooting:**

```bash
# Check what binary your supervisor will spawn
needle supervise --dry-run

# Verify the path exists and is executable
test -x /opt/needle/bin/needle && echo "OK" || echo "MISSING"

# Check supervisor logs for the resolved path
grep "worker spawn path" ~/.needle/logs/supervisor.log
```

**See also:** GitHub issue [jedarden/NEEDLE#11](https://github.com/jedarden/NEEDLE/issues/11) — background on why this override exists.

---

## Agent Configuration

The `agent` section controls how NEEDLE invokes AI agents.

### Basic Agent Settings

```yaml
# ~/.config/needle/config.yaml
agent:
  default: claude              # Default agent CLI (default: "claude")
  timeout: 3600                # Agent process timeout in seconds (default: 3600 = 1 hour)
  args: []                      # Extra arguments passed before the prompt (default: [])

  # Directory containing adapter YAML files (default: ~/.config/needle/adapters)
  adapters_dir: ~/.config/needle/adapters
```

### Stream usage format

Adapters that emit per-turn usage can declare the stream vocabulary used for
cost accounting. Supported values are `claude_stream_json`, `codex_jsonl`,
`opencode_jsonl`, and `omp_jsonl`. An omitted or `unknown` format has no usage
extractor and remains `costed: false` when no result envelope supplies cost.

```yaml
name: codex-agent
agent_cli: codex
usage_format: codex_jsonl
```

### Process Timeouts: Idle vs Hard Deadline

NEEDLE supports two complementary timeout mechanisms for agent processes:

#### Idle Timeout (Resettable)

The **idle timeout** fires when no stdout/stderr activity occurs for the configured duration. It resets on each output byte, allowing long-running agents that stay active.

**Characteristics:**
- **Resettable**: Deadline resets to `now + idle_timeout` on each output byte
- **Activity-dependent**: Only fires if the agent is silent for the full duration
- **Permissive**: Allows indefinite execution as long as agent produces output

**Example behavior:**
```text
idle_timeout = 10 seconds

Timeline:
t=0s:   Process spawns, idle deadline set to t=10s
t=5s:   Agent produces output → deadline resets to t=15s
t=12s:  Agent produces output → deadline resets to t=22s
t=30s:  Agent goes silent...
t=40s:  IDLE DEADLINE EXPIRES (10s of silence) → Process killed
```

**When to use:**
- Allow long-running agents that make continuous progress
- Detect hung or stalled agents (no output for an extended period)
- Support streaming agents that produce incremental results

#### Hard Deadline (Non-Resettable, Absolute)

The **hard deadline** is an absolute upper bound on total execution time. Once a process is spawned, the deadline is set to `spawn_time + hard_timeout_secs` and **never changes**, regardless of agent activity.

**Characteristics:**
- **Absolute**: Computed once at spawn time from `Instant::now()`
- **Non-resettable**: No mechanism extends or modifies the deadline after creation
- **Activity-independent**: Fires even if the agent is producing output
- **Strict enforcement**: Process is killed via `SIGKILL` when deadline expires

**Example behavior:**
```text
hard_timeout = 5 seconds

Timeline:
t=0s:  Process spawns, hard deadline set to t=5s
t=1s:  Agent produces output (deadline remains t=5s)
t=2s:  Agent produces output (deadline remains t=5s)
t=3s:  Agent produces output (deadline remains t=5s)
t=5s:  HARD DEADLINE EXPIRES → Process killed
```

**When to use:**
- Set strict upper bounds for expensive operations (e.g., model training, large file processing)
- Prevent runaway agents that produce output but never terminate
- Enforce service-level agreements on total execution time
- Complement idle timeout with a maximum wall-clock limit

#### Configuring Both Timeouts

You can configure both timeouts simultaneously:

```yaml
agent:
  default: claude
  timeout: 3600                # Legacy single timeout (for backward compatibility)

# New dual-timeout configuration (preferred)
process_limits:
  # 5 minutes of silence triggers idle timeout
  idle_timeout: 300s

  # 1 hour absolute upper bound (non-resettable)
  hard_deadline:
    enabled: true
    duration_secs: 3600
```

In this configuration:
- If the agent produces output continuously, it runs until the 1-hour hard deadline
- If the agent goes silent for 5 minutes, the idle deadline fires first
- The first deadline to expire kills the process

**Disabling timeouts:**
```yaml
process_limits:
  idle_timeout: null           # No idle timeout (process can hang indefinitely)
  hard_deadline:
    enabled: false             # No hard deadline (no absolute time limit)
```

### Evidence-Based Adapter Selection (N-T18)

Static routing matches on a model name and never learns. With
`agent.evidence_routing` a worker chooses among **already configured**
candidate adapters by the attempt ledger (`attempt.resolved` rows in
`~/.needle/logs`, bounded by file date), grouped by workspace, prompt-template
task class, and adapter. The ranking metric is verified successes per known
USD spent; each candidate receipt includes an approximate 95% Poisson
confidence interval. Provisional rows remain visible in `needle stats` but
do not count as authoritative routing evidence. An adapter needs
`min_attempts` judged attempts in that exact workspace/task-class pair to be
ranked. `exploration_share` sends that share of dispatches to the runner-up.
Only loaded configured candidates are eligible, and a missing candidate
falls back to the static model rule. Gate-degraded workspaces and
provider-degraded adapters freeze the choice on the static result. Every
decision is recorded in the `agent.evidence_routing` exposure receipt. This
is off by default and stays within the plan 5.7 L1 boundary: it selects among
configured adapters and records exposure.

`min_improvement` remains available for N-T61 workspace-only withholding
diagnostics; it does not gate the N-T18 metric ranking.

The receipt includes the evidence counts for every considered adapter, the
chosen adapter, the task class, the metric, whether exploration was used, and
whether a retry tier bias applied. `metric` currently accepts
`verified_success_per_usd`.

After two consecutive timeout or max-turns outcomes on the same bead,
`adapter_tiers` can bias its next retry to a higher-tier configured adapter.
Tier numbers are explicit and only take effect when the selected adapter has
a larger tier than the current choice.

With `workspace_scope: true` (N-T48, ADR-030 decision 4) the bead's own
workspace decides first: when the static default and at least one other
eligible candidate each have `min_attempts` judged attempts in that
workspace, the choice is made on that workspace's evidence alone. Below the
floor the fleet's evidence decides as before, and below that the static
default; the receipt's `scope` records which. A workspace where every
candidate clears the floor and verifies below `workspace_poor_threshold` is
not routed on: it emits `workspace.adapter_evidence_poor` once per window
instead (0 turns the signal off).

```yaml
agent:
  evidence_routing:
    enabled: false
    candidates: [claude-code-glm-5.3-flash, claude-code-glm-5.3]
    min_attempts: 20
    exploration_share: 0.10
    metric: verified_success_per_usd
    adapter_tiers: { claude-code-glm-5.3-flash: 1, claude-code-glm-5.3: 2 }
    min_improvement: 0.05
    window_days: 14
    refresh_secs: 600
    workspace_scope: false
    workspace_poor_threshold: 0.0
    workspace_only_candidates: []
```

`workspace_only_candidates` (N-T61) lists candidates that may only win where
their own workspace evidence decides. Such an adapter is never chosen on
fleet evidence and never explored fleet-wide, and when it would have won at
fleet scope the receipt's `reason` ends `+withheld:<adapter>`. This is how an
adapter that verifies well in one workspace is offered there without the
whole fleet migrating onto it — and, for a provider without a
`limits.providers` cap, without an unbounded spend change.

### Prompt-Variant Canaries (N-T19)

`prompt.variants` assigns each dispatch attempt independently and stamps the
selected `template_version` on that attempt's `attempt.resolved` row. The
durable exposure ledger caps each candidate at its declared `weight`, including
when workers assign concurrently. `prompt.experiments` evaluates the verified-
success rate, cost per verified close, retry amplification, and gate-error rate
at the configured cadence. It writes experiment records and receipts under
`~/.needle/state/experiments/`; a regression or breached guardrail withdraws
the candidate so later attempts use the baseline. A sufficiently better
candidate is marked `promotable`, but the controller never edits prompt files
or config. Operators can also roll an experiment back, which records a receipt
and returns future attempts to the baseline.

```yaml
prompt:
  experiments:
    enabled: true
    min_attempts: 30
    regression_margin: 0.15
    window_days: 14
    refresh_secs: 600
    guardrails:
      max_cost_per_verified_close_usd: null
      max_retry_amplification: 3.0
      max_gate_error_rate: 0.10
```

### Model-to-Adapter Routing

```yaml
agent:
  # Model-to-adapter routing (optional)
  routing:
    # Rules are evaluated in order; first match wins
    rules:
      - match_model: "(claude-)?(sonnet|opus|fable|haiku).*"
        adapter: claude         # Built-in adapter for Anthropic models
    default_adapter: claude     # Fallback for non-matching models
    strict: false                # If true, fail when no rule matches (default: false)
```

**User-defined adapter example:**

You can create custom adapters by placing YAML files in `~/.config/needle/adapters/`:

```yaml
# ~/.config/needle/adapters/my-custom-adapter.yaml
# Example: Custom adapter for a specific API endpoint
adapter:
  cli: my-custom-cli
  args:
    - --endpoint
    - https://api.example.com/v1
    - --model
    - "$MODEL"
  env:
    API_KEY: "${MY_API_KEY}"  # Environment variable reference
```

Then reference it in routing rules:

```yaml
agent:
  routing:
    rules:
      - match_model: "gpt-.*"
        adapter: my-custom-adapter  # Uses ~/.config/needle/adapters/my-custom-adapter.yaml
    default_adapter: claude
    strict: false
```

---

## Workspace Configuration

The `workspace` section defines the NEEDLE home compatibility fallback and which
workspace to process. Persistent state writers use the central `paths.state_dir`
root when configured.

```yaml
# ~/.config/needle/config.yaml
workspace:
  # Default workspace directory (default: current directory)
  default: ~/dev/my-project

  # Legacy NEEDLE home fallback (default: ~/.needle)
  home: ~/.needle

  # Domain labels for cross-workspace skill sharing (optional)
  labels:
    - rust
    - trading
    - api

  # Maximum distinct live workers holding in-progress beads (optional)
  # Omit it, or set it to 0, for unlimited workers.
  max_workers: 1
```

### Central state directory

`paths.state_dir` is the single root for host-level persistent state:
telemetry logs and log-writer files, heartbeats, the worker registry, gate and
provider health, experiment and routing receipts, attempt journals, and the
attempt-archive spool. It defaults to `~/.needle` for compatibility and takes
effect after a process restart.

```yaml
paths:
  state_dir: /var/lib/needle
```

For test harnesses and disposable runs, `NEEDLE_STATE_DIR` overrides the
configured value. It takes precedence over `paths.state_dir` and `$HOME/.needle`.
The layout beneath either root is stable: `logs/`, `state/heartbeats/`,
`state/workers.json`, `state/gate-health/`, `state/provider-health/`,
`state/experiments/`, `state/evidence_routing/`, `attempt-journals/`, and
`spool/`.

**Workspace overrides (`.needle.yaml`):**

Only certain fields can be overridden at the workspace level. Every workspace
with a bead store must explicitly bind its backend; NEEDLE does not infer store
ownership from whichever executable appears first on `PATH`.

```yaml
# .needle.yaml (in workspace root)
workspace:
  labels:                    # ONLY this field is overridable at workspace level
    - frontend
    - react

bead_cli:
  backend: bead-forge       # Existing bead-forge workspace
# backend: bead-rs          # Native bead-rs workspace after rehydration
# explicit_path: /opt/bin/bead  # Optional host-specific operator override

gates:                       # Validation gates owned by THIS workspace
  - type: command
    commands:
      - scripts/definition-of-done.sh --fast

# These fields are ignored if set in .needle.yaml:
# - workspace.default (resolved globally)
# - workspace.home (resolved globally)
```

`gates` (and its legacy `verification` spelling) declared here apply to beads
that **belong to this workspace**: they are resolved from the bead's workspace
config when the dispatch outcome is judged, the same way `bead_cli.backend` is.
A worker homed in a gate-declaring workspace does not carry those gates onto
beads elsewhere — a workspace that declares no gates runs none. Declare a gate
in every workspace whose work it should judge.

`bead-forge` resolves the `bf` executable and requires its identity to begin
with `bf `. `bead-rs` resolves `bead` and requires `bead `. Identity is checked
before the store is opened. A missing, unknown, or mismatched binding makes the
workspace ineligible for dispatch. Changing this value does not migrate data:
initialize and reconcile the destination store first, then change the binding
during the reviewed cutover.

Explore, Splice, and the supervisor load each target repository's binding
independently, so bead-forge and bead-rs workspaces can coexist during rollout.

---

## Strand Configuration

NEEDLE runs multiple "strands" that find or create work when the primary workspace is empty.

### Pluck (Reserved Lanes)

Priority orders one queue; it cannot reserve capacity. A P1 bead behind 200
ready beads — several of them P0 — is never selected, however important it is
to a particular stream of work. A **lane** reserves capacity instead: the
named workers are removed from general contention and claim only beads
carrying the lane's label.

```yaml
strands:
  pluck:
    # Empty by default: with no lane, selection is unchanged for every worker.
    lanes:
      - label: learning-loop        # a bead must carry this label to be claimable
        workers: [alpha, bravo]     # bare --identifier, or the qualified {adapter}-{identifier}
        when_empty: idle            # idle (default) | normal
```

- A listed worker claims **only** lane beads — in every Pluck relaxation tier
  (ready, relaxed worker labels, status-only, oldest-open) and in Explore's
  candidate admission while roaming other workspaces. Relaxation drops worker
  *preferences*; a lane is a reservation, so no tier widens it.
- Ordering inside the lane is unchanged: the same deterministic
  `(effective_priority, pinned_bucket, failure_count, created_at, id)` sort.
- **Ordinary workers are unaffected** and may still claim lane beads. A lane
  reserves a worker for a label, not a label for a worker.
- `when_empty: idle` (the default) returns no candidate when the lane holds
  nothing claimable, so the worker backs off and stays available for the next
  lane bead. `when_empty: normal` falls back to ordinary selection for that
  cycle. Either way `strand.pluck.lane_empty` is emitted, naming the lane, the
  workspace and the fallback taken. Under `normal` the fallback applies to
  Pluck's home-workspace selection only; Explore stays lane-scoped so a
  roaming worker cannot quietly leave its lane.
- Exclusions still apply inside a lane: a lane bead that is `deferred`,
  `human`, `blocked`, assigned, or under an active quarantine is no more
  claimable than it would be outside one.
- A worker listed in two lanes takes the first lane in configuration order.
- Live reloadable (Tier A).

### Build circuit breaker

Pluck and Explore read the latest `origin/main` build status before returning
work from a workspace. A failed Forgejo status in the `iad-ci/<template>`
context opens that workspace's circuit; while open, only repair-labelled beads
are claimable. The default is enabled and allows `fix-build` beads:

```yaml
strands:
  pluck:
    circuit_breaker:
      enabled: true
      labels: [fix-build]
```

Pending, missing, or unreachable status data is treated as `unknown`, so it
does not stop normal work. Forgejo is checked first; when no matching commit
status exists, NEEDLE falls back to the latest `needle-ci` workflow phase.
Status results are cached per workspace for 60 seconds. A failed default build
gate (`scripts/definition-of-done.sh --fast` or `cargo check`) creates one P0
`fix-build` bead when no repair bead is already open. `needle status` displays
the circuit state, source, and failing SHA for each known workspace.

### Explore (Multi-workspace Discovery)

```yaml
# ~/.config/needle/config.yaml
strands:
  explore:
    enabled: true                          # Enable Explore strand (default: true)

    # Leave empty for auto-discovery (recommended default)
    # All directories under workspace_root containing .beads/ are scanned
    workspaces: []

    # Root for auto-discovery (default: $HOME)
    workspace_root: ~/dev

    # Minimum cycles between scans; empty scans back off geometrically (default: 1)
    scan_interval_cycles: 1

    # Maximum cycles between scans after backoff (default: 8)
    max_scan_interval_cycles: 8

    # Re-scan for new workspaces every N cycles (default: 60)
    rediscovery_cycles: 60

    # Alert if no beads claimed for this many minutes (default: 15)
    starvation_threshold_minutes: 15
```

**Pinned mode (exception):** To restrict a worker to specific workspaces:

```yaml
strands:
  explore:
    workspaces:
      - ~/dev/project-a
      - ~/dev/project-b
    # WARNING: When workspaces is non-empty, auto-discovery is DISABLED
    # and only the listed paths are scanned
```

### Mitosis (Bead Splitting)

```yaml
strands:
  mitosis:
    enabled: true                # Enable mitosis (default: true)
    first_failure_only: true     # Evaluate only on the first failure (default: true)
    force_failure_threshold: 0   # Evaluate from the Nth failure on (0 = use the policy above)
    repeat_interval: 0           # Re-evaluate every N failures after the first (0 = disabled)
    max_depth: 2                 # Maximum generation depth (0 = UNLIMITED — not the default)
    max_children: 8              # Maximum children created per split
    child_count_warning_threshold: 24  # Warn when one parent's cumulative children cross this (0 = off)

    # Timeout-triggered mitosis (opt-in, default: disabled)
    timeout_triggered:
      enabled: false
      agent_wallclock_timeout: false
      handler_timeout: false
      min_elapsed_fraction: 0.9  # Trigger only if 90% of timeout elapsed
```

#### Worst-case blast radius

The two caps bound the size of one split tree, and they bound it as a
**product**, so reason about them together, not as two independent knobs.
Every split mints at most `max_children` children, one generation deeper
than its parent, and beads that reach `max_depth` are labelled `human`
instead of being split again. One bead whose dispatches keep failing with
the fault attributed to the work can therefore grow into:

```
1 + max_children + max_children² + … + max_children^max_depth
```

At the shipped defaults (`max_children: 8`, `max_depth: 2`) that is
**1 + 8 + 64 = 73 beads** from a single parent. Other shapes, for scale:

| `max_children` | `max_depth` | Worst case |
|---|---|---|
| 8 (default) | 2 (default) | 73 |
| 4 | 2 | 21 |
| 3 | 1 | 4 |
| 8 | 0 (unlimited) | unbounded |

How fast the ceiling is reached: a split mints up to `max_children` beads
in a single cycle — GitHub #18 went from one bead to seven in about 70
seconds — but each *further* generation costs every splitting child at
least one failed dispatch plus one mitosis analysis dispatch, so the full
73 needs at least `1 + max_children` failed dispatches under the default
trigger policy.

Two things lift the arithmetic above:

- **`repeat_interval` (default 0, off)** re-evaluates the *same* depth-0
  parent at later failure counts. Dedup only skips proposed children that
  already exist, so novel children accumulate past `max_children` across
  re-splits, and each of those can mint its own subtree — the per-parent
  ceiling above no longer holds.
- **`max_depth: 0` disables the depth cap entirely.** That is not the
  shipped default; setting it removes the only bound on generations.

To shrink the blast radius, tighten the product — `max_children: 3` with
`max_depth: 1` caps a parent at 4 beads — or disable the strand outright
(`strands.mitosis.enabled: false`).

#### What bounds a runaway today

Stated plainly, as of 2026-09-09 (see `docs/plan/plan.md` revision 32 and
beads `needle-3f82395d`, `needle-0be52050`):

- **Depth and children caps: enforced.** The evaluator refuses a bead at
  or past `max_depth` (labelling it `human` for the escalation ladder) and
  truncates a proposal past `max_children`.
- **Failure attribution: not yet.** The split call site still evaluates on
  any `Outcome::Failure`, and `Outcome::GateUnsatisfiable` exists in the
  taxonomy without a classification path producing it yet
  (`needle-6519f163`, `needle-857df79d`). Until that lands, a gate or
  configuration fault that fails on every dispatch *will* split on its
  first failure, because the trigger cannot tell "the work was too big"
  from "the gate can never pass". A workspace whose gates can be
  unsatisfiable should tighten the cap product or disable the strand until
  attribution gating ships.
- **Child-count warning: declared, not emitted.**
  `child_count_warning_threshold` (default 24 — one third of the shipped
  73 ceiling) and the `bead.mitosis.child_count_warning` event exist, but
  no code emits the event yet (`needle-3f82395d`). Counting is cumulative
  per parent, so it is the tripwire that catches `repeat_interval` growth
  that never breaches `max_children` in a single split.
- **`needle status`** shows the configured mitosis values; it does not yet
  surface live per-parent child counts (`needle-3f82395d`).

#### Trigger policy

The knobs interact — `force_failure_threshold` **replaces** the
first-failure policy rather than adding to it (`src/mitosis/mod.rs`):

- `first_failure_only: true` (default): evaluate exactly at failure count
  1. Retries never re-evaluate, except at `repeat_interval` ticks, and a
  bead carrying a `mitosis-depth:` label is never re-split.
- `first_failure_only: false`: evaluate on *every* failure — strictly more
  eager, never safer.
- `force_failure_threshold: N` (N > 0): evaluate from failure N onward,
  and `first_failure_only` / `repeat_interval` are ignored for as long as
  it is set.

Raising the threshold makes legitimate splits later (a genuinely oversized
bead burns N−1 extra dispatches first) but does **not** bound the
mis-attributed class: a failure that is not the work's fault repeats on
every dispatch by construction and clears any N. That class is bounded by
attribution gating, not by a higher trigger count — which is why
`first_failure_only` stays the shipped default. `timeout_triggered`, when
enabled, fires on a single qualifying timeout regardless of failure count.

### Weave, Unravel, Pulse (Opt-in Strands)

These strands are disabled by default — enable them explicitly:

```yaml
strands:
  weave:
    enabled: false              # Opt-in (default: false)
    max_beads_per_run: 5       # Maximum beads to create per run
    cooldown_hours: 24          # Minimum hours between runs
    duplicate_similarity_threshold: 0.35  # Drop near-duplicates at/above this similarity; 0 disables
    duplicate_closed_lookback_days: 30    # Closed beads this recent also suppress duplicates; 0 = open beads only
    doc_patterns:
      - "README*"
      - "AGENTS.md"
      - "docs/**/*"

  unravel:
    enabled: false              # Opt-in (default: false)
    max_beads_per_run: 5
    max_alternatives_per_bead: 3
    cooldown_hours: 168        # 7 days

  pulse:
    enabled: false              # Opt-in (default: false)
    max_beads_per_run: 5
    cooldown_hours: 48
    severity_threshold: 3      # 1-5, where 1 is critical
    scanners:
      - name: clippy
        command: cargo clippy --all-targets -- -D warnings
```

#### Weave candidate filters (duplicates and evidence at HEAD)

Every candidate Weave's agent proposes passes two deterministic filters before
it is filed (needle-ddf36d66). A 2026-10-16 triage of 7,632 open generated
proposals found about half were near-duplicates and, of 67 strong candidates
checked against the code, 36 were already implemented or stale: the generator
worked from documentation rather than from the code at HEAD.

**Near-duplicates.** The candidate's title and description are reduced to
their distinctive words (lower-cased, split on non-alphanumerics, words under
three characters and common filler words removed; Weave's own evidence section
and provenance footer are ignored). If the Jaccard similarity of that word set
to any bead that is not closed, any bead closed within
`duplicate_closed_lookback_days` (by its last update time; bead-rs list
output has no close time), or any candidate already filed in the same pass is
at or above `duplicate_similarity_threshold`, the candidate is dropped. The
default 0.35 was calibrated on the 2026-10-16 inventories of bead-rs,
mta-my-way and NEEDLE: replayed over their open generated proposals it keeps
36%, 39% and 49% of them (the triage judged ~50% distinct), and it catches
rephrasings
such as "Require authentication on public trip and journal read endpoints" vs
"Enforce authentication on public trips and journal GET endpoints". It is a
word-overlap measure, so beads that differ only by one name (for example
"Migrate X workspace to bead-rs" for different X) also count as similar; lower
the threshold to catch more rephrasings, raise it to admit more look-alikes,
or set `0` to disable the check. Exact title matches are dropped as before.

**Evidence at HEAD.** The built-in prompt lets the agent read and search the
workspace (read-only) and requires each candidate to carry an `evidence` list.
Each item is one of:

| `kind` | Fields | Verified how |
|---|---|---|
| `file_line` | `location` (`path:line`, `path:line:col` or `path:start-end`), `quote` | The file exists in the checkout, inside the workspace (not `.git`/`.beads`), and the whitespace-normalized quote (at least 5 characters) appears within two lines of the cited line |
| `missing_artifact` | `path` | The path does not exist in the checkout |
| `failing_command` | `command`, `observed` | Both present and non-empty; NEEDLE never re-runs a model-supplied command |

Every item must verify, and at least one must be a `file_line` outside the
documentation files Weave was shown (`doc_patterns`), a `missing_artifact`, or
a `failing_command` — a documentation quote alone proves only that the plan
mentions something. Verified evidence is appended to the filed bead under
`## Evidence at HEAD`. The check reads the workspace checkout as it is when
Weave runs (HEAD plus any uncommitted edits in a shared checkout). It applies
whichever template produced the response, so a custom `prompt_template` must
ask for the `evidence` list.

Each dropped candidate emits `generation.candidate_dropped` with `reason`
`duplicate` (with `matched_bead` and `similarity` for a near-duplicate),
`no_evidence` (nothing cited, or documentation only) or `evidence_unverified`
(a citation is malformed or the checkout contradicts it, e.g. a "missing"
file that exists), plus the candidate `title` and a `detail` string. Both
keys can also be set from the environment
(`NEEDLE_STRANDS__WEAVE__DUPLICATE_SIMILARITY_THRESHOLD`,
`NEEDLE_STRANDS__WEAVE__DUPLICATE_CLOSED_LOOKBACK_DAYS`); a threshold outside
0.0-1.0 is a configuration error.

### Low-water Generation (Weave and Pulse cooldown override)

When Pluck and Explore find nothing, the generation gate may let Weave or
Pulse bypass its own cooldown to replenish a thin workspace. It is off by
default:

```yaml
strands:
  generation:
    enabled: false              # Opt-in (default: false)
    low_water_reserve: 2        # Override only while eligible-ready work is below this; 0 disables the override
    lease_ttl_secs: 300         # Workspace-plus-strand lease; also bounds how often the gate is re-evaluated
    proposal_backlog_cap: 10    # Withhold the override at/above this many unadmitted generated proposals; 0 disables the cap
```

Environment overrides use the usual form, e.g.
`NEEDLE_STRANDS__GENERATION__PROPOSAL_BACKLOG_CAP=10`.

Generators file **proposals**, not eligible work: Weave labels its beads
`weave-generated` and Pulse `pulse-finding`, each beside `proposal-pending`
and `human`, and the eligible-ready count excludes them until an operator
admits them (removes `proposal-pending` and `human`). Generating therefore
never raises a workspace back above `low_water_reserve`. Without a bound, a
workspace below the reserve received a new proposal pass every lease period
— 4,897 proposals across 57 repositories in 3.5 days, none admitted
(needle-b117f398).

`proposal_backlog_cap` is that bound. After a worker wins the lease for a
workspace below the reserve, the gate counts the workspace's **open** beads
that carry `proposal-pending` and a generator provenance label
(`weave-generated` or `pulse-finding`, counted together). At or above the
cap it withholds the override, emits `generation.gate_evaluated` with reason
`proposal_backlog`, and the generator falls back to its ordinary cooldown —
which, for the fleet-wide Weave that only runs under the override, means it
moves on to the next workspace. Closed, deferred, and admitted beads do not
count, nor do Unravel's `unravel-proposal` alternatives. The won lease is kept,
so the inventory query runs at most once per workspace and strand per
`lease_ttl_secs`. If the inventory cannot be read the gate reports
`gate_disabled` and also falls back to the ordinary cooldown.

The cap is a threshold, not a quota: one permitted pass may still file up to
the generator's `max_beads_per_run`, so the backlog can exceed the cap by that
much before the next check withholds the override. Set it to `0` only to
restore the unbounded pre-cap behaviour.

Gate reasons reported on `generation.gate_evaluated`: `low_water` (override
granted), `contended` (another worker holds the lease), `backlog_healthy`
(eligible work meets the reserve), `proposal_backlog` (cap reached), and
`gate_disabled` (disabled, zero reserve, or the backlog could not be counted).

### Reflect and Learning Context (legacy, off by default)

Since N-T15 (plan section 4.4 step 0, ADR-026) the legacy Reflect
consolidator and everything it feeds are **off by default**. Its output —
`.beads/learnings.md`, `.beads/skills/`, decision and drift files — is
count-reinforced transcript scrape, which ADR-026 classifies as candidate
input rather than validated knowledge. A default-configured worker therefore:

- runs no Reflect pass (`strands.reflect.enabled: false`);
- builds prompts with **no** `## Workspace Learnings` or global-learnings
  section (`strands.learning.inject_legacy_learnings: false`);
- never writes to CLAUDE.md, and on boot strips any marker-fenced
  `<!-- needle-learning:* -->` block a previous placer run left there
  (`strands.reflect.claude_md_placement: false`) — text outside the markers
  is never touched;
- caps whatever learning-derived context it does inject (matched skills, or
  the legacy files when opted back in) at
  `strands.learning.max_learning_context_bytes` (default 8192). Configured
  `prompt.context_files` are operator policy and are never truncated.

What a retried bead *is* told is its own attempt history (plan revision 31
leaf R3). Every resolved attempt is appended to
`<workspace>/.beads/traces/<bead>/attempts.jsonl` — outcome, terminal reason,
exit code, commits it left, and a bounded, sanitized failure summary (the
rejecting gate's output, or the stream's terminal envelope plus a stderr
tail). The bounded newest five are mirrored into bead-rs structured data
(`bead data get --id <bead> --namespace needle-attempts`) so a worker on
another host sees them, and they survive `bead update --notes`, which
replaces notes. The newest attempts render into the `{failure_history}`
variable of the pluck and split templates as a "Previous attempts on this
bead" section that tells the agent not to repeat what already failed.

```yaml
strands:
  learning:
    failure_history:
      enabled: true            # record attempts and inject the history
      max_attempts: 3          # newest attempts rendered into the prompt
      max_bytes: 4000          # byte cap on the rendered section
      sync_to_bead_data: true  # mirror into bead-rs `data` (needs bead-rs >= 0.2.6)
      evidence:
        enabled: false         # capture structured transcript/gate evidence
        max_bytes: 2400        # serialized evidence cap per failed attempt
```

When enabled, each non-verified attempt also carries a bounded
`failure_evidence` object. It contains the final assistant message, the last
few failed tool results with a normalized signature and short excerpt, and the
first useful error block for each failing gate. Content is sanitized before it
is truncated; if sanitization cannot be constructed, an explicit blocked
marker is recorded instead of dropping the evidence. Timeouts and crashes use
the partial transcript available at resolution time. This wire is off by
default and does not change the existing `failure_summary` field.

On a retry (attempt ≥ `min_attempt`) NEEDLE can also ask an external command
for **prior fixes** of the failure and inject them as a bounded, clearly
labelled hints section (`{prior_fixes}`, after the attempt history). The
command gets one JSON request on stdin — `{bead_id, title, workspace,
attempt, failure_summary, terminal_reason}` — and answers with JSON lines
`{id, source, title, text}`, best first. A non-zero exit, a timeout or
malformed output yields no hints and never fails the dispatch. The IDs that
reached the prompt are emitted as `prompt.memory_retrieved` (the exposure
record). Retrieval reads; it never promotes anything (ADR-026 L0).

```yaml
strands:
  learning:
    retrieval:
      enabled: true
      # This fleet: the transcript knowledge graph (60k sessions, 22k error
      # signatures) queried by exact error-signature hash, FTS fallback.
      command: "python3 /home/coding/agent-transcript-archive/scripts/graph_query.py prior-fixes --limit 5"
      timeout_secs: 20
      max_results: 3
      max_bytes: 3000
      min_attempt: 2
```

The files on disk are left in place as the untrusted candidate corpus for the
N-T13 migration. To restore the pre-N-T15 behaviour byte-for-byte:

```yaml
strands:
  reflect:
    enabled: true
    drift_enabled: true
    claude_md_placement: true
  learning:
    inject_legacy_learnings: true
    max_learning_context_bytes: 1000000
```

---

## Telemetry Configuration

NEEDLE emits structured telemetry (logs, metrics, traces) to multiple sinks.

### File Sink (Local Logs)

```yaml
telemetry:
  file_sink:
    enabled: true               # Write logs to files (default: true)
    log_dir: null               # Null = use workspace.home/logs
    retention_days: 30          # Delete logs older than this (default: 30)
```

### Stdout Sink (Console Output)

```yaml
telemetry:
  stdout_sink:
    enabled: false               # Print to stdout (default: false)
    format: normal               # minimal | normal | verbose (default: normal)
    color: auto                 # auto | always | never (default: auto)
```

### OTLP Sink (OpenTelemetry Export)

```yaml
telemetry:
  otlp_sink:
    enabled: false               # Export to OTLP collector (default: false)
    endpoint: "http://localhost:4317"  # gRPC endpoint
    protocol: "grpc"            # grpc | http
    timeout_secs: 10            # Request timeout (default: 10)
    compression: "gzip"          # gzip | none | zstd
    tls:                        # Canonical TLS configuration
      insecure: false           # Disable TLS verification (not recommended for production)
      ca_file: ""               # Path to custom CA certificate (empty = system trust store)
    headers: []                 # e.g. ["Authorization: env:NEEDLE_OTLP_AUTHORIZATION"]
    resource_attributes: []     # Format: "key=value"
    metrics_interval_secs: 10   # Metrics export interval (default: 10)
    service_namespace: "needle-fleet"
```

The mapping above is the canonical representation in v0.3.1 and later. For
upgrade compatibility, legacy `tls: none` and `tls: tls` values are still
accepted and normalize to `{insecure: true, ca_file: ""}` and
`{insecure: false, ca_file: ""}` respectively. Convert those values to the
mapping above when editing a config; unsupported values such as `mtls` produce
a validation error before the worker starts.

If the collector requires authorization, keep the secret out of YAML and use
an environment reference in `headers`, for example
`Authorization: env:NEEDLE_OTLP_AUTHORIZATION`. The environment variable must
contain the complete header value (such as `Bearer <token>`).

Workers also load an optional operator-managed environment file at
`~/.config/needle/workers/env` before launch. Use one `KEY=VALUE` assignment per
line; comments and blank lines are accepted. Keep the file mode `600`. To
materialize it from the operator's secret store without putting the value in
the repository, pipe the selected field into the file:

```text
bao kv get -field=<key> secret/<cluster>/<app> > ~/.config/needle/workers/env
chmod 600 ~/.config/needle/workers/env
```

The file is applied by both `needle run` and supervisor-launched workers. A
missing file leaves the inherited environment unchanged. Launch warnings never
include file contents.

### Webhooks (Hooks)

```yaml
telemetry:
  hooks:
    - event_filter: "outcome.*"         # Glob pattern matched against event_type
      command: "/path/to/alert.sh"      # Shell command (event JSON via stdin)
      url: "https://hooks.slack.com/..."  # Webhook URL (optional)
```

---

## Health Configuration

```yaml
health:
  # Heartbeat interval in seconds (default: 30)
  heartbeat_interval_secs: 30

  # Heartbeat TTL in seconds (default: 300)
  # Heartbeats older than this are considered stale
  heartbeat_ttl_secs: 300

  # Directory for heartbeat files (default: state/heartbeats under workspace.home)
  heartbeat_dir: null
```

---

## Workspace and Adapter Health

Two fingerprint detectors share one window policy. The gate detector (N-T22)
degrades a *workspace* when one verification-failure fingerprint dominates
recent failures across distinct beads. The adapter detector (N-T23) degrades
an *adapter* when one infrastructure-shaped failure signal — a stream
envelope reporting an API error, exit code 124/126/127 or a signal, a crash,
a missing agent binary — dominates that adapter's recent failures across
distinct beads. An ordinary non-zero exit is a task result and is never
fingerprinted, so an agent that legitimately exits 1 cannot look like an
outage.

While an adapter is degraded, failures carrying its fingerprint resolve as
`infrastructure_failure` with no failure count (on 2026-09-10 the
`claude-print` watchdog's 341 exit-124 kills were all booked as bead
failures), and every worker on that adapter holds before claiming until the
cooldown since the last such failure elapses. A verified success on the
adapter lifts the degradation immediately. State lives in
`~/.needle/state/provider-health/`; `needle stats --by adapter|model|workspace`
shows the `INFRA` column these resolutions land in.

`provider_keyed_health` (N-T51, default `false`) keys that state by the
adapter's configured provider instead of the adapter: every adapter behind
one gateway — the GLM adapters on `zai-proxy`, for instance — shares one
degradation, so a storm on one trips the provider for all of them, their
same-shaped failures resolve as infrastructure together, routing evidence
excludes the whole group at once, and a verified success on any member
restores it. The `provider.degraded`/`provider.restored` events carry the
health key and the affected adapters either way. Adapters that declare no
provider keep their own state under both settings, and adapter-keyed state
files written before the flag was enabled migrate into the provider's file
without losing an active degradation.

Stream-derived provider health uses a separate `(adapter, provider)` window:
`provider_error_window_seconds` defaults to 1800 (30 minutes),
`provider_error_degraded_threshold` defaults to `0.50`, and
`provider_error_restored_threshold` defaults to `0.20`. The edge is not
evaluated until `provider_error_min_attempts` (default `5`) attempts exist,
which prevents a single provider error from flapping routing health. The state
stores only attempt counts and categorical classes, never provider error
bodies.

```yaml
workspace_health:
  fingerprint_window_seconds: 7200      # sliding window for both detectors
  fingerprint_window_max_failures: 20
  fingerprint_min_window_failures: 5    # failures before a trip is evaluated
  fingerprint_trip_ratio: 0.80          # share one fingerprint must cover
  fingerprint_min_distinct_beads: 3     # beads a fingerprint must span
  adapter_health_enabled: true          # N-T23 adapter detector
  adapter_degraded_cooldown_secs: 300   # claim hold after the last degraded failure
  provider_keyed_health: false          # N-T51: one health per provider, off by default
  provider_error_window_seconds: 1800   # N-T23 stream-error window (30 minutes)
  provider_error_degraded_threshold: 0.50
  provider_error_restored_threshold: 0.20
  provider_error_min_attempts: 5
```

---

## Validation Configuration

### Language-Default Gates (plan 4.4 step 6)

A workspace whose `.needle.yaml` declares no `gates:` (or `verification:`)
is judged by the gate its build files imply; an explicit `gates: []` opts
out, and a declared list always wins. `needle gates --workspace PATH` prints
the resolution. The gate is named `default_<language>` in gate reports and
the attempt ledger.

When `scripts/definition-of-done.sh` exists and the fallback is enabled, its
command runs before a language default is considered. The repository's own
acceptance script may include checks that `cargo check` or `go build` cannot
cover.

| Build file | Builtin command | Note |
|---|---|---|
| `Cargo.toml` | `cargo check --all-targets --quiet` | cheap, uses the shared cargo cache |
| `go.mod` | `go vet ./...` then `go build ./...` | |
| `pyproject.toml` / `setup.py` / `setup.cfg` / `requirements.txt` | none | set `validation.default_gates.python` |
| `package.json` with a real `test` script | none | set `validation.default_gates.node` |

Python and Node deliberately have no builtin: gates run in a clean
extraction of committed state, which has no virtualenv and no
`node_modules`, so `pytest` and `npm test` failed every time there on
2026-09-12 (25 false failures, two workspaces degraded) before the builtin
was removed. Configure a command that works in the extraction — one that
installs dependencies first, or a byte-compile step — per host or per repo.

```yaml
validation:
  default_gates:
    enabled: true
    rust: []      # empty = builtin
    go: []
    python: ["python3 -m compileall -q ."]
    node: ["npm ci --silent && npm test --silent"]
```

```yaml
validation:
  # Timeout for gate execution in seconds (default: 50)
  outcome_timeout_seconds: 50

  # Maximum bytes of gate command stderr captured on failure (default: 4096)
  stderr_cap_bytes: 4096
```

### Fallback gate opt-out (needle-66b015d6 part 3)

A workspace whose `.needle.yaml` declares no `gates:`/`verification:` and
implies no language default is judged by the built-in fallback gate. The gate
is armed by default so the ~60 workspaces with no `validation:` section are
covered with no config change, and **every dispatch logs whether the gate was
armed or opted out** — a `WARN` carrying `validation.fallback_gate is false`
explains a gate-less close from the logs alone.

A workspace opts itself out in its own `.needle.yaml` (resolved per
bead-workspace at dispatch time, like `gates:`; a non-boolean value fails the
config parse):

```yaml
# <workspace>/.needle.yaml
validation:
  fallback_gate: false   # skip the built-in gate for this workspace
```

The host-level `validation.fallback_gate` (global config) sets the default for
workspaces that do not set the key; an explicit per-workspace value wins in
either direction. `fallback_gate` is the only `validation` key a workspace may
set — the rest of the section stays host-level and warns as non-overridable
workspace config.

---

## Stop Configuration

```yaml
stop:
  # Seconds `needle stop` waits for a signalled process tree to drain,
  # polling at a short interval, before naming the PIDs that are still
  # alive (default: 10).
  #
  # Killed workers exit gracefully over a few seconds, so verifying a kill
  # with no grace period reports cleanly-dying processes as orphans. Only
  # processes still alive after this window are reported — and exit non-zero.
  grace_period_secs: 10
```

---

## Attempt Archive Configuration

**Default off. NEEDLE users are not required to run any archive sink.** With
`attempt_archive.enabled: false` (the default) this section has no effect at
all: no spool directory is created and trace retention behaves exactly as it
did before the section existed.

When enabled, NEEDLE bundles each finished dispatch attempt — the agent
transcript captured in the trace directory, the harness's own session
transcript when it can be located, and the exact prompt that was dispatched —
into one archive and writes it to a **local spool directory**. That is the
whole of NEEDLE's involvement: it never uploads, never holds a sink credential,
and never deletes from the spool. Uploading is a separate, optional,
operator-installed drain (`contrib/attempt-archive/`, see
`docs/attempt-archive.md`), and the spool layout is the only contract between
the two. ARMOR is the reference sink in this fleet; any S3-compatible endpoint,
or none, works.

The producer is `src/attempt_archive.rs`, called from the outcome handler
after A3 finalizes `metadata.json`. Each attempt yields
`<spool>/<host>/<workspace-slug>/<bead-id>/<attempt-id>.tar.zst` (Rust `tar`
and default-level Rust `zstd`; `.tar` when `compression: none`) and a sidecar
with the same stem. The bundle is fsynced and atomically renamed from a
`.partial` path before the sidecar is written and atomically renamed, so a
sidecar is the complete-pair commit marker. Bundle contents are exactly the
enabled `trace/`, `harness/`, and `prompt.md` entries; NEEDLE also records
`spooled.json` in the attempt trace directory after the pair is complete.
Spool failures leave the attempt outcome and local trace untouched, emit one
warning plus `attempt.archive_failed`, and do not make the attempt eligible
for archive-gated retention. Success emits `attempt.spooled`. The drain
validates the pair, uploads bundle then sidecar, and deletes both.

To install an unreleased local build safely (running workers pick the new
`:stable` up at their next bead boundary):

```bash
cargo build --release
target/release/needle upgrade --from-file target/release/needle   # :testing → canary → :stable
```

`--skip-canary` promotes without the canary suite. Never `cp`/`mv` onto
`~/.needle/bin/needle-stable` while workers run.

```yaml
attempt_archive:
  # Master switch. false (default) means nothing below has any effect.
  enabled: false

  # Where finished bundles are written for the drain to pick up. NEEDLE only
  # ever writes here; the drain reads and deletes. Tilde is expanded.
  spool_dir: ~/.needle/spool

  # What goes into each bundle.
  include:
    trace: true               # stdout.txt, stderr.txt, trace.jsonl, metadata.json
    harness_transcript: true  # the harness's own session file(s), by session_id
    prompt: true              # the exact BuiltPrompt bytes that were dispatched

  # zstd -> <attempt-id>.tar.zst (default); none -> <attempt-id>.tar
  compression: zstd

  # When true, trace retention may delete an attempt directory once its bundle
  # has been accepted by the spool. When false, retention is unchanged.
  prune_local_after_spool: true

  # `needle doctor` warns when queued bundles or the last drain are older than
  # this many hours (default: 6).
  doctor_warn_after_hours: 6
```

**Reload tier:** B (rebuild) for every key — a change takes effect at the next
cycle boundary, no restart.

**Scope:** global only. `attempt_archive` is not overridable from a workspace
`.needle.yaml` (it is listed in the non-overridable keys and produces a warning
there). The spool is a host resource, and whether a host archives at all is an
operator decision, not a repository's.

**Validation:** unknown keys anywhere under `attempt_archive` (including
`include.*`) are rejected when the configuration is loaded — the error names the
offending key — so a typo such as `uplaod:` fails fast instead of silently doing
nothing. The same key paths are accepted by the override key-path validator
(`validate_key_path`).

---

## Supervisor Configuration

```yaml
supervisor:
  # Path to supervisor's heartbeat file
  # (default: workspace.home/state/supervisor-heartbeat.json)
  heartbeat_path: null

  # Path to supervisor's control socket (optional)
  socket_path: null
```

---

## Audit Configuration

`needle audit` reconciles state already at rest and reports what it finds. It
never repairs anything. Every key below is read once per invocation of that
one-shot command, so the whole section is Tier A (live): a change applies to
the next run with no restart and no rebuild.

```yaml
audit:
  # The most beads `--file-beads` may create in one run (default: 3).
  #
  # A violation past the budget is still reported and still emits telemetry —
  # it is only the bead that is withheld. The cap exists because of what
  # happened without one: 931 of 946 self-filed alert beads were noise, and
  # the response to a noisy detector is to stop reading it, which is fatal for
  # a detector whose whole purpose is catching what nobody is watching.
  max_beads_per_run: 3

  # Bead store that owns a finding which resolves to no discovered workspace —
  # a fleet-scoped finding, say (default: the `workspace.default` directory).
  home_workspace: ~/NEEDLE

  # Factory-health thresholds. The defaults are the values the 2026-09-15
  # evidence was measured against, the run where one workspace took 22
  # attempts to zero verified closures and needle-ci stayed red for 20 h.
  factory:
    # Ledger window F1, F2 and F3 reconcile over (default: 72).
    window_hours: 72

    # Judged attempts a workspace needs inside the window before zero verified
    # closures counts as evidence rather than as a small sample (default: 10).
    min_attempts: 10

    # Percentage points by which verified yield on attempt tier >= 4 must
    # exceed tier-1 yield before the inversion is reported (default: 30).
    tier_inversion_points: 30

    # Rows each compared tier needs before the tiers are compared at all
    # (default: 20). A two-row tier can hold any rate whatsoever.
    tier_min_rows: 20

    # Costed rows an adapter needs before uncosted timeouts read as a defect
    # rather than as an adapter that never reported cost at all (default: 5).
    min_costed_rows: 5

    # Uncosted timeouts an adapter needs before the rule fires (default: 5).
    min_uncosted_timeouts: 5

    # How long a CI template must have been continuously red before it is
    # reported (default: 1). CI is allowed to be red for the minutes between
    # a bad push and its fix.
    ci_red_hours: 1

  # Learning-loop liveness (F5).
  loop:
    # Workspaces whose learning loop must stay alive. Empty — the default —
    # means `audit.home_workspace` alone.
    workspaces: []

    # Days without a closed `learning-loop` bead before the loop counts as
    # stalled (default: 3).
    #
    # A closed bead's `updated_at` stands in for its close time, because
    # bead-rs exposes no close timestamp. The approximation can only run late
    # — an edit after the close moves it forward, never back — so it can only
    # make this rule quieter, never noisier.
    stall_days: 3

  # A verification gate red at pristine HEAD (F6). Reads the per-bead attempt
  # journals (`.beads/traces/*/attempts.jsonl`) of every discovered workspace.
  gate_red:
    # Hours of attempt journals the rule reads, ending at collection time
    # (default: 72). The audit runs daily, so the window spans several runs.
    window_hours: 72

    # Distinct beads the same gate must have failed (`work_failure`,
    # `gate:<name>`) since the workspace's newest verified closure inside the
    # window before the gate counts as red at HEAD (default: 2). One bead
    # failing a gate is a bad change; several, with nothing verified in
    # between, is the gate.
    min_beads: 2

  # A checkout whose tree lags its own HEAD (F7). Runs read-only git
  # (`--no-optional-locks`) in every discovered workspace.
  tree_drift:
    # Tracked paths outside `.beads/` whose index or worktree content matches
    # an older commit than HEAD before the checkout is reported (default: 3).
    # Above one so a deliberate single-file revert in progress does not file
    # a P0; the 2026-10-16 drift in ~/NEEDLE was 85 paths.
    min_paths: 3

    # Commits touching the differing paths searched for that older content
    # (default: 500).
    history_commits: 500
```

The `factory` predicate group and the keys each rule reads:

| Rule | Severity | Reads |
|------|----------|-------|
| `F1_WORKSPACE_NO_VERIFIED_CLOSURES` | violation | `window_hours`, `min_attempts` |
| `F2_LATE_TIER_YIELD_INVERSION` | violation | `window_hours`, `tier_min_rows`, `tier_inversion_points` |
| `F3_UNCOSTED_TIMEOUTS` | violation | `window_hours`, `min_costed_rows`, `min_uncosted_timeouts` |
| `F4_CI_RED` | violation | `ci_red_hours` |
| `F5_LEARNING_LOOP_STALLED` | violation | `loop.workspaces`, `loop.stall_days` |
| `F6_GATE_RED_AT_HEAD` | violation | `gate_red.window_hours`, `gate_red.min_beads` |
| `F7_STALE_TREE_DRIFT` | violation | `tree_drift.min_paths`, `tree_drift.history_commits` |
| `I_CHECKLIST_DRIFT` | informational | bead inventories only — no threshold |

`F5_LEARNING_LOOP_STALLED` escalates rather than filing ordinary work. It fires
when the fleet has failed to move the learning loop, so handing the bead back to
the fleet would return the problem to its cause. The bead it files therefore
carries `escalation`, which `strands.pluck.exclude_labels` excludes by default,
and the run writes a brief to `~/.needle/state/escalations/<RULE>--<scope>.md`
for an interactive session or a stronger-model lane. The brief is rewritten in
place per rule and scope, never duplicated, and the filed bead names its path.
Nothing is reassigned or re-prioritised automatically.

`F6_GATE_RED_AT_HEAD` is filed as an operational defect: at P0, carrying
`operational-defect`, and never `human` or `proposal-pending` — it needs no
admission, because every attempt dispatched to the workspace until the gate is
fixed is spent for nothing. Its detail names the gate command, every failing
bead and each failing attempt's timestamp. One bead per (workspace, gate) is
kept across runs through the usual evidence signature. Added after NEEDLE's own
`gate_1` stayed red at pristine HEAD from 2026-10-08 while its fix waited five
days as a held proposal (needle-9c66c160).

`F7_STALE_TREE_DRIFT` is filed the same way. It reports a checkout whose
tracked files (outside `.beads/`) differ from HEAD and hold content — or an
absence — the path had in an older commit, which is the tree a branch ref
leaves behind when it is moved with `git update-ref`, `git reset --soft` or
`git branch -f`. Ordinary in-flight edits hold content no commit ever had and
are never counted. A checkout mid-merge or mid-rebase is reported as an input
that could not be judged rather than as drift. One bead per workspace is kept
across runs (needle-8879251b).

Informational rules (prefixed `I_`) report states that are correct as-is and
must never be repaired automatically. They still drive exit code 1, because
"clean" has to mean "nothing here needs a human".

---

## Improvement Loop Configuration

The measured autonomous improvement loop (ADR-029, plan section 4.10). NEEDLE
proposes its own improvements from the attempt ledger, admits them through an
explicit policy, and keeps them only when an impact receipt shows the
acceptance measure actually moved. The operator reads receipts; nobody curates
proposals.

Every key is read once per `needle improve` invocation, so the section is
Tier A (live): a change applies to the next run with no restart.

```yaml
improvements:
  # Whether the loop runs at all (default: false).
  #
  # `needle improve` exits with a message and does nothing while this is
  # false. `needle improvements` — the read-only view — works regardless,
  # because seeing what the loop *would* propose must not require enabling it.
  enabled: false

  # Days of attempt ledger each run generates proposals from (default: 7).
  window_days: 7

  admission:
    # Decide everything, admit nothing (default: true).
    #
    # This is the plan's first activation step, and it is the default rather
    # than a convenience: a loop that files beads the first time somebody runs
    # the command is one nobody can safely try. A shadow run still records a
    # full decision per proposal, and still distinguishes "would have been
    # admitted" from "would have been refused anyway", so it tells you what
    # turning it off would do.
    shadow: true

    # Proposals admitted per day (default: 1).
    #
    # The plan's activation order starts at one admitted L4 proposal per day
    # and raises it only after two consecutive horizons of net-positive
    # receipts. The budget is read back from the decision journal, so a
    # restarted controller cannot admit a second one by forgetting the first.
    per_day: 1

    # Admitted proposals that may be open before backpressure applies
    # (default: 3). More proposals into a backed-up factory make the pile
    # deeper, not the factory faster.
    max_open_admitted: 3

    # Whether Gate D has been accepted (default: false). Until then, L5
    # proposals — deploy new policy or code, widen authority, weaken a safety
    # bound — are refused with a recorded reason.
    #
    # Setting this true does not itself satisfy Gate D; the plan's section 9
    # evidence does. It is the switch an operator throws *after* that evidence
    # exists, and ADR-027 forbids any automatic change from throwing it.
    gate_d_satisfied: false
```

### What the loop writes

Two append-only journals under the state root, both read by
`needle improvements`:

| Path | Contents |
| --- | --- |
| `~/.needle/improvements/decisions.jsonl` | One admission decision per proposal, admitted and refused alike |
| `~/.needle/improvements/receipts.jsonl` | One impact receipt per judged proposal |

Neither is ever rewritten. A receipt records a decision that was already
taken, and a rewritable audit trail records what the loop currently believes
rather than what it did.

### Commands

- `needle improve` — run one pass: generate, rank, admit. Honours the config
  above.
- `needle improvements` — read-only view of proposals, decisions, receipts and
  the rolling fleet trend. Writes nothing and needs no configuration.

---

## Environment Variable Overrides

Any config field can be overridden via environment variables with the `NEEDLE_` prefix and `__` as separator:

```bash
# Set agent default
export NEEDLE_AGENT__DEFAULT=claude-interactive

# Set timeout
export NEEDLE_AGENT__TIMEOUT=7200

# Set routing
export NEEDLE_AGENT__ROUTING__DEFAULT_ADAPTER=claude

# Set worker limits
export NEEDLE_WORKER__MAX_WORKERS=8
export NEEDLE_WORKER__IDLE_TIMEOUT=120

# Set workspace
export NEEDLE_WORKSPACE__DEFAULT=~/dev/my-project
```

---

## Complete Example Configuration

```yaml
# ~/.config/needle/config.yaml
worker:
  max_workers: 4
  idle_timeout: 60
  launch_stagger_seconds: 2
  scratch_sweep:
    enabled: true
    ttl_hours: 48
  worker_binary_path: /opt/needle/bin/needle  # Override only if needed

agent:
  default: claude
  timeout: 3600
  adapters_dir: ~/.config/needle/adapters
  routing:
    rules:
      - match_model: "(claude-)?(sonnet|opus|fable|haiku).*"
        adapter: claude
    default_adapter: claude
    strict: false

# Put this binding in the repository's .needle.yaml, not only global config.
bead_cli:
  backend: bead-forge

workspace:
  default: ~/dev/my-project
  home: ~/.needle
  labels:
    - rust
    - api

strands:
  pluck:
    exclude_labels: []
    lanes: []
    split_after_failures: 3
  explore:
    enabled: true
    workspaces: []
    workspace_root: ~/dev
    scan_interval_cycles: 1
    max_scan_interval_cycles: 8
    rediscovery_cycles: 60
    starvation_threshold_minutes: 15
  mitosis:
    enabled: true
    first_failure_only: true
    force_failure_threshold: 0
    max_depth: 0

telemetry:
  file_sink:
    enabled: true
    retention_days: 30
  stdout_sink:
    enabled: false
  otlp_sink:
    enabled: false

health:
  heartbeat_interval_secs: 30
  heartbeat_ttl_secs: 300

validation:
  outcome_timeout_seconds: 50
  stderr_cap_bytes: 4096

stop:
  grace_period_secs: 10

attempt_archive:
  enabled: false            # default off; see "Attempt Archive Configuration"
  spool_dir: ~/.needle/spool
```

---

## CLI Commands

### `needle doctor` — System Health Check

The `needle doctor` command performs comprehensive system health checks and optionally attempts automatic repairs.

#### Usage

```bash
needle doctor [--workspace <path>] [--repair] [--json]
```

#### Checks Performed

- **Config** — Validates configuration file syntax and structure
- **Workspace** — Checks workspace accessibility and `.beads/` presence
- **JSONL consistency** — Validates `.beads/issues.jsonl` integrity
- **SQLite integrity** — Checks bead store database integrity
- **Lock files** — Detects stale lock files (optional repair)
- **Bead backend** — Verifies bead CLI availability and compatibility
- **Worker registry** — Checks for orphaned worker entries
- **Heartbeat directory** — Validates heartbeat directory permissions
- **Heartbeat files** — Checks heartbeat file staleness
- **Peer status** — Reports active worker peers
- **Agent binary** — Verifies agent adapter binary availability
- **Adapter transforms** — Checks transform binary availability
- **Disk space** — Validates available disk space
- **Telemetry logs** — Checks telemetry log directory health

#### Exit Codes

| Code | Condition |
|------|-----------|
| **0** | All checks passed (or only warnings — warnings never cause non-zero exit) |
| **1** | One or more checks failed |

The exit code rule applies to both normal and `--repair` mode: repairs run first, then the exit code reflects the post-repair state.

#### Output Format

```
NEEDLE Doctor
────────────────────────────────────────────────────────────
[PASS]  Config                       valid
[FAIL]  Bead backend                 binary not found: nonexistent-backend
         └─ bead_cli.backend points to 'nonexistent-backend'
         └─ but no such binary exists on PATH
         └─ fix: cargo install --git https://github.com/jedarden/bead-rs --bin bead
────────────────────────────────────────────────────────────
12 passed, 1 warning(s), 1 failure(s).
Exit code 1: 1 failure(s).
Run `needle doctor --repair` to attempt automatic fixes.
```

A row with a known repair prints the same `fix` command the `--json` row
carries in its `fix` field.

When all checks pass:
```
────────────────────────────────────────────────────────────
13 check(s) passed.
```

#### JSON Output

`--json` replaces the human table with exactly one machine-readable document on
stdout (nothing else is printed there):

```json
{
  "rows": [
    {
      "name": "Bead backend",
      "status": "fail",
      "detail": "binary not found: nonexistent-backend",
      "fix": "cargo install --git https://github.com/jedarden/bead-rs --bin bead"
    }
  ],
  "summary": { "pass": 12, "warn": 0, "fail": 1 },
  "exit_code": 1
}
```

- `status` is `pass`, `warn` or `fail`; `detail` is the human message plus any
  indented detail lines, joined with newlines.
- `fix` is the command that repairs the row, or `null` when there is nothing to
  run. Every `fail` row a machine could act on carries one — bead CLI missing,
  `.beads/` missing, `.needle.yaml` missing, agent binary missing, transform
  binary missing.
- `exit_code` mirrors the process exit code, so a consumer reading either one
  sees the same verdict.

As a CI gate:

```bash
needle doctor --json | jq -e '.summary.fail == 0'
```

#### Use Cases

- **Pre-deploy validation** — Verify system health before starting workers
- **Troubleshooting** — Identify configuration or dependency issues
- **CI/CD gates** — Use exit codes for automated health checks in pipelines
- **Fresh container validation** — Quickstart gate for new deployments (see `needle-e759f7f3`)

## See Also

- [README.md](../README.md) — Project overview and quickstart
- [ADR-009](../docs/adr/009-external-adopter-hardening.md) — Background on `worker_binary_path` and validation configurability
- [Source code: src/config/mod.rs](../src/config/mod.rs) — Full struct definitions and defaults
