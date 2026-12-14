#!/usr/bin/env bash
set -euo pipefail

SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="$SRC_DIR/workers.tsv"
ADAPTER_POLICY_CHECK="$SRC_DIR/../../scripts/check-adapter-cargo-environment.sh"

bash -n "$ADAPTER_POLICY_CHECK" "$SRC_DIR/apply-lab-fleet.sh"
grep -q 'EnvironmentFile=-%h/.config/needle/fleet-policy.env' "$SRC_DIR/needle-worker@.service"
for strand in GENERATION WEAVE PULSE UNRAVEL; do
    grep -qx "NEEDLE_STRANDS__${strand}__ENABLED=false" "$SRC_DIR/fleet-policy.env"
done
"$ADAPTER_POLICY_CHECK" --self-test

# The self-test exercises only synthetic fixtures: it stayed green while the
# checker misparsed lab's REAL adapter shape (systemd-run ... bash -c
# wrappers whose inner quotes use the '\'' escape idiom) and every
# apply-lab-fleet.sh run died at the policy gate (needle-01dea2ea). Check a
# checked-in mirror of lab's real adapter directory — refresh it from
# lab:~/.config/needle/adapters when that set changes (see testdata/README.md)
# — and the live host directory when one exists, so checker regressions
# against real shapes and live drift both fail here, not at the next deploy.
LAB_ADAPTER_MIRROR="$SRC_DIR/testdata/lab-adapters"
[[ -f "$LAB_ADAPTER_MIRROR/claude-code-glm-5.3-flash.yaml" ]] \
    || { echo "missing lab adapter mirror under testdata/lab-adapters" >&2; exit 1; }
"$ADAPTER_POLICY_CHECK" --label lab-mirror --adapters-dir "$LAB_ADAPTER_MIRROR"
if [[ -d "$HOME/.config/needle/adapters" ]]; then
    "$ADAPTER_POLICY_CHECK" --label "$(hostname)-live" --adapters-dir "$HOME/.config/needle/adapters"
fi

rows=$(awk -F'\t' '$1 !~ /^#/ && NF == 5 {print}' "$MANIFEST")
[[ "$(wc -l <<<"$rows")" -eq 6 ]]
[[ "$(cut -f1 <<<"$rows" | sort -u | wc -l)" -eq 6 ]]
[[ "$(awk -F'\t' '$1 !~ /^lab-/ {n++} END {print n+0}' <<<"$rows")" -eq 0 ]]
# gantry is the one Codex route; every other row is GLM.
[[ "$(awk -F'\t' '$3 != "claude-code-glm-5.3-flash" && $3 != "codex-gpt-5.6-luna-xhigh" {n++} END {print n+0}' <<<"$rows")" -eq 0 ]]
[[ "$(awk -F'\t' '$3 == "codex-gpt-5.6-luna-xhigh" {n++} END {print n+0}' <<<"$rows")" -eq 1 ]]
[[ "$(awk -F'\t' '$5 != "false" {n++} END {print n+0}' <<<"$rows")" -eq 0 ]]
# Archived repositories refuse pushes, so no worker there can ever close a task.
if grep -vE '^#' "$MANIFEST" | cut -f2 | grep -qxE '/home/coding/(tradegraph-platform|LOOM)'; then
    echo "workers.tsv names an archived repository" >&2; exit 1
fi
grep -q $'^lab-gantry\t/home/coding/gantry-rs\tcodex-gpt-5.6-luna-xhigh\t75\tfalse$' "$MANIFEST"
! grep -q $'^lab-codex-loom\t' "$MANIFEST"
! grep -q $'^lab-codex-tgplat\t' "$MANIFEST"
! grep -q $'^lab-needle\t' "$MANIFEST"
grep -q 'default.target.wants"/needle-worker@\*.service' "$SRC_DIR/apply-lab-fleet.sh"
grep -q 'systemctl --user disable' "$SRC_DIR/apply-lab-fleet.sh"
grep -q 'systemctl --user mask' "$SRC_DIR/apply-lab-fleet.sh"

# Both wrappers are tracked and installed by the same flag. Both must carry
# both hardenings: --slice keeps a needle.slice-contained worker's scope in
# needle.slice instead of app.slice (claudego-dd2fa6f4 for cargo-remote —
# the whole reason it was tracked — and claudego-4746d945 for bin/cargo's
# non-test fallback), and RuntimeMaxSec reaps a hung scope after 4h instead
# of never (needle-3d5c65d8).
for wrapper in cargo cargo-remote; do
    [[ -f "$SRC_DIR/bin/$wrapper" ]] || { echo "missing tracked wrapper: bin/$wrapper" >&2; exit 1; }
    bash -n "$SRC_DIR/bin/$wrapper"
