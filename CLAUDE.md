# NEEDLE Project Conventions

## Overview

NEEDLE (Navigates Every Enqueued Deliverable, Logs Effort) is a Rust bead worker
binary. It automates bead processing by running the workspace's configured
bead CLI (bead-rs `bead`, or bead-forge `bf` for explicitly bound legacy
workspaces) to select, claim, dispatch an AI agent, and handle outcomes.

## MSRV

Minimum Supported Rust Version: **1.95**, which is the build toolchain pinned
in `rust-toolchain.toml` (1.95.0).

The MSRV *is* the pin. Every `needle-ci` lane and every local build compiles
with it, so ordinary CI enforces the declaration. `scripts/check-msrv-drift.sh`
(run by the definition-of-done) fails when any workspace `rust-version`
(`Cargo.toml`, `crates/*/Cargo.toml`) differs from the pin's major.minor. To
adopt a newer compiler, bump the pin and every `rust-version` in one change.

History: the declaration read 1.75 from scaffolding until 2026-09-25, then
1.88, enforced by a separate `verify-msrv` needle-ci lane (bead
needle-c63fbb7f). That lane was removed on 2026-10-03 (needle-9cdd39b6,
needle-5e78a10d). It took 23 of a 37-minute median run, and NEEDLE is an
application with no crate dependents, so a floor below the build toolchain
protected only source builds on old compilers.

## Module Dependency Graph

```
cli
 └─ worker
     ├─ strand ─ bead_store ─ types
     ├─ claim  ─ bead_store, telemetry, types
     ├─ prompt ─ config, types
     ├─ dispatch ─ config, telemetry, types
     ├─ outcome  ─ bead_store, config, telemetry, types
     ├─ health   ─ config, telemetry, types
     ├─ bead_store ─ types
     ├─ telemetry  ─ types
     └─ config     ─ types
```

Leaf modules (no internal deps): `types`, `config`, `telemetry`, `bead_store`, `health`.

## Code Style

- No `unwrap()` or `expect()` in non-test code — use `?` with `anyhow`.
- All public functions return `Result<T>`.
- Telemetry must be emitted at every state transition and outcome.
- Match arms must be exhaustive — no catch-all `_` on outcome enums.
- Run `cargo clippy --all-targets -- -D warnings` before committing.
- Run `cargo fmt` before committing.

## Testing

- Unit tests live in `#[cfg(test)]` modules in each source file.
- Integration tests live in `tests/`.
- Do not use `tokio_test::block_on` — use `#[tokio::test]`.
- Test the public interface, not internals.

### Test Isolation Policy

**CRITICAL:** Any integration test that spawns the compiled `needle` binary as a real subprocess via `Command::new(CARGO_BIN_EXE_needle)` MUST isolate both `$HOME` and the Explore strand's scan root.

The Explore strand (enabled by default via `ExploreConfig::default_enabled()`) scans `workspace_root` (defaulting to `$HOME`) for bead workspaces. Without isolation, a test's spawned binary will leak into the real user environment and scan real repos, contaminating both the test and production bead stores.

**📖 Comprehensive isolation patterns documentation:** See `docs/testing-isolation-patterns.md` for detailed coverage of all 4 isolation patterns, decision trees, anti-patterns, and code examples. This policy is the summary; the full documentation includes when to use each pattern and common mistakes.

**Required isolation for subprocess tests:**

```rust
// Always set HOME to the test's tempdir
cmd.env("HOME", temp_dir.path())

// Optionally, disable Explore entirely via config if the test doesn't need it
// (prefer HOME isolation — it's more realistic and catches more bugs)
```

**Required isolation for in-process tests:**

Setting `HOME` only affects child processes. A test that builds a `Worker`
**in-process** (e.g. via a `test_config()` helper) never spawns one, so it
inherits `ExploreConfig::default()` — `workspaces: []` (auto-discover) with
`workspace_root` from `default_workspace_root()` -> `dirs_or_home("")`, the
real home directory. Pin the scan root explicitly:

```rust
config.strands.explore.workspace_root = temp_home.to_path_buf();
config.strands.explore.workspaces = Vec::new();
```

**Rationale:** This policy exists due to the 2026-07-20 contamination incident, where a non-isolated test created ~284 phantom beads across ~22 repos under fixture worker identifiers. See ADR-006 for full postmortem.

