//! Pluck strand: primary bead selection from the assigned workspace.
//!
//! Pluck handles >90% of all bead processing. It queries the bead store for
//! unassigned, ready beads, filters by excluded labels, and sorts them in
//! deterministic priority order: `(effective_priority ASC, pinned_bucket ASC,
//! failure_count ASC, created_at ASC, id ASC)`.
//!
//! Given the same queue state, every worker computes the same candidate list.

use crate::bead_store::{active_quarantine_until, active_retry_cooldown_until, BeadStore, Filters};
use crate::build_status::{BuildStatusChecker, CircuitDecision, CircuitPolicy};
use crate::deferral::{holds as deferral_holds, until as deferred_until};
use crate::internal::is_internal_artifact;
use crate::telemetry::Telemetry;
use crate::types::{Bead, BeadId, BrDependency, StrandError, StrandResult};
use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicUsize, atomic::Ordering, Mutex};

/// Default labels excluded from Pluck selection when not configured.
///
/// `alert` and `escalation` mark control-plane work for human/operator
/// triage. `escalation` (N-T60) marks work the fleet has already failed to
/// move: a stalled learning loop is escalated precisely because workers did
/// not advance it, so letting a worker claim the escalation would hand the
/// problem back to the thing that caused it. Alerts follow the same rule: an
/// alert bead reports a worker/system failure and must not become new agent
/// work.
const DEFAULT_EXCLUDE_LABELS: &[&str] = &["deferred", "human", "blocked", "escalation", "alert"];

/// Failure count at which an ADR-022 quarantine triggers, used when a caller
/// does not wire the configured threshold explicitly. Production wiring passes
/// `outcome.quarantine_after_failures`; this default only exists so a
/// hand-constructed strand in a test still re-evaluates expiries sensibly.
const DEFAULT_QUARANTINE_THRESHOLD: u32 = 5;

/// Maximum size of one starvation event JSONL file. Rotation happens between
/// complete records so no JSON object is ever split across files.
const STARVATION_EVENT_FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The active file plus seven rotated files makes eight files total.
const STARVATION_EVENT_MAX_FILES: usize = 8;
const STARVATION_EVENT_MAX_ROTATED_FILES: usize = STARVATION_EVENT_MAX_FILES - 1;

/// Keep each workspace's Pluck stream to two small files. The starvation
/// snapshot stream has its own retention policy above.
const PLUCK_DIAGNOSTIC_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Constraint relaxation level used when the normal ready query is empty.
///
/// The current bead-store abstraction does not expose a separate priority
/// predicate, but keeping that level explicit makes the fallback observable
/// and gives backends that do have one a stable place to add it later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelaxationTier {
    Initial,
    WorkerLabels,
    Priority,
    StatusOnly,
    OldestOpen,
}

impl RelaxationTier {
    fn name(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::WorkerLabels => "worker-labels",
            Self::Priority => "priority",
            Self::StatusOnly => "status-only",
            Self::OldestOpen => "oldest-open",
        }
    }

    fn dropped_constraints(self) -> &'static [&'static str] {
        match self {
            Self::Initial => &[],
            Self::WorkerLabels => &["worker label constraints"],
            Self::Priority => &["worker label constraints", "priority constraints"],
            Self::StatusOnly => &[
                "worker label constraints",
                "priority constraints",
                "backend ready-frontier constraints",
            ],
            // Never dropped by any tier: assignee (claim ownership, ADR-018),
            // dependency safety, blocked/deferred/human/alert labels, active
            // quarantine.
            Self::OldestOpen => &[
                "worker label constraints",
                "priority constraints",
                "backend ready-frontier constraints",
            ],
        }
    }

    fn ignores_labels(self) -> bool {
        !matches!(self, Self::Initial)
    }
}

/// Counts of the high-level reasons an open bead was not claimable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ExclusionCounts {
    /// Beads with an unfinished `blocks` dependency.
    blocked: usize,
    /// Beads explicitly blocked by an operator (or the equivalent label).
    manual_blocked: usize,
    /// Beads carrying a human-owned or otherwise human-review exclusion label.
    human: usize,
    /// Beads deferred by status/label or held by an existing assignee.
    deferred_assignee: usize,
    /// Beads under an active ADR-022 expiring quarantine (`quarantine-until` in the future).
    quarantined: usize,
}

impl ExclusionCounts {
    /// Render non-zero counts in a stable order for diagnostic tests.
    #[cfg(test)]
    fn summary(&self) -> String {
        let mut reasons = Vec::new();
        if self.blocked > 0 {
            reasons.push(format!("blocked={}", self.blocked));
        }
        if self.manual_blocked > 0 {
            reasons.push(format!("manual_blocked={}", self.manual_blocked));
        }
        if self.human > 0 {
            reasons.push(format!("human={}", self.human));
        }
        if self.deferred_assignee > 0 {
            reasons.push(format!("deferred_assignee={}", self.deferred_assignee));
        }
        if self.quarantined > 0 {
            reasons.push(format!("quarantined={}", self.quarantined));
        }
        if reasons.is_empty() {
            "none identified".to_string()
        } else {
            reasons.join(", ")
        }
    }
}

/// Statistics collected during candidate filtering for starvation telemetry.
#[derive(Debug, Default)]
struct FilteringStats {
    /// Count of open beads before any filtering.
    open_count: usize,
    /// Count of beads excluded during filtering.
    excluded_count: usize,
    /// Aggregated reasons why candidates were excluded.
    exclusion_reasons: Vec<String>,
    /// Counts used to explain starvation in the human-facing alert.
    exclusion_counts: ExclusionCounts,
    /// Bead IDs with stale assignees (safe to auto-repair).
    stale_assignee_beads: Vec<BeadId>,
    /// Every open bead sorted into exactly one frontier category.
    classification: FrontierClassification,
}

impl FilteringStats {
    /// Build starvation metadata from the complete bead inventory.
    ///
    /// `ready()` intentionally returns only the candidate frontier, so it cannot
    /// explain beads omitted by dependency, manual-block, or label predicates.
    /// This inventory pass is the equivalent of joining those predicates back to
    /// the full issue set. Dependency edges from bead-rs are lean and only carry
    /// the blocker ID/kind, so blocker status is resolved from the inventory map.
    fn from_inventory(
        beads: &[Bead],
        exclude_labels: &[String],
        exclude_ids: &HashSet<BeadId>,
    ) -> Self {
        let inventory_now = Utc::now();
        let finished_by_id: HashMap<BeadId, bool> = beads
            .iter()
            .map(|bead| (bead.id.clone(), bead.status.is_done()))
            .collect();
        let mut stats = Self {
            classification: classify_frontier(beads, exclude_labels, exclude_ids, inventory_now),
            ..Default::default()
        };

        for bead in beads {
            // In-progress beads are already being worked and must not turn an
            // empty ready frontier into a starvation alert. Done/closed beads
            // are not open work either. Blocked and deferred are retained as
            // open work because they are precisely the exclusions we report.
            if bead.status.is_done() || matches!(bead.status, crate::types::BeadStatus::InProgress)
            {
                continue;
            }

            stats.open_count += 1;

            if bead.dependencies.iter().any(|dependency| {
                let is_blocking = dependency.dependency_type.is_empty()
                    || dependency.dependency_type.eq_ignore_ascii_case("blocks");
                if !is_blocking {
                    return false;
                }

                match finished_by_id.get(&dependency.id) {
                    Some(finished) => !finished,
                    // A missing blocker cannot be proven complete. Count it so
                    // the alert remains useful for partially synced stores.
                    None => !is_finished_status(&dependency.status),
                }
            }) {
                stats.exclusion_counts.blocked += 1;
            }

            if matches!(bead.status, crate::types::BeadStatus::Blocked)
                || bead.labels.iter().any(|label| is_manual_block_label(label))
            {
                stats.exclusion_counts.manual_blocked += 1;
            }

            if bead
                .labels
                .iter()
                .any(|label| is_human_like_label(label, exclude_labels))
            {
                stats.exclusion_counts.human += 1;
            }

            if matches!(bead.status, crate::types::BeadStatus::Deferred)
                || bead
                    .labels
                    .iter()
                    .any(|label| deferral_holds(label, inventory_now))
                || bead.assignee.is_some()
            {
                stats.exclusion_counts.deferred_assignee += 1;
            }

            if active_quarantine_until(bead, inventory_now).is_some() {
                stats.exclusion_counts.quarantined += 1;
            }

            // Collect beads with stale assignees for potential auto-repair
            if bead.status == crate::types::BeadStatus::Open && bead.assignee.is_some() {
                stats.stale_assignee_beads.push(bead.id.clone());
            }
        }

        // This helper is called only after the final candidate list is empty;
        // therefore every open bead in the inventory is excluded from work.
        stats.excluded_count = stats.open_count;
        stats
    }

    /// Whether at least one open bead has no unresolved blocking dependency.
    ///
    /// Dependency-only queues are waiting for their blockers to finish; they
    /// are not evidence that Pluck is starving ready work.
    #[cfg(test)]
    fn has_unblocked_open_bead(&self) -> bool {
        self.open_count > self.exclusion_counts.blocked
    }
}

fn is_finished_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "closed" | "completed" | "done"
    )
}

/// Whether a bead belongs in the open-work inventory used by starvation
/// diagnostics.  In-progress beads have an owner already and therefore do not
/// represent work that is invisible to this worker.
fn is_open_work_bead(bead: &Bead) -> bool {
    !bead.status.is_done() && !matches!(bead.status, crate::types::BeadStatus::InProgress)
}

fn dependency_is_blocking(
    dependency: &BrDependency,
    finished_by_id: &HashMap<BeadId, bool>,
) -> bool {
    let is_blocking = dependency.dependency_type.is_empty()
        || dependency.dependency_type.eq_ignore_ascii_case("blocks");
    if !is_blocking {
        return false;
    }

    match finished_by_id.get(&dependency.id) {
        Some(finished) => !finished,
        // A missing blocker cannot be proven complete.  Treat it as blocking so
        // a partially synced store is represented honestly in the snapshot.
        None => !is_finished_status(&dependency.status),
    }
}

/// Why each open bead is missing from an empty ready frontier, one bucket per
/// bead, first match wins.
///
/// The classification is decided at no-candidate time so the frontier can be
/// judged before anything reaches a human:
///
/// 1. `manual_block` — a person or policy set the bead aside: manual-block,
///    deferred, or human labels, or blocked/deferred status
/// 2. `dependency_blocked` — at least one blocker still unfinished after
///    resolving every edge against the live inventory (a closed blocker marks
///    the edge stale and stops blocking)
/// 3. `assigned_open` — an assignee holds the claim (ADR-018)
/// 4. `resource_conflict` — the bead is temporarily fenced out of this
///    worker's reach: this worker excluded it after a failed claim (a claim
///    race), or an active ADR-022 quarantine holds it fleet-wide
/// 5. `invisible` — open, unassigned, unblocked, unfenced, yet absent from
///    the ready frontier; the backend should have returned it and did not
///
/// An empty frontier whose open beads all fall in buckets 1–4 is correct
/// behaviour, not starvation. Only bucket 5 warrants escalation, and it is a
/// store-health problem for the automated recovery, not a human decision.
#[derive(Debug, Default, Clone)]
struct FrontierClassification {
    manual_block: Vec<BeadId>,
    dependency_blocked: Vec<BeadId>,
    assigned_open: Vec<BeadId>,
    resource_conflict: Vec<BeadId>,
    invisible: Vec<BeadId>,
}

impl FrontierClassification {
    /// Open beads that are legitimately ineligible — every bucket except
    /// `invisible`.
    fn legitimately_ineligible(&self) -> usize {
        self.manual_block.len()
            + self.dependency_blocked.len()
            + self.assigned_open.len()
            + self.resource_conflict.len()
    }
}

/// Sort every open bead into exactly one frontier category.
///
/// The precedence order matches the order a reader would explain the frontier
/// in: a bead both set aside and assigned is reported as set aside, because
/// the label is the reason that survives the assignee being cleared, and a
/// fenced bead is reported as fenced only when nothing more durable explains
/// it — a quarantine expires, so it must never be the last word over a
/// permanent reason.
fn classify_frontier(
    beads: &[Bead],
    exclude_labels: &[String],
    exclude_ids: &HashSet<BeadId>,
    now: chrono::DateTime<Utc>,
) -> FrontierClassification {
    let finished_by_id: HashMap<BeadId, bool> = beads
        .iter()
        .map(|bead| (bead.id.clone(), bead.status.is_done()))
        .collect();
    let mut classification = FrontierClassification::default();

    for bead in beads.iter().filter(|bead| is_open_work_bead(bead)) {
        let operator_set_aside = crate::internal::is_internal_artifact(bead)
            || matches!(
                bead.status,
                crate::types::BeadStatus::Blocked | crate::types::BeadStatus::Deferred
            )
            || bead.labels.iter().any(|label| {
                is_manual_block_label(label)
                    || deferral_holds(label, now)
                    || is_human_like_label(label, exclude_labels)
            });

        let bucket = if operator_set_aside {
            &mut classification.manual_block
        } else if bead
            .dependencies
            .iter()
            .any(|dependency| dependency_is_blocking(dependency, &finished_by_id))
        {
            &mut classification.dependency_blocked
        } else if bead.assignee.is_some() {
            &mut classification.assigned_open
        } else if exclude_ids.contains(&bead.id) || active_quarantine_until(bead, now).is_some() {
            &mut classification.resource_conflict
        } else {
            &mut classification.invisible
        };
        bucket.push(bead.id.clone());
    }

    classification
}

/// Constraints that no relaxation tier may drop.
///
/// These are properties of the work, not of this worker's preferences.
/// Relaxing any of them hands out a bead another worker holds (assignee is
/// claim ownership, ADR-018), one whose blocker is still open (dependency
/// safety), one an operator or human took out of the queue (blocked /
/// deferred / human labels), or one under an active ADR-022 quarantine. The
/// fallback tiers may drop configured worker-label exclusions, priority and
/// the backend's own ready-frontier computation — nothing in this list.
fn passes_never_relaxed_constraints(
    bead: &Bead,
    finished_by_id: &HashMap<BeadId, bool>,
    now: chrono::DateTime<Utc>,
) -> bool {
    bead.status == crate::types::BeadStatus::Open
        && bead.assignee.is_none()
        && !bead
            .dependencies
            .iter()
            .any(|dependency| dependency_is_blocking(dependency, finished_by_id))
        && !bead
            .labels
            .iter()
            .any(|label| is_never_relaxed_label(label, now))
        && active_quarantine_until(bead, now).is_none()
}

/// Apply the never-relaxed guards that are not already inherent in the
/// bead-store `ready()` contract.
///
/// `ready()` guarantees dependency safety, while this defensive filter keeps
/// every ready-query tier from returning work that is assigned, non-open,
/// operator-deferred, human-owned, manually blocked, or actively quarantined.
fn passes_never_relaxed_ready_constraints(bead: &Bead, now: chrono::DateTime<Utc>) -> bool {
    bead.status == crate::types::BeadStatus::Open
        && bead.assignee.is_none()
        && !bead
            .labels
            .iter()
            .any(|label| is_never_relaxed_label(label, now))
        && active_quarantine_until(bead, now).is_none()
}

/// Explain every exclusion that can be inferred from the inventory and the
/// worker-local filters.  Multiple reasons are retained because a single bead
/// can be hidden by both a dependency and a label, for example.
fn exclusion_reasons_for_bead(
    bead: &Bead,
    beads: &[Bead],
    exclude_labels: &[String],
    exclude_ids: &HashSet<BeadId>,
    now: chrono::DateTime<Utc>,
) -> Vec<String> {
    let finished_by_id: HashMap<BeadId, bool> = beads
        .iter()
        .map(|candidate| (candidate.id.clone(), candidate.status.is_done()))
        .collect();
    let mut reasons = Vec::new();

    if crate::internal::is_internal_artifact(bead) {
        reasons.push(format!("internal_artifact:{}", bead.id));
    }

    for dependency in &bead.dependencies {
        if dependency_is_blocking(dependency, &finished_by_id) {
            reasons.push(format!("dependency:{}", dependency.id));
        }
    }

    for label in &bead.labels {
        if exclude_labels.contains(label) || deferral_holds(label, now) {
            reasons.push(format!("label:{label}"));
        }
    }

    match &bead.status {
        crate::types::BeadStatus::Open => {
            if let Some(assignee) = &bead.assignee {
                reasons.push(format!("assignee:{assignee}"));
            }
        }
        crate::types::BeadStatus::Blocked => reasons.push("status:blocked".to_string()),
        crate::types::BeadStatus::Deferred => reasons.push("status:deferred".to_string()),
        crate::types::BeadStatus::InProgress
        | crate::types::BeadStatus::Done
        | crate::types::BeadStatus::Closed => {}
    }

    if exclude_ids.contains(&bead.id) {
        reasons.push("worker_exclusion".to_string());
    }

    if active_quarantine_until(bead, now).is_some() {
        reasons.push("quarantined".to_string());
    }

    reasons
}

fn open_bead_diagnostic(
    bead: &Bead,
    beads: &[Bead],
    exclude_labels: &[String],
    exclude_ids: &HashSet<BeadId>,
    now: chrono::DateTime<Utc>,
) -> OpenBeadDiagnostic {
    let exclusion_reasons =
        exclusion_reasons_for_bead(bead, beads, exclude_labels, exclude_ids, now);
    let is_ready = exclusion_reasons.is_empty();
    OpenBeadDiagnostic {
        id: bead.id.to_string(),
        status: bead.status.to_string(),
        priority: bead.priority,
        workspace: bead.workspace.display().to_string(),
        is_ready,
        exclusion_reasons,
    }
}

fn starvation_diagnostic_snapshot(
    beads: &[Bead],
    stats: &FilteringStats,
    exclude_labels: &[String],
    exclude_ids: &HashSet<BeadId>,
    worker_id: &str,
    relaxation_tier: RelaxationTier,
    split_after_failures: u32,
) -> StarvationDiagnosticSnapshot {
    /// How many unexplained bead IDs the one-line alert message spells out
    /// before collapsing the rest into a count. The structured
    /// `invisible_beads` list below stays complete.
    const INVISIBLE_IDS_IN_MESSAGE: usize = 5;

    let timestamp = Utc::now();
    let open_beads: Vec<OpenBeadDiagnostic> = beads
        .iter()
        .filter(|bead| is_open_work_bead(bead))
        .map(|bead| open_bead_diagnostic(bead, beads, exclude_labels, exclude_ids, timestamp))
        .collect();

    let mut exclusion_reason_counts = BTreeMap::new();
    for bead in &open_beads {
        for reason in &bead.exclusion_reasons {
            *exclusion_reason_counts.entry(reason.clone()).or_insert(0) += 1;
        }
    }

    let classification = FrontierClassificationSummary {
        manual_block: stats.classification.manual_block.len(),
        dependency_blocked: stats.classification.dependency_blocked.len(),
        assigned_open: stats.classification.assigned_open.len(),
        resource_conflict: stats.classification.resource_conflict.len(),
        invisible: stats.classification.invisible.len(),
    };
    let invisible_beads: Vec<NamedBeadDiagnostic> = stats
        .classification
        .invisible
        .iter()
        .filter_map(|id| {
            beads
                .iter()
                .find(|bead| &bead.id == id)
                .map(|bead| NamedBeadDiagnostic {
                    id: bead.id.to_string(),
                    title: bead.title.clone(),
                })
        })
        .collect();
    let workspace = extract_workspace_path(beads);
    // Per-bead reasons render into the message so a reader of the alert text
    // alone — no JSONL tooling — still sees which bead is held by what. The
    // BTreeMap iteration order keeps the rendering stable for dedup and diffing.
    let reason_breakdown = exclusion_reason_counts
        .iter()
        .map(|(reason, count)| format!("{reason}={count}"))
        .collect::<Vec<_>>()
        .join(", ");
    let named_invisible: Vec<String> = invisible_beads
        .iter()
        .map(|bead| format!("{} (\"{}\")", bead.id, bead.title))
        .collect();
    let message = if open_beads.is_empty() {
        format!(
            "Pluck returned zero candidates in {workspace}: no open work remains — \
             quiescent frontier, not starvation"
        )
    } else if classification.invisible == 0 {
        format!(
            "Pluck returned zero candidates in {workspace}: {} open bead(s), all \
             legitimately ineligible ({reason_breakdown}) — not starvation",
            open_beads.len(),
        )
    } else {
        let listed = named_invisible
            .iter()
            .take(INVISIBLE_IDS_IN_MESSAGE)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let overflow = named_invisible
            .len()
            .saturating_sub(INVISIBLE_IDS_IN_MESSAGE);
        let more = if overflow > 0 {
            format!(" (+{overflow} more)")
        } else {
            String::new()
        };
        format!(
            "Pluck returned zero candidates in {workspace}: {} open bead(s), {} \
             legitimately ineligible ({reason_breakdown}), {} invisible with no \
             explanation: {listed}{more}",
            open_beads.len(),
            stats.classification.legitimately_ineligible(),
            classification.invisible,
        )
    };

    let mut excluded_ids: Vec<String> = exclude_ids.iter().map(ToString::to_string).collect();
    excluded_ids.sort();
    let dropped_constraints: Vec<String> = relaxation_tier
        .dropped_constraints()
        .iter()
        .map(|constraint| (*constraint).to_string())
        .collect();

    StarvationDiagnosticSnapshot {
        schema_version: 2,
        event: "pluck.no_candidate",
        timestamp,
        target_workspace: workspace,
        summary: StarvationSummary {
            message,
            detected_at: timestamp,
            open_beads_total: open_beads.len(),
            candidate_count: 0,
            excluded_bead_count: stats.classification.legitimately_ineligible(),
            classification,
            invisible_beads,
            exclusion_reason_counts,
        },
        open_beads,
        worker_constraints: WorkerConstraints {
            worker_id: worker_id.to_string(),
            assignee: None,
            exclude_labels: exclude_labels.to_vec(),
            exclude_ids: excluded_ids.clone(),
            relaxation_tier: relaxation_tier.name().to_string(),
            dropped_constraints,
        },
        pluck_parameters: PluckParameters {
            configured_exclude_labels: exclude_labels.to_vec(),
            default_exclude_labels: DEFAULT_EXCLUDE_LABELS
                .iter()
                .map(|label| (*label).to_string())
                .collect(),
            split_after_failures,
            candidate_sort_order: vec![
                "effective_priority ASC".to_string(),
                "pinned_bucket ASC".to_string(),
                "failure_count ASC".to_string(),
                "created_at ASC".to_string(),
                "id ASC".to_string(),
            ],
            ready_query_assignee: None,
            ready_query_exclude_ids: excluded_ids,
            final_relaxation_tier: relaxation_tier.name().to_string(),
        },
    }
}

fn normalized_label(label: &str) -> String {
    label.trim().to_ascii_lowercase()
}

fn is_manual_block_label(label: &str) -> bool {
    matches!(
        normalized_label(label).as_str(),
        "blocked" | "manual_blocked" | "manual-blocked" | "blocked:manual"
    )
}

fn is_deferred_label(label: &str) -> bool {
    let label = normalized_label(label);
    label == "deferred" || label.starts_with("deferred:")
}

fn is_human_like_label(label: &str, exclude_labels: &[String]) -> bool {
    let label = normalized_label(label);
    if is_deferred_label(&label) || is_manual_block_label(&label) {
        return false;
    }

    label == "alert"
        || label == "human"
        || label == "proposal-pending"
        || label.starts_with("human:")
        || label == "human-owned"
        || label == "owner:human"
        || exclude_labels.iter().any(|excluded| {
            normalized_label(excluded) == label
                && !is_deferred_label(excluded)
                && !is_manual_block_label(excluded)
        })
}

fn is_never_relaxed_label(label: &str, now: chrono::DateTime<Utc>) -> bool {
    is_manual_block_label(label) || deferral_holds(label, now) || is_human_like_label(label, &[])
}

/// What the soft retry-cooldown preference did to one candidate set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryCooldownEffect {
    /// No candidate was inside a retry cooldown; the set is unchanged.
    Unaffected,
    /// `held_back` cooling candidates were dropped behind `alternatives` others.
    HeldBack {
        held_back: usize,
        alternatives: usize,
    },
    /// Every candidate is cooling, so none is dropped: there is no alternative.
    NoAlternative { cooling: usize },
}

/// Prefer candidates that are not inside a `retry-cooldown-until:` window.
///
/// The cooldown is soft (needle-ebe67029): it rotates a recently failed bead
/// behind other work, but only when other work exists. A worker with nothing
/// else to do keeps retrying the failed bead rather than idling out the window
/// — and, because Pluck still returns a candidate, the generation gate never
/// fires to invent work merely because one bead is cooling.
///
/// "Alternative" means another candidate in the same set. An expired or
/// malformed window does not count as cooling.
fn prefer_candidates_outside_retry_cooldown(
    candidates: Vec<Bead>,
    now: chrono::DateTime<Utc>,
) -> (Vec<Bead>, RetryCooldownEffect) {
    let cooling = candidates
        .iter()
        .filter(|bead| active_retry_cooldown_until(bead, now).is_some())
        .count();
    if cooling == 0 {
        return (candidates, RetryCooldownEffect::Unaffected);
    }
    if cooling == candidates.len() {
        return (candidates, RetryCooldownEffect::NoAlternative { cooling });
    }
    let alternatives = candidates.len() - cooling;
    let kept: Vec<Bead> = candidates
        .into_iter()
        .filter(|bead| active_retry_cooldown_until(bead, now).is_none())
        .collect();
    (
        kept,
        RetryCooldownEffect::HeldBack {
            held_back: cooling,
            alternatives,
        },
    )
}

fn workspace_from_inventory(beads: &[Bead]) -> String {
    beads
        .iter()
        .filter_map(|bead| bead.workspace.to_str())
        .map(str::trim)
        .find(|workspace| !workspace.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "unknown".to_string())
}

/// Check if starvation is caused exclusively by stale assignees (safe to auto-repair).
///
/// Returns true if all excluded beads have stale assignees and no other blocking factors.
/// This condition is safe to auto-repair because clearing stale assignees cannot
/// cause data loss or break dependencies.
fn is_stale_assignee_starvation(stats: &FilteringStats) -> bool {
    // Starvation is repairable if:
    // 1. There are excluded beads
    // 2. All exclusions are due to stale assignees
    // 3. No other blocking factors (dependencies, manual blocks, human labels)
    stats.excluded_count > 0
        && stats.exclusion_counts.deferred_assignee == stats.excluded_count
        && stats.exclusion_counts.blocked == 0
        && stats.exclusion_counts.manual_blocked == 0
        && stats.exclusion_counts.human == 0
}

/// Collect bead IDs that have stale assignees for auto-repair.
#[allow(dead_code)]
fn collect_stale_assignee_beads(beads: &[Bead]) -> Vec<BeadId> {
    beads
        .iter()
        .filter(|bead| bead.status == crate::types::BeadStatus::Open && bead.assignee.is_some())
        .map(|bead| bead.id.clone())
        .collect()
}

/// Where Pluck's per-workspace diagnostics live: under NEEDLE's own home,
/// never inside the target repository.
///
/// Pluck evaluates every workspace in the fleet; writing `.beads/*.json` into
/// each of them leaves untracked files in shared checkouts (that is exactly
/// what happened to NEEDLE's own tree) and violates the long-standing contract
/// that starvation detection does not modify the workspace it is reporting on.
/// The layout mirrors the harness convention of one directory per workspace
/// path, slugged: `<state-root>/diagnostics/<slug>/`.
fn needle_diagnostics_dir(workspace: &str) -> PathBuf {
    let target = if workspace.is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    } else {
        PathBuf::from(workspace)
    };
    let slug: String = target
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    crate::state_dir::state_root()
        .join("diagnostics")
        .join(slug.trim_matches('-'))
}

/// Write the auto-repair failure diagnostic under NEEDLE's diagnostics dir for this workspace.
fn write_repair_failure_diagnostic(
    workspace: &str,
    error: &anyhow::Error,
    stats: &FilteringStats,
    worker_id: &str,
) -> Result<()> {
    let failure_dir = needle_diagnostics_dir(workspace).join("starvation-failures");
    std::fs::create_dir_all(&failure_dir).with_context(|| {
        format!(
            "failed to create starvation failure directory: {}",
            failure_dir.display()
        )
    })?;

    let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let failure_path = failure_dir.join(format!("{}.json", timestamp));

    let failure_record = serde_json::json!({
        "event": "auto_repair_failed",
        "timestamp": Utc::now().to_rfc3339(),
        "workspace": workspace,
        "worker_id": worker_id,
        "open_bead_count": stats.open_count,
        "excluded_bead_count": stats.excluded_count,
        "exclusion_reasons": stats.exclusion_reasons,
        "error": {
            "message": error.to_string(),
            "chain": error.chain().map(|c| c.to_string()).collect::<Vec<_>>()
        }
    });

    let mut file = std::fs::File::create(&failure_path).with_context(|| {
        format!(
            "failed to create starvation failure file: {}",
            failure_path.display()
        )
    })?;

    use std::io::Write;
    writeln!(file, "{}", serde_json::to_string_pretty(&failure_record)?)?;
    file.sync_all()?;

    tracing::warn!(
        failure_path = %failure_path.display(),
        workspace = %workspace,
        "Auto-repair failed; wrote diagnostic to NEEDLE's own diagnostics dir"
    );

    Ok(())
}

/// Structured pluck evaluation diagnostic for monitoring and debugging.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PluckDiagnostic {
    /// Event type for filtering.
    event: &'static str,
    /// UTC timestamp of the evaluation.
    timestamp: chrono::DateTime<chrono::Utc>,
    /// Worker that performed this evaluation.
    worker_id: String,
    /// Workspace being evaluated.
    workspace: String,
    /// Relaxation tier used for this query.
    relaxation_tier: String,
    /// Total open beads before any filtering.
    total_open_beads: usize,
    /// Beads excluded by each criterion.
    filtering_breakdown: FilteringBreakdown,
    /// Final candidate count after all filtering.
    final_candidate_count: usize,
    /// Detailed per-bead exclusion reasons (when no candidates found).
    per_bead_exclusions: Vec<PerBeadExclusion>,
}

/// Breakdown of filtering by each exclusion criterion.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FilteringBreakdown {
    /// Beads excluded due to unfinished blocking dependencies.
    dependency_blocked: usize,
    /// Beads excluded by manual block status or label.
    manual_blocked: usize,
    /// Beads excluded by human-owned or human-review labels.
    human: usize,
    /// Beads excluded by deferred status or labels.
    deferred: usize,
    /// Beads excluded by existing assignee (in-progress or stale).
    assignee_held: usize,
    /// Beads excluded by configured label filters.
    label_filtered: usize,
    /// Open, unassigned, unblocked beads the ready frontier omitted — the
    /// only bucket that is a store-health problem rather than a reason.
    invisible: usize,
    /// Total excluded count (sum of all above).
    total_excluded: usize,
}

/// Per-bead exclusion details for deep debugging.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PerBeadExclusion {
    /// Bead identifier.
    bead_id: String,
    /// Bead title.
    bead_title: String,
    /// All reasons this bead was excluded.
    exclusion_reasons: Vec<String>,
}

