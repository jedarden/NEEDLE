#!/usr/bin/env bash
# Converge the lab bare-metal NEEDLE fleet to the policy tracked in this
# directory (needle-3d5c65d8, 2026-09-10).
#
# Installs:
#   needle.slice            -> ~/.config/systemd/user/needle.slice
#   needle-worker@.service  -> ~/.config/systemd/user/needle-worker@.service
#   trace-retention.{service,timer} -> ~/.config/systemd/user/
#   ../ex44/needle-release-upgrade{,.service,.timer} -> ~/.local/bin/, ~/.config/systemd/user/
#   workers.tsv instances   -> ~/.config/needle/workers/<identifier>.env
# and enables exactly the manifest instances. Any other needle-worker@<id>
# instance that is still enabled gets MASKED (not merely disabled): the
# 2026-09-09 right-size retired 12+ instances of the old 15-unit fleet, and a
# disabled unit can still be started by hand or by a stale tool loop — mask
# makes retired instances unstartable. With --install-cargo-wrapper, also
# installs bin/cargo, bin/cargo-remote, bin/node-remote, bin/npm and
# bin/rust-ci-gate -> ~/.local/bin/ (shared test-offload clients; opt-in
# because the operator and non-fleet agents use them too) and
# enables the wrapper-drift timer (fleet/lab/wrapper-drift.{service,timer}),
# which fails whenever a deployed wrapper stops matching the tracked copy —
# the 2026-08-12 codinghome cargo-remote clobber hid for five weeks because
# nothing made that comparison. --wrappers-only does just that wrapper +
# drift-watch half and skips the fleet convergence entirely; that is the
# codinghome form, since this manifest must not converge there.
#
# With --install-bead-router (opt-in; combinable with --wrappers-only), also
# runs bin/install-bead-router.sh: the bead-route router replaces
# ~/.local/bin/bead (the real binary moves to ~/.local/lib/bead-route/
# bead-real) and bead-routes.json becomes ~/.config/bead-route/routes.json,
# so each routed repo has ONE authoritative live bead store across hosts
# (README.md "bead-route"). The drift timer then also watches the router.
#
# Never touched:
#   ~/.config/needle/worker-common.env  (credentials; must already exist)
#   ~/.config/systemd/user/user.control/  (systemd set-property drop-ins)
#   existing needle.slice.d/ drop-ins     (set the same values as the fragment)
#
# Running workers are NOT restarted: `systemctl --user daemon-reload` only,
# so a converge never interrupts in-flight attempts. Restart an instance
# explicitly when you want it to pick up unit changes:
#   systemctl --user restart needle-worker@<identifier>
#
# Usage: apply-lab-fleet.sh [--dry-run] [--install-cargo-wrapper] [--wrappers-only]
#                           [--install-bead-router]
set -euo pipefail

SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SYSTEMD_DIR="$HOME/.config/systemd/user"
WORKERS_DIR="$HOME/.config/needle/workers"
MANIFEST="$SRC_DIR/workers.tsv"
ADAPTER_POLICY_CHECK="$SRC_DIR/../../scripts/check-adapter-cargo-environment.sh"

DRY_RUN=0
INSTALL_CARGO_WRAPPER=0
WRAPPERS_ONLY=0
INSTALL_BEAD_ROUTER=0
for arg in "$@"; do
    case "$arg" in
        --dry-run) DRY_RUN=1 ;;
        --install-cargo-wrapper) INSTALL_CARGO_WRAPPER=1 ;;
        --wrappers-only) WRAPPERS_ONLY=1 ;;
        --install-bead-router) INSTALL_BEAD_ROUTER=1 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

run() {
    if [[ "$DRY_RUN" == 1 ]]; then
        echo "  [dry-run] $*"
    else
        "$@"
    fi
}