The in-process clause was added after 2026-08-05, when `test_config()` in
`tests/integration_tests.rs` — which isolated `workspace.default` and
`workspace.home` but not `strands.explore` — let an orphaned local
`integration_tests` binary roam into bead-forge's live store, mutate beads to
`in_progress` under assignee `echo-test-test-worker`, and truncate
`.beads/issues.jsonl` to 0 bytes (2302 beads, recovered from git). The
subprocess clause above was already in force and did not cover this shape.

**Do not run `cargo test` locally.** Full verification is the `needle-ci` workflow, which runs on push to `main`. **CI host change (2026-12-07):** iad-ci is retired (unschedulable since 2026-11-30, hard stop 2026-12-08 17:00 CT) and nothing should depend on it. `needle-ci` moves to the **Argo Workflows `ci` lane on ardenone-cluster** (namespace `ci`; templates vendored under `declarative-config/k8s/ardenone-cluster/ci/`; trigger is the shared `argo-events/ci-generic-sensor.yml` fed by the Forgejo push webhook `https://webhooks-ardenone-cluster.ardenone.com/ci-push`). Status per `declarative-config/docs/spot-exit/ci-move-list.md` row 1: **NEEDS-PORT on ardenone-cluster, port in progress** (declarative-config `ec425cd45`, `declarat-b622eb36`), tracked by `declarat-33d4f455`. Until its push cutover is enabled in the Sensor, a push may produce **no** workflow at all; an empty poll is not a green CI. The destination run is named `needle-ci-<first 12 of SHA>` and posts commit status context `ardenone-cluster/needle-ci`.

After pushing, poll for the triggered workflow and wait for it to complete:

```bash
# Record push time and SHA, then poll for the triggered workflow
PUSH_TIME=$(date -u +%Y-%m-%dT%H:%M:%SZ)
SHA=$(git rev-parse HEAD)
git push origin main

# Wait up to 40 min for the workflow to appear (mirror propagation is minutes,
# with real variance: ~3 min on one push 2026-10-23; another push never
# triggered at all).
# Reads go through the credential-free, read-only tailnet endpoint for
# ardenone-cluster (namespace `ci`); it cannot submit or delete. Match on the revision parameter, not
# creation time alone: a workflow that appears quickly may belong to an older
# queued push, and periodic `needle-ci-periodic-*` runs carry revision=main.
# If the loop exhausts empty, poll again later — mirror lag is not a green CI,
# and the periodic run (revision=main) is a fallback signal that HEAD is
# being built.
WF=""
for i in $(seq 120); do
  sleep 20
  WF=$(kubectl --server=http://traefik-ardenone-cluster:8001 -n ci \
    get workflows --sort-by=.metadata.creationTimestamp \
    -o jsonpath='{range .items[*]}{.metadata.name} {.metadata.creationTimestamp} {.spec.arguments.parameters[?(@.name=="revision")].value}{"\n"}{end}' \
    2>/dev/null | awk -v t="$PUSH_TIME" -v sha="$SHA" '$2 >= t && $1 ~ /^needle-ci-/ && $3 == sha {print $1}' | tail -1)
  [[ -n "$WF" ]] && break
done
echo "Workflow: $WF"

# Poll until done. "Running" can be pure ConfigMap-lock queue wait for an hour
# or more (runs serialize on a lock of 1) — check the pending node's message
# before diagnosing a stall. Completed workflow objects are TTL-reaped
# (needle-ci declares 1 h after success, 48 h after failure; the controller
# default for other templates is 5 min / 30 min).
for i in $(seq 60); do
  PHASE=$(kubectl --server=http://traefik-ardenone-cluster:8001 -n ci \
    get workflow "$WF" -o jsonpath='{.status.phase}' 2>/dev/null)
  echo "[$i] $WF phase=$PHASE"
  if [[ "$PHASE" == "Succeeded" || "$PHASE" == "Failed" || "$PHASE" == "Error" ]]; then break; fi
  sleep 30
done

# On failure, fetch logs from the retained pods. needle-ci overrides the
# controller-default podGC (OnPodCompletion) with `podGC: OnWorkflowSuccess`,
# so a failed run's pods are NOT deleted when they finish — read them instead
# of streaming while running or re-submitting. Something outside podGC reaps
# the pods eventually, so fetch promptly. The verify log ends with a
# "Definition of Done Summary" listing every failed check and exit code.
if [[ "$PHASE" != "Succeeded" ]]; then
  kubectl --server=http://traefik-ardenone-cluster:8001 -n ci \
    get pods -l workflows.argoproj.io/workflow="$WF" \
    -o custom-columns='NAME:.metadata.name,PHASE:.status.phase'
  for POD in $(kubectl --server=http://traefik-ardenone-cluster:8001 -n ci \
    get pods -l workflows.argoproj.io/workflow="$WF" \
    -o jsonpath='{range .items[?(@.status.phase=="Failed")]}{.metadata.name}{"\n"}{end}'); do
    kubectl --server=http://traefik-ardenone-cluster:8001 -n ci \
      logs "$POD" -c main --tail=200
  done
fi
```