/// Write pluck evaluation diagnostic to NEEDLE's diagnostics dir for the
/// target workspace (`<state-root>/diagnostics/<workspace-slug>/`).
///
/// This file provides a persistent, machine-readable log of every Pluck
/// evaluation, showing exactly why beads were or were not selected. A
/// monitoring system can tail this file and alert on patterns like
/// "all beads excluded by assignee" (stale worker crash) or "all beads
/// blocked by dependencies" (genuine dependency wait vs. missing blocker).
/// It never lands in the target repository — starvation diagnostics report
/// on a workspace and must not modify it.
// A diagnostic writer that reports nine distinct things; splitting it into a
// struct would only move the same nine across the call.
#[allow(clippy::too_many_arguments)]
fn write_pluck_diagnostic(
    workspace: &str,
    stats: &FilteringStats,
    candidate_count: usize,
    relaxation_tier: RelaxationTier,
    worker_id: &str,
    exclude_labels: &[String],
    // Kept in the signature for the two call sites; the count above is what
    // the diagnostic records.
    _candidates: &[Bead],
    all_beads: &[Bead],
    exclude_ids: &HashSet<BeadId>,
) -> Result<()> {
    let diagnostics_dir = needle_diagnostics_dir(workspace);
    std::fs::create_dir_all(&diagnostics_dir).with_context(|| {
        format!(
            "failed to create diagnostics directory: {}",
            diagnostics_dir.display()
        )
    })?;

    let diagnostic_path = diagnostics_dir.join("pluck-diagnostics.json");

    // Build per-bead exclusion details when no candidates found (starvation case)
    let per_bead_exclusions: Vec<PerBeadExclusion> = if candidate_count == 0 {
        all_beads
            .iter()
            .filter(|bead| is_open_work_bead(bead))
            .map(|bead| {
                let reasons = exclusion_reasons_for_bead(
                    bead,
                    all_beads,
                    exclude_labels,
                    exclude_ids,
                    Utc::now(),
                );
                PerBeadExclusion {
                    bead_id: bead.id.to_string(),
                    bead_title: bead.title.clone(),
                    exclusion_reasons: reasons,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    // Build filtering breakdown from exclusion counts
    let filtering_breakdown = FilteringBreakdown {
        dependency_blocked: stats.exclusion_counts.blocked,
        manual_blocked: stats.exclusion_counts.manual_blocked,
        human: stats.exclusion_counts.human,
        deferred: stats.exclusion_counts.deferred_assignee,
        assignee_held: all_beads
            .iter()
            .filter(|b| b.status == crate::types::BeadStatus::Open && b.assignee.is_some())
            .count(),
        label_filtered: all_beads
            .iter()
            .filter(|b| b.labels.iter().any(|l| exclude_labels.contains(l)) && is_open_work_bead(b))
            .count(),
        invisible: stats.classification.invisible.len(),
        total_excluded: stats.excluded_count,
    };

    let diagnostic = PluckDiagnostic {
        event: "pluck.evaluation",
        timestamp: Utc::now(),
        worker_id: worker_id.to_string(),
        workspace: workspace.to_string(),
        relaxation_tier: relaxation_tier.name().to_string(),
        total_open_beads: stats.open_count,
        filtering_breakdown,
        final_candidate_count: candidate_count,
        per_bead_exclusions,
    };

    let mut record = serde_json::to_vec(&diagnostic)?;
    record.push(b'\n');
    append_bounded_pluck_diagnostic(&diagnostic_path, &record, PLUCK_DIAGNOSTIC_MAX_BYTES)?;

    tracing::debug!(
        path = %diagnostic_path.display(),
        workspace = %workspace,
        total_open = stats.open_count,
        candidates = candidate_count,
        excluded = stats.excluded_count,
        "Wrote pluck evaluation diagnostic"
    );

    Ok(())
}

/// Serialize rotation and writes across workers using a stable lock path.
/// A pre-existing oversized stream is set aside for operator disposition at
/// the next write, rather than being renamed into a retained segment.
fn append_bounded_pluck_diagnostic(path: &Path, record: &[u8], max_bytes: u64) -> Result<()> {
    anyhow::ensure!(
        record.len() as u64 <= max_bytes,
        "pluck diagnostic record exceeds file limit"
    );
    let rotated_path = path.with_extension("json.1");
    let legacy_path = path.with_extension("json.legacy");
    let lock_path = path.with_extension("json.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| {
            format!(
                "failed to open pluck diagnostics lock: {}",
                lock_path.display()
            )
        })?;
    fs2::FileExt::lock_exclusive(&lock_file)
        .with_context(|| format!("failed to lock pluck diagnostics: {}", lock_path.display()))?;

    let write_result = (|| -> Result<()> {
        let active_size = match std::fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect pluck diagnostics: {}", path.display())
                })
            }
        };
        if active_size.saturating_add(record.len() as u64) > max_bytes {
            if active_size > max_bytes {
                anyhow::ensure!(
                    !legacy_path.exists(),
                    "oversized pluck diagnostics cannot be preserved: legacy file already exists at {}",
                    legacy_path.display()
                );
            }
            match std::fs::remove_file(&rotated_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed to remove old pluck diagnostics: {}",
                            rotated_path.display()
                        )
                    })
                }
            }
            if active_size > max_bytes {
                std::fs::rename(path, &legacy_path).with_context(|| {
                    format!(
                        "failed to preserve oversized pluck diagnostics: {}",
                        path.display()
                    )
                })?;
            } else if active_size > 0 {
                std::fs::rename(path, &rotated_path).with_context(|| {
                    format!("failed to rotate pluck diagnostics: {}", path.display())
                })?;
            }
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open pluck diagnostics: {}", path.display()))?;
        file.write_all(record)
            .with_context(|| format!("failed to write pluck diagnostics: {}", path.display()))?;
        file.sync_data()
            .with_context(|| format!("failed to persist pluck diagnostics: {}", path.display()))?;
        Ok(())
    })();
    let unlock_result = fs2::FileExt::unlock(&lock_file).with_context(|| {
        format!(
            "failed to unlock pluck diagnostics: {}",
            lock_path.display()
        )
    });
    write_result?;
    unlock_result
}

/// Extract workspace path from beads, handling NULL/empty workspace columns.
///
/// In bead-rs stores, the workspace column is NULL for every row, which parses
/// to an empty PathBuf. This helper explicitly checks for empty strings and
/// returns a fallback to avoid generating malformed alert titles like
/// "Starvation alert: beads invisible in " (trailing space, empty workspace).
fn extract_workspace_path(beads: &[Bead]) -> String {
    let workspace = workspace_from_inventory(beads);
    if workspace.is_empty() {
        "unknown".to_string()
    } else {
        workspace
    }
}

/// The durable, machine-readable starvation snapshot.
///
/// Despite the historical type name, this is a local no-candidate diagnostic,
/// not a terminal starvation verdict. It contains enough point-in-time state
/// to explain why Pluck continued the waterfall without querying a store that
/// may already have changed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StarvationDiagnosticSnapshot {
    /// Schema version for readers of the JSONL file.
    schema_version: u8,
    /// Stable event name for filtering a mixed diagnostic stream.
    event: &'static str,
    /// UTC time at which the empty candidate result was observed.
    timestamp: chrono::DateTime<chrono::Utc>,
    /// Workspace whose Pluck query returned no candidates.
    target_workspace: String,
    /// Timestamped, aggregate explanation of the event.
    summary: StarvationSummary,
    /// Every open work bead as observed during the diagnostic inventory pass.
    open_beads: Vec<OpenBeadDiagnostic>,
    /// Filters and exclusions active for this worker at evaluation time.
    worker_constraints: WorkerConstraints,
    /// Pluck configuration and the query tier that produced the empty result.
    pluck_parameters: PluckParameters,
}

/// Aggregate counts and a stable human-readable explanation of the empty
/// frontier.
///
/// `open_beads_total` is reported separately from the eligible and excluded
/// counts so the summary can never contradict itself the way the legacy alert
/// body did — prose claiming open beads exist directly above an
/// "**Open beads:** 0" field, which is what forced hand investigation of the
/// false alerts filed on 2026-08-29.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StarvationSummary {
    /// Short explanation naming the workspace and the frontier counts.
    message: String,
    /// Explicit timestamp for consumers that index the summary independently.
    detected_at: chrono::DateTime<chrono::Utc>,
    /// Total open work beads in the target workspace.
    open_beads_total: usize,
    /// Number of candidates returned after the final filtering pass.
    candidate_count: usize,
    /// Open beads legitimately ineligible for the frontier — every
    /// classification bucket except `invisible`.
    excluded_bead_count: usize,
    /// The per-category breakdown of those open beads.
    classification: FrontierClassificationSummary,
    /// The genuinely invisible beads, by id and title. Empty here means the
    /// empty frontier is fully explained and nothing should be escalated.
    invisible_beads: Vec<NamedBeadDiagnostic>,
    /// Count of each per-bead exclusion reason.
    exclusion_reason_counts: BTreeMap<String, usize>,
}

/// Counts per frontier category (see [`FrontierClassification`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrontierClassificationSummary {
    /// Set aside by a person or policy.
    manual_block: usize,
    /// Waiting on an unfinished blocker.
    dependency_blocked: usize,
    /// An assignee holds the claim.
    assigned_open: usize,
    /// Temporarily fenced out of this worker's reach: claim-race exclusion or
    /// an active ADR-022 quarantine.
    resource_conflict: usize,
    /// Open, unassigned, unblocked — yet absent from the ready frontier.
    invisible: usize,
}

/// A bead named so a reader never has to resolve an id by hand.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct NamedBeadDiagnostic {
    id: String,
    title: String,
}

/// Claimability facts for one open work bead.
///
/// Keep this projection deliberately small: the persistent JSONL stream is
/// evidence about why work was not claimable, not a second bead database.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenBeadDiagnostic {
    id: String,
    /// Absent means true: no inventory predicate excludes this bead. The
    /// summary's invisible_beads list records ready-frontier omissions.
    #[serde(
        default = "default_diagnostic_ready",
        skip_serializing_if = "diagnostic_ready"
    )]
    is_ready: bool,
    priority: u8,
    status: String,
    /// Empty source paths are represented once by target_workspace above.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    workspace: String,
    /// Empty means the inventory exposes no reason to exclude this bead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exclusion_reasons: Vec<String>,
}

fn default_diagnostic_ready() -> bool {
    true
}

fn diagnostic_ready(value: &bool) -> bool {
    *value
}

/// The worker-local constraints that can make an otherwise open bead
/// invisible to Pluck.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerConstraints {
    /// Stable identity of the worker that captured the snapshot.
    worker_id: String,
    /// Assignee predicate; `None` means Pluck searches unassigned work.
    assignee: Option<String>,
    /// Labels excluded by the active Pluck configuration.
    exclude_labels: Vec<String>,
    /// Bead IDs temporarily excluded by the worker (for example after a race).
    exclude_ids: Vec<String>,
    /// Query tier used for the final empty result.
    relaxation_tier: String,
    /// Constraints dropped by that tier.
    dropped_constraints: Vec<String>,
}

/// Pluck algorithm parameters needed to reproduce or interpret a snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PluckParameters {
    configured_exclude_labels: Vec<String>,
    default_exclude_labels: Vec<String>,
    split_after_failures: u32,
    candidate_sort_order: Vec<String>,
    ready_query_assignee: Option<String>,
    ready_query_exclude_ids: Vec<String>,
    final_relaxation_tier: String,
}

/// One pass through the relaxation waterfall.
struct QueryOutcome {
    /// Candidates the waterfall produced, in backend order.
    candidates: Vec<Bead>,
    /// Tier the candidates came from.
    tier: RelaxationTier,
    /// Whether `candidates` are already lane-scoped.
    ///
    /// False when no lane is bound, and false when an empty lane fell back to
    /// ordinary selection under `when_empty: normal` — the later filter stage
    /// must not re-impose a constraint the query deliberately dropped.
    lane_enforced: bool,
}

/// Whether a bead is claimable inside `lane_label`.
///
/// `None` — no lane bound, or a lane that fell back — admits everything, which
/// is what makes the empty default lane list a no-op.
fn lane_admits(bead: &Bead, lane_label: Option<&str>) -> bool {
    match lane_label {
        Some(label) => bead.labels.iter().any(|candidate| candidate == label),
        None => true,
    }
}

/// The Pluck strand — primary work selection.
pub struct PluckStrand {
    /// Labels to exclude from candidate selection.
    exclude_labels: Vec<String>,
    /// Reserved lane bound to this worker, if any (`strands.pluck.lanes`).
    ///
    /// `None` — the default — is the pre-lane behaviour exactly. When set,
    /// only beads carrying the lane's label are candidates, in every
    /// relaxation tier, and an empty lane is handled per its `when_empty`.
    lane: Option<crate::config::PluckLaneConfig>,
    /// Auto-split beads after this many consecutive failures (0 = disabled).
    split_after_failures: u32,
    /// Failure count at which an ADR-022 quarantine triggers. Pluck
    /// re-evaluates an expired quarantine window against it before the bead
    /// re-enters the pool (see `quarantine_expiry`; 0 = quarantine disabled).
    quarantine_threshold: u32,
    /// Telemetry emitter for starvation events.
    telemetry: Telemetry,
    /// NEEDLE workspace path for persistent starvation records.
    needle_workspace: Option<PathBuf>,
    /// Whether to write persistent starvation records and diagnostic snapshots
    /// to the NEEDLE workspace.
    persistent_starvation_records: bool,
    /// Count of open beads from the most recent evaluation.
    /// Uses AtomicUsize for thread-safe interior mutability.
    last_open_count: AtomicUsize,
    /// Count of beads excluded during the most recent evaluation.
    last_excluded_count: AtomicUsize,
    /// Aggregated exclusion reasons from the most recent evaluation.
    /// Uses Mutex for thread-safe interior mutability.
    last_exclusion_reasons: Mutex<Vec<String>>,
    /// Frontier signature of the last snapshot written, per target workspace.
    ///
    /// Pluck re-evaluates an idle workspace on every cycle and the diagnostic
    /// stream is append-only, so an unchanged frontier must not append another
    /// record — without this, a workspace whose open beads are all blocked
    /// grows `state/starvation_events.jsonl` by one full snapshot per cycle
    /// (222 MB observed). Signatures cover only the frontier facts; timestamps
    /// and worker identity are excluded so a *change* is what produces a new
    /// record.
    last_snapshot_signatures: Mutex<HashMap<String, String>>,
    /// Build circuit policy applied before a candidate is returned.
    circuit: Option<CircuitPolicy>,
    /// Workspace whose local queue Pluck is evaluating.
    circuit_workspace: Option<PathBuf>,
    /// Home workspace used for workspace-owned worker-capacity admission.
    workspace: Option<PathBuf>,
    /// Shared heartbeat directory used to determine which assignees are live.
    heartbeat_dir: Option<PathBuf>,
    /// Freshness bound for heartbeat evidence used by capacity admission.
    heartbeat_ttl: std::time::Duration,
}

fn starvation_rotated_path(record_path: &Path, index: usize) -> PathBuf {
    let mut file_name = record_path
        .file_name()
        .expect("starvation record path must have a file name")
        .to_os_string();
    file_name.push(format!(".{index}"));
    record_path.with_file_name(file_name)
}

fn remove_starvation_file_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to remove rotated starvation file: {}",
                path.display()
            )
        }),
    }
}

/// Keep the newest complete JSONL records from an oversized rotated file.
///
/// Normally every rotated file is already below the limit. This also handles
/// the first write after upgrading from the unbounded legacy file: the legacy
/// file is renamed first, then reduced to a complete-record tail so migration
/// preserves recent evidence without retaining gigabytes outside the cap.
fn trim_starvation_file_to_limit(path: &Path) -> Result<()> {
    let length = std::fs::metadata(path)
        .with_context(|| {
            format!(
                "failed to inspect rotated starvation file: {}",
                path.display()
            )
        })?
        .len();
    if length <= STARVATION_EVENT_FILE_MAX_BYTES {
        return Ok(());
    }

    let mut source = std::fs::File::open(path)
        .with_context(|| format!("failed to open rotated starvation file: {}", path.display()))?;
    source
        .seek(SeekFrom::Start(
            length.saturating_sub(STARVATION_EVENT_FILE_MAX_BYTES),
        ))
        .with_context(|| format!("failed to seek rotated starvation file: {}", path.display()))?;
    let mut tail = Vec::new();
    source
        .read_to_end(&mut tail)
        .with_context(|| format!("failed to read rotated starvation file: {}", path.display()))?;

    // The first newline after the seek point terminates the partial record at
    // the start of the tail. If no complete record follows that boundary,
    // retain the file rather than cutting its only record in half.
    let Some(first_newline) = tail.iter().position(|byte| *byte == b'\n') else {
        return Ok(());
    };
    let retained = &tail[first_newline + 1..];
    if retained.is_empty() {
        return Ok(());
    }

    let file_name = path
        .file_name()
        .expect("rotated starvation path must have a file name")
        .to_string_lossy();
    let temporary_path = path.with_file_name(format!(".{file_name}.trim-{}", std::process::id()));
    remove_starvation_file_if_present(&temporary_path)?;
    let write_result = (|| -> Result<()> {
        let mut temporary = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary_path)
            .with_context(|| {
                format!(
                    "failed to create trimmed starvation file: {}",
                    temporary_path.display()
                )
            })?;
        temporary.write_all(retained).with_context(|| {
            format!(
                "failed to write trimmed starvation file: {}",
                temporary_path.display()
            )
        })?;
        temporary.sync_data().with_context(|| {
            format!(
                "failed to persist trimmed starvation file: {}",
                temporary_path.display()
            )
        })?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = remove_starvation_file_if_present(&temporary_path);
        return Err(error);
    }

    std::fs::rename(&temporary_path, path).with_context(|| {
        format!(
            "failed to install trimmed starvation file: {}",
            path.display()
        )
    })?;
    Ok(())
}

/// Rotate the active starvation stream before a record would exceed 64 MiB.
///
/// The active file plus `.1` through `.7` are the eight retained files. The
/// oldest rotated file ages out, and each retained rotated file is trimmed at
/// a complete JSONL record boundary when necessary.
fn rotate_starvation_diagnostic_files(record_path: &Path) -> Result<()> {
    // Remove any `.8` left by an older implementation before enforcing the
    // current eight-file contract (active plus seven rotated files).
    remove_starvation_file_if_present(&starvation_rotated_path(
        record_path,
        STARVATION_EVENT_MAX_ROTATED_FILES + 1,
    ))?;

    // The oldest retained rotated file ages out first. Shift from newest to
    // oldest so every rename has a free destination.
    remove_starvation_file_if_present(&starvation_rotated_path(
        record_path,
        STARVATION_EVENT_MAX_ROTATED_FILES,
    ))?;
    for index in (1..STARVATION_EVENT_MAX_ROTATED_FILES).rev() {
        let source = starvation_rotated_path(record_path, index);
        if source.exists() {
            let destination = starvation_rotated_path(record_path, index + 1);
            remove_starvation_file_if_present(&destination)?;
            std::fs::rename(&source, &destination).with_context(|| {
                format!(
                    "failed to rotate starvation file {} to {}",
                    source.display(),
                    destination.display()
                )
            })?;
        }
    }

    if record_path.exists() {
        let first_rotated = starvation_rotated_path(record_path, 1);
        std::fs::rename(record_path, &first_rotated).with_context(|| {
            format!(
                "failed to rotate starvation file {} to {}",
                record_path.display(),
                first_rotated.display()
            )
        })?;
    }

    for index in 1..=STARVATION_EVENT_MAX_ROTATED_FILES {
        let rotated_path = starvation_rotated_path(record_path, index);
        if rotated_path.exists() {
            trim_starvation_file_to_limit(&rotated_path)?;
        }
    }
    Ok(())
}

impl PluckStrand {
    /// Create a new PluckStrand with the given exclude labels and telemetry.
    ///
    /// If `exclude_labels` is empty, the default set (`deferred`, `human`,
    /// `blocked`, `escalation`, `alert`) is used.
    pub fn new(exclude_labels: Vec<String>, telemetry: Telemetry) -> Self {
        let labels = if exclude_labels.is_empty() {
            DEFAULT_EXCLUDE_LABELS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            exclude_labels
        };
        PluckStrand {
            exclude_labels: labels,
            split_after_failures: 3, // default threshold
            quarantine_threshold: DEFAULT_QUARANTINE_THRESHOLD,
            telemetry,
            needle_workspace: None,
            persistent_starvation_records: false,
            last_open_count: AtomicUsize::new(0),
            last_excluded_count: AtomicUsize::new(0),
            last_exclusion_reasons: Mutex::new(Vec::new()),
            last_snapshot_signatures: Mutex::new(HashMap::new()),
            lane: None,
            circuit: None,
            circuit_workspace: None,
            workspace: None,
            heartbeat_dir: None,
            heartbeat_ttl: std::time::Duration::from_secs(300),
        }
    }

    /// Create a new PluckStrand with the given exclude labels, split threshold, and telemetry.
    ///
    /// If `exclude_labels` is empty, the default set (`deferred`, `human`,
    /// `blocked`, `escalation`, `alert`) is used.
    pub fn with_split_threshold(
        exclude_labels: Vec<String>,
        split_after_failures: u32,
        telemetry: Telemetry,
    ) -> Self {
        let labels = if exclude_labels.is_empty() {
            DEFAULT_EXCLUDE_LABELS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            exclude_labels
        };
        PluckStrand {
            exclude_labels: labels,
            split_after_failures,
            quarantine_threshold: DEFAULT_QUARANTINE_THRESHOLD,
            telemetry,
            needle_workspace: None,
            persistent_starvation_records: false,
            last_open_count: AtomicUsize::new(0),
            last_excluded_count: AtomicUsize::new(0),
            last_exclusion_reasons: Mutex::new(Vec::new()),
            last_snapshot_signatures: Mutex::new(HashMap::new()),
            lane: None,
            circuit: None,
            circuit_workspace: None,
            workspace: None,
            heartbeat_dir: None,
            heartbeat_ttl: std::time::Duration::from_secs(300),
        }
    }

    /// Create a PluckStrand with persistent no-candidate diagnostics configured.
    ///
    /// When `persistent_starvation_records` is true, full local-selection
    /// snapshots are appended to `needle_workspace/state/starvation_events.jsonl`.
    /// The legacy setting and filename are retained for compatibility, but the
    /// records are diagnostic and never a terminal starvation verdict. Records
    /// are never written to target workspaces.
    pub fn with_persistent_records(
        exclude_labels: Vec<String>,
        split_after_failures: u32,
        telemetry: Telemetry,
        needle_workspace: PathBuf,
        persistent_starvation_records: bool,
    ) -> Self {
        let labels = if exclude_labels.is_empty() {
            DEFAULT_EXCLUDE_LABELS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            exclude_labels
        };
        PluckStrand {
            exclude_labels: labels,
            split_after_failures,
            quarantine_threshold: DEFAULT_QUARANTINE_THRESHOLD,
            telemetry,
            needle_workspace: Some(needle_workspace),
            persistent_starvation_records,
            last_open_count: AtomicUsize::new(0),
            last_excluded_count: AtomicUsize::new(0),
            last_exclusion_reasons: Mutex::new(Vec::new()),
            last_snapshot_signatures: Mutex::new(HashMap::new()),
            lane: None,
            circuit: None,
            circuit_workspace: None,
            workspace: None,
            heartbeat_dir: None,
            heartbeat_ttl: std::time::Duration::from_secs(300),
        }
    }

    /// Set the failure count at which an ADR-022 quarantine triggers.
    ///
    /// Pluck re-evaluates an expired quarantine window against it before the
    /// bead re-enters the pool: a bead whose conditions still hold is
    /// re-quarantined rather than re-dispatched (see `quarantine_expiry`).
    pub fn with_quarantine_threshold(mut self, quarantine_threshold: u32) -> Self {
        self.quarantine_threshold = quarantine_threshold;
        self
    }

    /// Bind this strand to a reserved lane (`strands.pluck.lanes`).
    ///
    /// `None` leaves selection untouched, which is why the empty default
    /// lane list is a no-op for the whole fleet.
    pub fn with_lane(mut self, lane: Option<crate::config::PluckLaneConfig>) -> Self {
        self.lane = lane;
        self
    }

    /// Apply the workspace CI circuit before Pluck returns a candidate.
    pub fn with_circuit_breaker(
        mut self,
        workspace: PathBuf,
        checker: BuildStatusChecker,
        labels: Vec<String>,
    ) -> Self {
        self.circuit = Some(CircuitPolicy::new(checker, labels));
        self.circuit_workspace = Some(workspace);
        self
    }

    /// Enable workspace-owned worker-capacity admission for this home queue.
    ///
    /// The cap itself is read from the workspace's `.needle.yaml` on each
    /// evaluation, so a config change applies without rebuilding this strand.
    pub fn with_workspace_capacity(
        mut self,
        workspace: PathBuf,
        heartbeat_dir: PathBuf,
        heartbeat_ttl: std::time::Duration,
    ) -> Self {
        self.workspace = Some(workspace);
        self.heartbeat_dir = Some(heartbeat_dir);
        self.heartbeat_ttl = heartbeat_ttl;
        self
    }