done
for wrapper in cargo cargo-remote; do
    grep -q -- '--slice="$(current_slice)"' "$SRC_DIR/bin/$wrapper" \
        || { echo "bin/$wrapper lost --slice hardening" >&2; exit 1; }
    grep -q 'RuntimeMaxSec=14400' "$SRC_DIR/bin/$wrapper" \
        || { echo "bin/$wrapper lost RuntimeMaxSec" >&2; exit 1; }
done

# Drift check: parses, and its comparator detects every divergence shape.
bash -n "$SRC_DIR/bin/check-wrapper-drift.sh"
"$SRC_DIR/bin/check-wrapper-drift.sh" --self-test > /dev/null
grep -q 'wrapper-drift.timer' "$SRC_DIR/apply-lab-fleet.sh" \
    || { echo "apply-lab-fleet.sh does not enable the drift timer" >&2; exit 1; }
grep -q -- '--wrappers-only' "$SRC_DIR/apply-lab-fleet.sh" \
    || { echo "apply-lab-fleet.sh lost --wrappers-only" >&2; exit 1; }
grep -q 'enable --now needle-release-upgrade.timer' "$SRC_DIR/apply-lab-fleet.sh" \
    || { echo "apply-lab-fleet.sh does not enable the release-upgrade timer" >&2; exit 1; }
for f in needle-release-upgrade needle-release-upgrade.service needle-release-upgrade.timer; do
    [[ -f "$SRC_DIR/../ex44/$f" ]] || { echo "missing shared upgrade file fleet/ex44/$f" >&2; exit 1; }
done
bash "$SRC_DIR/../ex44/needle-release-upgrade" --self-test >/dev/null
# The wrappers-only exit must precede the manifest sanity loop, so codinghome
# never converges the lab manifest.
awk '/^if \[\[ "\$WRAPPERS_ONLY" == 1 \]\]; then/{w=NR} /^while IFS=\$.\t. read -r id ws agent delay explore; do/{if (w && NR < w) {print "wrappers-only exit is after the manifest sanity loop"; exit 1}}' "$SRC_DIR/apply-lab-fleet.sh"
for unit in wrapper-drift.service wrapper-drift.timer; do
    [[ -f "$SRC_DIR/$unit" ]] || { echo "missing drift unit: $unit" >&2; exit 1; }
done

# The fleet checkpoint sweep (needle-4c858e12) self-tests its census oracle
# against git fixtures.
"$SRC_DIR/bin/needle-checkpoint-sweep" --self-test

# A timed-out Type=oneshot can leave the OnUnitActiveSec timer active with no
# next elapse. The watchdog requests one service start, suppresses repeats,
# and clears its gate after the timer re-arms.
bash -n "$SRC_DIR/bin/needle-checkpoint-sweep-watchdog"
"$SRC_DIR/bin/needle-checkpoint-sweep-watchdog" --self-test
for unit in needle-checkpoint-sweep-watchdog.service needle-checkpoint-sweep-watchdog.timer; do
    [[ -f "$SRC_DIR/$unit" ]] || { echo "missing checkpoint sweep watchdog unit: $unit" >&2; exit 1; }
done
grep -q 'needle-checkpoint-sweep-watchdog.timer' "$SRC_DIR/apply-lab-fleet.sh" \
    || { echo "apply-lab-fleet.sh does not enable the checkpoint sweep watchdog" >&2; exit 1; }
grep -q 'TimeoutStartSec=3600' "$SRC_DIR/needle-checkpoint-sweep.service" \
    || { echo "checkpoint sweep timeout was not raised for lab" >&2; exit 1; }

# bead-route (needle-fdc34782): one authoritative live bead store per routed
# repo across hosts. The router, its installer, the routing table, and the
# checkpoint publisher guards run end to end against a fake bead and an ssh
# stub (isolated HOME; no network, no live store).
bash -n "$SRC_DIR/bin/install-bead-router.sh"
python3 -c 'import json, sys; json.load(open(sys.argv[1]))' "$SRC_DIR/bead-routes.json"
grep -q -- '--install-bead-router' "$SRC_DIR/apply-lab-fleet.sh" \
    || { echo "apply-lab-fleet.sh lost --install-bead-router" >&2; exit 1; }
python3 -B -m unittest discover -s "$SRC_DIR/tests" -p 'test_bead_route.py'

echo "lab fleet policy tests passed"