If CI fails, add the log output as a note to the bead and do **not** close it. Fix the issue and push again.

## Commit Convention

```
feat(needle-XYZ): short description
fix(needle-XYZ): short description
test(needle-XYZ): short description
```

## Bead Workflow

> Historical/non-operational reference: `br` below is a retired shim alias
> for bead-forge, named only as an operational warning. It must never be
> invoked or emitted in a prompt template or doc.
<!-- retired-br: historical-only -->

The primary backend is bead-rs (`bead`); bead-forge (`bf`) remains supported
for explicitly bound legacy workspaces. Check `.needle.yaml` (`bead_cli.backend`)
and the `.beads/` layout (`.beads/config.json` = bead-rs, `.beads/config.yaml`
= bf) before running either CLI — do not infer the backend from which binaries
happen to be installed. **This repository's own workspace is bead-rs.** `br`
is a deprecated alias that survives only as a shim on some hosts — never
invoke it, and never emit it from a prompt template or doc. Never use one
backend's repair or import command on the other backend's database. Each
bead's body contains deliverables and acceptance criteria. Close beads with:

```bash
bead close BEAD_ID --reason "Summary of what was done"
```

Note `--reason`, not `--body`: `--body` is not a valid flag and the close will
fail. (bf uses the same `--reason` flag if you are working an explicitly
bf-bound legacy workspace.)

### Reopening Beads

When a closed bead needs to be revisited, use `bead reopen`:

```bash
bead reopen BEAD_ID
```

**Critical behavior:** `bead reopen` **clears the assignee**, making the bead
immediately claimable by any worker. This is intentional design (see ADR-018)
to prevent silent starvation where a reopened bead with a stale assignee would
become permanently unclaimable.

The reopen contract:
- Transitions status from `closed` to `open`
- Clears `assignee` (making the bead claimable)
- Clears `closed_at` and `close_reason`
- Clears `manual_blocked` flag
- Preserves full audit trail (previous assignee remains visible in history)

If you need a specific worker to continue a reopened bead, manually reassign
it after reopening with `bead update <id> --assignee <worker>`.

## Capabilities Negotiation

NEEDLE uses the `bead capabilities --profile native-v1` command to verify backend
compatibility at workspace-open time. This is **mandatory** for bead-rs backends.

**Required contract:** The command must return JSON with:
- `implementation: "bead-rs"` — backend identity verification
- `atomic_claim: true` — asserts atomic claim operations (critical for multi-worker safety)
- `statuses: ["open", "in_progress", "deferred", "closed"]` — all four required
- `schemas: [...]` — all three required URNs (issue, event, field-guide)

**Failure mode:** Missing or invalid capabilities cause workspace open to fail
closed. This is intentional — capability gaps can silently break safety guarantees.

**See:** `docs/capabilities-negotiation.md` for the full contract, validation logic,
and backend capability descriptors.

## Checkpoint Commits

When committing checkpoint changes (anything under `.beads/checkpoint/`), you
MUST commit the active root objects referenced by `current.json` and
`previous.json` alongside the pointer files. Use the provided script:

```bash
./scripts/commit-checkpoint.sh "chore: checkpoint commit with active root objects"
```

This ensures a fresh clone can verify checkpoint integrity. Never manually run
`git add .beads/checkpoint/` — it will either miss the active roots (broken
verification) or accumulate superseded objects (bloat). See
`docs/checkpoint-tracking.md` for details.

A standalone checkpoint-only invocation (nothing else staged or modified) is
debounced to at most one commit per 15 minutes per repo — a skip is not an
error, it means the changes stay uncommitted for the next invocation to pick
up. This never delays a commit that already has other, real work staged; that
one always lands immediately. Pass `--force` only when a checkpoint commit
must be visible right now (e.g. immediately before a release).