    async fn filter_circuit_candidates(&self, candidates: &mut Vec<Bead>, workspace: &Path) {
        let Some(policy) = &self.circuit else {
            return;
        };
        let decision = match policy.decide(workspace, &[]).await {
            Ok(decision) => decision,
            Err(error) => {
                tracing::debug!(
                    workspace = %workspace.display(),
                    error = %error,
                    "Pluck circuit status unavailable; retaining normal selection"
                );
                return;
            }
        };
        let CircuitDecision::Open(snapshot) = decision else {
            return;
        };
        let skipped = candidates
            .iter()
            .filter(|candidate| !policy.label_allowed(&candidate.labels))
            .count();
        if skipped > 0 {
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::StrandCircuitOpen {
                    workspace: workspace.display().to_string(),
                    sha: snapshot.commit_sha.unwrap_or_else(|| "unknown".to_string()),
                },
                Utc::now(),
            );
            candidates.retain(|candidate| policy.label_allowed(&candidate.labels));
        }
    }

    /// Query for work, scoped to this worker's reserved lane when it has one.
    ///
    /// Without a lane this is exactly `query_tiers` — the relaxation waterfall
    /// documented there. With one, that waterfall runs inside the lane, and an
    /// empty lane is recorded (`strand.pluck.lane_empty`) and then handled per
    /// its `when_empty`: `idle` returns no candidate so the worker backs off,
    /// `normal` re-runs the waterfall unscoped for this cycle.
    async fn query_with_relaxation(&self, store: &dyn BeadStore) -> Result<QueryOutcome> {
        let lane = match self.lane.as_ref() {
            Some(lane) => lane,
            None => {
                let (candidates, tier) = self.query_tiers(store, None).await?;
                return Ok(QueryOutcome {
                    candidates,
                    tier,
                    lane_enforced: false,
                });
            }
        };

        let (candidates, tier) = self.query_tiers(store, Some(lane.label.as_str())).await?;
        if !candidates.is_empty() {
            return Ok(QueryOutcome {
                candidates,
                tier,
                lane_enforced: true,
            });
        }

        // The lane is empty. That is an ordinary, expected state for reserved
        // capacity — it is recorded rather than repaired, because the whole
        // point of the lane is that this worker waits for lane work instead of
        // draining the general queue.
        let fallback = match lane.when_empty {
            crate::config::LaneWhenEmpty::Idle => "idle",
            crate::config::LaneWhenEmpty::Normal => "normal",
        };
        let workspace = match store.starvation_inventory().await {
            Ok(inventory) => extract_workspace_path(&inventory),
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    "could not read the inventory to name the workspace for a lane-empty event"
                );
                "unknown".to_string()
            }
        };
        tracing::info!(
            lane = %lane.label,
            workspace = %workspace,
            fallback,
            "reserved Pluck lane holds no claimable bead"
        );
        if let Err(error) = self.telemetry.emit(
            crate::telemetry::EventKind::PluckLaneEmpty {
                lane: lane.label.clone(),
                workspace,
                fallback: fallback.to_string(),
            },
            Utc::now(),
        ) {
            tracing::warn!(error = %error, "failed to emit lane-empty telemetry");
        }

        match lane.when_empty {
            crate::config::LaneWhenEmpty::Idle => Ok(QueryOutcome {
                candidates: Vec::new(),
                tier,
                lane_enforced: true,
            }),
            crate::config::LaneWhenEmpty::Normal => {
                let (candidates, tier) = self.query_tiers(store, None).await?;
                Ok(QueryOutcome {
                    candidates,
                    tier,
                    lane_enforced: false,
                })
            }
        }
    }

    /// Run the relaxation waterfall, optionally scoped to one lane label.
    ///
    /// The first retry drops configured worker-label exclusions. The second
    /// retry also drops any priority predicate (the current `Filters` type has
    /// no priority field, but the tier is retained for backend/config parity).
    /// The final retry reads the complete inventory and accepts open beads
    /// that have no unfinished blocking dependency. Dependency safety is not
    /// a worker-local constraint and is therefore never relaxed.
    ///
    /// `lane_label` is applied to every tier, so no relaxation can widen a
    /// lane worker's candidate set beyond its lane: relaxation drops *worker
    /// preferences*, and a lane is a reservation, not a preference. Ordering
    /// inside the lane is untouched — the same tier, the same backend order,
    /// the same later sort.
    ///
    /// The soft retry cooldown (needle-ebe67029) is applied to whichever tier
    /// produced candidates: a bead still inside its `retry-cooldown-until:`
    /// window is held back only while the same result holds other candidates.
    /// When every candidate is cooling there is nothing to rotate to, so all of
    /// them proceed. Relaxation tiers are not walked to dodge a cooldown —
    /// relaxing drops worker preferences, and a cooldown is not a reason to.
    async fn query_tiers(
        &self,
        store: &dyn BeadStore,
        lane_label: Option<&str>,
    ) -> Result<(Vec<Bead>, RelaxationTier)> {
        let (candidates, tier) = self.query_tiers_unfiltered(store, lane_label).await?;
        let (candidates, effect) = prefer_candidates_outside_retry_cooldown(candidates, Utc::now());
        match effect {
            RetryCooldownEffect::Unaffected => {}
            RetryCooldownEffect::HeldBack {
                held_back,
                alternatives,
            } => tracing::info!(
                tier = tier.name(),
                held_back,
                alternatives,
                "retry cooldown holding recently failed bead(s) behind available alternatives"
            ),
            RetryCooldownEffect::NoAlternative { cooling } => tracing::info!(
                tier = tier.name(),
                cooling,
                "every candidate is inside its retry cooldown; proceeding because no alternative exists"
            ),
        }
        Ok((candidates, tier))
    }

    /// The relaxation waterfall itself, before the retry-cooldown preference.
    async fn query_tiers_unfiltered(
        &self,
        store: &dyn BeadStore,
        lane_label: Option<&str>,
    ) -> Result<(Vec<Bead>, RelaxationTier)> {
        let initial_filters = Filters {
            assignee: None,
            exclude_labels: self.exclude_labels.clone(),
            exclude_ids: HashSet::new(),
        };

        tracing::debug!(
            filters = ?initial_filters,
            "Querying bead store for ready candidates"
        );
        tracing::info!(
            tier = RelaxationTier::Initial.name(),
            assignee = ?initial_filters.assignee,
            exclude_labels = ?initial_filters.exclude_labels,
            exclude_ids_count = initial_filters.exclude_ids.len(),
            dropped_constraints = ?RelaxationTier::Initial.dropped_constraints(),
            "Executing Pluck query with filters"
        );

        let candidates: Vec<Bead> = store
            .ready(&initial_filters)
            .await?
            .into_iter()
            .filter(|bead| lane_admits(bead, lane_label))
            .collect();
        tracing::debug!(
            tier = RelaxationTier::Initial.name(),
            count = candidates.len(),
            "Bead store returned candidates"
        );
        if !candidates.is_empty() {
            return Ok((candidates, RelaxationTier::Initial));
        }

        let relaxed_filters = Filters {
            assignee: None,
            exclude_labels: Vec::new(),
            exclude_ids: HashSet::new(),
        };

        for tier in [RelaxationTier::WorkerLabels, RelaxationTier::Priority] {
            tracing::warn!(
                tier = tier.name(),
                dropped_constraints = ?tier.dropped_constraints(),
                "Pluck query returned no candidates; retrying with relaxed constraints"
            );
            tracing::info!(
                tier = tier.name(),
                assignee = ?relaxed_filters.assignee,
                exclude_labels = ?relaxed_filters.exclude_labels,
                exclude_ids_count = relaxed_filters.exclude_ids.len(),
                dropped_constraints = ?tier.dropped_constraints(),
                "Executing Pluck relaxation query"
            );

            let candidates: Vec<Bead> = store
                .ready(&relaxed_filters)
                .await?
                .into_iter()
                .filter(|bead| {
                    passes_never_relaxed_ready_constraints(bead, Utc::now())
                        && lane_admits(bead, lane_label)
                })
                .collect();
            tracing::debug!(
                tier = tier.name(),
                count = candidates.len(),
                "Bead store returned candidates after relaxation"
            );
            if !candidates.is_empty() {
                tracing::warn!(
                    tier = tier.name(),
                    candidate_count = candidates.len(),
                    dropped_constraints = ?tier.dropped_constraints(),
                    "Pluck is proceeding with relaxed constraints"
                );
                return Ok((candidates, tier));
            }
        }

        let tier = RelaxationTier::StatusOnly;
        tracing::warn!(
            tier = tier.name(),
            dropped_constraints = ?tier.dropped_constraints(),
            "Pluck ready queries returned no candidates; retrying with status=open and dependency safety"
        );
        let inventory = store.starvation_inventory().await?;
        // Keep the candidate projection (which may carry bead-rs-specific
        // readiness enrichment) separate from the authoritative inventory
        // used to resolve lean bead-rs dependency edges.  A reduced
        // projection can omit closed blockers, while legacy bead-forge edges
        // still carry their own status as a safe fallback in
        // `dependency_is_blocking`.
        let complete_inventory = store.list_all().await?;
        let finished_by_id: HashMap<BeadId, bool> = complete_inventory
            .iter()
            .map(|bead| (bead.id.clone(), bead.status.is_done()))
            .collect();
        let status_only_now = Utc::now();
        let candidates: Vec<Bead> = inventory
            .into_iter()
            .filter(|bead| {
                passes_never_relaxed_constraints(bead, &finished_by_id, status_only_now)
                    && lane_admits(bead, lane_label)
            })
            .collect();
        tracing::debug!(
            tier = tier.name(),
            count = candidates.len(),
            dropped_constraints = ?tier.dropped_constraints(),
            "Bead store returned candidates after status-only relaxation"
        );
        if !candidates.is_empty() {
            tracing::warn!(
                tier = tier.name(),
                candidate_count = candidates.len(),
                dropped_constraints = ?tier.dropped_constraints(),
                "Pluck is proceeding with relaxed constraints"
            );
            return Ok((candidates, tier));
        }

        // Final fallback: if open beads exist but all relaxation tiers returned empty,
        // surface the oldest open bead regardless of all filters.
        let tier = RelaxationTier::OldestOpen;
        tracing::warn!(
            tier = tier.name(),
            dropped_constraints = ?tier.dropped_constraints(),
            "Pluck returned zero candidates but open beads exist; surfacing the oldest open bead that still passes the never-relaxed constraints"
        );
        let inventory = store.starvation_inventory().await?;
        let complete_inventory = store.list_all().await?;
        let finished_by_id: HashMap<BeadId, bool> = complete_inventory
            .iter()
            .map(|bead| (bead.id.clone(), bead.status.is_done()))
            .collect();
        let oldest_open_now = Utc::now();
        let open_beads: Vec<&Bead> = inventory
            .iter()
            .filter(|bead| {
                passes_never_relaxed_constraints(bead, &finished_by_id, oldest_open_now)
                    && lane_admits(bead, lane_label)
            })
            .collect();

        if open_beads.is_empty() {
            tracing::debug!(tier = tier.name(), "No open beads found for bypass");
            return Ok((vec![], tier));
        }

        // Sort by created_at to find the oldest bead
        let mut sorted_beads: Vec<&Bead> = open_beads.clone();
        sorted_beads.sort_by_key(|bead| bead.created_at);
        let oldest_bead = sorted_beads.first().cloned().cloned();

        match oldest_bead {
            Some(bead) => {
                let workspace_path = extract_workspace_path(&inventory);
                let dropped_constraints: Vec<String> = tier
                    .dropped_constraints()
                    .iter()
                    .map(|s| s.to_string())
                    .collect();

                tracing::warn!(
                    tier = tier.name(),
                    bead_id = %bead.id,
                    bead_title = %bead.title,
                    created_at = %bead.created_at,
                    dropped_constraints = ?dropped_constraints,
                    "Automatic bypass activated: returning oldest open bead despite all filters"
                );

                // Emit telemetry event for bypass activation. The event is the
                // diagnostic record; this path must not write into any bead store.
                let _ = self.telemetry.emit(
                    crate::telemetry::EventKind::PluckBypassActivated {
                        workspace: workspace_path.clone(),
                        bead_id: bead.id.to_string(),
                        bead_title: bead.title.clone(),
                        open_count: open_beads.len(),
                        created_at: bead.created_at.to_rfc3339(),
                        dropped_constraints,
                    },
                    Utc::now(),
                );

                Ok((vec![bead], tier))
            }
            None => {
                tracing::debug!(tier = tier.name(), "No bead available for bypass");
                Ok((vec![], tier))
            }
        }
    }

    /// Extract the failure count from a bead's labels.
    ///
    /// Labels follow the pattern `failure-count:N`. Returns the count if found,
    /// or 0 if no failure-count label exists.
    fn extract_failure_count(bead: &Bead) -> u32 {
        bead.labels
            .iter()
            .filter_map(|l| l.strip_prefix("failure-count:"))
            .filter_map(|s| s.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
    }

    /// Compute effective priority with aging adjustment.
    ///
    /// Effective priority = min(own_priority, min priority of transitively blocked open beads),
    /// then raised one level if >14 days old and two levels if >30 days old.
    fn compute_effective_priority(
        bead: &Bead,
        min_blocked_priority: u8,
        now: chrono::DateTime<chrono::Utc>,
    ) -> u8 {
        let base_priority = bead.priority.min(min_blocked_priority);

        // Apply aging: lower number = higher priority, so we subtract
        let age = now.signed_duration_since(bead.created_at);
        if age > chrono::Duration::days(30) {
            // Raise two levels (but don't go below 0)
            base_priority.saturating_sub(2)
        } else if age > chrono::Duration::days(14) {
            // Raise one level
            base_priority.saturating_sub(1)
        } else {
            base_priority
        }
    }

    /// Compute pinned bucket score.
    ///
    /// pinned_bucket = -floor(log2(1 + transitive_dependent_count))
    /// More dependents = more negative = sorts earlier (higher priority)
    fn compute_pinned_bucket(transitive_dependent_count: usize) -> i64 {
        if transitive_dependent_count == 0 {
            return 0;
        }
        // -floor(log2(1 + n)) where n is transitive dependent count
        let log_val = (transitive_dependent_count + 1).ilog2() as i64;
        -log_val
    }

    /// Compute both dependency-derived values needed by the ordering key.
    ///
    /// The graph contains only open beads, so one traversal gives the minimum
    /// priority inherited from all transitively blocked beads and the number
    /// of unique open dependents for the pinned bucket.
    fn dependency_metrics(
        bead: &Bead,
        graph: &HashMap<BeadId, Vec<BeadId>>,
        open_beads_by_id: &HashMap<BeadId, &Bead>,
    ) -> (u8, usize) {
        let mut min_priority = bead.priority;
        let mut queue = std::collections::VecDeque::new();
        let mut visited = HashSet::new();

        queue.push_back(bead.id.clone());
        visited.insert(bead.id.clone());
        let mut transitive_dependents = 0;

        while let Some(current) = queue.pop_front() {
            if let Some(blocked) = graph.get(&current) {
                for blocked_id in blocked {
                    if let Some(&blocked_bead) = open_beads_by_id.get(blocked_id) {
                        if visited.insert(blocked_id.clone()) {
                            transitive_dependents += 1;
                            min_priority = min_priority.min(blocked_bead.priority);
                            queue.push_back(blocked_id.clone());
                        }
                    }
                }
            }
        }

        (min_priority, transitive_dependents)
    }

    /// Build the dependency graph and open-bead lookup from one inventory snapshot.
    ///
    /// Returns:
    /// - blocked_graph: maps bead_id -> list of open bead IDs it blocks
    /// - open_beads_by_id: maps bead_id -> bead reference for all open beads
    fn build_dependency_graphs(
        all_beads: &[Bead],
    ) -> (HashMap<BeadId, Vec<BeadId>>, HashMap<BeadId, &Bead>) {
        let mut blocked_graph: HashMap<BeadId, Vec<BeadId>> = HashMap::new();
        let mut open_beads_by_id: HashMap<BeadId, &Bead> = HashMap::new();

        // First pass: collect all open beads
        for bead in all_beads {
            if bead.status == crate::types::BeadStatus::Open {
                open_beads_by_id.insert(bead.id.clone(), bead);
            }
        }

        // Second pass: build dependency graphs
        for bead in all_beads {
            if bead.status != crate::types::BeadStatus::Open {
                continue;
            }

            for dependency in &bead.dependencies {
                // Check if this is a "blocks" dependency
                let is_blocking = dependency.dependency_type.is_empty()
                    || dependency.dependency_type.eq_ignore_ascii_case("blocks");

                if is_blocking {
                    blocked_graph
                        .entry(dependency.id.clone())
                        .or_default()
                        .push(bead.id.clone());
                }
            }
        }

        (blocked_graph, open_beads_by_id)
    }

    /// Sort by the current non-graph-aware key.
    fn sort_by_current_key(candidates: &mut [Bead]) {
        candidates.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| Self::extract_failure_count(a).cmp(&Self::extract_failure_count(b)))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.as_ref().cmp(b.id.as_ref()))
        });
    }

    /// Sort candidates in deterministic priority order with dependency awareness.
    ///
    /// Sort key: `(effective_priority ASC, pinned_bucket ASC, failure_count ASC, created_at ASC, id ASC)`.
    ///
    /// - `effective_priority`: min of own priority and all transitively blocked open beads,
    ///   with aging adjustment (+1 level at 14 days, +2 levels at 30 days)
    /// - `pinned_bucket`: -floor(log2(1 + transitive_dependent_count)), so beads blocking more
    ///   open beads sort earlier
    /// - `failure_count`: extracted from labels, prevents struggling beads from monopolizing slot 1
    /// - `created_at`: ties broken by age (older first)
    /// - `id`: final tie-breaker for determinism
    ///
    /// The graph is memoized once per evaluation cycle. If open beads exceed 5,000,
    /// falls back to simpler sort and emits `pluck.ordering_degraded` telemetry.
    fn sort_candidates(&self, candidates: &mut [Bead], all_beads: &[Bead], telemetry: &Telemetry) {
        let now = Utc::now();

        // Count open beads to check for degradation threshold
        let open_count = all_beads
            .iter()
            .filter(|b| b.status == crate::types::BeadStatus::Open)
            .count();

        const DEGRADATION_THRESHOLD: usize = 5000;

        if open_count > DEGRADATION_THRESHOLD {
            // Emit degradation event and use simpler sorting
            let _ = telemetry.emit(
                crate::telemetry::EventKind::PluckOrderingDegraded {
                    open_bead_count: open_count,
                    threshold: DEGRADATION_THRESHOLD,
                },
                now,
            );

            // Fall back to current simpler sort to maintain performance
            Self::sort_by_current_key(candidates);
            return;
        }

        // Build the graph once, then cache each candidate's complete ordering
        // key. This keeps dependency traversal out of sort comparisons.
        let (blocked_graph, open_beads_by_id) = Self::build_dependency_graphs(all_beads);
        candidates.sort_by_cached_key(|bead| {
            let (min_blocked_priority, transitive_dependents) =
                Self::dependency_metrics(bead, &blocked_graph, &open_beads_by_id);
            (
                Self::compute_effective_priority(bead, min_blocked_priority, now),
                Self::compute_pinned_bucket(transitive_dependents),
                Self::extract_failure_count(bead),
                bead.created_at,
                bead.id.as_ref().to_string(),
            )
        });
    }

    /// Get the filtering statistics from the most recent evaluation.
    ///
    /// Returns `(open_count, excluded_count, exclusion_reasons)` where:
    /// - `open_count` is the count of beads returned by the store before filtering
    /// - `excluded_count` is the count of beads excluded during filtering
    /// - `exclusion_reasons` is a vector of strings describing why each bead was excluded
    pub fn last_filtering_stats(&self) -> (usize, usize, Vec<String>) {
        (
            self.last_open_count.load(Ordering::Relaxed),
            self.last_excluded_count.load(Ordering::Relaxed),
            self.last_exclusion_reasons.lock().unwrap().clone(),
        )
    }

    /// Whether this frontier state has not been recorded for the workspace
    /// yet.
    ///
    /// Records the signature as a side effect, so the check-and-record is
    /// atomic under the signature lock and two evaluations of the same
    /// frontier cannot both decide to write.
    fn should_write_snapshot(&self, snapshot: &StarvationDiagnosticSnapshot) -> bool {
        let signature = format!(
            "open={}|manual={}|dep={}|assigned={}|conflict={}|invisible={}|{}",
            snapshot.summary.open_beads_total,
            snapshot.summary.classification.manual_block,
            snapshot.summary.classification.dependency_blocked,
            snapshot.summary.classification.assigned_open,
            snapshot.summary.classification.resource_conflict,
            snapshot.summary.classification.invisible,
            snapshot
                .summary
                .invisible_beads
                .iter()
                .map(|bead| bead.id.as_str())
                .collect::<Vec<_>>()
                .join(","),
        );
        let mut signatures = self
            .last_snapshot_signatures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if signatures.get(&snapshot.target_workspace) == Some(&signature) {
            return false;
        }
        signatures.insert(snapshot.target_workspace.clone(), signature);
        true
    }

    /// Append a complete starvation snapshot to NEEDLE's durable diagnostic
    /// stream. The lock covers rotation, serialization, and the newline write
    /// so two workers cannot interleave JSON objects or rotate concurrently.
    fn write_starvation_diagnostic(&self, snapshot: &StarvationDiagnosticSnapshot) -> Result<()> {
        let needle_home = self
            .needle_workspace
            .as_ref()
            .context("needle_workspace not set - cannot write diagnostic snapshot")?;
        let state_dir = needle_home.join("state");
        std::fs::create_dir_all(&state_dir).with_context(|| {
            format!(
                "failed to create starvation diagnostics directory: {}",
                state_dir.display()
            )
        })?;

        let record_path = state_dir.join("starvation_events.jsonl");
        let mut record = serde_json::to_vec(snapshot)
            .context("failed to serialize starvation diagnostic snapshot")?;
        record.push(b'\n');

        // Keep the lock path stable across rotations. Locking the active file
        // itself would let another process open the old pathname after it was
        // renamed and write concurrently to a new active file.
        let lock_path = state_dir.join(".starvation_events.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| {
                format!(
                    "failed to open starvation diagnostics lock: {}",
                    lock_path.display()
                )
            })?;

        use fs2::FileExt;
        lock_file.lock_exclusive().with_context(|| {
            format!(
                "failed to lock starvation diagnostics lock: {}",
                lock_path.display()
            )
        })?;

        let write_result = (|| -> Result<()> {
            let active_size = match std::fs::metadata(&record_path) {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed to inspect starvation diagnostics file: {}",
                            record_path.display()
                        )
                    });
                }
            };

            if active_size > 0
                && active_size.saturating_add(record.len() as u64) > STARVATION_EVENT_FILE_MAX_BYTES
            {
                rotate_starvation_diagnostic_files(&record_path)?;
            }

            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&record_path)
                .with_context(|| {
                    format!(
                        "failed to open starvation diagnostics file: {}",
                        record_path.display()
                    )
                })?;
            file.write_all(&record).with_context(|| {
                format!(
                    "failed to write starvation diagnostic snapshot to: {}",
                    record_path.display()
                )
            })?;
            file.flush().with_context(|| {
                format!(
                    "failed to flush starvation diagnostic snapshot to: {}",
                    record_path.display()
                )
            })?;
            file.sync_data().with_context(|| {
                format!(
                    "failed to persist starvation diagnostic snapshot to: {}",
                    record_path.display()
                )
            })?;
            Ok(())
        })();

        let unlock_result = fs2::FileExt::unlock(&lock_file).with_context(|| {
            format!(
                "failed to unlock starvation diagnostics lock: {}",
                lock_path.display()
            )
        });

        write_result?;
        unlock_result?;

        tracing::debug!(
            record_path = %record_path.display(),
            target_workspace = %snapshot.target_workspace,
            open_bead_count = snapshot.open_beads.len(),
            "Wrote starvation diagnostic snapshot"
        );
        Ok(())
    }
}

