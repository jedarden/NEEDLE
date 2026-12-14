# ex44 NEEDLE fleet policy

This directory makes the codinghome/ex44 worker capacity and backlog policy
reproducible. It registers 38 workers across the Z.ai, OpenAI, and Anthropic
provider pools; 36 can roam, while two workers remain scoped to their home
repositories: `claude-needle-01` to NEEDLE and `codex-luna-warp` to WARP.
Every roaming worker tries its listed home
workspace first, then may use the maintained-workspace frontier when that
route has no eligible work. Eight workers use GLM-5.3, fourteen use
GLM-5.3-Flash, eleven use Codex GPT-5.6 Luna, four use Codex GPT-6 Luna, and
one uses Claude. Live-session concurrency is enforced separately from the
number of registered workers.
Codex instance environments disable the fleet-wide GLM evidence router so
those fifteen workers remain Codex capacity rather than entering its 10% GLM
exploration sample.

## What this implements

1. **Rehabilitate the queue.** The deployed worker uses expired-quarantine
   recovery, so automatically quarantined beads return to selection after the
   hold expires. Human/manual holds remain hard exclusions.
2. **Finish high-leverage blockers first.** Pluck orders pinned candidates by
   open-dependent impact before normal priority/age tie-breakers.
3. **Fix routing.** `workers.tsv` removes the superseded CLASP route, keeps
   AgentScribe and irreversible-command-gate as the home-first routes for their
   assigned workers, and lets every worker fall back to roaming. This avoids
   idling a pinned worker while eligible work exists elsewhere. The home paths
   in `workers.tsv` are Pluck-first routes, not an Explore allowlist; the fleet
   leaves Explore's workspace list empty so recursive discovery also reaches
   repositories created after this manifest was written.
4. **Work the approved queue, then propose.** `fleet-policy.env` enables
   Generation and Weave (operator directive 2026-10-11, needle-1eb46f73) and
   keeps Pulse and Unravel disabled. Weave runs only after Pluck and Explore
   find nothing and only for a repository whose eligible-ready frontier is
   below the low-water reserve (5), at most five beads per pass and one pass
   per one-hour lease. Every bead it creates carries `weave-generated`,
   `proposal-pending` and `human`, so it still needs admission before
   dispatch; see the
   [productivity policy](../../docs/productivity-policy.md).
5. **Observe available work.** `needle-backlog-slo.timer` measures eligible
   inventory every five minutes. Minimum and target counts are zero: fleet
   capacity and unused quota do not justify creating tasks. Pending proposals
   are excluded from runnable inventory.
6. **Improve task yield.** Full agent-wallclock timeouts trigger Mitosis once
   90% of the configured timeout has elapsed. New beads should describe one
   bounded deliverable, name an executable acceptance check, and use dependency
   edges for work that touches the same file or function.
7. **Recover stuck routes.** Workers whose home queues repeatedly fail before
   Explore use the managed `~/.needle/roam-only` home. It has an explicit bead
   backend binding and no bead store, so home strands skip cleanly and Explore
   selects work from the recursive Explore discovery surface.
8. **Follow published releases.** The workers are standalone systemd units,
   so they do not run the release poller built into `needle supervise`.
   `needle-release-upgrade.timer` checks every six hours under a host-local
   lock. Its helper resolves the public `releases/latest` redirect instead of
   the shared-host GitHub API quota, downloads the platform binary and output
   transforms, verifies `checksums.txt`, and hands them to the canary-gated
   `needle upgrade --from-file` path. A newer release is staged to
   `needle-testing`, promoted atomically to `needle-stable` only after its
   canary passes, and picked up by workers at safe bead boundaries. An
   already-current or newer-than-published host is unchanged.
   `apply-ex44-fleet.sh` installs the helper next to the units, and `test.sh`
   runs the helper's `--self-test` alongside the unit-content assertions.
9. **Watch checkout drift across hosts.** `checkout-drift.timer` runs
   `bin/check-checkout-drift.py` every 15 minutes (needle-05eb7ee7). It
   read-only scans every git checkout under `~` here and pipes itself over
   SSH to lab and gmktec, so nothing is installed remotely. Per checkout it
   reports in-progress merge/rebase state with its age, unpushed commits
   with the age of the oldest, commits behind origin after a fetch
   (remote-tracking refs only — the one bounded write, `GIT_OPTIONAL_LOCKS=0`
   everywhere else), and modified paths under `.beads/checkpoint`. The
   report lands in `~/.local/state/checkout-drift/last-report.json`;
   findings page through the local telegram-relay with a 4h dedupe. The
   unit fails on purpose: exit 1 when a checkout has been mid-merge over an
   hour, has unpushed commits older than six hours, or is over 100 commits
   behind; exit 2 when a configured host could not be scanned, because a
   blind detector is not a clean run. `test.sh` runs the checker's
   `--self-test` and its unittest suite, whose AST allowlist test rejects
   any mutating git verb in the checker source.

The backlog audit intentionally counts selection eligibility rather than raw
open beads. It excludes active timed holds, manual/human work, and ordinary
deferred work while admitting an expired automatic quarantine marking.

## Explore scope

The fleet's general-purpose Explore configuration intentionally leaves
`strands.explore.workspaces` empty (or omitted), which enables recursive
discovery under `workspace_root`. A repository with a `.beads/` directory is
therefore picked up without editing this roster, including when it is created
after workers start.

An explicit, non-empty `workspaces` list is a deliberate pinning exception.
Use it only when a particular worker must be restricted to a fixed set of
repositories; it disables recursive discovery for that worker. The apply
script does not populate or maintain such a list.

## Validate and apply