# The remote test clients (needle-3d9c7a2a): cargo/cargo-remote offload to the
# ardenone-cluster ci lane; node-remote/npm run capped locally; rust-ci-gate is
# deprecated but retargeted. Keep in step with WRAPPERS in
# bin/check-wrapper-drift.sh.
install_cargo_wrappers() {
    for wrapper in cargo cargo-remote node-remote npm rust-ci-gate; do
        if ! cmp -s "$SRC_DIR/bin/$wrapper" "$HOME/.local/bin/$wrapper" 2>/dev/null; then
            echo "- installing ~/.local/bin/$wrapper (backing up previous)"
            if [[ "$DRY_RUN" != 1 ]]; then
                [[ -f "$HOME/.local/bin/$wrapper" ]] && \
                    cp "$HOME/.local/bin/$wrapper" "$HOME/.local/bin/$wrapper.bak-$(date -u +%Y%m%dT%H%M%SZ)"
                install -m 755 "$SRC_DIR/bin/$wrapper" "$HOME/.local/bin/$wrapper"
            else
                echo "  [dry-run] backup + install ~/.local/bin/$wrapper"
            fi
        else
            echo "- ~/.local/bin/$wrapper already current"
        fi
    done
    install_drift_units
}

install_drift_units() {
    # The drift check runs straight from this checkout, so the checker itself
    # cannot drift; it fetches origin/main for its reference, so a stale
    # checkout cannot hide upstream movement either (fleet/lab/bin/
    # check-wrapper-drift.sh for the exit-code contract).
    for unit in wrapper-drift.service wrapper-drift.timer; do
        if ! cmp -s "$SRC_DIR/$unit" "$SYSTEMD_DIR/$unit" 2>/dev/null; then
            echo "- installing $unit"
            run install -m 644 "$SRC_DIR/$unit" "$SYSTEMD_DIR/$unit"
        else
            echo "- $unit already current"
        fi
    done
    if [[ "$DRY_RUN" == 1 ]]; then
        echo "  [dry-run] systemctl --user enable --now wrapper-drift.timer"
    else
        systemctl --user enable --now wrapper-drift.timer
    fi
}

# bead-route (fleet/lab/bin/bead): one authoritative live bead store per routed
# repo. The installer validates the routing table, preserves the real bead as
# ~/.local/lib/bead-route/bead-real, swaps the router in with an atomic rename,
# verifies, and restores the previous binary on failure; it honors --dry-run
# itself. The drift timer then compares the router and routing table too.
install_bead_router() {
    echo "- bead-route router -> ~/.local/bin/bead"
    if [[ "$DRY_RUN" == 1 ]]; then
        "$SRC_DIR/bin/install-bead-router.sh" --dry-run "$SRC_DIR/bin/bead" "$SRC_DIR/bead-routes.json"
    else
        "$SRC_DIR/bin/install-bead-router.sh" "$SRC_DIR/bin/bead" "$SRC_DIR/bead-routes.json"
    fi
    install_drift_units
}

# --wrappers-only: for a host that runs the wrappers but not this manifest
# (codinghome). Installs the wrappers + drift units and nothing else — never
# the lab needle-worker convergence below.
if [[ "$WRAPPERS_ONLY" == 1 ]]; then
    echo "== wrapper + drift-watch install only (src: $SRC_DIR)"
    "$ADAPTER_POLICY_CHECK" --label codinghome --adapters-dir "$HOME/.config/needle/adapters"
    install_cargo_wrappers
    if [[ "$INSTALL_BEAD_ROUTER" == 1 ]]; then
        install_bead_router
    fi
    echo "== wrappers current"
    exit 0
fi

manifest_ids() {
    awk -F'\t' '$1 !~ /^#/ && NF >= 5 { print $1 }' "$MANIFEST"
}

echo "== lab fleet converge (src: $SRC_DIR)"

# Lab keeps its adapter YAMLs machine-local, so validate the counterpart set
# on this host before converging any units or worker environment files.
"$ADAPTER_POLICY_CHECK" --label lab --adapters-dir "$HOME/.config/needle/adapters"