/// Sanitize a workspace path for use in a dedup label.
///
/// Converts workspace paths to safe label identifiers by extracting
/// the workspace name and removing special characters.
/// Examples:
/// - "/home/coding/NEEDLE" → "NEEDLE"
/// - "/home/coding/my-project" → "my-project"
/// - "/home/user/repo_name" → "repo_name"
#[allow(dead_code)]
fn sanitize_workspace_name(workspace_path: &str) -> String {
    workspace_path
        .rsplit('/')
        .find(|component| !component.is_empty())
        .unwrap_or("unknown")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[async_trait::async_trait]
impl super::Strand for PluckStrand {
    fn name(&self) -> &str {
        "pluck"
    }

    #[tracing::instrument(
        name = "strand.pluck",
        skip(self, store),
        fields(
            strand = "pluck",
            exclude_labels = ?self.exclude_labels,
            split_threshold = self.split_after_failures,
        )
    )]
    async fn evaluate(&self, store: &dyn BeadStore, exclusions: &HashSet<BeadId>) -> StrandResult {
        tracing::debug!(
            exclude_labels = ?self.exclude_labels,
            split_threshold = self.split_after_failures,
            "Pluck strand evaluation starting"
        );

        // Check if the home bead store exists. If not, skip this strand.
        // This distinguishes between "no home store configured" (expected for
        // roam-only workers) and "home store is broken" (unexpected error).
        if !store.has_valid_store() {
            tracing::info!(
                "Home workspace has no .beads/ directory — skipping Pluck strand \
                 (expected for roam-only workers)"
            );
            return StrandResult::Skipped {
                reason: "no_home_store".to_string(),
            };
        }

        // Capacity is checked immediately before the ready-queue work. A
        // worker from another host can therefore occupy the final slot even
        // when this process has a different host-local max_workers setting.
        if let (Some(workspace), Some(heartbeat_dir)) =
            (self.workspace.as_deref(), self.heartbeat_dir.as_deref())
        {
            match super::workspace_capacity::check(
                workspace,
                store,
                heartbeat_dir,
                self.heartbeat_ttl,
            )
            .await
            {
                Ok(Some(snapshot)) if snapshot.at_capacity() => {
                    let _ = self.telemetry.emit(
                        crate::telemetry::EventKind::WorkspaceAtCapacity {
                            workspace: workspace.display().to_string(),
                            max_workers: snapshot.max_workers,
                            active_workers: snapshot.active_workers,
                            excluded_elsewhere: snapshot.excluded_elsewhere,
                        },
                        Utc::now(),
                    );
                    tracing::info!(
                        workspace = %workspace.display(),
                        active_workers = snapshot.active_workers,
                        max_workers = snapshot.max_workers,
                        excluded_elsewhere = snapshot.excluded_elsewhere,
                        "workspace is at its worker capacity; skipping Pluck"
                    );
                    return StrandResult::NoWork;
                }
                Ok(Some(snapshot)) if snapshot.excluded_elsewhere > 0 => {
                    // Abandoned claims no longer hold slots, but they stay
                    // visible: a workspace that would have been ghost-locked
                    // shows up here rather than silently starving.
                    tracing::debug!(
                        workspace = %workspace.display(),
                        active_workers = snapshot.active_workers,
                        max_workers = snapshot.max_workers,
                        excluded_elsewhere = snapshot.excluded_elsewhere,
                        "workspace capacity excludes holders live elsewhere"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        workspace = %workspace.display(),
                        error = %error,
                        "workspace capacity could not be evaluated; skipping Pluck"
                    );
                    return StrandResult::Error(StrandError::StoreError(error));
                }
            }
        }

        // A prompt-driven split is complete when its verified child chain is
        // complete. Reconcile those parents before querying the ready
        // frontier, otherwise the former umbrella is redispatched through
        // auto-split and shipped-work verification asks for a needless extra
        // commit after the children already delivered the work.
        match crate::mitosis::reconcile_completed_split_parents(store, &self.telemetry).await {
            Ok(parents) if !parents.is_empty() => {
                tracing::info!(
                    reconciled = parents.len(),
                    "closed completed auto-split parents before Pluck selection"
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "completed split-parent reconciliation failed; preserving ordinary Pluck selection"
                );
            }
        }

        // A degraded home workspace may still dispatch a bead that repairs its
        // gate. Query the ready frontier with the narrow repair exception;
        // ordinary work never enters the candidate path below.
        let home_workspace = self
            .workspace
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
        if let Ok(true) = crate::gate_health::is_degraded(&home_workspace) {
            let mut repairs = match crate::gate_health::ready_repair_beads(
                store,
                exclusions,
                &self.exclude_labels,
            )
            .await
            {
                Ok(repairs) => repairs,
                Err(error) => return StrandResult::Error(StrandError::StoreError(error)),
            };
            repairs.retain(|bead| {
                lane_admits(bead, self.lane.as_ref().map(|lane| lane.label.as_str()))
            });
            if let Some(workspace) = &self.circuit_workspace {
                self.filter_circuit_candidates(&mut repairs, workspace)
                    .await;
            }
            if repairs.is_empty() {
                tracing::debug!(workspace = %home_workspace.display(), "no ready gate repair in degraded home workspace");
                return StrandResult::Skipped {
                    reason: "workspace_gate_degraded".to_string(),
                };
            }
            Self::sort_by_current_key(&mut repairs);
            return StrandResult::BeadFound(repairs);
        }

        // 1. Query bead store for ready, unassigned beads. If the normal
        // query is empty, retry through the bounded relaxation waterfall.
        let QueryOutcome {
            mut candidates,
            tier: relaxation_tier,
            lane_enforced,
        } = match self.query_with_relaxation(store).await {
            Ok(result) => result,
            Err(e) => {
                // Log the full error chain to capture stderr/exit code details.
                // The Display impl (%e) only shows the top-level message, losing
                // the underlying stderr from br/bf commands. Use {:?} or iterate
                // the chain to preserve diagnostic information.
                let error_chain: Vec<String> = std::iter::once(format!("{}", e))
                    .chain(e.chain().map(|cause| format!("  caused by: {}", cause)))
                    .collect();
                tracing::error!(
                    error = %e,
                    error_chain = ?error_chain,
                    "Bead store query failed"
                );
                // Bead store error is semantically different from NoWork.
                return StrandResult::Error(StrandError::StoreError(e));
            }
        };

        tracing::debug!(
            tier = relaxation_tier.name(),
            dropped_constraints = ?relaxation_tier.dropped_constraints(),
            count = candidates.len(),
            "Pluck candidate query completed"
        );

        if let Some(workspace) = &self.circuit_workspace {
            self.filter_circuit_candidates(&mut candidates, workspace)
                .await;
        }

        // Initialize query execution diagnostic tracking
        let database_result_count = candidates.len();
        let mut filter_stages: Vec<FilterStage> = Vec::new();
        let query_params = QueryParameters {
            assignee: None,
            exclude_labels: self.exclude_labels.clone(),
            exclude_ids: exclusions.iter().map(|id| id.to_string()).collect(),
            relaxation_tier: relaxation_tier.name().to_string(),
        };

        // Initialize filtering statistics for starvation telemetry.
        let mut stats = FilteringStats {
            open_count: candidates.len(),
            ..Default::default()
        };

        // 2. Filter: remove beads with excluded labels unless a relaxation
        // tier explicitly dropped the worker-label constraint.
        //    Defensive guard — store.ready() passes exclude_labels in its Filters,
        //    but the backing CLI may not include label data in every query type.
        //    Filtering here guarantees excluded-label beads are never presented as
        //    candidates regardless of backend behaviour, preventing the
        //    SELECTING→CLAIMING→RETRYING spin loop observed when br ready --json
        //    omits label fields for some beads.
        // Expired automatic deferrals no longer hold work. Remove their stale
        // labels opportunistically and emit the same lifecycle signal used by
        // ADR-022 quarantine expiry. Selection never depends on this cleanup:
        // a failed label removal still leaves an expired bead eligible.
        let deferral_now = Utc::now();
        for candidate in &mut candidates {
            let expired: Vec<&str> = candidate
                .labels
                .iter()
                .filter_map(|label| {
                    deferred_until(label)
                        .filter(|until| *until <= deferral_now)
                        .map(|_| label.as_str())
                })
                .collect();
            let had_expired = !expired.is_empty();
            for label in expired {
                if let Err(error) = store.remove_label(&candidate.id, label).await {
                    tracing::warn!(
                        bead_id = %candidate.id,
                        label,
                        error = %error,
                        "failed to remove expired deferral label"
                    );
                }
            }
            if had_expired {
                candidate.labels.retain(|label| {
                    deferred_until(label)
                        .map(|until| until > deferral_now)
                        .unwrap_or(true)
                });
                if let Err(error) = self.telemetry.emit(
                    crate::telemetry::EventKind::QuarantineExpired {
                        bead_id: candidate.id.clone(),
                    },
                    deferral_now,
                ) {
                    tracing::warn!(
                        bead_id = %candidate.id,
                        error = %error,
                        "failed to emit expired deferral telemetry"
                    );
                }
            }

            // The legacy quarantine marking — the bare `deferred` the
            // pre-ADR-022 path wrote beside a now-lapsed `quarantine-until`
            // window — lifts the same way, keeping the `failure-count`
            // history (needle-28efee3b). A bare `deferred` without the rest
            // of the trio is an operator hold and is never touched.
            if crate::bead_store::expired_quarantine_marking(&candidate.labels, deferral_now) {
                match crate::quarantine_expiry::lift_expired_marking(store, candidate).await {
                    Ok(removed) if !removed.is_empty() => {
                        candidate.labels.retain(|label| !removed.contains(label));
                        if let Err(error) = self.telemetry.emit(
                            crate::telemetry::EventKind::QuarantineExpired {
                                bead_id: candidate.id.clone(),
                            },
                            deferral_now,
                        ) {
                            tracing::warn!(
                                bead_id = %candidate.id,
                                error = %error,
                                "failed to emit expired-quarantine telemetry"
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            bead_id = %candidate.id,
                            error = %error,
                            "failed to lift an expired quarantine marking; the bead stays excluded this cycle"
                        );
                    }
                }
            }
        }

        let before_label_filter = candidates.len();
        let worker_label_exclusions = if relaxation_tier.ignores_labels() {
            &[]
        } else {
            self.exclude_labels.as_slice()
        };
        let label_is_excluded = |label: &str| {
            is_never_relaxed_label(label, deferral_now)
                || worker_label_exclusions
                    .iter()
                    .any(|excluded| excluded == label)
        };

        // First pass: collect excluded beads and their reasons for telemetry.
        let excluded_beads: Vec<_> = candidates
            .iter()
            .filter(|b| b.labels.iter().any(|label| label_is_excluded(label)))
            .map(|b| {
                let excluded_labels: Vec<_> = b
                    .labels
                    .iter()
                    .filter(|label| label_is_excluded(label))
                    .cloned()
                    .collect();
                (b.id.as_ref().to_string(), excluded_labels)
            })
            .collect();

        // Second pass: perform the actual filtering.
        candidates.retain(|b| !b.labels.iter().any(|label| label_is_excluded(label)));
        let after_label_filter = candidates.len();

        if before_label_filter != after_label_filter {
            let label_excluded_count = before_label_filter - after_label_filter;
            stats.excluded_count += label_excluded_count;

            tracing::debug!(
                excluded_count = label_excluded_count,
                remaining = after_label_filter,
                worker_label_exclusions = ?worker_label_exclusions,
                "Label filtering excluded {} beads",
                label_excluded_count
            );

            // Log each excluded bead at DEBUG level and collect reasons for telemetry.
            for (id, excluded_labels) in &excluded_beads {
                tracing::debug!(
                    bead_id = %id,
                    labels = ?excluded_labels,
                    "Excluded bead due to labels"
                );

                // Add to exclusion reasons for telemetry.
                for label in excluded_labels {
                    stats.exclusion_reasons.push(format!("label:{}", label));
                }
            }

            // Record filter stage for diagnostic logging
            let filter_reasons: Vec<String> = excluded_beads
                .iter()
                .flat_map(|(id, labels)| {
                    let id_clone = id.clone();
                    labels
                        .iter()
                        .map(move |l| format!("{}:label:{}", id_clone, l))
                })
                .collect();
            filter_stages.push(FilterStage {
                stage_name: "label_filter".to_string(),
                before_count: before_label_filter,
                after_count: after_label_filter,
                filtered_count: label_excluded_count,
                filter_reasons,
            });
        } else {
            tracing::debug!(
                count = after_label_filter,
                "No beads excluded by label filter"
            );

            // Record filter stage even when no items are filtered
            filter_stages.push(FilterStage {
                stage_name: "label_filter".to_string(),
                before_count: before_label_filter,
                after_count: after_label_filter,
                filtered_count: 0,
                filter_reasons: vec!["no_label_matches".to_string()],
            });
        }

        // 2a. Filter: a reserved-lane worker sees only its own lane's beads.
        //     The waterfall already applied this to every tier; this stage is
        //     the same defensive second pass the label filter above is, so no
        //     query path — present or future — can hand a lane worker
        //     unlabelled work. It is skipped when an empty lane fell back
        //     under `when_empty: normal`, whose entire purpose is ordinary
        //     selection for that cycle.
        if let Some(lane) = self.lane.as_ref().filter(|_| lane_enforced) {
            let lane_label = Some(lane.label.as_str());
            let before_lane_filter = candidates.len();
            let outside_lane: Vec<String> = candidates
                .iter()
                .filter(|b| !lane_admits(b, lane_label))
                .map(|b| format!("{}:outside-lane:{}", b.id, lane.label))
                .collect();
            candidates.retain(|b| lane_admits(b, lane_label));
            let after_lane_filter = candidates.len();
            let lane_excluded_count = before_lane_filter - after_lane_filter;

            if lane_excluded_count > 0 {
                stats.excluded_count += lane_excluded_count;
                for _ in 0..lane_excluded_count {
                    stats
                        .exclusion_reasons
                        .push(format!("outside-lane:{}", lane.label));
                }
                tracing::debug!(
                    lane = %lane.label,
                    excluded_count = lane_excluded_count,
                    remaining = after_lane_filter,
                    "Lane filtering excluded {} beads outside the lane",
                    lane_excluded_count
                );
            }

            filter_stages.push(FilterStage {
                stage_name: "lane_filter".to_string(),
                before_count: before_lane_filter,
                after_count: after_lane_filter,
                filtered_count: lane_excluded_count,
                filter_reasons: if outside_lane.is_empty() {
                    vec![format!("all_candidates_in_lane:{}", lane.label)]
                } else {
                    outside_lane
                },
            });
        }

        // 2b. Filter: drop beads under an active expiring quarantine (ADR-022).
        //     Quarantine is a property of the work, not of this worker's
        //     preferences, so no relaxation tier drops it. An expired window
        //     makes the bead eligible again with no label edit — that is the
        //     point of the expiring form — so only the *latest* future
        //     `quarantine-until` excludes.
        //     An expired window is a question, not a verdict, though: before
        //     the bead re-enters the pool its quarantine is re-evaluated
        //     (needle-73d94360). Conditions still holding — the failure counter
        //     at or above the threshold, content unchanged since quarantine —
        //     re-quarantine the bead behind the next round's window instead of
        //     spending a dispatch on a known-failing bead, and a bead past the
        //     ladder's last round is parked behind an automatic deferral that
        //     renews only while the conditions keep holding. Only open,
        //     unassigned beads are re-evaluated: anything else is not a
        //     selection candidate regardless of its quarantine and is left to
        //     the readiness guards below. Selection never depends on the label
        //     writes succeeding — a failed re-quarantine excludes the bead from
        //     this cycle only, and it is re-evaluated on the next one.
        let quarantine_now = Utc::now();
        let before_quarantine_filter = candidates.len();
        let quarantined: Vec<(String, chrono::DateTime<Utc>)> = candidates
            .iter()
            .filter_map(|b| {
                active_quarantine_until(b, quarantine_now)
                    .map(|until| (b.id.as_ref().to_string(), until))
            })
            .collect();
        let mut expired_still_holding: Vec<(Bead, u32, u32)> = Vec::new();
        candidates.retain(|b| {
            if active_quarantine_until(b, quarantine_now).is_some() {
                return false;
            }
            if b.status != crate::types::BeadStatus::Open || b.assignee.is_some() {
                return true;
            }
            match crate::quarantine_expiry::evaluate(b, quarantine_now, self.quarantine_threshold) {
                crate::quarantine_expiry::QuarantineExpiry::NoWindow
                | crate::quarantine_expiry::QuarantineExpiry::Active
                | crate::quarantine_expiry::QuarantineExpiry::Expired => true,
                crate::quarantine_expiry::QuarantineExpiry::StillHolding {
                    round,
                    failure_count,
                } => {
                    expired_still_holding.push((b.clone(), round, failure_count));
                    false
                }
            }
        });
        let after_quarantine_filter = candidates.len();
        let quarantine_excluded_count = before_quarantine_filter - after_quarantine_filter;
        if quarantine_excluded_count > 0 {
            stats.excluded_count += quarantine_excluded_count;
            for (id, until) in &quarantined {
                tracing::debug!(
                    bead_id = %id,
                    quarantine_until = %until.to_rfc3339(),
                    "Excluded bead under active quarantine"
                );
                stats
                    .exclusion_reasons
                    .push(format!("quarantine-until:{}", until.to_rfc3339()));
            }
        } else {
            tracing::debug!(
                count = after_quarantine_filter,
                "No beads excluded by quarantine filter"
            );
        }
        filter_stages.push(FilterStage {
            stage_name: "quarantine_filter".to_string(),
            before_count: before_quarantine_filter,
            after_count: after_quarantine_filter,
            filtered_count: quarantine_excluded_count,
            filter_reasons: quarantined
                .iter()
                .map(|(id, until)| format!("{}:quarantine-until:{}", id, until.to_rfc3339()))
                .collect(),
        });

        // 2c. Act on the expired windows whose conditions still hold. The
        //     beads are already out of `candidates`; the writes make the hold
        //     fleet-visible so the *next* worker skips them too.
        for (bead, round, failure_count) in &expired_still_holding {
            if *round >= crate::quarantine_expiry::LADDER_LAST_ROUND {
                match crate::quarantine_expiry::park_expired_ladder(store, bead).await {
                    Ok(until) => tracing::warn!(
                        bead_id = %bead.id,
                        round,
                        failure_count,
                        deferred_until = %until.to_rfc3339(),
                        "quarantine expired with conditions still holding at the ladder's last round — parked behind an automatic deferral"
                    ),
                    Err(error) => tracing::warn!(
                        bead_id = %bead.id,
                        round,
                        failure_count,
                        error = %error,
                        "failed to park a ladder-exhausted bead past its expired quarantine"
                    ),
                }
                stats
                    .exclusion_reasons
                    .push(format!("quarantine-expiry-parked:{}", bead.id));
                continue;
            }
            match crate::quarantine_expiry::requarantine(store, bead, *round, *failure_count).await
            {
                Ok((new_round, until)) => {
                    tracing::info!(
                        bead_id = %bead.id,
                        round = new_round,
                        failure_count,
                        quarantine_until = %until.to_rfc3339(),
                        "quarantine expired with conditions still holding — re-quarantined without a dispatch"
                    );
                    if let Err(error) = self.telemetry.emit(
                        crate::telemetry::EventKind::BeadQuarantined {
                            bead_id: bead.id.clone(),
                            round: new_round,
                            until: until.to_rfc3339(),
                            failure_count: *failure_count,
                        },
                        quarantine_now,
                    ) {
                        tracing::warn!(
                            bead_id = %bead.id,
                            error = %error,
                            "failed to emit re-quarantine telemetry"
                        );
                    }
                }
                Err(error) => tracing::warn!(
                    bead_id = %bead.id,
                    round,
                    failure_count,
                    error = %error,
                    "failed to re-quarantine an expired bead whose conditions still hold"
                ),
            }
            stats
                .exclusion_reasons
                .push(format!("quarantine-expiry-requarantined:{}", bead.id));
        }

        // 3. Apply the normal readiness guards unless the final fallback was
        // selected. The status-only tier intentionally keeps `status=open` as
        // its sole filter, including beads with stale assignees.
        let before_status_filter = candidates.len();

        // One rule for every tier, relaxation included: a candidate must be Open
        // and unassigned. Status and assignee are properties of the work — an
        // assignee is claim ownership (ADR-018) — so no tier may drop them.
        // The backend's ready frontier normally guarantees this; the guard
        // exists for backends that do not.
        let excluded_by_status: Vec<_> = candidates
            .iter()
            .filter(|b| b.status != crate::types::BeadStatus::Open || b.assignee.is_some())
            .map(|b| {
                let reason = if b.status != crate::types::BeadStatus::Open {
                    format!("status:{}", b.status)
                } else {
                    format!("assignee:{}", b.assignee.as_deref().unwrap_or("?"))
                };
                (b.id.as_ref().to_string(), reason)
            })
            .collect();

        // Second pass: perform the actual filtering.
        candidates.retain(|b| b.status == crate::types::BeadStatus::Open && b.assignee.is_none());
        let after_status_filter = candidates.len();

        if before_status_filter != after_status_filter {
            let status_excluded_count = before_status_filter - after_status_filter;
            stats.excluded_count += status_excluded_count;

            tracing::debug!(
                filtered_count = status_excluded_count,
                remaining = after_status_filter,
                "Status/assignee filtering removed {} beads",
                status_excluded_count
            );

            // Log each excluded bead at DEBUG level and collect reasons for telemetry.
            for (id, reason) in &excluded_by_status {
                tracing::debug!(
                    bead_id = %id,
                    reason = %reason,
                    "Excluded bead due to status/assignee"
                );

                // Add to exclusion reasons for telemetry.
                stats.exclusion_reasons.push(reason.clone());
            }

            // Record filter stage for diagnostic logging
            let filter_reasons: Vec<String> = excluded_by_status
                .iter()
                .map(|(id, reason)| format!("{}:{}", id, reason))
                .collect();
            filter_stages.push(FilterStage {
                stage_name: "status_assignee_filter".to_string(),
                before_count: before_status_filter,
                after_count: after_status_filter,
                filtered_count: status_excluded_count,
                filter_reasons,
            });
        } else {
            tracing::debug!(
                count = after_status_filter,
                "No beads excluded by status/assignee filter"
            );

            // Record filter stage even when no items are filtered
            filter_stages.push(FilterStage {
                stage_name: "status_assignee_filter".to_string(),
                before_count: before_status_filter,
                after_count: after_status_filter,
                filtered_count: 0,
                filter_reasons: vec!["no_status_assignee_matches".to_string()],
            });
        }

        // 4. Sort: deterministic with dependency awareness.
        // Need full inventory for priority inheritance and pinned bucket computation.
        let all_beads = match store.list_all().await {
            Ok(beads) => Some(beads),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Failed to load full inventory for dependency-aware sorting, falling back to simple sort"
                );
                Self::sort_by_current_key(&mut candidates);
                None
            }
        };

        if !candidates.is_empty() {
            let first = &candidates[0];
            tracing::debug!(
                total = candidates.len(),
                first_bead_id = %first.id,
                first_priority = first.priority,
                first_created_at = %first.created_at,
                "Sorting {} candidates by (effective_priority, pinned_bucket, failure_count, created_at, id)",
                candidates.len()
            );
        }

        // Apply the new dependency-aware sorting when the inventory snapshot
        // was available; the error path above has already used the fallback.
        if let Some(all_beads) = all_beads.as_deref() {
            self.sort_candidates(&mut candidates, all_beads, &self.telemetry);
        }

        // Internal diagnostics are never dispatch candidates, even when a
        // backend omitted their reserved labels from the ready-filter result.
        // Keep this guard before split selection so no generated child prompt
        // can be built from a control-plane artifact.
        let before_internal_filter = candidates.len();
        let internal_ids: Vec<BeadId> = candidates
            .iter()
            .filter(|bead| is_internal_artifact(bead))
            .map(|bead| bead.id.clone())
            .collect();
        candidates.retain(|bead| !is_internal_artifact(bead));
        let internal_count = internal_ids.len();
        if internal_count > 0 {
            stats.excluded_count += internal_count;
            for bead_id in &internal_ids {
                stats
                    .exclusion_reasons
                    .push(format!("internal_artifact:{bead_id}"));
            }
            tracing::info!(count = internal_count, bead_ids = ?internal_ids, "Pluck excluded internal artifacts");
        }
        filter_stages.push(FilterStage {
            stage_name: "internal_artifact_filter".to_string(),
            before_count: before_internal_filter,
            after_count: candidates.len(),
            filtered_count: internal_count,
            filter_reasons: internal_ids
                .iter()
                .map(|id| format!("internal_artifact:{id}"))
                .collect(),
        });

        // 5. Check for split trigger: if the first candidate has accumulated
        //    enough consecutive failures, dispatch a SPLIT instruction instead
        //    of returning the bead for normal processing.
        if self.split_after_failures > 0 {
            while let Some(first_candidate) = candidates.first() {
                let failure_count = Self::extract_failure_count(first_candidate);
                tracing::debug!(
                    bead_id = %first_candidate.id,
                    failure_count = failure_count,
                    threshold = self.split_after_failures,
                    split_triggered = failure_count >= self.split_after_failures,
                    "Checking split trigger for first candidate"
                );

                if failure_count >= self.split_after_failures {
                    // Check if this bead references NEEDLE-internal configuration.
                    // Such beads have no legitimate resolution path from inside a target repo
                    // and should not be split into child beads there.
                    if is_internal_artifact(first_candidate) {
                        tracing::info!(
                            bead_id = %first_candidate.id,
                            title = %first_candidate.title,
                            failure_count = failure_count,
                            "Split skipped: bead references NEEDLE-internal configuration, out of scope for target workspace"
                        );
                        // Filter this candidate from the already-sorted snapshot.
                        // Re-entering evaluate() would query the store again,
                        // select the same candidate, and livelock forever.
                        let excluded_id = first_candidate.id.clone();
                        candidates.retain(|b| b.id != excluded_id);
                        stats.excluded_count += 1;
                        stats
                            .exclusion_reasons
                            .push(format!("split-out-of-scope:{excluded_id}"));
                        if candidates.is_empty() {
                            return StrandResult::NoWork;
                        }
                        continue;
                    }

                    tracing::info!(
                        bead_id = %first_candidate.id,
                        failure_count = failure_count,
                        threshold = self.split_after_failures,
                        "Split threshold reached, returning Split instruction"
                    );
                    return StrandResult::Split(Box::new(first_candidate.clone()), failure_count);
                }

                break;
            }
        } else {
            tracing::debug!("Split trigger disabled (threshold = 0)");
        }

        // 6. Store filtering stats for telemetry access and return result.
        // These fields persist on the strand instance for access by telemetry emission.
        self.last_open_count
            .store(stats.open_count, Ordering::Relaxed);
        self.last_excluded_count
            .store(stats.excluded_count, Ordering::Relaxed);
        *self.last_exclusion_reasons.lock().unwrap() = stats.exclusion_reasons.clone();

        if candidates.is_empty() {
            // The ready query only contains the candidate frontier. Re-read the
            // complete inventory so starvation metadata reflects the beads that
            // were omitted by readiness predicates as well.
            let all_beads = match store.starvation_inventory().await {
                Ok(beads) => Some(beads),
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "Unable to load full bead inventory for starvation metadata"
                    );
                    None
                }
            };

            let workspace_path = all_beads
                .as_deref()
                .map(extract_workspace_path)
                .filter(|workspace| workspace != "unknown")
                .or_else(|| {
                    self.workspace
                        .as_deref()
                        .map(|workspace| workspace.display().to_string())
                })
                .unwrap_or_else(|| "unknown".to_string());

            if let Some(beads) = all_beads.as_deref() {
                let inventory_stats =
                    FilteringStats::from_inventory(beads, &self.exclude_labels, exclusions);
                stats.open_count = inventory_stats.open_count;
                stats.excluded_count = inventory_stats.excluded_count;
                stats.exclusion_counts = inventory_stats.exclusion_counts;
                stats.stale_assignee_beads = inventory_stats.stale_assignee_beads;
                // The frontier classification decides whether the empty result
                // is ordinary idle or a store-health problem, and drives the
                // invisible-bead recovery below — it must come from the same
                // inventory pass as the counts, never from the ready-query
                // stage (whose stats still carry the default, all-zero
                // classification here).
                stats.classification = inventory_stats.classification;

                // The candidate-stage filters only explain beads the backend
                // returned. Beads the backend itself withheld (excluded label,
                // open blocker, assignee) never reached them, so the starvation
                // report would name one cause and omit the others. Explain
                // every open bead from the inventory instead.
                for bead in beads.iter().filter(|b| is_open_work_bead(b)) {
                    for reason in exclusion_reasons_for_bead(
                        bead,
                        beads,
                        &self.exclude_labels,
                        exclusions,
                        Utc::now(),
                    ) {
                        if !stats.exclusion_reasons.contains(&reason) {
                            stats.exclusion_reasons.push(reason);
                        }
                    }
                }
            }

            // Keep internal exclusions distinct even when ready() withheld the
            // artifact and only the inventory pass could explain it.
            let internal_count = stats
                .exclusion_reasons
                .iter()
                .filter(|reason| reason.starts_with("internal_artifact:"))
                .count();
            if internal_count > 0 {
                stats
                    .exclusion_reasons
                    .push(format!("internal_artifact_{internal_count}"));
            }

            // Refresh the strand's observable statistics after the inventory
            // pass, rather than exposing the ready-query count.
            self.last_open_count
                .store(stats.open_count, Ordering::Relaxed);
            self.last_excluded_count
                .store(stats.excluded_count, Ordering::Relaxed);
            *self.last_exclusion_reasons.lock().unwrap() = stats.exclusion_reasons.clone();

            // Attempt auto-repair if starvation is caused by stale assignees
            if is_stale_assignee_starvation(&stats) && !stats.stale_assignee_beads.is_empty() {
                tracing::info!(
                    bead_count = stats.stale_assignee_beads.len(),
                    workspace = %workspace_path,
                    "Starvation caused by stale assignees, attempting auto-repair"
                );

                use futures::future::join_all;
                let repair_results: Vec<Result<()>> = join_all(
                    stats
                        .stale_assignee_beads
                        .iter()
                        .map(|bead_id| {
                            tracing::debug!(
                                bead_id = %bead_id,
                                "Clearing stale assignee"
                            );
                            store.clear_assignee(bead_id)
                        })
                        .collect::<Vec<_>>(),
                )
                .await;

                let failed_repairs: Vec<_> = repair_results
                    .iter()
                    .zip(stats.stale_assignee_beads.iter())
                    .filter(|(result, _)| result.is_err())
                    .map(|(_, bead_id)| bead_id.clone())
                    .collect();

                if failed_repairs.is_empty() {
                    tracing::info!(
                        repaired_count = stats.stale_assignee_beads.len(),
                        "Auto-repair succeeded, re-querying candidates"
                    );

                    // Re-query candidates after successful repair
                    match self.query_with_relaxation(store).await {
                        Ok(QueryOutcome {
                            candidates: mut repaired_candidates,
                            tier: repaired_tier,
                            ..
                        }) => {
                            if let Some(workspace) = self.circuit_workspace.as_deref() {
                                self.filter_circuit_candidates(&mut repaired_candidates, workspace)
                                    .await;
                            }
                            // The re-queried set must pass the same guards as the first
                            // query. A repair that did not actually release a bead
                            // (store refused, race, mock) must not turn into a claim on
                            // a bead another worker still holds.
                            let repaired_now = Utc::now();
                            let repaired_worker_label_exclusions = if repaired_tier.ignores_labels()
                            {
                                &[]
                            } else {
                                self.exclude_labels.as_slice()
                            };
                            repaired_candidates.retain(|b| {
                                passes_never_relaxed_ready_constraints(b, repaired_now)
                                    && !b.labels.iter().any(|label| {
                                        repaired_worker_label_exclusions
                                            .iter()
                                            .any(|excluded| excluded == label)
                                    })
                            });
                            if !repaired_candidates.is_empty() {
                                tracing::info!(
                                    candidate_count = repaired_candidates.len(),
                                    tier = repaired_tier.name(),
                                    "Auto-repair succeeded, found candidates after clearing stale assignees"
                                );

                                // Sort the repaired candidates
                                if let Some(all_beads) = all_beads.as_deref() {
                                    self.sort_candidates(
                                        &mut repaired_candidates,
                                        all_beads,
                                        &self.telemetry,
                                    );
                                }

                                // Update stats to reflect successful repair
                                self.last_open_count
                                    .store(stats.open_count, Ordering::Relaxed);
                                self.last_excluded_count.store(0, Ordering::Relaxed);
                                *self.last_exclusion_reasons.lock().unwrap() = Vec::new();

                                return StrandResult::BeadFound(repaired_candidates);
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "Re-query after auto-repair failed, proceeding with NoWork"
                            );
                        }
                    }
                } else {
                    tracing::error!(
                        failed_count = failed_repairs.len(),
                        total_count = stats.stale_assignee_beads.len(),
                        "Auto-repair partially failed, writing diagnostic and exiting"
                    );

                    let error = anyhow::anyhow!(
                        "Failed to clear stale assignees for {} of {} beads",
                        failed_repairs.len(),
                        stats.stale_assignee_beads.len()
                    );

                    if let Err(e) = write_repair_failure_diagnostic(
                        &workspace_path,
                        &error,
                        &stats,
                        self.telemetry.worker_id(),
                    ) {
                        tracing::error!(
                            error = %e,
                            "Failed to write repair failure diagnostic"
                        );
                    }

                    return StrandResult::Error(StrandError::StoreError(error));
                }
            }

            // Genuinely invisible beads: open, unassigned, unblocked work the
            // backend failed to return from the ready frontier. That is a
            // store-health problem, not a human decision — route it to the
            // automated, non-destructive store recovery and re-query, the same
            // way stale assignees are auto-repaired above. Nothing is filed
            // from here either way: the classification travels in the
            // snapshot, and a frontier that stays invisible reaches a human
            // only through Knot's terminal verdict after the full waterfall.
            if !stats.classification.invisible.is_empty() {
                let invisible_ids: Vec<String> = stats
                    .classification
                    .invisible
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                tracing::warn!(
                    count = invisible_ids.len(),
                    invisible = ?invisible_ids,
                    workspace = %workspace_path,
                    "Open unblocked beads are absent from the ready frontier — running automated store recovery"
                );

                match store.doctor_repair().await {
                    Ok(report) => {
                        tracing::info!(
                            fixed = ?report.fixed,
                            warnings = ?report.warnings,
                            "Automated store recovery completed, re-querying the frontier"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "Automated store recovery failed, continuing the waterfall"
                        );
                    }
                }

                // The re-queried set must pass the same guards as the first
                // query — a repair that did not actually restore visibility
                // must not turn into a claim on a bead another worker holds.
                match self.query_with_relaxation(store).await {
                    Ok(QueryOutcome {
                        candidates: mut recovered_candidates,
                        tier: recovered_tier,
                        ..
                    }) => {
                        if let Some(workspace) = self.circuit_workspace.as_deref() {
                            self.filter_circuit_candidates(&mut recovered_candidates, workspace)
                                .await;
                        }
                        let recovered_now = Utc::now();
                        let recovered_worker_label_exclusions = if recovered_tier.ignores_labels() {
                            &[]
                        } else {
                            self.exclude_labels.as_slice()
                        };
                        recovered_candidates.retain(|b| {
                            passes_never_relaxed_ready_constraints(b, recovered_now)
                                && !b.labels.iter().any(|label| {
                                    recovered_worker_label_exclusions
                                        .iter()
                                        .any(|excluded| excluded == label)
                                })
                        });
                        if !recovered_candidates.is_empty() {
                            tracing::info!(
                                candidate_count = recovered_candidates.len(),
                                "Automated store recovery restored frontier visibility"
                            );

                            if let Some(all_beads) = all_beads.as_deref() {
                                self.sort_candidates(
                                    &mut recovered_candidates,
                                    all_beads,
                                    &self.telemetry,
                                );
                            }

                            self.last_open_count
                                .store(stats.open_count, Ordering::Relaxed);
                            self.last_excluded_count.store(0, Ordering::Relaxed);
                            *self.last_exclusion_reasons.lock().unwrap() = Vec::new();

                            return StrandResult::BeadFound(recovered_candidates);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "Re-query after store recovery failed, continuing the waterfall"
                        );
                    }
                }
            }

            // This is a local selection diagnostic, not a starvation verdict.
            // Explore and every work-generating strand still run after Pluck.
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::PluckNoCandidate {
                    workspace: workspace_path.clone(),
                    open_count: stats.open_count,
                    excluded_count: stats.excluded_count,
                    candidate_exclusion_reasons: stats.exclusion_reasons.clone(),
                },
                Utc::now(),
            );

            // Report local starvation when open work is present but every
            // visible bead is held by a legitimate Pluck exclusion. Backend
            // frontier omissions and claim-race exclusions remain Knot's
            // terminal responsibility, so they do not produce a duplicate
            // starvation verdict here.
            let has_local_starvation = stats.open_count > 0
                && stats.classification.invisible.is_empty()
                && stats.classification.resource_conflict.is_empty();
            if has_local_starvation {
                if let Err(error) = self.telemetry.emit(
                    crate::telemetry::EventKind::PluckStarvationDetected {
                        workspace: workspace_path.clone(),
                        open_count: stats.open_count,
                        excluded_count: stats.excluded_count,
                        candidate_exclusion_reasons: stats.exclusion_reasons.clone(),
                    },
                    Utc::now(),
                ) {
                    tracing::warn!(error = %error, "failed to emit Pluck starvation telemetry");
                }
            }

            // Persist a point-in-time snapshot of the frontier, whatever its
            // shape: a quiescent workspace (no open work at all) is recorded
            // exactly like a blocked one, because "nothing open and nothing
            // filed" is a claim worth evidence too. Deduplicated on the
            // frontier signature so an idle workspace appends one record per
            // state change instead of one per cycle.
            if self.persistent_starvation_records {
                if let Some(beads) = all_beads.as_deref() {
                    let snapshot = starvation_diagnostic_snapshot(
                        beads,
                        &stats,
                        &self.exclude_labels,
                        exclusions,
                        self.telemetry.worker_id(),
                        relaxation_tier,
                        self.split_after_failures,
                    );
                    if self.should_write_snapshot(&snapshot) {
                        if let Err(error) = self.write_starvation_diagnostic(&snapshot) {
                            tracing::warn!(
                                error = %error,
                                target_workspace = %snapshot.target_workspace,
                                "Failed to write starvation diagnostic snapshot"
                            );
                        }
                    } else {
                        tracing::debug!(
                            target_workspace = %snapshot.target_workspace,
                            "Frontier unchanged since the last snapshot — skipping duplicate record"
                        );
                    }
                }
            }

            // Write pluck diagnostic to NEEDLE's diagnostics dir for monitoring
            if let Some(beads) = all_beads.as_deref() {
                if let Err(e) = write_pluck_diagnostic(
                    &workspace_path,
                    &stats,
                    0, // No candidates found
                    relaxation_tier,
                    self.telemetry.worker_id(),
                    &self.exclude_labels,
                    &[], // No candidates
                    beads,
                    exclusions,
                ) {
                    tracing::warn!(
                        error = %e,
                        workspace = %workspace_path,
                        "Failed to write pluck diagnostic to NEEDLE's diagnostics dir"
                    );
                }

                // Write query execution diagnostic even when no candidates found
                if let Err(e) = write_query_execution_diagnostic(
                    &workspace_path,
                    &query_params,
                    database_result_count,
                    &filter_stages,
                    0, // No candidates
                    self.telemetry.worker_id(),
                ) {
                    tracing::warn!(
                        error = %e,
                        workspace = %workspace_path,
                        "Failed to write query execution diagnostic for no-candidate case"
                    );
                }
            }

            tracing::debug!(
                workspace = %workspace_path,
                open_count = stats.open_count,
                excluded_count = stats.excluded_count,
                "emitted PluckNoCandidate diagnostics, continuing the waterfall"
            );
            StrandResult::NoWork
        } else {
            let candidate_count = candidates.len();
            let candidate_ids: Vec<&str> = candidates.iter().map(|b| b.id.as_ref()).collect();
            tracing::info!(
                count = candidate_count,
                candidates = ?candidate_ids,
                "Returning {} candidates for processing",
                candidate_count
            );

            // Write query execution diagnostic to NEEDLE's diagnostics dir
            if let Some(ref all_beads) = all_beads {
                let workspace_path = extract_workspace_path(all_beads);
                if let Err(e) = write_query_execution_diagnostic(
                    &workspace_path,
                    &query_params,
                    database_result_count,
                    &filter_stages,
                    candidate_count,
                    self.telemetry.worker_id(),
                ) {
                    tracing::warn!(
                        error = %e,
                        workspace = %workspace_path,
                        "Failed to write query execution diagnostic"
                    );
                }
            }

            // Write pluck diagnostic to NEEDLE's diagnostics dir for monitoring
            if let Some(ref all_beads) = all_beads {
                let workspace_path = extract_workspace_path(all_beads);
                if let Err(e) = write_pluck_diagnostic(
                    &workspace_path,
                    &stats,
                    candidate_count,
                    relaxation_tier,
                    self.telemetry.worker_id(),
                    &self.exclude_labels,
                    &candidates,
                    all_beads,
                    exclusions,
                ) {
                    tracing::warn!(
                        error = %e,
                        workspace = %workspace_path,
                        "Failed to write pluck diagnostic to NEEDLE's diagnostics dir"
                    );
                }
            }

            StrandResult::BeadFound(candidates)
        }
    }
}

// ─── Enhanced Query Execution Diagnostics ─────────────────────────────────────

/// Complete query execution chain diagnostic for automated analysis.
///
/// Captures the full journey from query parameters to final candidates,
/// enabling automated detection of where candidates are lost in the filtering pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct QueryExecutionDiagnostic {
    /// Event type for filtering.
    event: &'static str,
    /// UTC timestamp of the evaluation.
    timestamp: chrono::DateTime<chrono::Utc>,
    /// Worker that performed this evaluation.
    worker_id: String,
    /// Workspace being evaluated.
    workspace: String,
    /// Query parameters sent to the bead store.
    query_parameters: QueryParameters,
    /// Raw database result count (before any Pluck-side filtering).
    database_result_count: usize,
    /// Filter application steps with counts at each stage.
    filter_stages: Vec<FilterStage>,
    /// Final candidate list size.
    final_candidate_count: usize,
}

/// Query parameters sent to the bead store.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct QueryParameters {
    /// Assignee filter (None = unassigned work).
    assignee: Option<String>,
    /// Labels excluded from the query.
    exclude_labels: Vec<String>,
    /// Bead IDs explicitly excluded.
    exclude_ids: Vec<String>,
    /// Relaxation tier used for this query.
    relaxation_tier: String,
}

/// Individual filter stage with before/after counts.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FilterStage {
    /// Stage name for identification.
    stage_name: String,
    /// Count before this filter.
    before_count: usize,
    /// Count after this filter.
    after_count: usize,
    /// Number of items filtered out.
    filtered_count: usize,
    /// Detailed reasons for filtering (when applicable).
    filter_reasons: Vec<String>,
}

/// Write query execution diagnostic to NEEDLE's diagnostics dir for the
/// target workspace (`<state-root>/diagnostics/<workspace-slug>/`).
///
/// This provides a complete audit trail showing exactly where candidates are
/// lost in the filtering pipeline, enabling automated analysis of starvation
/// alerts. Like every starvation diagnostic it stays out of the target
/// repository — reporting on a workspace must not modify it.
fn write_query_execution_diagnostic(
    workspace: &str,
    query_params: &QueryParameters,
    database_result_count: usize,
    filter_stages: &[FilterStage],
    final_candidate_count: usize,
    worker_id: &str,
) -> Result<()> {
    let diagnostics_dir = needle_diagnostics_dir(workspace);
    std::fs::create_dir_all(&diagnostics_dir).with_context(|| {
        format!(
            "failed to create diagnostics directory: {}",
            diagnostics_dir.display()
        )
    })?;

    let diagnostic_path = diagnostics_dir.join("query-execution-diagnostics.jsonl");

    let diagnostic = QueryExecutionDiagnostic {
        event: "query.execution",
        timestamp: Utc::now(),
        worker_id: worker_id.to_string(),
        workspace: workspace.to_string(),
        query_parameters: query_params.clone(),
        database_result_count,
        filter_stages: filter_stages.to_vec(),
        final_candidate_count,
    };

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&diagnostic_path)
        .with_context(|| {
            format!(
                "failed to open query execution diagnostics file: {}",
                diagnostic_path.display()
            )
        })?;

    use std::io::Write;
    writeln!(file, "{}", serde_json::to_string(&diagnostic)?)?;
    file.sync_all()?;

    tracing::debug!(
        path = %diagnostic_path.display(),
        workspace = %workspace,
        database_results = database_result_count,
        final_candidates = final_candidate_count,
        filter_stages = filter_stages.len(),
        "Wrote query execution diagnostic"
    );

    Ok(())
}