```bash
fleet/ex44/test.sh
fleet/ex44/apply-ex44-fleet.sh --dry-run
fleet/ex44/backlog-slo.sh --table
fleet/ex44/apply-ex44-fleet.sh --start-new --retire-strays
```

The apply script backs up changed host files, enables exactly the manifest
units, starts only inactive workers when requested, and never restarts a
running worker. Route changes therefore take effect naturally at the next safe
service restart. `--retire-strays` disables and masks non-manifest instances
without stopping their current process.

Worker credentials remain in the host-only `worker-common.env`; neither the
manifest nor the shared policy contains secrets. To roll back, restore the
timestamped files under `~/.config/systemd/user` and `~/.config/needle`, run
`systemctl --user daemon-reload`, then restart only idle worker instances.

`needle-zai-governor` protects the proxy without fighting the manifest. It
scales the eight expansion workers (`glm-icg` and `glm-roam-18` through `24`)
between one and eight, for 15--22 active GLM workers including the fixed base.
The fifteen Codex workers and the Claude worker are outside this Z.ai-specific
controller. The total registered-service range is 31--38; excluding the two
home-pinned workers, the general roaming range remains 29--36 workers. The
home-first ICG worker is first in the pool and is therefore preserved by the
one-worker floor, but it can roam when ICG has no eligible work. A productive
window with no
recoverable 429 adds one worker. One independently affected request holds the
quota boundary; multiple affected requests or any terminal 429 remove one.
The separate 16-worker GLM base fleet is never disabled by this controller.
Scale-down disables the excess unit immediately but stops it only after NEEDLE
reports `EXHAUSTED` with no current bead; selectors and executors drain instead
of abandoning an epoch-fenced claim. A v3 state file starts at the prior
four-worker expansion ceiling, so the four new roamers are probed one per clean
window rather than enabled together.

The 2026-09-17 Z.ai concurrency experiment moved three workers to the Luna
adapter, then renamed their service identities to describe both model and
harness: `codex-luna-tradegraph`, `codex-luna-adc`, and
`codex-luna-needle-01`. Existing role suffixes keep the operational purpose
visible; the `codex-luna-*` prefix prevents dashboards and operators from
mistaking these workers for Z.ai-backed GLM capacity.

## Home routing after the TradeGraph cutover

The TradeGraph queue moved to lab (`queue.owner_host=lab`, needle-4164f30e), so
a codinghome worker homed on `/home/coding/tradegraph-platform` fails Pluck with
`workspace_queue_owner_mismatch`; with Explore off (`codex-luna-tgplat-01`/`-02`
before needle-182be85c) it could never work at all. No roster row may name that
path (`test.sh` asserts it), and the backlog SLO must not count it as a pool.

The four roam-only Codex workers were also idle: Explore exceeds its 120 s
wall-clock budget on every cycle and reports no work, and no Codex worker made a
single off-home claim in a full day. Pluck against a home queue does not have
that dependency, so needle-182be85c gave those workers, the two former
TradeGraph GLM slots and `glm-roam-22` real homes. Homes were chosen because
they are unstaffed, roam-accessible, hold at least seven eligible beads, have no
in-progress bead or live process, have been quiet for an hour, and are under
1 GB. The later GPT-6 redistribution in needle-5413ef37 retired the roam-only
canary and reused four historical service identifiers for the paired cohort.
Identifiers remain unchanged (they name the slot's history, not its current
home), so unit names, logs and claim history stay continuous.

Z.ai saturation guard: the productive GLM fleet (~19 workers) sits at the
throughput knee of about 16 concurrent sessions (roughly 80% of plateau throughput
at 13-15 sessions, 97% at 15-17). Roster changes must keep GLM mean concurrent
sessions at or above 15.5 and GLM launch-admission holds under 3% of time.

## Luna model comparison

The first canary put one GPT-6 Luna worker beside GPT-5.6 Luna on NEEDLE. It
produced no quality signal: all nine GPT-6 attempts and both matched GPT-5.6
attempts reached the common one-hour boundary or handler failure. The queue and
hard cap dominated the model comparison.

Needle-5413ef37 replaces that canary with four paired home queues. Utilities,
clustertop, bootstrap, and brand-kit each retain one GPT-5.6 Luna worker and
receive one GPT-6 Luna worker. Both profiles keep xhigh reasoning, the Codex
JSONL usage parser, the same timeout, and Explore fallback. Total Codex and
fleet concurrency remain fixed. Compare non-provisional attempts only after
both models have resolved work on each home:

```bash
/home/coding/.needle/bin/needle logs --since 7d \
  --filter event_type=attempt.resolved --format json |
  jq -s '
    ["/home/coding/utilities", "/home/coding/clustertop",
     "/home/coding/bootstrap", "/home/coding/brand-kit"] as $homes
    | [.[] | select(.data.workspace as $ws | $homes | index($ws))
      | select(.data.model == "gpt-5.6-luna" or .data.model == "gpt-6-luna")
      | select(.data.provisional == false)]
    | group_by([.data.workspace, .data.model])
    | map({workspace: .[0].data.workspace, model: .[0].data.model,
           attempts: length,
           verified_closes: (map(select(.data.outcome == "verified_success")) | length),
           failures: (map(select(.data.outcome == "work_failure")) | length),
           avg_minutes: ((map(.data.duration_ms // 0) | add) / length / 60000)})'
```

Use the redistribution activation timestamp as the lower bound so historical
GPT-5.6 attempts do not inflate its cohort. Keep worker assignments and prompts
fixed while collecting the comparison. Queue assignment is atomic but not
randomized, so report each home separately before aggregating. Codex attempt
costs are currently unreported; compare verified success per worker-hour and
latency rather than nominal cost.