# --- sanity: manifest rows are well-formed and workspaces exist -------------
while IFS=$'\t' read -r id ws agent delay explore; do
    [[ "$id" =~ ^(lab-|#) ]] || { echo "manifest row has bad identifier: $id" >&2; exit 1; }
    [[ -d "$ws" ]] || { echo "manifest row $id: workspace missing on this host: $ws" >&2; exit 1; }
done < <(awk -F'\t' '$1 !~ /^#/ && NF >= 5 { print $1"\t"$2"\t"$3"\t"$4"\t"$5 }' "$MANIFEST")

# --- units -------------------------------------------------------------------
for unit in needle.slice needle-worker@.service; do
    if ! cmp -s "$SRC_DIR/$unit" "$SYSTEMD_DIR/$unit" 2>/dev/null; then
        echo "- installing $unit"
        run install -m 644 "$SRC_DIR/$unit" "$SYSTEMD_DIR/$unit"
    else
        echo "- $unit already current"
    fi
done

for unit in trace-retention.service trace-retention.timer; do
    if ! cmp -s "$SRC_DIR/$unit" "$SYSTEMD_DIR/$unit" 2>/dev/null; then
        echo "- installing $unit"
        run install -m 644 "$SRC_DIR/$unit" "$SYSTEMD_DIR/$unit"
    else
        echo "- $unit already current"
    fi
done

# Canary-gated release poller, shared with codinghome (fleet/ex44). Both hosts
# are NixOS with /home/coding, so the helper and units apply unchanged. Lab sat
# on a hand-installed 0.6.36 for a week without it (needle-803b9ff4). A promoted
# :stable reaches running workers by re-exec at a bead boundary, never a restart.
for unit in needle-release-upgrade.service needle-release-upgrade.timer; do
    if ! cmp -s "$SRC_DIR/../ex44/$unit" "$SYSTEMD_DIR/$unit" 2>/dev/null; then
        echo "- installing $unit"
        run install -m 644 "$SRC_DIR/../ex44/$unit" "$SYSTEMD_DIR/$unit"
    else
        echo "- $unit already current"
    fi
done

# --- per-instance env files --------------------------------------------------
mkdir -p "$WORKERS_DIR"
run install -m 644 "$SRC_DIR/fleet-policy.env" "$HOME/.config/needle/fleet-policy.env"
run install -d "$HOME/.local/bin" "$HOME/.local/lib/needle-checkpoint"
run install -m 755 "$SRC_DIR/bin/needle-checkpoint-unwedge" "$HOME/.local/bin/needle-checkpoint-unwedge"
run install -m 755 "$SRC_DIR/../ex44/needle-release-upgrade" "$HOME/.local/bin/needle-release-upgrade"
for helper in commit-checkpoint.sh checkpoint-publish.sh checkpoint-set-v2.py; do
    run install -m 755 "$SRC_DIR/../../scripts/$helper" "$HOME/.local/lib/needle-checkpoint/$helper"
done
for publisher in needle-checkpoint-unwedge needle-checkpoint-unwedge-beadrs needle-checkpoint-unwedge-fleet; do
    for kind in service timer; do
        # These timers exist only on hosts with checkpoint publication enabled.
        [[ -f "$SYSTEMD_DIR/$publisher.$kind" ]] || continue
        run install -d "$SYSTEMD_DIR/$publisher.$kind.d"
        run install -m 644 "$SRC_DIR/checkpoint-publication-$kind.conf" \
            "$SYSTEMD_DIR/$publisher.$kind.d/productivity.conf"
    done
done
# Fleet-wide publication sweep (needle-4c858e12): publishes every bead-rs
# workspace under $HOME through the publication-only wrapper and pushes a
# branch only when every unpushed commit is checkpoint-only, at the same
# 15-minute cadence. Unlike the legacy per-repo publication units above, the
# sweep timer is enabled on every fleet host — it is what keeps the
# git-committed handoff channel current. The companion watchdog is enabled on
# every lab converge: a timed-out Type=oneshot can leave an OnUnitActiveSec
# timer active with NextElapseUSecMonotonic=infinity, and restarting only the
# timer does not create the service activation that re-arms it.
run install -m 755 "$SRC_DIR/bin/needle-checkpoint-sweep" "$HOME/.local/bin/needle-checkpoint-sweep"
run install -m 755 "$SRC_DIR/bin/needle-checkpoint-sweep-watchdog" "$HOME/.local/bin/needle-checkpoint-sweep-watchdog"
for kind in service timer; do
    run install -m 644 "$SRC_DIR/needle-checkpoint-sweep.$kind" "$SYSTEMD_DIR/needle-checkpoint-sweep.$kind"
done
for kind in service timer; do
    run install -m 644 "$SRC_DIR/needle-checkpoint-sweep-watchdog.$kind" "$SYSTEMD_DIR/needle-checkpoint-sweep-watchdog.$kind"
done
# Refresh the user manager before enabling units that may be newly installed.
run systemctl --user daemon-reload
run systemctl --user enable --now needle-checkpoint-sweep.timer
run systemctl --user enable --now needle-checkpoint-sweep-watchdog.timer
while IFS=$'\t' read -r id ws agent delay explore; do
    [[ "$id" =~ ^# ]] && continue
    target="$WORKERS_DIR/$id.env"
    content=$(printf 'NEEDLE_WS=%s\nNEEDLE_AGENT=%s\nNEEDLE_START_DELAY=%s\nNEEDLE_STRANDS__EXPLORE__ENABLED=%s\n' \
        "$ws" "$agent" "$delay" "$explore")
    if [[ -f "$target" ]] && [[ "$(cat "$target")" == "$content" ]]; then
        echo "- $id.env already current"
        continue
    fi
    if [[ -f "$target" && "$DRY_RUN" != 1 ]]; then
        # Preserve any operator-local values (recoverability over tidiness).
        cp "$target" "$target.bak-$(date -u +%Y%m%dT%H%M%SZ)"
    fi
    echo "- rendering $id.env"
    if [[ "$DRY_RUN" != 1 ]]; then
        printf '%s\n' "$content" > "$target"
        chmod 644 "$target"
    fi
done < "$MANIFEST"

# --- enable exactly the manifest; disable enabled strays ---------------------
for id in $(manifest_ids); do
    if ! systemctl --user is-enabled -q "needle-worker@$id.service" 2>/dev/null; then
        echo "- enabling needle-worker@$id.service"
        run systemctl --user enable "needle-worker@$id.service"
    else
        echo "- needle-worker@$id.service already enabled"
    fi
done

for link in "$SYSTEMD_DIR/default.target.wants"/needle-worker@*.service; do
    [[ -e "$link" || -L "$link" ]] || continue
    unit="${link##*/}"
    id="${unit#needle-worker@}"; id="${id%.service}"
    if ! grep -qx "$id" < <(manifest_ids); then
        echo "- DISABLING + MASKING stray unit: $unit (not in workers.tsv)"
        # `systemctl list-unit-files needle-worker@*` only reports the template
        # on some systemd versions, not enabled template instances. Enumerate
        # the target wants directly, then remove that enablement before masking.
        run systemctl --user disable "$unit"
        run systemctl --user mask "$unit"
    fi
done

# --- cargo wrappers + drift watch (opt-in: shared with non-fleet users) ------
if [[ "$INSTALL_CARGO_WRAPPER" == 1 ]]; then
    install_cargo_wrappers
fi
if [[ "$INSTALL_BEAD_ROUTER" == 1 ]]; then
    install_bead_router
fi

# --- reload (never restarts anything) ----------------------------------------
run systemctl --user daemon-reload
run systemctl --user enable --now trace-retention.timer
run systemctl --user enable --now needle-release-upgrade.timer

echo
echo "== fleet policy applied. Current state:"
systemctl --user list-units 'needle-worker@*' --no-pager --no-legend || true
echo
echo "== budget check (see README.md \"CPU budget accounting\"):"
systemctl --user show needle.slice -p CPUQuotaPerSecUSec -p MemoryMax -p MemoryHigh 2>/dev/null || true
echo
if [[ ! -f "$HOME/.config/needle/worker-common.env" ]]; then
    echo "NOTE: ~/.config/needle/worker-common.env is missing; workers will run without" >&2
    echo "shared fleet credentials (OTLP export auth). It is host-only by design —" >&2
    echo "create it on the host, never in this repo." >&2
fi