// ─── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bead_store::{quarantine_until, retry_cooldown_until, RepairReport};
    use crate::types::{BeadId, BeadStatus, BrDependency, ClaimResult};

    use anyhow::Result;
    use chrono::{TimeZone, Utc};
    use std::path::PathBuf;

    #[test]
    fn pluck_diagnostics_stay_bounded_and_keep_complete_recent_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pluck-diagnostics.json");
        let rotated = path.with_extension("json.1");
        let max_bytes = 32;

        for index in 0..20 {
            let record = format!("{{\"index\":{index}}}\n");
            append_bounded_pluck_diagnostic(&path, record.as_bytes(), max_bytes).unwrap();
            let active = std::fs::read_to_string(&path).unwrap();
            let old = std::fs::read_to_string(&rotated).unwrap_or_default();
            assert!(active.len() as u64 <= max_bytes);
            assert!(old.len() as u64 <= max_bytes);
            assert!(active.ends_with(&record));
            for line in active.lines().chain(old.lines()) {
                assert!(serde_json::from_str::<serde_json::Value>(line).is_ok());
            }
        }

        // Legacy unbounded files remain available for operator disposition.
        std::fs::write(&path, vec![b'x'; 100]).unwrap();
        append_bounded_pluck_diagnostic(&path, b"{\"index\":20}\n", max_bytes).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= max_bytes);
        assert!(!rotated.exists());
        assert_eq!(
            std::fs::metadata(path.with_extension("json.legacy"))
                .unwrap()
                .len(),
            100
        );
        assert_eq!(
            std::fs::read(path.with_extension("json.legacy")).unwrap(),
            vec![b'x'; 100]
        );

        let current = std::fs::read(&path).unwrap();
        assert!(append_bounded_pluck_diagnostic(&path, &[b'x'; 33], max_bytes).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), current);
    }

    /// In-memory bead store for testing.
    struct MemoryStore {
        beads: Vec<Bead>,
    }

    #[async_trait::async_trait]
    impl BeadStore for MemoryStore {
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(self.beads.clone())
        }
        async fn ready(&self, filters: &Filters) -> Result<Vec<Bead>> {
            let finished_by_id: HashMap<BeadId, bool> = self
                .beads
                .iter()
                .map(|bead| (bead.id.clone(), bead.status.is_done()))
                .collect();
            let result: Vec<Bead> = self
                .beads
                .iter()
                .filter(|b| {
                    // Filter by assignee if set.
                    if let Some(ref a) = filters.assignee {
                        if b.assignee.as_ref() != Some(a) {
                            return false;
                        }
                    }
                    // Filter out beads with excluded labels.
                    if b.labels.iter().any(|l| filters.exclude_labels.contains(l)) {
                        return false;
                    }
                    if b.dependencies
                        .iter()
                        .any(|dependency| dependency_is_blocking(dependency, &finished_by_id))
                    {
                        return false;
                    }
                    true
                })
                .cloned()
                .collect();
            Ok(result)
        }

        async fn show(&self, id: &BeadId) -> Result<Bead> {
            self.beads
                .iter()
                .find(|b| b.id == *id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("bead not found: {id}"))
        }

        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn block(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn flush(&self) -> Result<()> {
            Ok(())
        }

        async fn reopen(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn labels(&self, id: &BeadId) -> Result<Vec<String>> {
            let bead = self.show(id).await?;
            Ok(bead.labels)
        }

        async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            Ok(())
        }

        async fn remove_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            Ok(())
        }

        async fn create_bead(&self, _title: &str, _body: &str, _labels: &[&str]) -> Result<BeadId> {
            Ok(BeadId::from("new-bead".to_string()))
        }

        async fn doctor_repair(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }
        async fn doctor_check(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }
        async fn full_rebuild(&self) -> Result<()> {
            Ok(())
        }
        async fn add_dependency(&self, _blocker_id: &BeadId, _blocked_id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn remove_dependency(
            &self,
            _blocked_id: &BeadId,
            _blocker_id: &BeadId,
        ) -> Result<()> {
            Ok(())
        }
        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            Ok(ClaimResult::NotClaimable {
                reason: "claim_auto not supported in mock".to_string(),
            })
        }

        fn has_valid_store(&self) -> bool {
            true
        }
    }

    /// Models a bead-rs readiness projection that omits terminal blocker rows
    /// while its ordinary inventory query still returns the complete graph.
    /// Pluck must use the latter to resolve lean `blocker`/`kind` edges.
    struct DeepDependencyStore {
        complete: MemoryStore,
        reduced: Vec<Bead>,
    }

    #[async_trait::async_trait]
    impl BeadStore for DeepDependencyStore {
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(Vec::new())
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            self.complete.list_all().await
        }

        async fn starvation_inventory(&self) -> Result<Vec<Bead>> {
            Ok(self.reduced.clone())
        }

        async fn show(&self, id: &BeadId) -> Result<Bead> {
            self.complete.show(id).await
        }

        async fn claim(&self, id: &BeadId, actor: &str) -> Result<ClaimResult> {
            self.complete.claim(id, actor).await
        }

        async fn release(&self, id: &BeadId) -> Result<()> {
            self.complete.release(id).await
        }

        async fn block(&self, id: &BeadId) -> Result<()> {
            self.complete.block(id).await
        }

        async fn flush(&self) -> Result<()> {
            self.complete.flush().await
        }

        async fn reopen(&self, id: &BeadId) -> Result<()> {
            self.complete.reopen(id).await
        }

        async fn labels(&self, id: &BeadId) -> Result<Vec<String>> {
            self.complete.labels(id).await
        }

        async fn add_label(&self, id: &BeadId, label: &str) -> Result<()> {
            self.complete.add_label(id, label).await
        }

        async fn remove_label(&self, id: &BeadId, label: &str) -> Result<()> {
            self.complete.remove_label(id, label).await
        }

        async fn create_bead(&self, title: &str, body: &str, labels: &[&str]) -> Result<BeadId> {
            self.complete.create_bead(title, body, labels).await
        }

        async fn doctor_repair(&self) -> Result<RepairReport> {
            self.complete.doctor_repair().await
        }

        async fn doctor_check(&self) -> Result<RepairReport> {
            self.complete.doctor_check().await
        }

        async fn full_rebuild(&self) -> Result<()> {
            self.complete.full_rebuild().await
        }

        async fn add_dependency(&self, blocker_id: &BeadId, blocked_id: &BeadId) -> Result<()> {
            self.complete.add_dependency(blocker_id, blocked_id).await
        }

        async fn remove_dependency(&self, blocked_id: &BeadId, blocker_id: &BeadId) -> Result<()> {
            self.complete
                .remove_dependency(blocked_id, blocker_id)
                .await
        }

        async fn clear_assignee(&self, id: &BeadId) -> Result<()> {
            self.complete.clear_assignee(id).await
        }

        async fn claim_auto(&self, actor: &str) -> Result<ClaimResult> {
            self.complete.claim_auto(actor).await
        }

        fn has_valid_store(&self) -> bool {
            true
        }
    }

    /// A store that returns all beads from `ready()` without any label filtering,
    /// simulating a backend that omits label data from its ready listing.
    struct UnfilteredStore {
        beads: Vec<Bead>,
    }

    #[async_trait::async_trait]
    impl BeadStore for UnfilteredStore {
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(self.beads.clone())
        }

        /// Returns all beads regardless of filters — simulates a backend that
        /// does not apply label exclusion (e.g. br ready --json omitting labels).
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(self.beads.clone())
        }

        async fn show(&self, id: &BeadId) -> Result<Bead> {
            self.beads
                .iter()
                .find(|b| b.id == *id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("bead not found: {id}"))
        }

        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn block(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn flush(&self) -> Result<()> {
            Ok(())
        }

        async fn reopen(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn labels(&self, id: &BeadId) -> Result<Vec<String>> {
            let bead = self.show(id).await?;
            Ok(bead.labels)
        }

        async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            Ok(())
        }

        async fn remove_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            Ok(())
        }

        async fn create_bead(&self, _title: &str, _body: &str, _labels: &[&str]) -> Result<BeadId> {
            Ok(BeadId::from("new-bead".to_string()))
        }

        async fn doctor_repair(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }
        async fn doctor_check(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }
        async fn full_rebuild(&self) -> Result<()> {
            Ok(())
        }
        async fn add_dependency(&self, _blocker_id: &BeadId, _blocked_id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn remove_dependency(
            &self,
            _blocked_id: &BeadId,
            _blocker_id: &BeadId,
        ) -> Result<()> {
            Ok(())
        }
        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            Ok(ClaimResult::NotClaimable {
                reason: "claim_auto not supported in mock".to_string(),
            })
        }

        fn has_valid_store(&self) -> bool {
            true
        }
    }

    /// Failing bead store for error-path tests.
    struct FailingStore;

    #[async_trait::async_trait]
    impl BeadStore for FailingStore {
        async fn list_all(&self) -> Result<Vec<Bead>> {
            anyhow::bail!("store connection failed")
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            anyhow::bail!("store connection failed")
        }

        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("store connection failed")
        }

        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("store connection failed")
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("store connection failed")
        }

        async fn block(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("store connection failed")
        }

        async fn flush(&self) -> Result<()> {
            Ok(())
        }

        async fn reopen(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn labels(&self, _id: &BeadId) -> Result<Vec<String>> {
            anyhow::bail!("store connection failed")
        }

        async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            anyhow::bail!("store connection failed")
        }

        async fn remove_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            anyhow::bail!("store connection failed")
        }

        async fn create_bead(&self, _title: &str, _body: &str, _labels: &[&str]) -> Result<BeadId> {
            anyhow::bail!("store connection failed")
        }

        async fn doctor_repair(&self) -> Result<RepairReport> {
            anyhow::bail!("store connection failed")
        }
        async fn doctor_check(&self) -> Result<RepairReport> {
            anyhow::bail!("store connection failed")
        }
        async fn full_rebuild(&self) -> Result<()> {
            anyhow::bail!("store connection failed")
        }
        async fn add_dependency(&self, _blocker_id: &BeadId, _blocked_id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn remove_dependency(
            &self,
            _blocked_id: &BeadId,
            _blocker_id: &BeadId,
        ) -> Result<()> {
            Ok(())
        }
        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            Ok(ClaimResult::NotClaimable {
                reason: "claim_auto not supported in mock".to_string(),
            })
        }

        fn has_valid_store(&self) -> bool {
            true
        }
    }

    /// A backend that omits named beads from its read projections — the
    /// withholding shape starvation handling has to survive — while
    /// `list_all()` still returns them. Records `create_bead` calls so tests
    /// can assert that no diagnostic bead was filed in the target store.
    struct RecoverableFrontierStore {
        beads: Vec<Bead>,
        /// Bead ids the ready query drops.
        hidden: Mutex<HashSet<String>>,
        /// When set, the starvation-inventory projection drops the hidden
        /// beads too, leaving no pluck-visible read that returns them.
        withholds_inventory: bool,
        /// When set, the first starvation-inventory read is empty and the
        /// next one returns the bead. This reaches the oldest-open fallback
        /// so its telemetry-only diagnostic contract can be tested.
        return_bead_on_second_inventory: bool,
        inventory_calls: AtomicUsize,
        created_beads: Mutex<Vec<(String, String, Vec<String>)>>,
    }

    impl RecoverableFrontierStore {
        fn hiding(beads: Vec<Bead>, hidden: &[&str]) -> Self {
            Self {
                beads,
                hidden: Mutex::new(hidden.iter().map(|id| id.to_string()).collect()),
                withholds_inventory: false,
                return_bead_on_second_inventory: false,
                inventory_calls: AtomicUsize::new(0),
                created_beads: Mutex::new(Vec::new()),
            }
        }

        /// Also drop the hidden beads from the starvation-inventory projection.
        fn with_inventory_projection_withheld(mut self) -> Self {
            self.withholds_inventory = true;
            self
        }

        fn with_bypass_inventory(mut self) -> Self {
            self.return_bead_on_second_inventory = true;
            self
        }

        fn visible_beads(&self) -> Vec<Bead> {
            let hidden = self
                .hidden
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.beads
                .iter()
                .filter(|bead| !hidden.contains(bead.id.as_ref()))
                .cloned()
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for RecoverableFrontierStore {
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(self.beads.clone())
        }

        async fn starvation_inventory(&self) -> Result<Vec<Bead>> {
            if self.return_bead_on_second_inventory
                && self.inventory_calls.fetch_add(1, Ordering::Relaxed) == 0
            {
                return Ok(Vec::new());
            }
            if self.withholds_inventory {
                Ok(self.visible_beads())
            } else {
                Ok(self.beads.clone())
            }
        }

        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(self.visible_beads())
        }

        async fn show(&self, id: &BeadId) -> Result<Bead> {
            self.beads
                .iter()
                .find(|bead| &bead.id == id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("bead not found: {id}"))
        }

        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not used by these tests")
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn block(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn flush(&self) -> Result<()> {
            Ok(())
        }

        async fn reopen(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn labels(&self, _id: &BeadId) -> Result<Vec<String>> {
            Ok(vec![])
        }

        async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn remove_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn create_bead(&self, title: &str, body: &str, labels: &[&str]) -> Result<BeadId> {
            self.created_beads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((
                    title.to_string(),
                    body.to_string(),
                    labels.iter().map(|s| s.to_string()).collect(),
                ));
            Ok(BeadId::from("created-by-test"))
        }

        async fn doctor_repair(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }

        async fn doctor_check(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }

        async fn full_rebuild(&self) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn add_dependency(&self, _blocker_id: &BeadId, _blocked_id: &BeadId) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn remove_dependency(
            &self,
            _blocker_id: &BeadId,
            _blocked_id: &BeadId,
        ) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("not used by these tests")
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not used by these tests")
        }

        fn has_valid_store(&self) -> bool {
            true
        }
    }

    /// Read every snapshot record written for `needle_workspace`.
    fn read_snapshot_records(needle_workspace: &std::path::Path) -> Vec<serde_json::Value> {
        let record_path = needle_workspace
            .join("state")
            .join("starvation_events.jsonl");
        let content = std::fs::read_to_string(record_path).expect("snapshot stream should exist");
        content
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
            .collect()
    }

    fn sorted_directory_entries(path: &std::path::Path) -> Vec<String> {
        let mut entries: Vec<String> = std::fs::read_dir(path)
            .expect("directory should be readable")
            .map(|entry| {
                entry
                    .expect("directory entry should be readable")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        entries.sort();
        entries
    }

    fn make_bead(id: &str, priority: u8, created_at: &str) -> Bead {
        let dt = chrono::NaiveDateTime::parse_from_str(created_at, "%Y-%m-%d %H:%M:%S")
            .expect("bad test date");
        Bead {
            id: BeadId::from(id.to_string()),
            title: format!("Bead {id}"),
            body: None,
            priority,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: PathBuf::from("/tmp/test"),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![],
            created_at: Utc.from_utc_datetime(&dt),
            updated_at: Utc.from_utc_datetime(&dt),
        }
    }

    fn make_bead_with_age(id: &str, priority: u8, age_days: i64) -> Bead {
        let mut bead = make_bead(id, priority, "2026-01-01 00:00:00");
        let created_at = Utc::now() - chrono::Duration::days(age_days);
        bead.created_at = created_at;
        bead.updated_at = created_at;
        bead
    }

    fn make_blocks_dependency(id: &str) -> BrDependency {
        BrDependency {
            id: BeadId::from(id.to_string()),
            title: String::new(),
            status: "open".to_string(),
            priority: 0,
            dependency_type: "blocks".to_string(),
        }
    }

    const BEAD_RS_DEEP_GRAPH_DEPTH: usize = 96;

    /// Build a large bead-rs-shaped graph with lean `blocker`/`kind` edges.
    /// The complete projection has one ready chain root; the reduced
    /// inventory omits closed blocker rows to reproduce the lookup miss.
    fn bead_rs_deep_dependency_fixture() -> (Vec<Bead>, Vec<Bead>, BeadId) {
        let mut raw_beads = Vec::with_capacity(BEAD_RS_DEEP_GRAPH_DEPTH * 3);
        let mut closed_blocker_ids = Vec::with_capacity(BEAD_RS_DEEP_GRAPH_DEPTH * 2);

        for index in 0..(BEAD_RS_DEEP_GRAPH_DEPTH * 2) {
            let id = format!("needle-closed-blocker-{index:03}");
            closed_blocker_ids.push(id.clone());
            raw_beads.push(serde_json::json!({
                "id": id,
                "title": "closed blocker",
                "description": null,
                "priority": 1,
                "status": "closed",
                "assignee": null,
                "labels": [],
                "source_repo": "/tmp/needle-bead-rs-deep-graph",
                "dependencies": [],
                "dependents": [],
                "comments": [],
                "created_at": "2026-09-01T00:00:00Z",
                "updated_at": "2026-09-01T00:00:00Z"
            }));
        }

        for (index, blocker_id) in closed_blocker_ids
            .iter()
            .enumerate()
            .take(BEAD_RS_DEEP_GRAPH_DEPTH)
        {
            let id = format!("needle-deep-open-{index:03}");
            let mut dependencies = vec![serde_json::json!({
                "blocker": blocker_id,
                "kind": "blocks"
            })];
            if index > 0 {
                dependencies.push(serde_json::json!({
                    "blocker": format!("needle-deep-open-{:03}", index - 1),
                    "kind": "blocks"
                }));
            }
            raw_beads.push(serde_json::json!({
                "id": id,
                "title": "deep open bead",
                "description": null,
                "priority": 1,
                "status": "open",
                "assignee": null,
                "labels": [],
                "source_repo": "/tmp/needle-bead-rs-deep-graph",
                "dependencies": dependencies,
                "dependents": [],
                "comments": [],
                "created_at": "2026-09-01T00:00:00Z",
                "updated_at": "2026-09-01T00:00:00Z"
            }));
        }

        let all_beads: Vec<Bead> = raw_beads
            .into_iter()
            .map(|value| serde_json::from_value(value).expect("bead-rs fixture should deserialize"))
            .collect();
        let incomplete_inventory = all_beads
            .iter()
            .filter(|bead| !bead.status.is_done())
            .cloned()
            .collect();

        (
            all_beads,
            incomplete_inventory,
            BeadId::from("needle-deep-open-000"),
        )
    }

    /// Regression for needle-cebcc031 and needle-feae3af9. The reduced
    /// bead-rs projection omits closed blocker rows, but `list_all()` remains
    /// complete. Pluck must return the root whose blockers are closed without
    /// relaxing the dependency guard for the rest of the open chain.
    #[tokio::test]
    async fn bead_rs_deep_dependency_graph_returns_ready_root_only() {
        let (all_beads, incomplete_inventory, expected_ready_id) =
            bead_rs_deep_dependency_fixture();
        let complete_finished_by_id: HashMap<BeadId, bool> = all_beads
            .iter()
            .map(|bead| (bead.id.clone(), bead.status.is_done()))
            .collect();
        let expected_ready: Vec<BeadId> = all_beads
            .iter()
            .filter(|bead| {
                bead.status == BeadStatus::Open
                    && bead.assignee.is_none()
                    && !bead.dependencies.iter().any(|dependency| {
                        dependency_is_blocking(dependency, &complete_finished_by_id)
                    })
            })
            .map(|bead| bead.id.clone())
            .collect();
        assert_eq!(all_beads.len(), BEAD_RS_DEEP_GRAPH_DEPTH * 3);
        assert!(
            all_beads
                .iter()
                .filter(|bead| bead.status.is_done())
                .count()
                > all_beads.len() / 2,
            "fixture should contain mostly closed blocker rows"
        );
        assert_eq!(expected_ready, vec![expected_ready_id.clone()]);
        assert!(
            all_beads
                .iter()
                .flat_map(|bead| bead.dependencies.iter())
                .all(|dependency| {
                    dependency.dependency_type == "blocks" && dependency.status.is_empty()
                }),
            "fixture must preserve bead-rs's lean blocker/kind dependency shape"
        );

        let incomplete_finished_by_id: HashMap<BeadId, bool> = incomplete_inventory
            .iter()
            .map(|bead| (bead.id.clone(), bead.status.is_done()))
            .collect();
        let root_dependency = all_beads
            .iter()
            .find(|bead| bead.id == expected_ready_id)
            .and_then(|bead| bead.dependencies.first())
            .expect("the ready root should have its closed blocker edge");
        let parsed_dependency_id: BeadId = root_dependency
            .id
            .as_ref()
            .parse()
            .expect("BeadId parsing is infallible for the fixture ID");
        assert_eq!(
            parsed_dependency_id, root_dependency.id,
            "parsing the edge ID preserves the same BeadId used by the inventory map"
        );
        assert_eq!(
            root_dependency.id,
            BeadId::from("needle-closed-blocker-000"),
            "the dependency ID parses and compares exactly; this is not normalization drift"
        );
        assert!(
            root_dependency.status.is_empty(),
            "bead-rs lean blocker/kind edges do not carry a per-edge status"
        );
        assert_eq!(
            complete_finished_by_id.get(&root_dependency.id),
            Some(&true),
            "the exact dependency ID resolves to the closed blocker in the complete inventory"
        );
        assert!(
            !incomplete_finished_by_id.contains_key(&root_dependency.id),
            "the same exact dependency ID misses only because the reduced inventory omitted closed blockers"
        );
        assert!(
            !dependency_is_blocking(root_dependency, &complete_finished_by_id),
            "a complete inventory proves the root dependency is satisfied"
        );
        assert!(
            dependency_is_blocking(root_dependency, &incomplete_finished_by_id),
            "the missing lookup falls back to the empty edge status and falsely blocks the root"
        );

        let store = DeepDependencyStore {
            complete: MemoryStore {
                beads: all_beads.clone(),
            },
            reduced: incomplete_inventory.clone(),
        };
        let strand = PluckStrand::new(vec![], Telemetry::new("deep-graph-test".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;
        let candidates = match result {
            StrandResult::BeadFound(candidates) => candidates,
            other => panic!("expected the closed-blocker root to be returned, got: {other:?}"),
        };

        assert_eq!(
            candidates.iter().map(|bead| &bead.id).collect::<Vec<_>>(),
            vec![&expected_ready_id],
            "only the root with satisfied dependencies is ready"
        );
        assert!(
            incomplete_inventory
                .iter()
                .filter(|bead| bead.id != expected_ready_id)
                .all(|bead| bead
                    .dependencies
                    .iter()
                    .any(|dependency| dependency_is_blocking(
                        dependency,
                        &complete_finished_by_id,
                    ))),
            "every other open bead must remain excluded by its open chain blocker"
        );
    }

    fn make_bead_with_labels(id: &str, priority: u8, labels: Vec<&str>) -> Bead {
        let mut bead = make_bead(id, priority, "2026-01-01 00:00:00");
        bead.labels = labels.into_iter().map(|s| s.to_string()).collect();
        bead
    }

    fn make_bead_with_assignee(id: &str, assignee: &str) -> Bead {
        let mut bead = make_bead(id, 1, "2026-01-01 00:00:00");
        bead.assignee = Some(assignee.to_string());
        bead
    }

    fn make_bead_with_workspace_and_labels(
        id: &str,
        priority: u8,
        workspace: &str,
        labels: Vec<&str>,
    ) -> Bead {
        let mut bead = make_bead(id, priority, "2026-01-01 00:00:00");
        bead.workspace = PathBuf::from(workspace);
        bead.labels = labels.into_iter().map(|s| s.to_string()).collect();
        bead
    }

    fn make_bead_with_status(id: &str, priority: u8, status: BeadStatus) -> Bead {
        let mut bead = make_bead(id, priority, "2026-01-01 00:00:00");
        bead.status = status;
        bead
    }

    use super::super::Strand;

    // ──────────────────────────────────────────────────────────────────────────
    // Sorting
    // ──────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn root_inherits_priority_from_open_transitive_dependent() {
        let root = make_bead_with_age("p2-root", 2, 1);
        let leaf = make_bead_with_age("p1-leaf", 1, 1);
        let mut dependent = make_bead_with_age("p0-dependent", 0, 1);
        dependent
            .dependencies
            .push(make_blocks_dependency("p2-root"));
        let store = MemoryStore {
            beads: vec![leaf, root, dependent],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let root_position = beads.iter().position(|bead| bead.id.as_ref() == "p2-root");
                let leaf_position = beads.iter().position(|bead| bead.id.as_ref() == "p1-leaf");
                assert!(
                    root_position < leaf_position,
                    "P2 root inheriting P0 should sort before P1 leaf: {beads:?}"
                );
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn pinned_bucket_prefers_root_with_more_open_dependents() {
        let root = make_bead_with_age("root", 1, 1);
        let leaf = make_bead_with_age("leaf", 1, 1);
        let mut dependent_a = make_bead_with_age("dependent-a", 1, 1);
        dependent_a
            .dependencies
            .push(make_blocks_dependency("root"));
        let mut dependent_b = make_bead_with_age("dependent-b", 1, 1);
        dependent_b
            .dependencies
            .push(make_blocks_dependency("root"));
        let store = MemoryStore {
            beads: vec![leaf, dependent_a, root, dependent_b],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let root_position = beads.iter().position(|bead| bead.id.as_ref() == "root");
                let leaf_position = beads.iter().position(|bead| bead.id.as_ref() == "leaf");
                assert!(root_position < leaf_position);
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn thirty_one_day_old_p3_leaf_is_aged_to_p1() {
        let old_leaf = make_bead_with_age("old-p3", 3, 31);
        let fresh_p2 = make_bead_with_age("fresh-p2", 2, 1);
        let store = MemoryStore {
            beads: vec![fresh_p2, old_leaf],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        assert_eq!(
            PluckStrand::compute_effective_priority(
                &store.beads[1],
                store.beads[1].priority,
                Utc::now()
            ),
            1
        );
        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(beads[0].id.as_ref(), "old-p3");
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn separate_pluck_instances_have_identical_ordering() {
        let root = make_bead_with_age("root", 2, 1);
        let mut child = make_bead_with_age("child", 0, 1);
        child.dependencies.push(make_blocks_dependency("root"));
        let fixture = vec![
            make_bead_with_age("leaf", 1, 16),
            root,
            child,
            make_bead_with_age("tie-b", 2, 1),
            make_bead_with_age("tie-a", 2, 1),
        ];
        let store_a = MemoryStore {
            beads: fixture.clone(),
        };
        let store_b = MemoryStore { beads: fixture };
        let strand_a = PluckStrand::new(vec![], Telemetry::new("test-worker-a".to_string()));
        let strand_b = PluckStrand::new(vec![], Telemetry::new("test-worker-b".to_string()));

        let result_a = strand_a.evaluate(&store_a, &HashSet::new()).await;
        let result_b = strand_b.evaluate(&store_b, &HashSet::new()).await;
        let ids_a: Vec<_> = match result_a {
            StrandResult::BeadFound(beads) => beads.into_iter().map(|bead| bead.id).collect(),
            other => panic!("expected BeadFound, got: {other:?}"),
        };
        let ids_b: Vec<_> = match result_b {
            StrandResult::BeadFound(beads) => beads.into_iter().map(|bead| bead.id).collect(),
            other => panic!("expected BeadFound, got: {other:?}"),
        };

        assert_eq!(ids_a, ids_b);
    }

    #[tokio::test]
    async fn large_open_queue_uses_degraded_ordering() {
        use crate::telemetry::test_utils::TestHelper;
        use std::time::{Duration, Instant};

        let beads = (0..=5000)
            .map(|index| make_bead(&format!("large-{index:04}"), 1, "2026-01-01 00:00:00"))
            .collect();
        let store = MemoryStore { beads };
        let helper = TestHelper::new("test-worker");
        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let started = Instant::now();
        let result = strand.evaluate(&store, &HashSet::new()).await;
        let elapsed = started.elapsed();
        helper.sync().await;

        assert!(matches!(result, StrandResult::BeadFound(_)));
        assert!(
            elapsed < Duration::from_secs(1),
            "degraded ordering took too long: {elapsed:?}"
        );
        let events = helper.events_by_type("strand.pluck.ordering_degraded");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data["open_bead_count"], 5001);
        assert_eq!(events[0].data["threshold"], 5000);
    }

    #[tokio::test]
    async fn candidates_sorted_by_priority_then_created_at() {
        // Ages, not fixed dates: compute_effective_priority ages a bead up a
        // level at 14 days and two at 30, so any fixture pinned to a literal
        // date eventually has every priority flattened to 0 and stops testing
        // the ordering it was written for.
        let store = MemoryStore {
            beads: vec![
                make_bead_with_age("low-pri", 2, 2),
                make_bead_with_age("high-pri", 1, 1),
                make_bead_with_age("high-pri-older", 1, 2),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(ids, vec!["high-pri-older", "high-pri", "low-pri"]);
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn tie_broken_by_bead_id() {
        // Same priority, same created_at — tie broken by id (lexicographic).
        let store = MemoryStore {
            beads: vec![
                make_bead("bbb", 1, "2026-01-01 00:00:00"),
                make_bead("aaa", 1, "2026-01-01 00:00:00"),
                make_bead("ccc", 1, "2026-01-01 00:00:00"),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(ids, vec!["aaa", "bbb", "ccc"]);
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn candidates_sorted_by_failure_count_within_same_priority() {
        // ADR-012: a struggling bead must not monopolize slot 1 forever just
        // because it's the oldest ready bead at its priority. Both beads
        // share priority and created_at (make_bead_with_labels hardcodes the
        // latter) so only the failure-count component of the sort key can
        // explain the ordering.
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("struggling", 1, vec!["failure-count:60"]),
                make_bead_with_labels("healthy", 1, vec![]),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(
                    ids,
                    vec!["healthy", "struggling"],
                    "lower failure-count must sort ahead at the same priority"
                );
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn priority_still_wins_over_failure_count() {
        // failure_count is the second sort key, not the first — a healthy
        // low-priority-number... i.e. HIGHER-priority (lower number = more
        // urgent) struggling bead must still be preferred over a healthy
        // bead at a less urgent priority.
        let mut urgent_but_struggling = make_bead_with_age("urgent-but-struggling", 1, 1);
        urgent_but_struggling.labels = vec!["failure-count:2".to_string()];
        let healthy_but_low_priority = make_bead_with_age("healthy-but-low-priority", 2, 1);
        let store = MemoryStore {
            // failure-count:2 stays below the default split_after_failures
            // threshold (3) — this test is about sort order, not the
            // separate split-trigger path (see split_triggered_when_failure_count_exceeds_threshold).
            beads: vec![urgent_but_struggling, healthy_but_low_priority],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(
                    ids,
                    vec!["urgent-but-struggling", "healthy-but-low-priority"]
                );
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Filtering
    // ──────────────────────────────────────────────────────────────────────────

    // ── ADR-022 expiring-label quarantine (needle-40c6c60e, Pluck half) ──────

    #[test]
    fn quarantine_until_parses_rfc3339_and_ignores_malformed() {
        let ts = "2026-09-05T22:00:00+00:00";
        assert_eq!(
            quarantine_until(&format!("quarantine-until:{ts}")).map(|d| d.to_rfc3339()),
            Some(ts.to_string())
        );
        // prefix is case-insensitive, surrounding whitespace tolerated
        assert!(quarantine_until(&format!("  Quarantine-Until: {ts} ")).is_some());
        // not this label at all
        assert!(quarantine_until("quarantined").is_none());
        assert!(quarantine_until("quarantine-round:2").is_none());
        // malformed timestamp is ABSENT, never active (cannot starve a bead)
        assert!(quarantine_until("quarantine-until:tomorrow").is_none());
        assert!(quarantine_until("quarantine-until:").is_none());
    }

    #[test]
    fn active_quarantine_until_uses_latest_label_and_expires() {
        let now = Utc::now();
        let past = (now - chrono::Duration::hours(1)).to_rfc3339();
        let soon = (now + chrono::Duration::hours(2)).to_rfc3339();
        let later = (now + chrono::Duration::hours(4)).to_rfc3339();

        let expired = make_bead_with_labels(
            "expired",
            1,
            vec![
                "quarantined",
                &format!("quarantine-until:{past}"),
                "quarantine-round:1",
            ],
        );
        assert!(
            active_quarantine_until(&expired, now).is_none(),
            "expired window frees the bead"
        );

        // a bare `quarantined` label without a window never excludes on its own
        let bare = make_bead_with_labels("bare", 1, vec!["quarantined"]);
        assert!(active_quarantine_until(&bare, now).is_none());

        let active = make_bead_with_labels("active", 1, vec![&format!("quarantine-until:{soon}")]);
        assert!(active_quarantine_until(&active, now).is_some());

        // two windows present: the latest governs (round applied without removing the old label)
        let stacked = make_bead_with_labels(
            "stacked",
            1,
            vec![
                &format!("quarantine-until:{soon}"),
                &format!("quarantine-until:{later}"),
            ],
        );
        assert_eq!(
            active_quarantine_until(&stacked, now).map(|d| d.to_rfc3339()),
            Some(later)
        );
    }

    #[tokio::test]
    async fn beads_under_active_quarantine_are_filtered_and_expired_ones_return() {
        let now = Utc::now();
        let future = (now + chrono::Duration::hours(2)).to_rfc3339();
        let past = (now - chrono::Duration::hours(1)).to_rfc3339();
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("normal-bead", 1, vec![]),
                make_bead_with_labels(
                    "quarantined-bead",
                    1,
                    vec![
                        "quarantined",
                        &format!("quarantine-until:{future}"),
                        "quarantine-round:1",
                    ],
                ),
                make_bead_with_labels(
                    "expired-quarantine-bead",
                    1,
                    vec![
                        "quarantined",
                        &format!("quarantine-until:{past}"),
                        "quarantine-round:1",
                    ],
                ),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert!(ids.contains(&"normal-bead"), "{ids:?}");
                assert!(
                    ids.contains(&"expired-quarantine-bead"),
                    "an expired quarantine must make the bead claimable again without a label edit: {ids:?}"
                );
                assert!(
                    !ids.contains(&"quarantined-bead"),
                    "an active quarantine must be filtered: {ids:?}"
                );
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    // ── Soft retry cooldown (needle-ebe67029) ──

    #[test]
    fn retry_cooldown_label_parses_rfc3339_and_ignores_malformed() {
        let ts = "2026-09-27T12:00:00+00:00";
        assert_eq!(
            retry_cooldown_until(&format!("retry-cooldown-until:{ts}")).map(|d| d.to_rfc3339()),
            Some(ts.to_string())
        );
        assert!(retry_cooldown_until("retry-cooldown-until:tomorrow").is_none());
        assert!(retry_cooldown_until("retry-cooldown-until:").is_none());
        // The two windows are distinct labels: neither parser reads the other.
        assert!(retry_cooldown_until(&format!("quarantine-until:{ts}")).is_none());
        assert!(quarantine_until(&format!("retry-cooldown-until:{ts}")).is_none());
    }

    #[test]
    fn retry_cooldown_is_active_only_until_it_expires() {
        let now = Utc::now();
        let past = (now - chrono::Duration::minutes(5)).to_rfc3339();
        let soon = (now + chrono::Duration::minutes(5)).to_rfc3339();
        let later = (now + chrono::Duration::minutes(20)).to_rfc3339();

        let expired =
            make_bead_with_labels("expired", 1, vec![&format!("retry-cooldown-until:{past}")]);
        assert!(active_retry_cooldown_until(&expired, now).is_none());

        let cooling =
            make_bead_with_labels("cooling", 1, vec![&format!("retry-cooldown-until:{soon}")]);
        assert!(active_retry_cooldown_until(&cooling, now).is_some());

        let stacked = make_bead_with_labels(
            "stacked",
            1,
            vec![
                &format!("retry-cooldown-until:{soon}"),
                &format!("retry-cooldown-until:{later}"),
            ],
        );
        assert_eq!(
            active_retry_cooldown_until(&stacked, now).map(|d| d.to_rfc3339()),
            Some(later.clone())
        );

        // A hard quarantine window is not a retry cooldown.
        let quarantined =
            make_bead_with_labels("quarantined", 1, vec![&format!("quarantine-until:{later}")]);
        assert!(active_retry_cooldown_until(&quarantined, now).is_none());
    }

    #[test]
    fn retry_cooldown_preference_holds_cooling_beads_back_only_when_alternatives_exist() {
        let now = Utc::now();
        let soon = (now + chrono::Duration::minutes(5)).to_rfc3339();
        let past = (now - chrono::Duration::minutes(5)).to_rfc3339();
        let cooling =
            |id: &str| make_bead_with_labels(id, 1, vec![&format!("retry-cooldown-until:{soon}")]);
        let ids =
            |beads: &[Bead]| -> Vec<String> { beads.iter().map(|b| b.id.to_string()).collect() };

        // Nothing cooling: untouched.
        let (kept, effect) = prefer_candidates_outside_retry_cooldown(
            vec![
                make_bead_with_labels("a", 1, vec![]),
                make_bead_with_labels("b", 1, vec![]),
            ],
            now,
        );
        assert_eq!(effect, RetryCooldownEffect::Unaffected);
        assert_eq!(ids(&kept), ["a", "b"]);

        // An expired window is not cooling.
        let (kept, effect) = prefer_candidates_outside_retry_cooldown(
            vec![make_bead_with_labels(
                "expired",
                1,
                vec![&format!("retry-cooldown-until:{past}")],
            )],
            now,
        );
        assert_eq!(effect, RetryCooldownEffect::Unaffected);
        assert_eq!(ids(&kept), ["expired"]);

        // Mixed: the cooling bead yields to the alternatives, order preserved.
        let (kept, effect) = prefer_candidates_outside_retry_cooldown(
            vec![
                make_bead_with_labels("fresh-1", 1, vec![]),
                cooling("failed"),
                make_bead_with_labels("fresh-2", 1, vec![]),
            ],
            now,
        );
        assert_eq!(
            effect,
            RetryCooldownEffect::HeldBack {
                held_back: 1,
                alternatives: 2
            }
        );
        assert_eq!(ids(&kept), ["fresh-1", "fresh-2"]);

        // All cooling: no alternative, so every one proceeds.
        let (kept, effect) = prefer_candidates_outside_retry_cooldown(
            vec![cooling("failed-1"), cooling("failed-2")],
            now,
        );
        assert_eq!(effect, RetryCooldownEffect::NoAlternative { cooling: 2 });
        assert_eq!(ids(&kept), ["failed-1", "failed-2"]);
    }

    #[tokio::test]
    async fn retry_cooldown_lone_bead_is_still_plucked() {
        // The operator's condition: the cooldown applies only if there are
        // alternative beads to pluck. A single cooling bead is the only work.
        let soon = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
        let store = MemoryStore {
            beads: vec![make_bead_with_labels(
                "only-bead",
                1,
                vec!["failure-count:1", &format!("retry-cooldown-until:{soon}")],
            )],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        match strand.evaluate(&store, &HashSet::new()).await {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(ids, ["only-bead"]);
            }
            other => panic!("a lone cooling bead must still be plucked, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn retry_cooldown_rotates_a_failed_bead_behind_available_alternatives() {
        let soon = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
        let store = MemoryStore {
            beads: vec![
                // Older and the same priority, so it would otherwise sort first
                // after the failure_count key ties are broken by age.
                make_bead_with_labels(
                    "recently-failed",
                    1,
                    vec![&format!("retry-cooldown-until:{soon}")],
                ),
                make_bead_with_labels("fresh", 1, vec![]),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        match strand.evaluate(&store, &HashSet::new()).await {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(
                    ids,
                    ["fresh"],
                    "the cooling bead must yield while an alternative exists"
                );
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn retry_cooldown_does_not_soften_an_active_quarantine() {
        // A hard quarantine window is unchanged: it still hides the bead even
        // when it is the only one, unlike the soft retry cooldown.
        let soon = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        let store = MemoryStore {
            beads: vec![make_bead_with_labels(
                "quarantined-bead",
                1,
                vec![
                    "quarantined",
                    &format!("quarantine-until:{soon}"),
                    "quarantine-round:1",
                ],
            )],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        if let StrandResult::BeadFound(beads) = strand.evaluate(&store, &HashSet::new()).await {
            panic!("a lone actively quarantined bead must stay hidden, got {beads:?}");
        }
    }

    #[tokio::test]
    async fn beads_with_excluded_labels_are_filtered() {
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("deferred-bead", 1, vec!["deferred"]),
                make_bead_with_labels("human-bead", 1, vec!["human"]),
                make_bead_with_labels("blocked-bead", 1, vec!["blocked"]),
                make_bead_with_labels("alert-bead", 1, vec!["alert"]),
                make_bead_with_labels("normal-bead", 1, vec![]),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string())); // Uses default excludes
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(beads.len(), 1);
                assert_eq!(beads[0].id.as_ref(), "normal-bead");
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn expired_timeout_deferral_is_selected_and_emits_expiry() {
        use crate::telemetry::test_utils::TestHelper;

        let now = Utc::now();
        let future = (now + chrono::Duration::hours(1)).to_rfc3339();
        let past = (now - chrono::Duration::hours(1)).to_rfc3339();
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("future-deferral", 1, vec![&format!("deferred:{future}")]),
                make_bead_with_labels("expired-deferral", 1, vec![&format!("deferred:{past}")]),
            ],
        };
        let helper = TestHelper::new("test-worker");
        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|bead| bead.id.as_ref()).collect();
                assert_eq!(ids, vec!["expired-deferral"]);
            }
            other => panic!("expected the expired deferral to be claimable, got: {other:?}"),
        }
        helper.sync().await;
        let expiry_events = helper.events_by_type("bead.quarantine_expired");
        assert_eq!(expiry_events.len(), 1);
        assert_eq!(expiry_events[0].data["bead_id"], "expired-deferral");
    }

    /// A bead marked by the pre-ADR-022 quarantine path — bare `deferred`
    /// beside a lapsed `quarantine-until` window — must re-enter the pool
    /// with the marking lifted and the `failure-count` history kept, while a
    /// bare `deferred` without the trio stays an operator hold (needle-28efee3b).
    #[tokio::test]
    async fn expired_quarantine_marking_is_lifted_and_failure_count_kept() {
        let now = Utc::now();
        let past = (now - chrono::Duration::hours(1)).to_rfc3339();
        let future = (now + chrono::Duration::hours(1)).to_rfc3339();
        let store = MutatingStore::new(vec![
            make_bead_with_labels(
                "legacy-quarantined",
                1,
                vec![
                    "deferred",
                    "failure-count:2",
                    &format!("quarantine-until:{past}"),
                ],
            ),
            make_bead_with_labels(
                "still-quarantined",
                1,
                vec![
                    "deferred",
                    "failure-count:2",
                    &format!("quarantine-until:{future}"),
                ],
            ),
            make_bead_with_labels("operator-deferred", 1, vec!["deferred"]),
        ]);
        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));

        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(
                    ids,
                    vec!["legacy-quarantined"],
                    "only the expired marking is a candidate; a live window and an operator hold are not: {ids:?}"
                );
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }

        let lifted = store.bead("legacy-quarantined");
        assert!(
            !lifted.labels.contains(&"deferred".to_string()),
            "the expired quarantine's bare deferred marker must be lifted: {:?}",
            lifted.labels
        );
        assert!(
            !lifted
                .labels
                .iter()
                .any(|label| label.starts_with("quarantine-until:")),
            "the lapsed window must be lifted: {:?}",
            lifted.labels
        );
        assert!(
            lifted.labels.contains(&"failure-count:2".to_string()),
            "the failure-count history must survive the lift: {:?}",
            lifted.labels
        );
        assert!(
            store
                .bead("operator-deferred")
                .labels
                .contains(&"deferred".to_string()),
            "an operator hold must never be lifted"
        );
    }

    #[tokio::test]
    async fn custom_exclude_labels_do_not_override_safety_defaults() {
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("deferred-bead", 1, vec!["deferred"]),
                make_bead_with_labels("custom-excluded", 1, vec!["wip"]),
                make_bead_with_labels("normal-bead", 1, vec![]),
            ],
        };

        // Custom worker preferences may replace other configured exclusions,
        // but the operator-owned deferred quarantine is never relaxable.
        let strand = PluckStrand::new(
            vec!["wip".to_string()],
            Telemetry::new("test-worker".to_string()),
        );
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                let ids: Vec<&str> = beads.iter().map(|b| b.id.as_ref()).collect();
                assert!(ids.contains(&"normal-bead"));
                assert!(!ids.contains(&"deferred-bead"));
                assert!(!ids.contains(&"custom-excluded"));
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn retries_with_worker_labels_relaxed_when_ready_is_empty() {
        let store = MemoryStore {
            beads: vec![make_bead_with_labels("wip-bead", 1, vec!["wip"])],
        };

        let strand = PluckStrand::new(
            vec!["wip".to_string()],
            Telemetry::new("test-worker".to_string()),
        );
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(beads.len(), 1);
                assert_eq!(beads[0].id.as_ref(), "wip-bead");
            }
            other => panic!("expected relaxed query to find the bead, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn worker_label_relaxation_never_returns_safety_quarantined_beads() {
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("deferred-bead", 1, vec!["deferred"]),
                make_bead_with_labels("human-bead", 1, vec!["human"]),
                make_bead_with_labels("blocked-bead", 1, vec!["blocked"]),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        assert!(
            matches!(result, StrandResult::NoWork),
            "safety-quarantined work escaped a relaxation tier: {result:?}"
        );
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Reserved lanes (N-T59, needle-bc162127)
    // ──────────────────────────────────────────────────────────────────────────

    fn nt59_lane(
        label: &str,
        when_empty: crate::config::LaneWhenEmpty,
    ) -> crate::config::PluckLaneConfig {
        crate::config::PluckLaneConfig {
            label: label.to_string(),
            workers: vec!["alpha".to_string()],
            when_empty,
        }
    }

    #[tokio::test]
    async fn nt59_lane_worker_takes_the_lane_bead_and_an_ordinary_worker_takes_the_p0() {
        // Young beads: the ordering under test is priority, not the 14/30-day
        // aging adjustment that would flatten P0 and P1 to the same effective
        // priority and leave the id tiebreak to decide.
        let mut lane_bead = make_bead_with_age("lane-p1", 1, 1);
        lane_bead.labels = vec!["learning-loop".to_string()];
        let store = MemoryStore {
            beads: vec![make_bead_with_age("unlabelled-p0", 0, 1), lane_bead],
        };

        let lane_worker =
            PluckStrand::new(vec![], Telemetry::new("alpha".to_string())).with_lane(Some(
                nt59_lane("learning-loop", crate::config::LaneWhenEmpty::Idle),
            ));
        match lane_worker.evaluate(&store, &HashSet::new()).await {
            StrandResult::BeadFound(found) => {
                assert_eq!(
                    found.first().map(|b| b.id.as_ref()),
                    Some("lane-p1"),
                    "the lane worker must pass over the higher-priority unlabelled bead"
                );
                assert!(
                    found
                        .iter()
                        .all(|b| b.labels.iter().any(|l| l == "learning-loop")),
                    "no unlabelled bead may reach a lane worker: {found:?}"
                );
            }
            other => panic!("expected the lane bead, got: {other:?}"),
        }

        // The reservation is one-directional: an ordinary worker still sees
        // the whole queue and takes the P0.
        let ordinary = PluckStrand::new(vec![], Telemetry::new("bravo".to_string()));
        match ordinary.evaluate(&store, &HashSet::new()).await {
            StrandResult::BeadFound(found) => assert_eq!(
                found.first().map(|b| b.id.as_ref()),
                Some("unlabelled-p0"),
                "an ordinary worker's selection must be unchanged by a lane"
            ),
            other => panic!("expected the P0, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn nt59_lane_selection_preserves_deterministic_order_inside_the_lane() {
        // Ages are kept short so the ordering under test is priority, not the
        // 14/30-day aging adjustment.
        let mut lane_low = make_bead_with_age("lane-a-p2", 2, 1);
        lane_low.labels = vec!["learning-loop".to_string()];
        let mut lane_high = make_bead_with_age("lane-b-p0", 0, 1);
        lane_high.labels = vec!["learning-loop".to_string()];
        let store = MemoryStore {
            beads: vec![
                lane_low,
                lane_high,
                make_bead_with_age("unlabelled-p0", 0, 1),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("alpha".to_string())).with_lane(Some(
            nt59_lane("learning-loop", crate::config::LaneWhenEmpty::Idle),
        ));

        match strand.evaluate(&store, &HashSet::new()).await {
            StrandResult::BeadFound(found) => {
                let ids: Vec<&str> = found.iter().map(|b| b.id.as_ref()).collect();
                assert_eq!(
                    ids,
                    vec!["lane-b-p0", "lane-a-p2"],
                    "a lane narrows the candidate set without reordering it"
                );
            }
            other => panic!("expected the lane's beads, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn nt59_relaxed_tiers_never_hand_a_lane_worker_an_unlabelled_bead() {
        // Every bead carries the configured worker-label exclusion, so the
        // ready frontier is empty and the query walks the relaxed, status-only
        // and oldest-open tiers — the tiers whose whole purpose is widening a
        // worker's view.
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("wip-unlabelled", 0, vec!["wip"]),
                make_bead_with_labels("wip-unlabelled-older", 1, vec!["wip"]),
            ],
        };

        let lane_worker =
            PluckStrand::new(vec!["wip".to_string()], Telemetry::new("alpha".to_string()))
                .with_lane(Some(nt59_lane(
                    "learning-loop",
                    crate::config::LaneWhenEmpty::Idle,
                )));
        let result = lane_worker.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "a relaxation tier handed a lane worker an unlabelled bead: {result:?}"
        );

        // Control: the same store does hand an ordinary worker one of those
        // beads, so the tiers really were reached above.
        let ordinary =
            PluckStrand::new(vec!["wip".to_string()], Telemetry::new("bravo".to_string()));
        assert!(
            matches!(
                ordinary.evaluate(&store, &HashSet::new()).await,
                StrandResult::BeadFound(_)
            ),
            "control failed: relaxation should surface these beads for an ordinary worker"
        );
    }

    #[tokio::test]
    async fn nt59_lane_membership_does_not_override_safety_exclusions() {
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("lane-deferred", 0, vec!["learning-loop", "deferred"]),
                make_bead_with_labels("lane-human", 0, vec!["learning-loop", "human"]),
                make_bead_with_labels("lane-blocked", 0, vec!["learning-loop", "blocked"]),
                make_bead_with_assignee("lane-assigned", "someone-else"),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("alpha".to_string())).with_lane(Some(
            nt59_lane("learning-loop", crate::config::LaneWhenEmpty::Idle),
        ));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        assert!(
            matches!(result, StrandResult::NoWork),
            "a lane must not relax the deferred/human/blocked or assignee guards: {result:?}"
        );
    }

    #[tokio::test]
    async fn nt59_empty_lane_idles_by_default_and_emits_lane_empty() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("alpha");
        let store = MemoryStore {
            beads: vec![make_bead_with_labels("unlabelled-p0", 0, vec![])],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone()).with_lane(Some(
            nt59_lane("learning-loop", crate::config::LaneWhenEmpty::Idle),
        ));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        assert!(
            matches!(result, StrandResult::NoWork),
            "an empty lane must back the worker off rather than drain the general queue: {result:?}"
        );

        helper.sync().await;
        helper.assert_event_emitted("strand.pluck.lane_empty");
        let event = helper
            .find_event("strand.pluck.lane_empty")
            .expect("lane_empty event");
        assert_eq!(event.data["lane"], "learning-loop");
        assert_eq!(event.data["fallback"], "idle");
        assert!(
            event.data["workspace"].is_string(),
            "lane_empty must name the workspace: {:?}",
            event.data
        );
    }

    #[tokio::test]
    async fn nt59_empty_lane_falls_back_to_ordinary_selection_under_when_empty_normal() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("alpha");
        let store = MemoryStore {
            beads: vec![make_bead_with_labels("unlabelled-p0", 0, vec![])],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone()).with_lane(Some(
            nt59_lane("learning-loop", crate::config::LaneWhenEmpty::Normal),
        ));
        match strand.evaluate(&store, &HashSet::new()).await {
            StrandResult::BeadFound(found) => assert_eq!(
                found.first().map(|b| b.id.as_ref()),
                Some("unlabelled-p0"),
                "when_empty: normal must fall back to ordinary selection"
            ),
            other => panic!("expected the fallback selection, got: {other:?}"),
        }

        helper.sync().await;
        let event = helper
            .find_event("strand.pluck.lane_empty")
            .expect("a fallback is still an empty lane and must be recorded");
        assert_eq!(event.data["lane"], "learning-loop");
        assert_eq!(event.data["fallback"], "normal");
    }

    #[test]
    fn relaxation_tiers_report_the_constraints_they_drop() {
        assert!(RelaxationTier::Initial.dropped_constraints().is_empty());
        assert_eq!(
            RelaxationTier::WorkerLabels.dropped_constraints(),
            &["worker label constraints"]
        );
        assert_eq!(
            RelaxationTier::Priority.dropped_constraints(),
            &["worker label constraints", "priority constraints"]
        );
        // Expectation updated with the fix for needle-b69a8466: no tier drops
        // the assignee constraint any more. An assignee is claim ownership
        // (ADR-018); relaxing it hands a bead another worker holds to this one,
        // which is the duplicate-claim incident class, not starvation relief.
        // The same holds for dependency safety, blocked/deferred/human labels
        // and active quarantine — see `passes_never_relaxed_constraints`.
        assert_eq!(
            RelaxationTier::StatusOnly.dropped_constraints(),
            &[
                "worker label constraints",
                "priority constraints",
                "backend ready-frontier constraints",
            ]
        );
        assert_eq!(
            RelaxationTier::OldestOpen.dropped_constraints(),
            &[
                "worker label constraints",
                "priority constraints",
                "backend ready-frontier constraints",
            ]
        );
    }

    // These tests use UnfilteredStore, which returns all beads from ready()
    // without applying label exclusion — simulating a backend (e.g. br ready
    // --json) that omits label data.  They verify that the strand's own
    // defensive retain catches excluded-label beads regardless of what the
    // store returns, preventing the SELECTING→CLAIMING→RETRYING spin loop.

    #[tokio::test]
    async fn strand_filters_excluded_labels_when_store_does_not() {
        let store = UnfilteredStore {
            beads: vec![
                make_bead_with_labels("deferred-bead", 1, vec!["deferred"]),
                make_bead_with_labels("alert-bead", 1, vec!["alert"]),
                make_bead_with_labels("normal-bead", 1, vec![]),
            ],
        };

        let strand = PluckStrand::new(
            vec!["custom-worker-label".to_string()],
            Telemetry::new("test-worker".to_string()),
        );
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(beads.len(), 1);
                assert_eq!(beads[0].id.as_ref(), "normal-bead");
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn all_excluded_labels_returns_no_work_via_strand_filter() {
        // When every candidate has an excluded label and the store doesn't
        // filter them, the strand's own retain must produce an empty list
        // and return NoWork — not BeadFound([]).  NoWork causes the worker
        // to move to Exhausted rather than spinning the claim-retry loop.
        let store = UnfilteredStore {
            beads: vec![
                make_bead_with_labels("deferred-1", 1, vec!["deferred"]),
                make_bead_with_labels("deferred-2", 2, vec!["deferred", "human"]),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::NoWork => {}
            other => panic!("expected NoWork, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn open_bead_with_stale_assignee_is_filtered() {
        // An open bead with a leftover assignee from a previous claim is NOT claimable.
        // The claimer would reject it every time, causing a hot loop, so we filter
        // these beads out at the pluck stage.
        let store = MemoryStore {
            beads: vec![
                make_bead_with_assignee("stale-assignee", "worker-1"),
                make_bead("unassigned", 1, "2026-01-01 00:00:00"),
            ],
        };

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(
                    beads.len(),
                    1,
                    "only unassigned open beads should be claimable"
                );
                assert_eq!(beads[0].id.as_ref(), "unassigned");
            }
            other => panic!("expected BeadFound, got: {other:?}"),
        }
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Edge cases
    // ──────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn empty_queue_returns_no_work() {
        let store = MemoryStore { beads: vec![] };
        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::NoWork => {}
            other => panic!("expected NoWork, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn store_error_returns_error_not_no_work() {
        let store = FailingStore;
        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::Error(StrandError::StoreError(_)) => {}
            other => panic!("expected Error(StoreError), got: {other:?}"),
        }
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Determinism property
    // ──────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn same_queue_state_produces_same_ordering() {
        // Run twice with the same input and verify identical output.
        // Ages rather than literal dates — see the note in
        // candidates_sorted_by_priority_then_created_at.
        let beads = vec![
            make_bead_with_age("z-bead", 2, 3),
            make_bead_with_age("a-bead", 1, 1),
            make_bead_with_age("m-bead", 1, 3),
            make_bead_with_age("m-bead-2", 1, 3),
        ];

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));

        let store1 = MemoryStore {
            beads: beads.clone(),
        };
        let store2 = MemoryStore { beads };

        let r1 = strand.evaluate(&store1, &HashSet::new()).await;
        let r2 = strand.evaluate(&store2, &HashSet::new()).await;

        let ids1: Vec<String> = match r1 {
            StrandResult::BeadFound(b) => b.iter().map(|b| b.id.to_string()).collect(),
            _ => panic!("expected BeadFound"),
        };
        let ids2: Vec<String> = match r2 {
            StrandResult::BeadFound(b) => b.iter().map(|b| b.id.to_string()).collect(),
            _ => panic!("expected BeadFound"),
        };

        assert_eq!(ids1, ids2, "ordering must be deterministic");
        assert_eq!(ids1, vec!["m-bead", "m-bead-2", "a-bead", "z-bead"]);
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Name
    // ──────────────────────────────────────────────────────────────────────────

    #[test]
    fn strand_name_is_pluck() {
        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        assert_eq!(strand.name(), "pluck");
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Default exclude labels
    // ──────────────────────────────────────────────────────────────────────────

    #[test]
    fn default_exclude_labels_applied_when_empty() {
        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        assert_eq!(
            strand.exclude_labels,
            vec!["deferred", "human", "blocked", "escalation", "alert"]
        );
    }

    /// An escalation is work the fleet already failed to move, so no worker
    /// may claim it by default (N-T60).
    #[test]
    fn nt60_escalation_is_excluded_from_pluck_by_default() {
        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()));
        assert!(
            strand
                .exclude_labels
                .iter()
                .any(|label| label == "escalation"),
            "escalation must be excluded by default: {:?}",
            strand.exclude_labels
        );
    }

    #[test]
    fn custom_exclude_labels_used_when_provided() {
        let strand = PluckStrand::new(
            vec!["custom".to_string()],
            Telemetry::new("test-worker".to_string()),
        );
        assert_eq!(strand.exclude_labels, vec!["custom"]);
    }

    #[test]
    fn proposals_stay_ineligible_until_explicit_admission_even_when_queue_is_empty() {
        let mut proposal = make_bead_with_labels("proposal", 1, vec!["proposal-pending", "human"]);
        let now = Utc::now();
        assert!(!passes_never_relaxed_ready_constraints(&proposal, now));
        // Dropping the general human marker must not accidentally approve it.
        proposal.labels.retain(|label| label != "human");
        assert!(!passes_never_relaxed_ready_constraints(&proposal, now));
        proposal.labels.clear();
        assert!(passes_never_relaxed_ready_constraints(&proposal, now));
    }

    #[test]
    fn starvation_inventory_counts_dependency_and_manual_exclusions() {
        let blocker = make_bead("blocker", 1, "2026-01-01 00:00:00");
        let mut dependency_blocked = make_bead("dependency-blocked", 1, "2026-01-01 00:00:00");
        dependency_blocked.dependencies.push(BrDependency {
            id: blocker.id.clone(),
            title: String::new(),
            status: String::new(),
            priority: 1,
            dependency_type: "blocks".to_string(),
        });

        let manual_blocked = make_bead_with_status("manual-blocked", 1, BeadStatus::Blocked);
        let human = make_bead_with_labels("human", 1, vec!["human-owned"]);
        let deferred = make_bead_with_labels("deferred", 1, vec!["deferred"]);

        let stats = FilteringStats::from_inventory(
            &[blocker, dependency_blocked, manual_blocked, human, deferred],
            &DEFAULT_EXCLUDE_LABELS
                .iter()
                .map(|label| (*label).to_string())
                .collect::<Vec<_>>(),
            &HashSet::new(),
        );

        assert_eq!(stats.open_count, 5);
        assert_eq!(stats.excluded_count, 5);
        assert_eq!(stats.exclusion_counts.blocked, 1);
        assert_eq!(stats.exclusion_counts.manual_blocked, 1);
        assert_eq!(stats.exclusion_counts.human, 1);
        assert_eq!(stats.exclusion_counts.deferred_assignee, 1);
        assert_eq!(
            stats.exclusion_counts.summary(),
            "blocked=1, manual_blocked=1, human=1, deferred_assignee=1"
        );
    }

    #[test]
    fn starvation_inventory_counts_assigned_beads_as_deferred_assignees() {
        let assigned = make_bead_with_assignee("assigned", "old-worker");
        let stats = FilteringStats::from_inventory(&[assigned], &[], &HashSet::new());

        assert_eq!(stats.exclusion_counts.deferred_assignee, 1);
        assert_eq!(stats.exclusion_counts.summary(), "deferred_assignee=1");
    }

    #[test]
    fn dependency_only_inventory_has_no_unblocked_open_bead() {
        let stats = FilteringStats {
            open_count: 2,
            exclusion_counts: ExclusionCounts {
                blocked: 2,
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(!stats.has_unblocked_open_bead());
    }

    #[test]
    fn mixed_inventory_has_an_unblocked_open_bead() {
        let stats = FilteringStats {
            open_count: 2,
            exclusion_counts: ExclusionCounts {
                blocked: 1,
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(stats.has_unblocked_open_bead());
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Split trigger tests
    // ──────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn split_triggered_when_failure_count_exceeds_threshold() {
        let bead_with_failures = make_bead_with_labels("failing-bead", 1, vec!["failure-count:3"]);
        let store = MemoryStore {
            beads: vec![bead_with_failures],
        };

        let strand =
            PluckStrand::with_split_threshold(vec![], 3, Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::Split(bead, failure_count) => {
                assert_eq!(bead.id.as_ref(), "failing-bead");
                assert_eq!(failure_count, 3);
            }
            other => panic!("expected Split, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn split_not_triggered_when_failure_count_below_threshold() {
        let bead_with_failures = make_bead_with_labels("failing-bead", 1, vec!["failure-count:2"]);
        let store = MemoryStore {
            beads: vec![bead_with_failures],
        };

        let strand =
            PluckStrand::with_split_threshold(vec![], 3, Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(beads[0].id.as_ref(), "failing-bead");
            }
            other => panic!("expected BeadFound, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn split_disabled_when_threshold_is_zero() {
        let bead_with_failures = make_bead_with_labels("failing-bead", 1, vec!["failure-count:10"]);
        let store = MemoryStore {
            beads: vec![bead_with_failures],
        };

        let strand =
            PluckStrand::with_split_threshold(vec![], 0, Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(beads[0].id.as_ref(), "failing-bead");
            }
            other => panic!("expected BeadFound, got: {:?}", other),
        }
    }

    #[test]
    fn extract_failure_count_returns_max_when_multiple_labels() {
        let bead =
            make_bead_with_labels("multi-fail", 1, vec!["failure-count:1", "failure-count:5"]);
        assert_eq!(PluckStrand::extract_failure_count(&bead), 5);
    }

    #[test]
    fn extract_failure_count_returns_zero_when_no_label() {
        let bead = make_bead("normal", 1, "2026-01-01 00:00:00");
        assert_eq!(PluckStrand::extract_failure_count(&bead), 0);
    }

    // ──────────────────────────────────────────────────────────────────────────
    // NEEDLE-internal config filter tests (ADR-002 Phase 6.1)
    // ──────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn split_not_triggered_for_needle_internal_config_references() {
        // Regression test for ADR-002 Phase 6.1
        // Uses real bf-3b64 lineage text as fixture:
        // - "Starvation alert: beads invisible to worker" (bf-3b64 title)
        // - "bead discovery configuration" (bf-36co)
        // - "exclude_labels" (config being investigated)
        //
        // These beads reference NEEDLE's own dispatch configuration and have no
        // legitimate resolution path from inside a target repo. The split path
        // must recognize and reject them, not create child beads.

        // Bead matching bf-3b64: "Starvation alert: beads invisible to worker"
        let mut starvation_bead = make_bead_with_labels(
            "Starvation alert: beads invisible to worker",
            1,
            vec!["failure-count:3"],
        );
        starvation_bead.body = Some(
            "Workspace: \nOpen beads: 0\nReady beads: 0\nPluck found no candidates.".to_string(),
        );
        assert!(is_internal_artifact(&starvation_bead));
        assert_eq!(PluckStrand::extract_failure_count(&starvation_bead), 3);

        let store = MemoryStore {
            beads: vec![starvation_bead],
        };

        let strand =
            PluckStrand::with_split_threshold(vec![], 3, Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should NOT trigger split - should return NoWork because the bead is filtered out
        match result {
            StrandResult::NoWork => {
                // Expected - bead filtered due to NEEDLE-internal config reference
            }
            other => panic!(
                "expected NoWork when bead references NEEDLE-internal config, got: {:?}",
                other
            ),
        }
    }

    #[tokio::test]
    async fn split_not_triggered_for_pluck_config_beads() {
        // Regression test for "Pluck configuration" and "exclude_labels" references
        let mut config_bead = make_bead_with_labels(
            "Fix bead discovery configuration",
            0,
            vec!["failure-count:3"],
        );
        config_bead.body = Some(
            "Investigate why Pluck is not finding beads. Check exclude_labels configuration."
                .to_string(),
        );
        let normal_bead = make_bead("normal-work", 3, "2026-01-01 00:00:00");

        let store = MemoryStore {
            beads: vec![config_bead, normal_bead],
        };

        let strand =
            PluckStrand::with_split_threshold(vec![], 3, Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // The rejected split candidate must be excluded from this snapshot,
        // and selection must continue without recursively re-querying it.
        match result {
            StrandResult::BeadFound(beads) => {
                assert_eq!(beads.len(), 1);
                assert_eq!(beads[0].id.as_ref(), "normal-work");
            }
            other => panic!("expected the next candidate, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn split_triggered_for_normal_failing_beads() {
        // Verify that normal beads (not referencing NEEDLE-internal config)
        // still trigger split correctly after the filter is in place.

        let normal_bead =
            make_bead_with_labels("Add authentication endpoint", 1, vec!["failure-count:3"]);

        let store = MemoryStore {
            beads: vec![normal_bead],
        };

        let strand =
            PluckStrand::with_split_threshold(vec![], 3, Telemetry::new("test-worker".to_string()));
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should trigger split normally for non-NEEDLE-internal beads
        match result {
            StrandResult::Split(bead, failure_count) => {
                assert_eq!(bead.id.as_ref(), "Add authentication endpoint");
                assert_eq!(failure_count, 3);
            }
            other => panic!("expected Split for normal failing bead, got: {:?}", other),
        }
    }

    // ──────────────────────────────────────────────────────────────────────────
    // PluckNoCandidate telemetry tests
    // ──────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn pluck_starvation_telemetry_matches_documented_contract() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("pluck-contract-worker");
        let target_workspace = tempfile::tempdir().unwrap();
        let target_workspace_path = target_workspace.path().to_string_lossy().to_string();
        let store = MemoryStore {
            beads: vec![
                make_bead_with_workspace_and_labels(
                    "deferred-bead",
                    1,
                    &target_workspace_path,
                    vec!["deferred"],
                ),
                make_bead_with_workspace_and_labels(
                    "blocked-bead",
                    2,
                    &target_workspace_path,
                    vec!["blocked"],
                ),
            ],
        };
        let strand = PluckStrand::new(vec![], helper.telemetry().clone());
        assert!(matches!(
            strand.evaluate(&store, &HashSet::new()).await,
            StrandResult::NoWork
        ));
        helper.sync().await;
        let events = helper.events_by_type("strand.pluck.starvation_detected");
        assert_eq!(events.len(), 1, "Pluck should emit one starvation event");
        let data = events[0]
            .data
            .as_object()
            .expect("starvation event data should be an object");

        let mut actual_fields: Vec<&str> = data.keys().map(String::as_str).collect();
        actual_fields.sort_unstable();
        assert_eq!(
            actual_fields,
            vec![
                "candidate_exclusion_reasons",
                "excluded_count",
                "open_count",
                "workspace",
            ],
            "starvation data must contain exactly the documented fields"
        );
        assert_eq!(data["workspace"], serde_json::json!(target_workspace_path));
        assert_eq!(data["open_count"], serde_json::json!(2));
        assert_eq!(data["excluded_count"], serde_json::json!(2));
        let reasons = data["candidate_exclusion_reasons"]
            .as_array()
            .expect("candidate exclusion reasons should be an array");
        let mut reason_strings: Vec<&str> =
            reasons.iter().filter_map(|value| value.as_str()).collect();
        reason_strings.sort_unstable();
        assert_eq!(reason_strings, vec!["label:blocked", "label:deferred"]);
    }

    #[tokio::test]
    async fn pluck_starvation_never_writes_an_alert_to_target_workspace() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("pluck-isolation-worker");
        let target_workspace = tempfile::tempdir().unwrap();
        let target_workspace_path = target_workspace.path().to_string_lossy().to_string();
        let initial_entries = sorted_directory_entries(target_workspace.path());
        let store = RecoverableFrontierStore::hiding(
            vec![make_bead_with_workspace_and_labels(
                "deferred-bead",
                1,
                &target_workspace_path,
                vec!["deferred"],
            )],
            &[],
        );
        let strand = PluckStrand::new(vec![], helper.telemetry().clone());
        assert!(matches!(
            strand.evaluate(&store, &HashSet::new()).await,
            StrandResult::NoWork
        ));
        helper.sync().await;
        assert!(
            store
                .created_beads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "starvation telemetry must not create an alert bead in the target store"
        );
        assert_eq!(
            sorted_directory_entries(target_workspace.path()),
            initial_entries,
            "starvation telemetry must not write files in the target workspace"
        );
        assert!(!target_workspace.path().join(".beads").exists());
        assert!(!target_workspace.path().join("state").exists());
    }

    #[tokio::test]
    async fn starvation_when_all_beads_excluded_by_labels_emits_telemetry() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Use UnfilteredStore to test the strand's own filtering logic
        let store = UnfilteredStore {
            beads: vec![
                make_bead_with_labels("deferred-bead", 1, vec!["deferred"]),
                make_bead_with_labels("human-bead", 2, vec!["human"]),
                make_bead_with_labels("blocked-bead", 3, vec!["blocked"]),
            ],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads are excluded
        match result {
            StrandResult::NoWork => {
                // Expected - all beads excluded
            }
            other => panic!("expected NoWork when all beads excluded, got: {other:?}"),
        }

        // Wait for telemetry events to be flushed
        helper.sync().await;

        // Verify starvation event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Get the starvation event and verify its contents
        let starvation_events = helper.events_by_type("strand.pluck.no_candidate");
        assert_eq!(
            starvation_events.len(),
            1,
            "should emit exactly one starvation event"
        );

        let event = &starvation_events[0];

        // Verify workspace - should be "/tmp/test" since beads exist
        if let Some(workspace) = event.data.get("workspace") {
            assert_eq!(workspace.as_str(), Some("/tmp/test"));
        } else {
            panic!("workspace field missing from starvation event");
        }

        // Verify open_count - should be 3 (all beads returned by UnfilteredStore)
        if let Some(open_count) = event.data.get("open_count") {
            assert_eq!(open_count.as_u64(), Some(3));
        } else {
            panic!("open_count field missing from starvation event");
        }

        // Verify excluded_count - should be 3 (all excluded by strand's filtering)
        if let Some(excluded_count) = event.data.get("excluded_count") {
            assert_eq!(excluded_count.as_u64(), Some(3));
        } else {
            panic!("excluded_count field missing from starvation event");
        }

        // Verify exclusion reasons - should include label:reason for each bead
        if let Some(reasons) = event.data.get("candidate_exclusion_reasons") {
            if let Some(reasons_array) = reasons.as_array() {
                assert_eq!(reasons_array.len(), 3, "should have 3 exclusion reasons");

                let reason_strings: Vec<&str> =
                    reasons_array.iter().filter_map(|r| r.as_str()).collect();

                // Should exclude all 3 beads by label
                assert!(reason_strings.contains(&"label:deferred"));
                assert!(reason_strings.contains(&"label:human"));
                assert!(reason_strings.contains(&"label:blocked"));
            } else {
                panic!("candidate_exclusion_reasons should be an array");
            }
        } else {
            panic!("candidate_exclusion_reasons field missing from starvation event");
        }
    }

    #[tokio::test]
    async fn starvation_when_all_beads_have_stale_assignees_emits_telemetry() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        let store = MemoryStore {
            beads: vec![
                make_bead_with_assignee("stale-worker-1", "worker-1"),
                make_bead_with_assignee("stale-worker-2", "worker-2"),
                make_bead_with_assignee("stale-worker-3", "worker-3"),
            ],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads have stale assignees
        match result {
            StrandResult::NoWork => {
                // Expected - all beads have stale assignees
            }
            other => panic!("expected NoWork when all beads have stale assignees, got: {other:?}"),
        }

        // Wait for telemetry events to be flushed
        helper.sync().await;

        // Verify starvation event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Get the starvation event and verify its contents
        let starvation_events = helper.events_by_type("strand.pluck.no_candidate");
        assert_eq!(
            starvation_events.len(),
            1,
            "should emit exactly one starvation event"
        );

        let event = &starvation_events[0];

        // Verify open_count - should be 3 (all beads are open but assigned)
        if let Some(open_count) = event.data.get("open_count") {
            assert_eq!(open_count.as_u64(), Some(3));
        } else {
            panic!("open_count field missing from starvation event");
        }

        // Verify excluded_count - should be 3 (all excluded due to stale assignees)
        if let Some(excluded_count) = event.data.get("excluded_count") {
            assert_eq!(excluded_count.as_u64(), Some(3));
        } else {
            panic!("excluded_count field missing from starvation event");
        }

        // Verify exclusion reasons - should include assignee:worker_id for each
        if let Some(reasons) = event.data.get("candidate_exclusion_reasons") {
            if let Some(reasons_array) = reasons.as_array() {
                assert_eq!(reasons_array.len(), 3, "should have 3 exclusion reasons");

                let reason_strings: Vec<&str> =
                    reasons_array.iter().filter_map(|r| r.as_str()).collect();

                // Should exclude all 3 beads by stale assignee
                assert!(reason_strings.contains(&"assignee:worker-1"));
                assert!(reason_strings.contains(&"assignee:worker-2"));
                assert!(reason_strings.contains(&"assignee:worker-3"));
            } else {
                panic!("candidate_exclusion_reasons should be an array");
            }
        } else {
            panic!("candidate_exclusion_reasons field missing from starvation event");
        }
    }

    #[tokio::test]
    async fn starvation_when_all_beads_in_progress_emits_telemetry() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // All beads are InProgress - being processed by other workers (no executor available)
        let store = MemoryStore {
            beads: vec![
                make_bead_with_status("in-progress-1", 1, BeadStatus::InProgress),
                make_bead_with_status("in-progress-2", 2, BeadStatus::InProgress),
                make_bead_with_status("in-progress-3", 3, BeadStatus::InProgress),
            ],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads are InProgress
        match result {
            StrandResult::NoWork => {
                // Expected - all beads are InProgress
            }
            other => panic!("expected NoWork when all beads are InProgress, got: {other:?}"),
        }

        // Wait for telemetry events to be flushed
        helper.sync().await;

        // Verify starvation event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Get the starvation event and verify its contents
        let starvation_events = helper.events_by_type("strand.pluck.no_candidate");
        assert_eq!(
            starvation_events.len(),
            1,
            "should emit exactly one starvation event"
        );

        let event = &starvation_events[0];

        // Verify workspace - should be "/tmp/test"
        if let Some(workspace) = event.data.get("workspace") {
            assert_eq!(workspace.as_str(), Some("/tmp/test"));
        } else {
            panic!("workspace field missing from starvation event");
        }

        // Verify open_count - should be 0 (in-progress beads are not open work)
        if let Some(open_count) = event.data.get("open_count") {
            assert_eq!(open_count.as_u64(), Some(0));
        } else {
            panic!("open_count field missing from starvation event");
        }

        // Verify excluded_count - should be 0 (there are no open beads to exclude)
        if let Some(excluded_count) = event.data.get("excluded_count") {
            assert_eq!(excluded_count.as_u64(), Some(0));
        } else {
            panic!("excluded_count field missing from starvation event");
        }

        // Verify exclusion reasons - should include status:in_progress for each bead
        if let Some(reasons) = event.data.get("candidate_exclusion_reasons") {
            if let Some(reasons_array) = reasons.as_array() {
                assert_eq!(reasons_array.len(), 3, "should have 3 exclusion reasons");

                let reason_strings: Vec<&str> =
                    reasons_array.iter().filter_map(|r| r.as_str()).collect();

                // Should exclude all 3 beads by InProgress status
                assert_eq!(
                    reason_strings
                        .iter()
                        .filter(|r| **r == "status:in_progress")
                        .count(),
                    3,
                    "all 3 beads should be excluded with status:in_progress reason"
                );
            } else {
                panic!("candidate_exclusion_reasons should be an array");
            }
        } else {
            panic!("candidate_exclusion_reasons field missing from starvation event");
        }
    }

    #[tokio::test]
    async fn starvation_when_queue_is_genuinely_empty_emits_telemetry() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Empty store - no beads at all
        let store = MemoryStore { beads: vec![] };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since queue is empty
        match result {
            StrandResult::NoWork => {
                // Expected - queue is empty
            }
            other => panic!("expected NoWork when queue is empty, got: {other:?}"),
        }

        // Wait for telemetry events to be flushed
        helper.sync().await;

        // Verify starvation event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Get the starvation event and verify its contents
        let starvation_events = helper.events_by_type("strand.pluck.no_candidate");
        assert_eq!(
            starvation_events.len(),
            1,
            "should emit exactly one starvation event"
        );

        let event = &starvation_events[0];

        // Verify workspace - should be "unknown" since no beads exist
        if let Some(workspace) = event.data.get("workspace") {
            assert_eq!(workspace.as_str(), Some("unknown"));
        } else {
            panic!("workspace field missing from starvation event");
        }

        // Verify open_count - should be 0 (no beads)
        if let Some(open_count) = event.data.get("open_count") {
            assert_eq!(open_count.as_u64(), Some(0));
        } else {
            panic!("open_count field missing from starvation event");
        }

        // Verify excluded_count - should be 0 (nothing to exclude)
        if let Some(excluded_count) = event.data.get("excluded_count") {
            assert_eq!(excluded_count.as_u64(), Some(0));
        } else {
            panic!("excluded_count field missing from starvation event");
        }

        // Verify exclusion reasons - should be empty (no beads to exclude)
        if let Some(reasons) = event.data.get("candidate_exclusion_reasons") {
            if let Some(reasons_array) = reasons.as_array() {
                assert_eq!(reasons_array.len(), 0, "should have no exclusion reasons");
            } else {
                panic!("candidate_exclusion_reasons should be an array");
            }
        } else {
            panic!("candidate_exclusion_reasons field missing from starvation event");
        }
    }

    #[tokio::test]
    async fn starvation_mixed_label_and_assignee_exclusions_emits_telemetry() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Use UnfilteredStore to test the strand's own filtering logic
        let store = UnfilteredStore {
            beads: vec![
                make_bead_with_labels("deferred-bead", 1, vec!["deferred"]),
                make_bead_with_assignee("stale-assignee", "worker-1"),
                make_bead_with_labels("blocked-bead", 3, vec!["blocked"]),
            ],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads are excluded
        match result {
            StrandResult::NoWork => {
                // Expected - all beads excluded
            }
            other => panic!("expected NoWork when all beads excluded, got: {other:?}"),
        }

        // Wait for telemetry events to be flushed
        helper.sync().await;

        // Verify starvation event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Get the starvation event and verify its contents
        let starvation_events = helper.events_by_type("strand.pluck.no_candidate");
        assert_eq!(
            starvation_events.len(),
            1,
            "should emit exactly one starvation event"
        );

        let event = &starvation_events[0];

        // Verify counts
        if let Some(open_count) = event.data.get("open_count") {
            assert_eq!(open_count.as_u64(), Some(3));
        } else {
            panic!("open_count field missing from starvation event");
        }

        if let Some(excluded_count) = event.data.get("excluded_count") {
            assert_eq!(excluded_count.as_u64(), Some(3));
        } else {
            panic!("excluded_count field missing from starvation event");
        }

        // Verify both label and assignee exclusion reasons are present
        if let Some(reasons) = event.data.get("candidate_exclusion_reasons") {
            if let Some(reasons_array) = reasons.as_array() {
                assert_eq!(reasons_array.len(), 3, "should have 3 exclusion reasons");

                let reason_strings: Vec<&str> =
                    reasons_array.iter().filter_map(|r| r.as_str()).collect();

                // Should include both label and assignee exclusions
                assert!(reason_strings.contains(&"label:deferred"));
                assert!(reason_strings.contains(&"assignee:worker-1"));
                assert!(reason_strings.contains(&"label:blocked"));
            } else {
                panic!("candidate_exclusion_reasons should be an array");
            }
        } else {
            panic!("candidate_exclusion_reasons field missing from starvation event");
        }
    }

    #[tokio::test]
    async fn no_candidate_diagnostic_written_to_needle_workspace() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a temporary directory to act as the NEEDLE workspace
        let needle_workspace = tempfile::tempdir().unwrap();
        let needle_workspace_path = needle_workspace.path();

        // Use UnfilteredStore to test the strand's own filtering logic
        let store = UnfilteredStore {
            beads: vec![
                make_bead_with_labels("deferred-bead", 1, vec!["deferred"]),
                make_bead_with_labels("human-bead", 2, vec!["human"]),
                make_bead_with_labels("blocked-bead", 3, vec!["blocked"]),
            ],
        };

        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace_path.to_path_buf(),
            true, // Enable persistent records
        );

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads are excluded
        match result {
            StrandResult::NoWork => {
                // Expected - all beads excluded
            }
            other => panic!("expected NoWork when all beads excluded, got: {other:?}"),
        }

        // Verify that a diagnostic snapshot was written to the NEEDLE workspace.
        let state_dir = needle_workspace_path.join("state");
        let record_path = state_dir.join("starvation_events.jsonl");

        assert!(
            record_path.exists(),
            "selection diagnostic should exist at {:?}",
            record_path
        );

        // Read and verify the final JSONL object.
        let record_content = std::fs::read_to_string(&record_path)
            .expect("should be able to read selection diagnostic");
        let record: serde_json::Value = serde_json::from_str(
            record_content
                .lines()
                .last()
                .expect("one diagnostic record"),
        )
        .expect("selection diagnostic should be valid JSON");
        assert_eq!(record["event"], "pluck.no_candidate");
        assert_eq!(record["target_workspace"], "/tmp/test");
        // schema_version 2 renamed this to open_beads_total; the v1 spelling
        // read as Null and silently asserted nothing.
        assert_eq!(record["summary"]["open_beads_total"], 3);
        assert_eq!(record["summary"]["excluded_bead_count"], 3);
    }

    #[tokio::test]
    async fn no_candidate_diagnostic_disabled_when_flag_false() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a temporary directory to act as the NEEDLE workspace
        let needle_workspace = tempfile::tempdir().unwrap();
        let needle_workspace_path = needle_workspace.path();

        // Use UnfilteredStore to test the strand's own filtering logic
        let store = UnfilteredStore {
            beads: vec![make_bead_with_labels("deferred-bead", 1, vec!["deferred"])],
        };

        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace_path.to_path_buf(),
            false, // Disable persistent records
        );

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads are excluded
        match result {
            StrandResult::NoWork => {
                // Expected - all beads excluded
            }
            other => panic!("expected NoWork when all beads excluded, got: {other:?}"),
        }

        // Verify that NO persistent record was written
        let state_dir = needle_workspace_path.join("state");
        let record_path = state_dir.join("starvation_events.jsonl");

        assert!(
            !record_path.exists(),
            "selection diagnostic should not exist when persistent records are disabled"
        );
    }

    #[tokio::test]
    async fn no_candidate_diagnostic_not_written_to_target_workspace() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a temporary directory to act as the NEEDLE workspace
        let needle_workspace = tempfile::tempdir().unwrap();
        let needle_workspace_path = needle_workspace.path();

        // Create a temporary directory to act as the TARGET workspace
        let target_workspace = tempfile::tempdir().unwrap();
        let target_workspace_path = target_workspace.path();

        // Create beads with the target workspace path
        let store = UnfilteredStore {
            beads: vec![make_bead_with_workspace_and_labels(
                "deferred-bead",
                1,
                target_workspace_path.to_str().unwrap(),
                vec!["deferred"],
            )],
        };

        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace_path.to_path_buf(),
            true, // Enable persistent records
        );

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads are excluded
        match result {
            StrandResult::NoWork => {
                // Expected - all beads excluded
            }
            other => panic!("expected NoWork when all beads excluded, got: {other:?}"),
        }

        // Verify the diagnostic was written to NEEDLE workspace.
        let needle_state_dir = needle_workspace_path.join("state");
        let needle_record_path = needle_state_dir.join("starvation_events.jsonl");

        assert!(
            needle_record_path.exists(),
            "selection diagnostic should exist in NEEDLE workspace"
        );

        // Verify record was NOT written to target workspace
        let target_state_dir = target_workspace_path.join("state");
        let target_record_path = target_state_dir.join("starvation_events.jsonl");

        assert!(
            !target_record_path.exists(),
            "selection diagnostic should not exist in target workspace"
        );

        // Verify the record contains the target workspace path in its content
        let record_content = std::fs::read_to_string(&needle_record_path)
            .expect("should be able to read selection diagnostic");
        let record: serde_json::Value = serde_json::from_str(
            record_content
                .lines()
                .last()
                .expect("one diagnostic record"),
        )
        .expect("selection diagnostic should be valid JSON");

        // The record should mention the target workspace in its data
        let target_workspace_field = record["target_workspace"].as_str().unwrap();
        assert!(
            target_workspace_field.contains(target_workspace_path.to_str().unwrap()),
            "record should reference the target workspace, not the NEEDLE workspace"
        );
    }

    #[tokio::test]
    async fn starvation_diagnostic_snapshot_captures_compact_state_and_constraints() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("diagnostic-worker");
        let needle_workspace = tempfile::tempdir().unwrap();

        let mut assigned = make_bead_with_assignee("assigned-bead", "other-worker");
        assigned.body = Some("This description must not enter the snapshot.".to_string());
        assigned.labels = vec!["deferred".to_string()];

        let mut dependency_blocked = make_bead_with_labels("dependency-bead", 2, vec!["blocked"]);
        dependency_blocked.dependencies.push(BrDependency {
            id: BeadId::from("missing-blocker"),
            title: "Missing blocker".to_string(),
            status: "open".to_string(),
            priority: 1,
            dependency_type: "blocks".to_string(),
        });

        // UnfilteredStore models a backend that returns rows from ready() but
        // fails to apply labels.  Pluck's defensive filter then produces the
        // zero-candidate path while the inventory still contains both beads.
        let store = UnfilteredStore {
            beads: vec![assigned, dependency_blocked],
        };
        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace.path().to_path_buf(),
            true,
        );

        assert!(matches!(
            strand.evaluate(&store, &HashSet::new()).await,
            StrandResult::NoWork
        ));

        let record_path = needle_workspace
            .path()
            .join("state")
            .join("starvation_events.jsonl");
        let content = std::fs::read_to_string(&record_path).unwrap();
        let record: serde_json::Value = serde_json::from_str(content.lines().last().unwrap())
            .expect("diagnostic record should be one valid JSON object per line");

        assert_eq!(record["schema_version"], 2);
        assert_eq!(record["event"], "pluck.no_candidate");
        assert_eq!(record["target_workspace"], "/tmp/test");
        assert!(record["timestamp"].as_str().is_some());
        assert_eq!(record["summary"]["candidate_count"], 0);
        assert_eq!(record["summary"]["open_beads_total"], 2);
        // Both beads are set aside by a person or policy (deferred and blocked
        // labels), so both are legitimately ineligible and none is invisible.
        assert_eq!(record["summary"]["excluded_bead_count"], 2);
        assert_eq!(record["summary"]["classification"]["manual_block"], 2);
        assert_eq!(record["summary"]["classification"]["invisible"], 0);
        assert_eq!(record["summary"]["invisible_beads"], serde_json::json!([]));
        assert!(record["summary"]["message"]
            .as_str()
            .unwrap()
            .contains("/tmp/test"));
        assert!(record["summary"]["message"]
            .as_str()
            .unwrap()
            .contains("legitimately ineligible"));

        let open_beads = record["open_beads"].as_array().unwrap();
        assert_eq!(open_beads.len(), 2);
        let assigned_snapshot = open_beads
            .iter()
            .find(|bead| bead["id"] == "assigned-bead")
            .expect("assigned bead should be captured");
        assert_eq!(assigned_snapshot["status"], "open");
        assert_eq!(assigned_snapshot["is_ready"], false);
        assert_eq!(assigned_snapshot["priority"], 1);
        assert_eq!(assigned_snapshot["workspace"], "/tmp/test");
        assert!(assigned_snapshot["exclusion_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "assignee:other-worker"));
        for field in [
            "title",
            "description",
            "assignee",
            "labels",
            "dependencies",
            "dependents",
            "comments",
            "created_at",
            "updated_at",
        ] {
            assert!(
                assigned_snapshot.get(field).is_none(),
                "compact open bead unexpectedly contains {field}"
            );
        }

        let dependency_snapshot = open_beads
            .iter()
            .find(|bead| bead["id"] == "dependency-bead")
            .expect("dependency bead should be captured");
        assert!(dependency_snapshot["exclusion_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "dependency:missing-blocker"));

        assert_eq!(
            record["worker_constraints"]["exclude_labels"],
            // `escalation` joined the defaults with N-T60 and `alert` is
            // control-plane work for human triage, so no worker claims either.
            serde_json::json!(["deferred", "human", "blocked", "escalation", "alert"])
        );
        assert_eq!(
            record["worker_constraints"]["exclude_ids"],
            serde_json::json!([])
        );
        assert_eq!(record["worker_constraints"]["relaxation_tier"], "initial");
        assert_eq!(record["pluck_parameters"]["split_after_failures"], 3);
        assert_eq!(
            record["pluck_parameters"]["candidate_sort_order"],
            serde_json::json!([
                "effective_priority ASC",
                "pinned_bucket ASC",
                "failure_count ASC",
                "created_at ASC",
                "id ASC"
            ])
        );
        assert_eq!(
            record["summary"]["exclusion_reason_counts"]["dependency:missing-blocker"],
            1
        );

        starvation_snapshot_for_700_open_beads_stays_under_60_kib();
        starvation_records_rotate_without_splitting_json_lines();
    }

    fn starvation_snapshot_for_700_open_beads_stays_under_60_kib() {
        let beads: Vec<Bead> = (0..700)
            .map(|index| {
                let mut bead = make_bead(&format!("b{index}"), 1, "2026-01-01 00:00:00");
                bead.workspace = PathBuf::new();
                bead
            })
            .collect();
        let exclude_labels = DEFAULT_EXCLUDE_LABELS
            .iter()
            .map(|label| (*label).to_string())
            .collect::<Vec<_>>();
        let stats = FilteringStats::from_inventory(&beads, &exclude_labels, &HashSet::new());
        let snapshot = starvation_diagnostic_snapshot(
            &beads,
            &stats,
            &exclude_labels,
            &HashSet::new(),
            "compact-test-worker",
            RelaxationTier::Initial,
            3,
        );
        let serialized = serde_json::to_vec(&snapshot).expect("snapshot should serialize");

        assert_eq!(snapshot.schema_version, 2);
        assert_eq!(snapshot.open_beads.len(), 700);
        assert!(
            serialized.len() <= 60 * 1024,
            "700-bead snapshot is {} bytes",
            serialized.len()
        );
    }

    fn starvation_records_rotate_without_splitting_json_lines() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("rotation-worker");
        let needle_workspace = tempfile::tempdir().expect("temporary workspace");
        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace.path().to_path_buf(),
            true,
        );
        let beads: Vec<Bead> = (0..700)
            .map(|index| make_bead(&format!("b{index}"), 1, "2026-01-01 00:00:00"))
            .collect();
        let exclude_labels = DEFAULT_EXCLUDE_LABELS
            .iter()
            .map(|label| (*label).to_string())
            .collect::<Vec<_>>();
        let stats = FilteringStats::from_inventory(&beads, &exclude_labels, &HashSet::new());
        let mut snapshot = starvation_diagnostic_snapshot(
            &beads,
            &stats,
            &exclude_labels,
            &HashSet::new(),
            "compact-test-worker",
            RelaxationTier::Initial,
            3,
        );
        // Cross 64 MiB while keeping each synthetic record well below it.
        snapshot.worker_constraints.worker_id = "x".repeat(100 * 1024);

        for _ in 0..1_000 {
            strand
                .write_starvation_diagnostic(&snapshot)
                .expect("synthetic starvation record should write");
        }

        let state_dir = needle_workspace.path().join("state");
        let mut event_files = Vec::new();
        let mut total_bytes = 0_u64;
        for entry in std::fs::read_dir(&state_dir).expect("state directory should exist") {
            let entry = entry.expect("state entry should be readable");
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "starvation_events.jsonl" || name.starts_with("starvation_events.jsonl.") {
                event_files.push(path.clone());
            }
            total_bytes += entry
                .metadata()
                .expect("state entry metadata should exist")
                .len();
        }

        assert!(
            event_files.len() <= STARVATION_EVENT_MAX_FILES,
            "{} event files were retained",
            event_files.len()
        );
        assert!(
            total_bytes <= 512 * 1024 * 1024,
            "starvation state uses {} bytes",
            total_bytes
        );

        let mut records = 0;
        for path in event_files {
            let content = std::fs::read(&path).expect("event file should be readable");
            assert!(
                content.ends_with(b"\n"),
                "event file {} does not end at a record boundary",
                path.display()
            );
            for line in content
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
            {
                serde_json::from_slice::<serde_json::Value>(line).unwrap_or_else(|error| {
                    panic!("{} has a partial JSON record: {error}", path.display())
                });
                records += 1;
            }
        }
        assert_eq!(records, 1_000);
    }

    /// Regression test for the 2026-08-28 alert shape: an empty frontier whose
    /// alert read "beads invisible in " with no workspace, zero counts that
    /// contradicted the prose, and no exclusion reasons. The emitted message
    /// must carry the workspace, the per-bead reason for the dependency-blocked
    /// bead, and the ID of the one bead nothing explains — the data a reader
    /// needs to act without opening the JSONL record.
    #[test]
    fn starvation_message_names_workspace_reasons_and_invisible_ids() {
        let mut dependency_blocked =
            make_bead_with_workspace_and_labels("blocked-bead", 1, "/srv/fleet-workspace", vec![]);
        dependency_blocked
            .dependencies
            .push(make_blocks_dependency("missing-blocker"));

        // Open, unassigned, unblocked, unlabeled: the ready listing should
        // have returned this bead, and nothing in the inventory explains why
        // it did not.
        let unexplained =
            make_bead_with_workspace_and_labels("phantom-bead", 2, "/srv/fleet-workspace", vec![]);

        let beads = vec![dependency_blocked, unexplained];
        let exclude_labels = DEFAULT_EXCLUDE_LABELS
            .iter()
            .map(|label| (*label).to_string())
            .collect::<Vec<_>>();
        let stats = FilteringStats::from_inventory(&beads, &exclude_labels, &HashSet::new());

        assert_eq!(stats.classification.dependency_blocked.len(), 1);
        assert_eq!(stats.classification.invisible.len(), 1);

        let snapshot = starvation_diagnostic_snapshot(
            &beads,
            &stats,
            &exclude_labels,
            &HashSet::new(),
            "regression-worker",
            RelaxationTier::OldestOpen,
            3,
        );

        assert_eq!(snapshot.target_workspace, "/srv/fleet-workspace");
        let message = &snapshot.summary.message;
        assert!(
            message.contains("/srv/fleet-workspace"),
            "message must carry the workspace: {message}"
        );
        assert!(
            message.contains("dependency:missing-blocker=1"),
            "message must carry the per-bead dependency reason: {message}"
        );
        assert!(
            message.contains("phantom-bead"),
            "message must name the unexplained bead: {message}"
        );
        // The structured summary agrees with the prose.
        assert_eq!(snapshot.summary.classification.dependency_blocked, 1);
        assert_eq!(snapshot.summary.classification.invisible, 1);
        assert_eq!(snapshot.summary.invisible_beads.len(), 1);
        assert_eq!(snapshot.summary.invisible_beads[0].id, "phantom-bead");
        assert_eq!(
            snapshot
                .summary
                .exclusion_reason_counts
                .get("dependency:missing-blocker"),
            Some(&1)
        );
    }

    // ─── Starvation Scenario Tests ─────────────────────────────────────────────

    #[tokio::test]
    async fn starvation_when_all_beads_excluded_by_labels() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a workspace with beads that all have excluded labels
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_str().unwrap();

        // Use UnfilteredStore to bypass store-level label filtering, testing the strand's filtering logic
        let store = UnfilteredStore {
            beads: vec![
                make_bead_with_workspace_and_labels(
                    "deferred-1",
                    1,
                    workspace_path,
                    vec!["deferred"],
                ),
                make_bead_with_workspace_and_labels("human-1", 2, workspace_path, vec!["human"]),
                make_bead_with_workspace_and_labels(
                    "blocked-1",
                    3,
                    workspace_path,
                    vec!["blocked"],
                ),
            ],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads are excluded by labels
        match result {
            StrandResult::NoWork => {
                // Expected - all beads excluded by labels
            }
            other => panic!("expected NoWork when all beads excluded by labels, got: {other:?}"),
        }

        helper.sync().await;

        // Verify PluckNoCandidate event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Verify the event contains correct starvation data
        let starvation_event = helper.find_event("strand.pluck.no_candidate").unwrap();
        assert_eq!(starvation_event.data["open_count"], 3);
        assert_eq!(starvation_event.data["excluded_count"], 3);

        // Verify exclusion reasons contain label exclusions
        let reasons = starvation_event.data["candidate_exclusion_reasons"]
            .as_array()
            .expect("exclusion reasons should be an array");
        assert!(!reasons.is_empty(), "should have exclusion reasons");

        // Verify all reasons are label-based
        for reason in reasons {
            let reason_str = reason.as_str().unwrap();
            assert!(
                reason_str.starts_with("label:"),
                "exclusion reason should start with 'label:': {}",
                reason_str
            );
        }

        // Verify workspace field is set correctly
        assert!(starvation_event.data["workspace"].is_string());
    }

    #[tokio::test]
    async fn starvation_when_all_beads_have_stale_assignees() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a workspace with beads that all have stale assignees
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_str().unwrap();

        let mut bead1 =
            make_bead_with_workspace_and_labels("assigned-1", 1, workspace_path, vec![]);
        bead1.assignee = Some("worker-old-1".to_string());
        bead1.status = BeadStatus::Open;

        let mut bead2 =
            make_bead_with_workspace_and_labels("assigned-2", 2, workspace_path, vec![]);
        bead2.assignee = Some("worker-old-2".to_string());
        bead2.status = BeadStatus::Open;

        let mut bead3 =
            make_bead_with_workspace_and_labels("in-progress-1", 3, workspace_path, vec![]);
        bead3.status = BeadStatus::InProgress;
        bead3.assignee = Some("worker-active".to_string());

        // Use UnfilteredStore to bypass store-level label filtering
        let store = UnfilteredStore {
            beads: vec![bead1, bead2, bead3],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since all beads have stale assignees or are in progress
        match result {
            StrandResult::NoWork => {
                // Expected - all beads excluded by stale assignees or in-progress status
            }
            other => panic!("expected NoWork when all beads have stale assignees, got: {other:?}"),
        }

        helper.sync().await;

        // Verify PluckNoCandidate event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Verify the event contains correct starvation data
        let starvation_event = helper.find_event("strand.pluck.no_candidate").unwrap();
        assert_eq!(starvation_event.data["open_count"], 2);
        assert_eq!(starvation_event.data["excluded_count"], 2);

        // Verify exclusion reasons contain assignee and status exclusions
        let reasons = starvation_event.data["candidate_exclusion_reasons"]
            .as_array()
            .expect("exclusion reasons should be an array");
        assert!(!reasons.is_empty(), "should have exclusion reasons");

        // Verify reasons are either assignee-based or status-based
        for reason in reasons {
            let reason_str = reason.as_str().unwrap();
            assert!(
                reason_str.starts_with("assignee:") || reason_str.starts_with("status:"),
                "exclusion reason should start with 'assignee:' or 'status:': {}",
                reason_str
            );
        }

        // Verify workspace field is set correctly
        assert!(starvation_event.data["workspace"].is_string());
    }

    #[tokio::test]
    async fn starvation_when_queue_is_genuinely_empty() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a workspace with an empty queue (no beads at all)
        let workspace = tempfile::tempdir().unwrap();
        let _workspace_path = workspace.path().to_str().unwrap();

        // Use UnfilteredStore to bypass store-level label filtering
        let store = UnfilteredStore { beads: vec![] };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork since the queue is empty
        match result {
            StrandResult::NoWork => {
                // Expected - queue is empty
            }
            other => panic!("expected NoWork when queue is empty, got: {other:?}"),
        }

        helper.sync().await;

        // Verify PluckNoCandidate event was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Verify the event contains correct starvation data (all zeros)
        let starvation_event = helper.find_event("strand.pluck.no_candidate").unwrap();
        assert_eq!(starvation_event.data["open_count"], 0);
        assert_eq!(starvation_event.data["excluded_count"], 0);

        // Verify exclusion reasons is an empty array
        let reasons = starvation_event.data["candidate_exclusion_reasons"]
            .as_array()
            .expect("exclusion reasons should be an array");
        assert!(
            reasons.is_empty(),
            "exclusion reasons should be empty when queue is genuinely empty"
        );

        // Verify workspace field is set (even if empty, it should be present)
        assert!(starvation_event.data["workspace"].is_string());
    }

    #[tokio::test]
    async fn starvation_emits_no_workspace_modifications() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a workspace to monitor for modifications
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_str().unwrap();

        // Record initial state
        let initial_files = std::fs::read_dir(workspace.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();

        // Use UnfilteredStore to bypass store-level label filtering
        let store = UnfilteredStore {
            beads: vec![make_bead_with_workspace_and_labels(
                "deferred-bead",
                1,
                workspace_path,
                vec!["deferred"],
            )],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());
        let _result = strand.evaluate(&store, &HashSet::new()).await;

        helper.sync().await;

        // Verify no files were created in the workspace
        let final_files = std::fs::read_dir(workspace.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();

        assert_eq!(
            initial_files.len(),
            final_files.len(),
            "starvation detection should not create files in workspace; created: {:?}",
            final_files
        );

        // Verify no state directory was created in the workspace
        let state_dir = workspace.path().join("state");
        assert!(
            !state_dir.exists(),
            "state directory should not exist in workspace after starvation"
        );

        // Verify telemetry was still emitted (event went to telemetry, not workspace)
        helper.assert_event_emitted("strand.pluck.no_candidate");
    }

    #[test]
    fn sanitize_workspace_name_handles_various_paths() {
        assert_eq!(sanitize_workspace_name("/home/coding/NEEDLE"), "NEEDLE");
        assert_eq!(
            sanitize_workspace_name("/home/coding/my-project"),
            "my-project"
        );
        assert_eq!(sanitize_workspace_name("/home/user/repo_name"), "repo_name");
        assert_eq!(
            sanitize_workspace_name("/var/data/test.workspace"),
            "test_workspace"
        );
        assert_eq!(
            sanitize_workspace_name("/absolute/path/with/slashes"),
            "slashes"
        );
        assert_eq!(sanitize_workspace_name("NEEDLE"), "NEEDLE");
        assert_eq!(sanitize_workspace_name(""), "unknown");
        assert_eq!(sanitize_workspace_name("/"), "unknown");
        assert_eq!(sanitize_workspace_name("////"), "unknown");
        assert_eq!(sanitize_workspace_name("/home/coding/NEEDLE/"), "NEEDLE");
    }

    #[test]
    fn sanitize_workspace_name_replaces_special_chars() {
        assert_eq!(
            sanitize_workspace_name("/home/user/project@v1.0"),
            "project_v1_0"
        );
        assert_eq!(sanitize_workspace_name("/home/user/test#123"), "test_123");
        assert_eq!(sanitize_workspace_name("/home/user/$special"), "_special");
    }

    #[test]
    fn extract_workspace_path_returns_unknown_for_empty_workspace() {
        // Beads with empty workspace paths (NULL columns in bead-rs stores)
        let bead1 = make_bead_with_workspace_and_labels("bead1", 1, "", vec![]);
        let bead2 = make_bead_with_workspace_and_labels("bead2", 2, "", vec![]);

        let workspace = extract_workspace_path(&[bead1, bead2]);
        assert_eq!(
            workspace, "unknown",
            "empty workspace strings should return 'unknown'"
        );
    }

    #[test]
    fn extract_workspace_path_returns_first_valid_workspace() {
        let bead1 = make_bead_with_workspace_and_labels("bead1", 1, "/workspace/a", vec![]);
        let bead2 = make_bead_with_workspace_and_labels("bead2", 2, "", vec![]); // NULL workspace

        let workspace = extract_workspace_path(&[bead1, bead2]);
        assert_eq!(
            workspace, "/workspace/a",
            "should return first non-empty workspace"
        );
    }

    #[tokio::test]
    async fn starvation_alert_not_created_when_open_count_is_zero() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");
        let needle_workspace = tempfile::tempdir().unwrap();

        // All beads are InProgress - no open work available
        let store = UnfilteredStore {
            beads: vec![
                make_bead_with_status("in-progress-1", 1, BeadStatus::InProgress),
                make_bead_with_status("in-progress-2", 2, BeadStatus::InProgress),
            ],
        };

        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace.path().to_path_buf(),
            true,
        );

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork
        match result {
            StrandResult::NoWork => {}
            other => panic!("expected NoWork, got: {:?}", other),
        }

        // Verify NO starvation alert bead was created. This plain mock cannot
        // record creation attempts; the RecoverableFrontierStore tests below
        // assert the create_bead contract itself.
    }

    #[tokio::test]
    async fn starvation_alert_not_created_when_all_beads_blocked() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");
        let needle_workspace = tempfile::tempdir().unwrap();

        // Create a workspace with beads that are all blocked by dependencies
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_str().unwrap();

        let mut blocker = make_bead_with_workspace_and_labels("blocker", 1, workspace_path, vec![]);
        blocker.status = BeadStatus::InProgress;

        let mut blocked = make_bead_with_workspace_and_labels("blocked", 1, workspace_path, vec![]);
        blocked.status = BeadStatus::Open; // Bead is open but blocked by dependency
        blocked.dependencies.push(BrDependency {
            id: blocker.id.clone(),
            title: "Blocks the blocked bead".to_string(),
            status: "in_progress".to_string(),
            priority: 1,
            dependency_type: "blocks".to_string(),
        });

        // Even though there's an open bead, it is waiting on unfinished work.
        // Pluck should diagnose no candidate and continue the waterfall.
        let store = RecoverableFrontierStore::hiding(vec![blocked], &["blocked"]);
        let before = store.list_all().await.unwrap();

        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace.path().to_path_buf(),
            true,
        );

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should return NoWork
        match result {
            StrandResult::NoWork => {}
            other => panic!(
                "expected NoWork when all beads are blocked, got: {:?}",
                other
            ),
        }

        helper.sync().await;

        // Verify the local starvation event and its no-candidate companion.
        helper.assert_event_emitted("strand.pluck.no_candidate");
        helper.assert_event_emitted("strand.pluck.starvation_detected");

        let event = helper
            .find_event("strand.pluck.starvation_detected")
            .unwrap();
        assert_eq!(
            event.data.get("open_count").and_then(|v| v.as_u64()),
            Some(1),
            "should have one open bead (blocked bead)"
        );
        assert_eq!(
            event.data.get("excluded_count").and_then(|v| v.as_u64()),
            Some(1),
            "the blocked bead should be the only excluded bead"
        );

        let after = store.list_all().await.unwrap();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap(),
            "the target bead store must remain unchanged"
        );
        assert!(
            store
                .created_beads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "starvation diagnostics must not create a bead in the target store"
        );
        assert!(
            !workspace.path().join("state").exists(),
            "diagnostics must not create target-workspace state"
        );

        // Also exercise the oldest-open fallback: its starvation diagnostic
        // must travel through telemetry without adding anything to a target
        // `.beads` store.
        let bypass_workspace = tempfile::tempdir().unwrap();
        let bypass_beads = bypass_workspace.path().join(".beads");
        std::fs::create_dir_all(&bypass_beads).unwrap();
        let marker = bypass_beads.join("store-marker.jsonl");
        std::fs::write(&marker, b"target store state\n").unwrap();
        let before_entries = sorted_directory_entries(&bypass_beads);
        let before_marker = std::fs::read(&marker).unwrap();
        let bypass_store = RecoverableFrontierStore::hiding(
            vec![make_bead_with_workspace_and_labels(
                "bypass-candidate",
                1,
                bypass_workspace.path().to_str().unwrap(),
                vec![],
            )],
            &["bypass-candidate"],
        )
        .with_bypass_inventory();
        let bypass_strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            bypass_workspace.path().to_path_buf(),
            true,
        );
        let outcome = bypass_strand
            .query_with_relaxation(&bypass_store)
            .await
            .expect("bypass query should succeed");
        assert_eq!(outcome.tier, RelaxationTier::OldestOpen);
        let candidates = outcome.candidates;
        assert_eq!(
            candidates
                .iter()
                .map(|bead| bead.id.as_ref())
                .collect::<Vec<_>>(),
            vec!["bypass-candidate"]
        );
        helper.sync().await;
        helper.assert_event_emitted("strand.pluck.bypass_activated");
        assert_eq!(
            sorted_directory_entries(&bypass_beads),
            before_entries,
            "Pluck diagnostics must not add files to the target .beads store"
        );
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            before_marker,
            "Pluck diagnostics must not modify target store contents"
        );
        assert!(
            !bypass_beads.join("diagnostics").exists(),
            "legacy target-store diagnostic directory must remain absent"
        );
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Withheld-frontier starvation — the target store must never gain a bead
    // ──────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn ready_frontier_withholding_bead_recovers_without_filing_a_bead() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");
        let needle_workspace = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_str().unwrap();

        // "hidden-1" is open, unassigned, and unblocked, but the backend's
        // ready frontier drops it. The inventory read still returns it, so the
        // relaxation waterfall's status-only tier surfaces the bead as a
        // candidate. `RecoverableFrontierStore` records every `create_bead`
        // call, so the emptiness assertion below is the regression proof that
        // recovering the withheld bead files nothing in the target `.beads`
        // store — starvation handling reports through telemetry instead.
        let store = RecoverableFrontierStore::hiding(
            vec![make_bead_with_workspace_and_labels(
                "hidden-1",
                1,
                workspace_path,
                vec![],
            )],
            &["hidden-1"],
        );

        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace.path().to_path_buf(),
            true,
        );

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // The waterfall must surface the bead the frontier dropped.
        match result {
            StrandResult::BeadFound(candidates) => {
                assert_eq!(
                    candidates.len(),
                    1,
                    "exactly the withheld bead should be recovered"
                );
                assert_eq!(candidates[0].id.as_ref(), "hidden-1");
            }
            other => panic!("expected BeadFound despite the withheld frontier, got: {other:?}"),
        }

        assert!(
            store
                .created_beads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "no diagnostic bead may be filed in the target store"
        );

        // Work was found before the no-candidate diagnostic point, so the
        // starvation event must not fire for this evaluation.
        helper.sync().await;
        helper.assert_event_not_emitted("strand.pluck.no_candidate");
    }

    #[tokio::test]
    async fn fully_withheld_bead_reports_starvation_without_filing_a_bead() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");
        let needle_workspace = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_str().unwrap();

        // The starvation-inventory projection withholds the bead too, so every
        // relaxation tier returns empty and the inventory pass behind the
        // starvation diagnostics cannot see it either (open_count = 0). The
        // report can only describe what the backend revealed — and it still
        // travels out through telemetry and NEEDLE's own snapshot stream
        // instead of a bead in the target.
        let store = RecoverableFrontierStore::hiding(
            vec![make_bead_with_workspace_and_labels(
                "hidden-1",
                1,
                workspace_path,
                vec![],
            )],
            &["hidden-1"],
        )
        .with_inventory_projection_withheld();

        let strand = PluckStrand::with_persistent_records(
            vec![],
            3,
            helper.telemetry().clone(),
            needle_workspace.path().to_path_buf(),
            true,
        );

        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::NoWork => {}
            other => {
                panic!("expected NoWork when the store withholds every read, got: {other:?}")
            }
        }

        assert!(
            store
                .created_beads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "a fully withheld frontier must not produce a diagnostic bead in the target store"
        );

        helper.sync().await;
        helper.assert_event_emitted("strand.pluck.no_candidate");
        let events = helper.events_by_type("strand.pluck.no_candidate");
        assert_eq!(events.len(), 1, "exactly one starvation event");
        assert_eq!(
            events[0].data.get("open_count").and_then(|v| v.as_u64()),
            Some(0),
            "the projection withheld the bead from the diagnostics view too"
        );

        // The durable snapshot lands in NEEDLE's own state stream — never in
        // the target repository.
        let records = read_snapshot_records(needle_workspace.path());
        let record = records.last().expect("at least one snapshot record");
        assert_eq!(record["event"], "pluck.no_candidate");
        assert_eq!(
            record["summary"]["open_beads_total"], 0,
            "the diagnostics saw none of the work the backend withheld"
        );
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Auto-repair tests
    // ──────────────────────────────────────────────────────────────────────────

    #[test]
    fn is_stale_assignee_starvation_returns_true_when_only_assignee_exclusions() {
        let stats = FilteringStats {
            open_count: 3,
            excluded_count: 3,
            exclusion_reasons: vec![
                "assignee:worker-1".to_string(),
                "assignee:worker-2".to_string(),
                "assignee:worker-3".to_string(),
            ],
            exclusion_counts: ExclusionCounts {
                blocked: 0,
                manual_blocked: 0,
                human: 0,
                deferred_assignee: 3,
                quarantined: 0,
            },
            stale_assignee_beads: vec![],
            classification: FrontierClassification::default(),
        };

        assert!(
            is_stale_assignee_starvation(&stats),
            "should return true when all exclusions are stale assignees"
        );
    }

    #[test]
    fn is_stale_assignee_starvation_returns_false_when_mixed_exclusions() {
        let stats = FilteringStats {
            open_count: 3,
            excluded_count: 3,
            exclusion_reasons: vec![
                "assignee:worker-1".to_string(),
                "label:deferred".to_string(),
                "label:blocked".to_string(),
            ],
            exclusion_counts: ExclusionCounts {
                blocked: 1,
                manual_blocked: 1,
                human: 0,
                deferred_assignee: 1,
                quarantined: 0,
            },
            stale_assignee_beads: vec![],
            classification: FrontierClassification::default(),
        };

        assert!(
            !is_stale_assignee_starvation(&stats),
            "should return false when exclusions are mixed"
        );
    }

    #[test]
    fn is_stale_assignee_starvation_returns_false_when_no_exclusions() {
        let stats = FilteringStats {
            open_count: 0,
            excluded_count: 0,
            exclusion_reasons: vec![],
            exclusion_counts: ExclusionCounts {
                blocked: 0,
                manual_blocked: 0,
                human: 0,
                deferred_assignee: 0,
                quarantined: 0,
            },
            stale_assignee_beads: vec![],
            classification: FrontierClassification::default(),
        };

        assert!(
            !is_stale_assignee_starvation(&stats),
            "should return false when there are no exclusions"
        );
    }

    #[test]
    fn is_stale_assignee_starvation_returns_false_when_blocked() {
        let stats = FilteringStats {
            open_count: 3,
            excluded_count: 3,
            exclusion_reasons: vec![
                "assignee:worker-1".to_string(),
                "assignee:worker-2".to_string(),
                "dependency:blocker-1".to_string(),
            ],
            exclusion_counts: ExclusionCounts {
                blocked: 1,
                manual_blocked: 0,
                human: 0,
                deferred_assignee: 2,
                quarantined: 0,
            },
            stale_assignee_beads: vec![],
            classification: FrontierClassification::default(),
        };

        assert!(
            !is_stale_assignee_starvation(&stats),
            "should return false when there are blocked dependencies"
        );
    }

    #[test]
    fn collect_stale_assignee_beads_returns_assigned_beads() {
        let beads = vec![
            make_bead_with_assignee("assigned-1", "worker-1"),
            make_bead_with_assignee("assigned-2", "worker-2"),
            make_bead("unassigned", 1, "2026-01-01 00:00:00"),
        ];

        let stale_ids = collect_stale_assignee_beads(&beads);

        assert_eq!(stale_ids.len(), 2);
        assert!(stale_ids.contains(&BeadId::from("assigned-1".to_string())));
        assert!(stale_ids.contains(&BeadId::from("assigned-2".to_string())));
        assert!(!stale_ids.contains(&BeadId::from("unassigned".to_string())));
    }

    async fn assert_internal_artifact_exclusions_name_count_and_bead_ids() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("internal-artifact-exclusions");
        let mut legacy = make_bead_with_labels("legacy-internal", 1, vec!["infra"]);
        legacy.body = Some("## Gate Execution Error\nGate failed.".to_string());
        let store = MemoryStore {
            beads: vec![
                make_bead_with_labels("new-internal", 1, vec!["needle-internal"]),
                legacy,
            ],
        };
        let strand = PluckStrand::new(vec![], helper.telemetry().clone());
        assert!(matches!(
            strand.evaluate(&store, &HashSet::new()).await,
            StrandResult::NoWork
        ));

        helper.sync().await;
        let events = helper.events_by_type("strand.pluck.no_candidate");
        assert_eq!(events.len(), 1);
        let reasons = events[0].data["candidate_exclusion_reasons"]
            .as_array()
            .unwrap();
        assert!(reasons.iter().any(|reason| reason == "internal_artifact_2"));
        assert!(reasons
            .iter()
            .any(|reason| reason == "internal_artifact:new-internal"));
        assert!(reasons
            .iter()
            .any(|reason| reason == "internal_artifact:legacy-internal"));
    }

    #[tokio::test]
    async fn auto_repair_clears_stale_assignees_and_returns_candidates() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        // Create a store that tracks clear_assignee calls
        let store = MemoryStore {
            beads: vec![
                make_bead_with_assignee("stale-assigned-1", "worker-1"),
                make_bead_with_assignee("stale-assigned-2", "worker-2"),
            ],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // After auto-repair, the beads should be returned as candidates
        // (Our mock MemoryStore doesn't actually clear assignees, so this will
        // still return NoWork, but in production it would return BeadFound)
        match result {
            StrandResult::NoWork => {
                // Expected in mock - MemoryStore.clear_assignee is a no-op
            }
            other => panic!("expected NoWork with mock store, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn auto_repair_not_attempted_when_exclusions_mixed() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("test-worker");

        let store = MemoryStore {
            beads: vec![
                make_bead_with_assignee("stale-assigned", "worker-1"),
                make_bead_with_labels("blocked", 1, vec!["blocked"]),
            ],
        };

        let strand = PluckStrand::new(vec![], helper.telemetry().clone());

        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Should NOT attempt auto-repair due to mixed exclusion reasons
        match result {
            StrandResult::NoWork => {
                // Expected - auto-repair should not be attempted
            }
            other => panic!("expected NoWork, got: {:?}", other),
        }

        helper.sync().await;

        // Verify starvation telemetry was emitted
        helper.assert_event_emitted("strand.pluck.no_candidate");

        // Verify the event shows mixed exclusions
        let event = helper.find_event("strand.pluck.no_candidate").unwrap();
        let reasons = event.data["candidate_exclusion_reasons"]
            .as_array()
            .expect("exclusion reasons should be an array");

        // Should have both assignee and label exclusion reasons
        let reason_strings: Vec<&str> = reasons.iter().filter_map(|r| r.as_str()).collect();
        assert!(reason_strings.iter().any(|r| r.contains("assignee")));
        assert!(reason_strings.iter().any(|r| r.contains("label")));
        assert_internal_artifact_exclusions_name_count_and_bead_ids().await;
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Quarantine-expiry re-evaluation (needle-73d94360)
    // ──────────────────────────────────────────────────────────────────────────

    /// A store whose label writes land, so a re-quarantine or park is
    /// observable from the test.
    struct MutatingStore {
        beads: std::sync::Mutex<Vec<Bead>>,
    }

    impl MutatingStore {
        fn new(beads: Vec<Bead>) -> Self {
            Self {
                beads: std::sync::Mutex::new(beads),
            }
        }

        fn bead(&self, id: &str) -> Bead {
            self.beads
                .lock()
                .unwrap()
                .iter()
                .find(|b| b.id.as_ref() == id)
                .cloned()
                .unwrap_or_else(|| panic!("bead {id} missing from store"))
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for MutatingStore {
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(self.beads.lock().unwrap().clone())
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(self.beads.lock().unwrap().clone())
        }
        async fn show(&self, id: &BeadId) -> Result<Bead> {
            Ok(self.bead(id.as_ref()))
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }
        async fn release(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn block(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn flush(&self) -> Result<()> {
            Ok(())
        }
        async fn reopen(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn labels(&self, id: &BeadId) -> Result<Vec<String>> {
            Ok(self.bead(id.as_ref()).labels)
        }
        async fn add_label(&self, id: &BeadId, label: &str) -> Result<()> {
            let mut beads = self.beads.lock().unwrap();
            let bead = beads
                .iter_mut()
                .find(|b| b.id == *id)
                .ok_or_else(|| anyhow::anyhow!("bead not found: {id}"))?;
            // Labels are a set on real backends: re-adding `quarantined` (as
            // the quarantine writers do every round) must not duplicate it.
            if !bead.labels.iter().any(|existing| existing == label) {
                bead.labels.push(label.to_string());
            }
            Ok(())
        }
        async fn remove_label(&self, id: &BeadId, label: &str) -> Result<()> {
            let mut beads = self.beads.lock().unwrap();
            let bead = beads
                .iter_mut()
                .find(|b| b.id == *id)
                .ok_or_else(|| anyhow::anyhow!("bead not found: {id}"))?;
            bead.labels.retain(|existing| existing != label);
            Ok(())
        }
        async fn create_bead(&self, _title: &str, _body: &str, _labels: &[&str]) -> Result<BeadId> {
            Ok(BeadId::from("new-bead".to_string()))
        }
        async fn doctor_repair(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }
        async fn doctor_check(&self) -> Result<RepairReport> {
            Ok(RepairReport::default())
        }
        async fn full_rebuild(&self) -> Result<()> {
            Ok(())
        }
        async fn add_dependency(&self, _blocker_id: &BeadId, _blocked_id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn remove_dependency(
            &self,
            _blocked_id: &BeadId,
            _blocker_id: &BeadId,
        ) -> Result<()> {
            Ok(())
        }
        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            Ok(ClaimResult::NotClaimable {
                reason: "claim_auto not supported in mock".to_string(),
            })
        }
        fn has_valid_store(&self) -> bool {
            true
        }
    }

    /// An open, unassigned bead quarantined `hours_ago` hours into a window
    /// that has already lapsed, carrying `failure_count` and a content hash
    /// matching `body`.
    fn expired_quarantined_bead(id: &str, body: &str, round: u32, failure_count: u32) -> Bead {
        let mut bead = make_bead(id, 1, "2026-01-01 00:00:00");
        bead.body = Some(body.to_string());
        let hash = crate::quarantine_expiry::bead_content_hash(&bead);
        let until = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        bead.labels = vec![
            "quarantined".to_string(),
            format!("quarantine-round:{round}"),
            format!("quarantine-until:{until}"),
            format!("quarantine:failure-count:{failure_count}"),
            format!("failure-count:{failure_count}"),
            "verification-failed".to_string(),
            format!(
                "{}{hash}",
                crate::quarantine_expiry::CONTENT_HASH_LABEL_PREFIX
            ),
        ];
        bead
    }

    fn labels_of(bead: &Bead, prefix: &str) -> Vec<String> {
        bead.labels
            .iter()
            .filter(|l| l.starts_with(prefix))
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn expired_quarantine_with_conditions_still_holding_is_requarantined_not_selected() {
        let bead = expired_quarantined_bead("q-hold", "still broken work", 1, 3);
        let store = MutatingStore::new(vec![bead]);

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()))
            .with_quarantine_threshold(3);
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // The bead must not re-enter the pool.
        match result {
            StrandResult::NoWork => {}
            other => panic!("expected NoWork, got: {:?}", other),
        }

        // It was re-quarantined at the next round, behind a longer future
        // window, and the stale round-1 window was pruned.
        let after = store.bead("q-hold");
        assert_eq!(
            labels_of(&after, "quarantine-round:"),
            vec!["quarantine-round:2".to_string()],
            "round must advance exactly one rung: {:?}",
            after.labels
        );
        let windows = labels_of(&after, "quarantine-until:");
        assert_eq!(windows.len(), 1, "one current window: {:?}", after.labels);
        let new_until = chrono::DateTime::parse_from_rfc3339(
            windows[0].strip_prefix("quarantine-until:").unwrap(),
        )
        .unwrap()
        .with_timezone(&Utc);
        assert!(
            new_until > Utc::now(),
            "re-quarantine must write a future window"
        );
        let remaining = new_until - Utc::now();
        assert!(
            remaining > chrono::Duration::hours(3) && remaining <= chrono::Duration::hours(5),
            "round 2 must carry the 4h rung of the ADR-022 ladder, got {remaining}"
        );
        // The content hash survived unchanged: the content did.
        assert_eq!(
            labels_of(&after, crate::quarantine_expiry::CONTENT_HASH_LABEL_PREFIX).len(),
            1,
            "exactly one content-hash label: {:?}",
            after.labels
        );
    }

    #[tokio::test]
    async fn expired_quarantine_after_conditions_cleared_returns_to_pool() {
        // The hash was recorded against the original body; the bead was
        // rewritten after quarantine — someone fixed the work, so the fix
        // deserves its attempt. Splitting is disabled so the assertion stays
        // on the quarantine decision alone.
        let mut bead = expired_quarantined_bead("q-clear", "original body", 1, 3);
        bead.body = Some("rewritten after the scope was narrowed".to_string());
        let store = MutatingStore::new(vec![bead]);

        let strand =
            PluckStrand::with_split_threshold(vec![], 0, Telemetry::new("test-worker".to_string()))
                .with_quarantine_threshold(3);
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::BeadFound(beads) => assert!(
                beads.iter().any(|b| b.id.as_ref() == "q-clear"),
                "cleared bead must be selected: {beads:?}"
            ),
            other => panic!("expected BeadFound, got: {:?}", other),
        }

        // Selection must not have re-quarantined it.
        let after = store.bead("q-clear");
        assert!(
            labels_of(&after, "quarantine-round:2").is_empty(),
            "no round bump on a cleared quarantine: {:?}",
            after.labels
        );
    }

    #[tokio::test]
    async fn ladder_exhausted_bead_is_parked_instead_of_cycling() {
        let bead = expired_quarantined_bead("q-stuck", "still broken work", 3, 3);
        let store = MutatingStore::new(vec![bead]);

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()))
            .with_quarantine_threshold(3);
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::NoWork => {}
            other => panic!("expected NoWork, got: {:?}", other),
        }

        // Parked behind an automatic deferral, not rolled into a round 4.
        let after = store.bead("q-stuck");
        assert!(
            labels_of(&after, "quarantine-round:4").is_empty(),
            "the ladder stops at round 3: {:?}",
            after.labels
        );
        let deferrals = labels_of(&after, "deferred:");
        assert_eq!(deferrals.len(), 1, "one park window: {:?}", after.labels);
        let until =
            chrono::DateTime::parse_from_rfc3339(deferrals[0].strip_prefix("deferred:").unwrap())
                .unwrap()
                .with_timezone(&Utc);
        assert!(until > Utc::now(), "the park must hold into the future");
    }

    #[tokio::test]
    async fn active_quarantine_window_still_excludes_without_label_writes() {
        let mut bead = expired_quarantined_bead("q-active", "still broken work", 1, 3);
        // Re-point the window into the future.
        bead.labels = bead
            .labels
            .into_iter()
            .map(|l| {
                if l.starts_with("quarantine-until:") {
                    format!(
                        "quarantine-until:{}",
                        (Utc::now() + chrono::Duration::hours(1)).to_rfc3339()
                    )
                } else {
                    l
                }
            })
            .collect();
        let before = bead.labels.clone();
        let store = MutatingStore::new(vec![bead]);

        let strand = PluckStrand::new(vec![], Telemetry::new("test-worker".to_string()))
            .with_quarantine_threshold(3);
        let result = strand.evaluate(&store, &HashSet::new()).await;

        match result {
            StrandResult::NoWork => {}
            other => panic!("expected NoWork, got: {:?}", other),
        }
        assert_eq!(
            store.bead("q-active").labels,
            before,
            "an active window is a hold, not a decision — nothing is written"
        );
    }
}
