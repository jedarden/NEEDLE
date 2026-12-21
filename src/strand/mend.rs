//! Mend strand: maintenance and self-healing.
//!
//! Strand 2 in the waterfall. Runs after Pluck finds no work. Cleans up
//! stale claims, orphaned locks, broken dependency links, and database
//! corruption. If any cleanup is performed, returns `WorkCreated` so the
//! waterfall restarts from Pluck (released beads may now be claimable).
//!
//! Depends on: `bead_store`, `config`, `health`, `peer`, `registry`,
//!             `telemetry`, `types`, `trace`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::bead_store::{BeadStore, RecoveryReleaseOutcome};
use crate::config::{LimitsConfig, MendConfig};
use crate::health::{
    BeadExecution, ExecutorLookup, HealthMonitor, HeartbeatClaimIdentity, HeartbeatData,
};
use crate::learning::LearningsFile;
use crate::peer::PeerMonitor;
use crate::registry::{is_pid_alive, Registry, WorkerEntry};
use crate::telemetry::{EventKind, Telemetry};
use crate::trace::{cleanup_traces_with_live_workers, TraceCleanupOptions};
use crate::types::{Bead, BeadId, BeadStatus, ClaimStatus, StrandError, StrandResult};

// ──────────────────────────────────────────────────────────────────────────────
// Store-scoped orphan cleanup (shared between Mend and Explore)
// ──────────────────────────────────────────────────────────────────────────────

/// Scan all in-progress beads in a store and apply the shared legacy recovery
/// policy. Mend uses its private exact-identity path; Explore remains on this
/// qualified-assignee projection until its own identity contract is enrolled.
/// A live heartbeat naming idle or other work is ambiguous and cannot release
/// a claim through this projection; only positive process-death evidence can.
///
/// This is a store-scoped function for Explore's remote workspace recovery.
/// Mend uses its private exact-identity gate below.
///
/// # Arguments
/// * `store` - The bead store to scan (can be home or remote)
/// * `registry` - Worker registry for live worker lookup
/// * `telemetry` - Telemetry emitter for claim ownership and release events
/// * `claim_ttl` - Optional claim TTL, carried as a diagnostic on unknown-
///   ownership telemetry (never itself permission to release)
/// * `heartbeat_ttl` - Maximum heartbeat age that can prove a claim is active
///
/// # Returns
/// * `Ok(u32)` - Number of claims released on confirmed evidence
/// * `Err(anyhow::Error)` - Store read failure
pub async fn cleanup_orphaned_in_progress(
    store: &dyn BeadStore,
    registry: &Registry,
    telemetry: &Telemetry,
    claim_ttl: Option<Duration>,
    heartbeat_ttl: Duration,
) -> Result<u32> {
    let heartbeat_dir = registry
        .path()
        .parent()
        .map(|state| state.join("heartbeats"));
    cleanup_in_progress(
        store,
        registry,
        telemetry,
        claim_ttl,
        heartbeat_dir.as_deref(),
        heartbeat_ttl,
        ClaimCleanupPolicy::SharedLegacy,
    )
    .await
}

/// Identify beads that are stale due to assignee overlap.
///
/// For each assignee with multiple in_progress beads, only the bead with the
/// most recent `updated_at` timestamp is considered valid. All older beads
/// for that assignee are considered stale and should be reaped, regardless of
/// the worker's liveness or claim age threshold.
///
/// This catches dispatch leaks where a worker ends up with multiple simultaneous
/// claims on different beads, even if the worker is still alive.
///
/// This is a pure predicate over store state. Since needle-26205003 it is no
/// longer Mend's release authority: timestamp order is not ownership
/// evidence, so `cleanup_in_progress` releases a claim only on the
/// heartbeat-confirmed verdicts of [`classify_claim_identity`].
///
/// # Arguments
/// * `all_beads` - All beads from the store (will be filtered for InProgress status)
///
/// # Returns
/// A `HashSet<BeadId>` containing the IDs of all beads that are stale due to
/// assignee overlap (i.e., they are NOT the newest bead for their assignee).
pub fn get_stale_by_assignee_overlap(all_beads: &[Bead]) -> HashSet<BeadId> {
    get_stale_by_assignee_overlap_with_active(all_beads, &HashMap::new())
}

/// Identify superseded claims while preserving the claim a live worker's
/// heartbeat says it is actually executing. The heartbeat wins over timestamp
/// order because a leaked claim can be newer than the real long-running one.
fn get_stale_by_assignee_overlap_with_active(
    all_beads: &[Bead],
    worker_current_beads: &HashMap<String, Option<BeadId>>,
) -> HashSet<BeadId> {
    use std::collections::{HashMap, HashSet};

    // Step 1: For each assignee, find the newest (most recently updated) bead
    let mut keeper_by_assignee: HashMap<String, (DateTime<Utc>, BeadId)> = HashMap::new();
    for bead in all_beads {
        if bead.status != BeadStatus::InProgress {
            continue;
        }
        let assignee = match &bead.assignee {
            Some(a) if !a.is_empty() => a,
            _ => continue,
        };
        let entry = keeper_by_assignee
            .entry(assignee.clone())
            .or_insert((bead.updated_at, bead.id.clone()));
        // Use the newest bead as the fallback. Break timestamp ties by ID so
        // duplicate claims with equal backend timestamps still have one keeper.
        if bead.updated_at > entry.0
            || (bead.updated_at == entry.0 && bead.id.as_ref() > entry.1.as_ref())
        {
            *entry = (bead.updated_at, bead.id.clone());
        }
    }

    // Exact live-heartbeat evidence is stronger than recency. Only accept the
    // heartbeat's bead when it is present in this store and assigned to the
    // same worker; a cross-workspace heartbeat must not protect an unrelated ID.
    for (assignee, current_bead) in worker_current_beads {
        let Some(current_bead) = current_bead else {
            continue;
        };
        if let Some(active) = all_beads.iter().find(|bead| {
            bead.status == BeadStatus::InProgress
                && bead.assignee.as_deref() == Some(assignee.as_str())
                && bead.id == *current_bead
        }) {
            keeper_by_assignee.insert(assignee.clone(), (active.updated_at, active.id.clone()));
        }
    }

    // Step 2: Mark all beads that are NOT the newest for their assignee as stale
    let mut stale_by_overlap: HashSet<BeadId> = HashSet::new();
    for bead in all_beads {
        if bead.status != BeadStatus::InProgress {
            continue;
        }
        let assignee = match &bead.assignee {
            Some(a) if !a.is_empty() => a,
            _ => continue,
        };

        // Check if this bead is the newest for its assignee
        if let Some((_keeper_updated, keeper_bead_id)) = keeper_by_assignee.get(assignee) {
            if bead.id != *keeper_bead_id {
                stale_by_overlap.insert(bead.id.clone());
            }
        }
    }

    stale_by_overlap
}

// ──────────────────────────────────────────────────────────────────────────────
// Claim-ownership evidence classification (needle-26205003)
// ──────────────────────────────────────────────────────────────────────────────

/// How far a heartbeat timestamp may sit in the future before it is treated as
/// clock-skewed rather than trusted as fresh evidence (seconds).
///
/// A heartbeat written moments ago can carry a timestamp slightly ahead of the
/// reader's clock (read/write race, a small clock step). Beyond this tolerance
/// the heartbeat can no longer be ordered against the claim at all — it
/// neither proves the claim current nor superseded — so it classifies as
/// unknown instead of fresh.
const MAX_HEARTBEAT_CLOCK_SKEW_SECS: i64 = 60;

/// What the worker registry says about one claim assignee, pre-resolved.
///
/// Only a registry entry whose PID was positively verified dead is release
/// evidence. An absent entry is absence of evidence: the registry is a
/// projection that lags registration and is itself cleaned of dead workers,
/// so "unregistered" must not masquerade as "dead".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistryLiveness {
    /// The registry read itself failed — no registry verdict is possible.
    Unread,
    /// The assignee has no registry entry.
    Unregistered,
    /// Registered, and the registered PID no longer exists.
    RegisteredDead,
    /// Registered, and the registered PID is alive.
    RegisteredAlive,
}

impl RegistryLiveness {
    fn as_str(self) -> &'static str {
        match self {
            RegistryLiveness::Unread => "registry_unread",
            RegistryLiveness::Unregistered => "unregistered",
            RegistryLiveness::RegisteredDead => "registry_pid_dead",
            RegistryLiveness::RegisteredAlive => "registered_alive",
        }
    }
}

/// Why a heartbeat could not decide ownership of a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndeterminedHeartbeat {
    /// The heartbeat lookup itself failed or no heartbeat directory exists.
    LookupUnavailable,
    /// No heartbeat file exists for the assignee.
    Missing,
    /// A heartbeat file exists but could not be read or parsed.
    Unparseable,
    /// The heartbeat parsed but is older than the configured TTL.
    Stale,
    /// The heartbeat timestamp sits in the future beyond the skew tolerance.
    ClockSkewed,
    /// The heartbeat exists and is fresh, but its exact claim identity is
    /// missing, inconsistent, or belongs to an unbound worker session.
    ClaimIdentityUnknown,
    /// The live bead-rs snapshot could not be read or lacks fencing fields.
    ClaimSnapshotUnknown,
}

impl UndeterminedHeartbeat {
    fn as_str(self) -> &'static str {
        match self {
            UndeterminedHeartbeat::LookupUnavailable => "heartbeat_lookup_unavailable",
            UndeterminedHeartbeat::Missing => "heartbeat_missing",
            UndeterminedHeartbeat::Unparseable => "heartbeat_unparseable",
            UndeterminedHeartbeat::Stale => "heartbeat_stale",
            UndeterminedHeartbeat::ClockSkewed => "heartbeat_clock_skewed",
            UndeterminedHeartbeat::ClaimIdentityUnknown => "claim_identity_unknown",
            UndeterminedHeartbeat::ClaimSnapshotUnknown => "claim_snapshot_unknown",
        }
    }
}

/// Full heartbeat lookup used by Mend. `ExecutorLookup` intentionally projects
/// only current_bead; recovery needs the credential-free claim identity too.
#[derive(Debug, Clone)]
enum ClaimHeartbeatLookup {
    Unavailable,
    Missing,
    Unparseable,
    Present(Box<HeartbeatData>),
}

/// Which positive signal proved the process behind a claim is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadProcessEvidence {
    /// The PID recorded in the assignee's heartbeat no longer exists.
    HeartbeatPid,
    /// The PID in the assignee's registry entry no longer exists.
    RegistryPid,
}

/// Original ownership projection retained for Explore's shared cleanup
/// wrapper. Mend uses the stricter full-identity policy below.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaimOwnership {
    ConfirmedCurrent,
    ConfirmedDead {
        evidence: DeadProcessEvidence,
    },
    Unknown {
        heartbeat: UndeterminedHeartbeat,
        registry: RegistryLiveness,
    },
}

fn classify_claim_ownership(
    bead_id: &BeadId,
    heartbeat: Option<&ExecutorLookup>,
    registry: RegistryLiveness,
    now: DateTime<Utc>,
) -> ClaimOwnership {
    let unknown_or_registry_dead = |reason| {
        if registry == RegistryLiveness::RegisteredDead {
            ClaimOwnership::ConfirmedDead {
                evidence: DeadProcessEvidence::RegistryPid,
            }
        } else {
            ClaimOwnership::Unknown {
                heartbeat: reason,
                registry,
            }
        }
    };
    let Some(heartbeat) = heartbeat else {
        return unknown_or_registry_dead(UndeterminedHeartbeat::LookupUnavailable);
    };
    match heartbeat {
        ExecutorLookup::Missing => unknown_or_registry_dead(UndeterminedHeartbeat::Missing),
        ExecutorLookup::Unparseable => unknown_or_registry_dead(UndeterminedHeartbeat::Unparseable),
        ExecutorLookup::Present(execution) if !execution.pid_alive => {
            ClaimOwnership::ConfirmedDead {
                evidence: DeadProcessEvidence::HeartbeatPid,
            }
        }
        ExecutorLookup::Present(execution)
            if execution.last_heartbeat
                > now + chrono::Duration::seconds(MAX_HEARTBEAT_CLOCK_SKEW_SECS) =>
        {
            ClaimOwnership::Unknown {
                heartbeat: UndeterminedHeartbeat::ClockSkewed,
                registry,
            }
        }
        ExecutorLookup::Present(execution) if !execution.heartbeat_fresh => {
            ClaimOwnership::Unknown {
                heartbeat: UndeterminedHeartbeat::Stale,
                registry,
            }
        }
        ExecutorLookup::Present(execution) if execution.current_bead.as_ref() == Some(bead_id) => {
            ClaimOwnership::ConfirmedCurrent
        }
        // This heartbeat may predate the claim or belong to a reused worker
        // name. Without claim-bound session/attempt identity, idle or other
        // work cannot prove that the live worker relinquished this claim.
        ExecutorLookup::Present(_) => ClaimOwnership::Unknown {
            heartbeat: UndeterminedHeartbeat::ClaimIdentityUnknown,
            registry,
        },
    }
}

#[derive(Debug, Clone)]
enum ClaimCleanupPolicy {
    /// Existing behavior for Explore's shared public cleanup wrapper.
    SharedLegacy,
    /// Exact recovery gate used only by Mend.
    MendExact { workspace_identity: Option<String> },
}

impl ClaimCleanupPolicy {
    fn is_mend_exact(&self) -> bool {
        matches!(self, Self::MendExact { .. })
    }
}

impl DeadProcessEvidence {
    fn as_str(self) -> &'static str {
        match self {
            DeadProcessEvidence::HeartbeatPid => "heartbeat_pid_dead",
            DeadProcessEvidence::RegistryPid => "registry_pid_dead",
        }
    }
}

/// Classified evidence about who owns one in-progress claim (needle-26205003).
///
/// Mend may only release an in-progress claim on a *confirmed* verdict;
/// [`ClaimIdentityVerdict::Unknown`] must never mutate the claim. Claim age is
/// diagnostic input to the telemetry that accompanies these verdicts and is
/// never allowed to promote an Unknown into a release.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaimIdentityVerdict {
    /// A fresh heartbeat from the exact live claim epoch says the worker still
    /// owns this bead.
    Current,
    /// A fresh heartbeat from the same claim-bound session proves it moved to
    /// another active claim. This is deliberately unavailable when the store
    /// cannot bind a session to the old claim.
    #[allow(dead_code)] // Current BeadStore snapshots omit the old claim's session binding.
    Superseded { named: Option<BeadId> },
    /// Positive process evidence shows the process behind the claim is dead.
    Dead { evidence: DeadProcessEvidence },
    /// The exact claim identity carries the expiry returned by the backend's
    /// verified fenced handle, and the live snapshot still has that epoch.
    Expired,
    /// A legacy claim has a revision but no claim epoch (and therefore no
    /// lease either). No live same-workspace heartbeat advertises the bead as
    /// current work, and the claim is older than Mend's configured TTL, so
    /// revision-only recovery may release it.
    ExpiredWithoutEpoch,
    /// The live claim no longer matches the bead inventory or heartbeat claim.
    FencedConflict,
    /// Ownership could not be determined. The decisive reason is carried for
    /// telemetry; the claim must be left untouched.
    Unknown {
        heartbeat: UndeterminedHeartbeat,
        registry: RegistryLiveness,
    },
}

#[derive(Debug, Clone, Copy)]
struct ClaimIdentityContext {
    registry: RegistryLiveness,
    heartbeat_ttl: Duration,
    stale_by_claim_ttl: bool,
    now: DateTime<Utc>,
}

impl ClaimIdentityVerdict {
    fn telemetry_fields(&self, policy: &ClaimCleanupPolicy) -> (&'static str, &'static str) {
        match self {
            Self::Current => ("current", "heartbeat_matches_live_claim"),
            Self::Superseded { .. } if policy.is_mend_exact() => {
                ("superseded", "same_session_has_another_active_claim")
            }
            Self::Superseded { named: Some(_) } => {
                ("superseded", "fresh_heartbeat_names_other_claim")
            }
            Self::Superseded { named: None } => ("superseded", "fresh_heartbeat_reports_idle"),
            Self::Dead { evidence } => ("dead", evidence.as_str()),
            Self::Expired => ("expired", "exact_claim_lease_expired"),
            Self::ExpiredWithoutEpoch => ("expired_without_epoch", "legacy_claim_ttl_expired"),
            Self::FencedConflict => ("fenced_conflict", "live_claim_no_longer_matches_inventory"),
            Self::Unknown { heartbeat, .. } => ("unknown", heartbeat.as_str()),
        }
    }
}

/// Canonical workspace identity used by claim handles. A path we cannot
/// canonicalize is not an identity and therefore cannot authorize recovery.
fn canonical_workspace_identity(workspace: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};

    if workspace.as_os_str().is_empty() {
        return None;
    }
    let canonical = std::fs::canonicalize(workspace).ok()?;
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    Some(format!("sha256:{digest:x}"))
}

/// The fields that make up an exact Mend claim identity. These newtypes keep
/// values from different identity domains from being accidentally compared or
/// substituted for one another.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MendClaimIdentity {
    workspace: CanonicalWorkspaceIdentity,
    bead_id: BeadId,
    assignee: QualifiedAssignee,
    worker_session: WorkerSessionId,
    attempt: ClaimAttemptId,
    claim_epoch: ClaimEpoch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CanonicalWorkspaceIdentity(String);

#[derive(Debug, Clone, PartialEq, Eq)]
struct QualifiedAssignee(String);

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerSessionId(String);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaimAttemptId(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClaimEpoch(u64);

/// A missing or mismatched field is intentionally different from an exact
/// identity. Callers must leave the claim untouched for either non-exact case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimIdentityField {
    Identity,
    Workspace,
    BeadId,
    QualifiedAssignee,
    WorkerSession,
    Attempt,
    ClaimEpoch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaimIdentityCorrelation {
    Exact(MendClaimIdentity),
    Missing(ClaimIdentityField),
    Mismatched(ClaimIdentityField),
}

/// Correlate a fresh heartbeat's claim identity with the live bead snapshot.
/// `session` on HeartbeatData is a reusable worker name, so it is never used
/// as a substitute for the unique claim-bound worker session ID.
fn correlate_mend_claim_identity(
    bead: &Bead,
    heartbeat: &HeartbeatData,
    live_claim: &ClaimStatus,
    store_workspace_identity: Option<&str>,
) -> ClaimIdentityCorrelation {
    use ClaimIdentityCorrelation::{Exact, Mismatched, Missing};
    use ClaimIdentityField as Field;

    let Some(identity) = heartbeat.claim_identity.as_ref() else {
        return Missing(Field::Identity);
    };

    let Some(expected_workspace) =
        store_workspace_identity.filter(|value| !value.trim().is_empty())
    else {
        return Missing(Field::Workspace);
    };
    let Some(workspace) = canonical_workspace_identity(&heartbeat.workspace) else {
        return Missing(Field::Workspace);
    };
    if identity.workspace_identity.trim().is_empty() {
        return Missing(Field::Workspace);
    }

    let Some(current_bead) = heartbeat.current_bead.as_ref() else {
        return Missing(Field::BeadId);
    };
    let Some(expected_assignee) = bead
        .assignee
        .as_deref()
        .filter(|assignee| !assignee.trim().is_empty())
    else {
        return Missing(Field::QualifiedAssignee);
    };
    let Some(live_assignee) = live_claim
        .assignee
        .as_deref()
        .filter(|assignee| !assignee.trim().is_empty())
    else {
        return Missing(Field::QualifiedAssignee);
    };
    if heartbeat.qualified_id.trim().is_empty() || identity.assignee.trim().is_empty() {
        return Missing(Field::QualifiedAssignee);
    }
    if identity.worker_session_id.trim().is_empty() {
        return Missing(Field::WorkerSession);
    }
    if identity.attempt_id.trim().is_empty() {
        return Missing(Field::Attempt);
    }
    let Some(identity_epoch) = identity.claim_epoch else {
        return Missing(Field::ClaimEpoch);
    };

    let observed = MendClaimIdentity {
        workspace: CanonicalWorkspaceIdentity(identity.workspace_identity.clone()),
        bead_id: identity.bead_id.clone(),
        assignee: QualifiedAssignee(identity.assignee.clone()),
        worker_session: WorkerSessionId(identity.worker_session_id.clone()),
        attempt: ClaimAttemptId(identity.attempt_id.clone()),
        claim_epoch: ClaimEpoch(identity_epoch),
    };

    if workspace != expected_workspace || observed.workspace.0 != expected_workspace {
        return Mismatched(Field::Workspace);
    }
    if observed.bead_id != bead.id || current_bead != &observed.bead_id {
        return Mismatched(Field::BeadId);
    }
    if live_assignee != expected_assignee
        || heartbeat.qualified_id != expected_assignee
        || observed.assignee.0 != expected_assignee
    {
        return Mismatched(Field::QualifiedAssignee);
    }
    // The legacy session and qualified ID identify a reusable worker slot,
    // not one process incarnation. Reject them if copied into the unique
    // worker-session field.
    if observed.worker_session.0 == heartbeat.session
        || observed.worker_session.0 == heartbeat.qualified_id
    {
        return Mismatched(Field::WorkerSession);
    }
    if heartbeat.activity.as_ref().is_some_and(|activity| {
        activity.attempt_id != observed.attempt.0 || activity.bead_id != observed.bead_id
    }) {
        return Mismatched(Field::Attempt);
    }
    let Some(live_epoch) = live_claim.claim_epoch else {
        return Missing(Field::ClaimEpoch);
    };
    if observed.claim_epoch.0 != live_epoch {
        return Mismatched(Field::ClaimEpoch);
    }

    Exact(observed)
}

/// Read each requested full heartbeat once. The health helper is intentionally
/// a smaller projection, so this preserves identity while retaining the same
/// missing vs unreadable distinction Mend already relied on.
fn lookup_claim_heartbeats(
    heartbeat_dir: &Path,
    qualified_ids: &[String],
) -> HashMap<String, ClaimHeartbeatLookup> {
    let parsed = match HealthMonitor::read_all_heartbeats(heartbeat_dir) {
        Ok(heartbeats) => heartbeats,
        Err(error) => {
            tracing::warn!(
                path = %heartbeat_dir.display(),
                error = %error,
                "failed to read heartbeats for exact Mend claim identity"
            );
            return qualified_ids
                .iter()
                .cloned()
                .map(|id| (id, ClaimHeartbeatLookup::Unavailable))
                .collect();
        }
    };

    let mut by_id = HashMap::new();
    let mut duplicates = HashSet::new();
    for heartbeat in parsed {
        let id = heartbeat.qualified_id.clone();
        if by_id.insert(id.clone(), heartbeat).is_some() {
            duplicates.insert(id);
        }
    }

    qualified_ids
        .iter()
        .map(|id| {
            let lookup = if duplicates.contains(id) {
                ClaimHeartbeatLookup::Unparseable
            } else if let Some(heartbeat) = by_id.remove(id) {
                ClaimHeartbeatLookup::Present(Box::new(heartbeat))
            } else {
                let path = heartbeat_dir.join(format!("{id}.json"));
                match std::fs::metadata(path) {
                    Ok(_) => ClaimHeartbeatLookup::Unparseable,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        ClaimHeartbeatLookup::Missing
                    }
                    Err(_) => ClaimHeartbeatLookup::Unavailable,
                }
            };
            (id.clone(), lookup)
        })
        .collect()
}

/// Whether a live heartbeat from the claim's own workspace advertises `bead`
/// as its current work.
///
/// This positive advertisement is what holds an otherwise unrecoverable
/// legacy-unfenced claim open (see the gate in [`classify_claim_identity`]).
/// "Live" requires the heartbeat's process to exist and its timestamp to be
/// within the heartbeat TTL: a stale file written by a dead or silent process
/// is not current work. "Same workspace" compares the heartbeat's workspace
/// against the store's canonical identity — through the heartbeat's own
/// canonical path or, when present, the claim identity's recorded workspace
/// hash — so a cross-workspace heartbeat can never protect an unrelated bead
/// ID. When the store's workspace identity cannot be established, the
/// comparison cannot be made and the heartbeat does not advertise.
fn live_heartbeat_advertises_bead(
    heartbeat: Option<&ClaimHeartbeatLookup>,
    bead: &Bead,
    store_workspace_identity: Option<&str>,
    heartbeat_ttl: Duration,
    now: DateTime<Utc>,
) -> bool {
    let Some(ClaimHeartbeatLookup::Present(heartbeat)) = heartbeat else {
        return false;
    };
    if !HealthMonitor::check_pid_alive(heartbeat.pid) {
        return false;
    }
    let age = now
        .signed_duration_since(heartbeat.last_heartbeat)
        .to_std()
        .unwrap_or(Duration::ZERO);
    if age > heartbeat_ttl {
        return false;
    }
    let names_bead = heartbeat.current_bead.as_ref() == Some(&bead.id)
        || heartbeat
            .claim_identity
            .as_ref()
            .is_some_and(|identity| identity.bead_id == bead.id);
    if !names_bead {
        return false;
    }
    let Some(expected) = store_workspace_identity else {
        return false;
    };
    canonical_workspace_identity(&heartbeat.workspace)
        .is_some_and(|workspace| workspace == expected)
        || heartbeat
            .claim_identity
            .as_ref()
            .is_some_and(|identity| identity.workspace_identity == expected)
}

fn classify_claim_identity(
    bead: &Bead,
    heartbeat: Option<&ClaimHeartbeatLookup>,
    live_claim: Option<&ClaimStatus>,
    store_workspace_identity: Option<&str>,
    context: ClaimIdentityContext,
) -> ClaimIdentityVerdict {
    let ClaimIdentityContext {
        registry,
        heartbeat_ttl,
        stale_by_claim_ttl,
        now,
    } = context;
    let unknown = |heartbeat| ClaimIdentityVerdict::Unknown {
        heartbeat,
        registry,
    };

    let Some(live_claim) = live_claim else {
        return unknown(UndeterminedHeartbeat::ClaimSnapshotUnknown);
    };
    if live_claim.status != BeadStatus::InProgress
        || live_claim.assignee.as_deref() != bead.assignee.as_deref()
    {
        return ClaimIdentityVerdict::FencedConflict;
    }
    let Some(_) = live_claim.revision else {
        // No observed revision means no compare-and-swap guard for the release
        // either, so revision-less snapshots stay undetermined regardless of
        // every other piece of evidence.
        return unknown(UndeterminedHeartbeat::ClaimSnapshotUnknown);
    };

    // Legacy-unfenced recovery (needle-f9a0dd86). A claim made before the
    // backend began fencing carries neither a claim epoch nor a lease, so it
    // can never expire through the exact-identity gate below; and because
    // every `--count 1` relaunch reuses the assignee name, positive process
    // death is never provable for it either. Such a claim is unrecoverable by
    // construction — 127 lab beads were held ~60 days this way. When the live
    // snapshot has that unfenced shape, the claim is older than Mend's claim
    // TTL, and no live same-workspace heartbeat advertises the bead as its
    // current work, the claim is dead by construction: classify it expired
    // and release it fenced on the observed revision, so a concurrent claim
    // or renewal wins the compare-and-swap. A claim that carries an epoch or
    // a lease keeps the exact gate, and a live advertising heartbeat wins.
    if live_claim.claim_epoch.is_none()
        && stale_by_claim_ttl
        && !live_heartbeat_advertises_bead(
            heartbeat,
            bead,
            store_workspace_identity,
            heartbeat_ttl,
            now,
        )
    {
        return ClaimIdentityVerdict::ExpiredWithoutEpoch;
    }

    let no_heartbeat_verdict = |reason| {
        if registry == RegistryLiveness::RegisteredDead {
            ClaimIdentityVerdict::Dead {
                evidence: DeadProcessEvidence::RegistryPid,
            }
        } else {
            unknown(reason)
        }
    };

    let heartbeat = match heartbeat {
        None | Some(ClaimHeartbeatLookup::Unavailable) => {
            return no_heartbeat_verdict(UndeterminedHeartbeat::LookupUnavailable);
        }
        Some(ClaimHeartbeatLookup::Missing) => {
            return no_heartbeat_verdict(UndeterminedHeartbeat::Missing);
        }
        Some(ClaimHeartbeatLookup::Unparseable) => {
            return no_heartbeat_verdict(UndeterminedHeartbeat::Unparseable);
        }
        Some(ClaimHeartbeatLookup::Present(heartbeat)) => heartbeat,
    };

    // A dead PID is positive evidence even when its last heartbeat or identity
    // is stale. A live-but-silent process, by contrast, remains unknown.
    if !HealthMonitor::check_pid_alive(heartbeat.pid) {
        return ClaimIdentityVerdict::Dead {
            evidence: DeadProcessEvidence::HeartbeatPid,
        };
    }
    if heartbeat.last_heartbeat > now + chrono::Duration::seconds(MAX_HEARTBEAT_CLOCK_SKEW_SECS) {
        return unknown(UndeterminedHeartbeat::ClockSkewed);
    }
    let age = now
        .signed_duration_since(heartbeat.last_heartbeat)
        .to_std()
        .unwrap_or(Duration::ZERO);
    if age > heartbeat_ttl {
        return unknown(UndeterminedHeartbeat::Stale);
    }

    let correlated_identity = match correlate_mend_claim_identity(
        bead,
        heartbeat,
        live_claim,
        store_workspace_identity,
    ) {
        ClaimIdentityCorrelation::Exact(identity) => identity,
        ClaimIdentityCorrelation::Missing(_) | ClaimIdentityCorrelation::Mismatched(_) => {
            return unknown(UndeterminedHeartbeat::ClaimIdentityUnknown);
        }
    };
    // The current claim is real, but the store does not persist the session or
    // attempt that made the old claim. A reused qualified name alone therefore
    // cannot prove supersession of another bead.
    if correlated_identity.bead_id != bead.id
        || Some(correlated_identity.claim_epoch.0) != live_claim.claim_epoch
    {
        return unknown(UndeterminedHeartbeat::ClaimIdentityUnknown);
    }
    let Some(identity) = heartbeat.claim_identity.as_ref() else {
        return unknown(UndeterminedHeartbeat::ClaimIdentityUnknown);
    };

    if identity
        .lease_expires_at
        .is_some_and(|lease_expires_at| lease_expires_at <= now)
    {
        // The expiry was copied from a backend-verified fenced claim handle.
        // Matching the live claim epoch above makes a renewal or reassignment
        // invalidate this evidence before recovery can use it.
        ClaimIdentityVerdict::Expired
    } else {
        ClaimIdentityVerdict::Current
    }
}

fn legacy_executor_lookup(
    heartbeat: Option<&ClaimHeartbeatLookup>,
    heartbeat_ttl: Duration,
    now: DateTime<Utc>,
) -> Option<ExecutorLookup> {
    match heartbeat {
        None | Some(ClaimHeartbeatLookup::Unavailable) => None,
        Some(ClaimHeartbeatLookup::Missing) => Some(ExecutorLookup::Missing),
        Some(ClaimHeartbeatLookup::Unparseable) => Some(ExecutorLookup::Unparseable),
        Some(ClaimHeartbeatLookup::Present(heartbeat)) => {
            let age = now
                .signed_duration_since(heartbeat.last_heartbeat)
                .to_std()
                .unwrap_or(Duration::ZERO);
            Some(ExecutorLookup::Present(BeadExecution {
                current_bead: heartbeat.current_bead.clone(),
                last_heartbeat: heartbeat.last_heartbeat,
                heartbeat_fresh: age <= heartbeat_ttl,
                pid_alive: HealthMonitor::check_pid_alive(heartbeat.pid),
            }))
        }
    }
}

fn classify_claim_with_policy(
    policy: &ClaimCleanupPolicy,
    bead: &Bead,
    heartbeat: Option<&ClaimHeartbeatLookup>,
    live_claim: Option<&ClaimStatus>,
    context: ClaimIdentityContext,
) -> ClaimIdentityVerdict {
    match policy {
        ClaimCleanupPolicy::MendExact { workspace_identity } => classify_claim_identity(
            bead,
            heartbeat,
            live_claim,
            workspace_identity.as_deref(),
            context,
        ),
        ClaimCleanupPolicy::SharedLegacy => {
            let ClaimIdentityContext {
                registry,
                heartbeat_ttl,
                now,
                ..
            } = context;
            let projected = legacy_executor_lookup(heartbeat, heartbeat_ttl, now);
            match classify_claim_ownership(&bead.id, projected.as_ref(), registry, now) {
                ClaimOwnership::ConfirmedCurrent => ClaimIdentityVerdict::Current,
                ClaimOwnership::ConfirmedDead { evidence } => {
                    ClaimIdentityVerdict::Dead { evidence }
                }
                ClaimOwnership::Unknown {
                    heartbeat,
                    registry,
                } => ClaimIdentityVerdict::Unknown {
                    heartbeat,
                    registry,
                },
            }
        }
    }
}

/// Resolve the per-assignee registry view used by the ownership classifier.
///
/// First entry for an identity wins (the registry is keyed by worker id, so
/// duplicates are not expected), and every entry's PID is checked live.
fn registry_liveness_map(workers: &[WorkerEntry]) -> HashMap<String, RegistryLiveness> {
    let mut liveness: HashMap<String, RegistryLiveness> = HashMap::new();
    for worker in workers {
        let entry = if HealthMonitor::check_pid_alive(worker.pid) {
            RegistryLiveness::RegisteredAlive
        } else {
            RegistryLiveness::RegisteredDead
        };
        liveness.entry(worker.id.clone()).or_insert(entry);
    }
    liveness
}

#[allow(clippy::too_many_arguments)]
fn emit_claim_identity_verdict(
    policy: &ClaimCleanupPolicy,
    telemetry: &Telemetry,
    bead: &Bead,
    assignee: &str,
    verdict: &str,
    evidence: &str,
    age_secs: u64,
    stale_by_ttl: bool,
    _identity: Option<&HeartbeatClaimIdentity>,
    observed: Option<&ClaimStatus>,
) {
    if !policy.is_mend_exact() {
        return;
    }
    tracing::info!(
        event_type = "mend.claim_identity_verdict",
        verdict,
        bead_id = %bead.id,
        assignee,
        evidence,
        age_secs,
        stale_by_ttl,
        claim_epoch = ?observed.and_then(|claim| claim.claim_epoch),
        revision = ?observed.and_then(|claim| claim.revision),
        workspace = %bead.workspace.display(),
        "Mend classified exact claim ownership"
    );
    let _ = telemetry.emit(
        EventKind::MendClaimIdentityVerdict {
            bead_id: bead.id.clone(),
            assignee: assignee.to_string(),
            verdict: verdict.to_string(),
            evidence: evidence.to_string(),
            age_secs,
            stale_by_ttl,
            claim_epoch: observed.and_then(|claim| claim.claim_epoch),
            revision: observed.and_then(|claim| claim.revision),
        },
        Utc::now(),
    );
    let _ = telemetry.emit(
        EventKind::Log {
            phase: "mend_claim_identity".to_string(),
            context: serde_json::json!({
                "verdict": verdict,
                "evidence": evidence,
                "age_secs": age_secs,
                "stale_by_ttl": stale_by_ttl,
                "claim_epoch": observed.and_then(|claim| claim.claim_epoch),
                "revision": observed.and_then(|claim| claim.revision),
                "workspace": bead.workspace,
            }),
            level: if verdict == "unknown" { "warn" } else { "info" }.to_string(),
            bead_id: Some(bead.id.clone()),
        },
        Utc::now(),
    );
}

/// Apply the selected recovery policy. Mend's exact mode requires a fresh
/// heartbeat identity matching the configured store workspace and live
/// bead-rs status, assignee, and claim epoch. Legacy snapshots with a
/// revision but no epoch may use the narrower TTL-plus-idle-heartbeat gate.
/// A different heartbeat claim is otherwise Unknown because the snapshot does
/// not bind the old claim to its session or attempt. Every release uses the
/// revision and epoch (when present) from its observed live snapshot; renewal
/// or reassignment wins through the backend compare-and-swap.
async fn cleanup_in_progress(
    store: &dyn BeadStore,
    registry: &Registry,
    telemetry: &Telemetry,
    claim_ttl: Option<Duration>,
    heartbeat_dir: Option<&Path>,
    heartbeat_ttl: Duration,
    policy: ClaimCleanupPolicy,
) -> Result<u32> {
    let all_beads = store.list_all().await?;

    // Early exit if there are no in-progress beads at all.
    // This avoids the expensive spawn_blocking call for registry.list()
    // when there's nothing to clean up, which prevents deadlocks in
    // test environments with limited blocking thread pools.
    let has_any_in_progress = all_beads.iter().any(|b| b.status == BeadStatus::InProgress);
    if !has_any_in_progress {
        return Ok(0);
    }

    // Registry::list_all() does blocking file I/O (and the liveness map below
    // adds the PID checks), so run it through spawn_blocking to keep the
    // async executor free. It must be the *unfiltered* read: `Registry::list()`
    // lazily drops dead-PID entries and persists that cleanup, so a liveness
    // map built from it could never contain `RegisteredDead` and a dead
    // registered worker would silently degrade to "unregistered" — unknown
    // ownership, claim held forever. A failed read is unknown registry
    // evidence, not an abort: heartbeat evidence may still decide each claim,
    // and an unread registry must never become permission to release
    // (needle-26205003).
    let registry_for_blocking = registry.clone();
    let registry_liveness: Option<HashMap<String, RegistryLiveness>> =
        match tokio::task::spawn_blocking(move || registry_for_blocking.list_all()).await {
            Ok(Ok(workers)) => Some(registry_liveness_map(&workers)),
            Ok(Err(error)) => {
                tracing::warn!(
                    error = %error,
                    "registry read failed; registry claim-ownership evidence is unknown for this sweep"
                );
                None
            }
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "registry read task failed; registry claim-ownership evidence is unknown for this sweep"
                );
                None
            }
        };

    let assignee_ids: Vec<String> = all_beads
        .iter()
        .filter(|bead| bead.status == BeadStatus::InProgress)
        .filter_map(|bead| bead.assignee.clone())
        .filter(|assignee| !assignee.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    // Read complete heartbeat records, including the retained claim identity.
    // The existing executor projection intentionally omits the session,
    // attempt, workspace, and claim epoch needed for this recovery decision.
    let heartbeat_lookup = if let Some(heartbeat_dir) = heartbeat_dir {
        let path = heartbeat_dir.to_path_buf();
        let ids = assignee_ids.clone();
        match tokio::task::spawn_blocking(move || lookup_claim_heartbeats(&path, &ids)).await {
            Ok(lookup) => lookup,
            Err(error) => {
                tracing::warn!(
                    path = %heartbeat_dir.display(),
                    error = %error,
                    "heartbeat lookup task failed; claim identities stay unknown"
                );
                assignee_ids
                    .iter()
                    .cloned()
                    .map(|id| (id, ClaimHeartbeatLookup::Unavailable))
                    .collect()
            }
        }
    } else {
        assignee_ids
            .iter()
            .cloned()
            .map(|id| (id, ClaimHeartbeatLookup::Unavailable))
            .collect()
    };

    let mut released = 0u32;
    let now = Utc::now();

    for bead in &all_beads {
        if bead.status != BeadStatus::InProgress {
            continue;
        }

        let assignee = bead.assignee.as_deref().unwrap_or_default();

        let claim_age = now.signed_duration_since(bead.updated_at).to_std().ok();
        let age_secs = claim_age.map_or(0, |age| age.as_secs());
        // Claim age is diagnostic only: it rides along on telemetry so an
        // operator can see a suspiciously old claim, but it must never turn
        // undetermined ownership evidence into a release verdict.
        let stale_by_ttl =
            claim_ttl.is_some_and(|ttl| claim_age.map(|age| age >= ttl).unwrap_or(false));

        let registry_evidence = match &registry_liveness {
            Some(liveness) => liveness
                .get(assignee)
                .copied()
                .unwrap_or(RegistryLiveness::Unregistered),
            None => RegistryLiveness::Unread,
        };
        let heartbeat_evidence = heartbeat_lookup.get(assignee);
        let identity = match heartbeat_evidence {
            Some(ClaimHeartbeatLookup::Present(heartbeat)) => heartbeat.claim_identity.as_ref(),
            _ => None,
        };
        // Mend classifies and releases from one live snapshot. The shared
        // Explore path keeps its original ordering and reads only when it has
        // positive legacy recovery evidence.
        let observed = if policy.is_mend_exact() {
            match store.claim_status(&bead.id).await {
                Ok(observed) => Some(observed),
                Err(error) => {
                    emit_claim_identity_verdict(
                        &policy,
                        telemetry,
                        bead,
                        assignee,
                        "unknown",
                        "claim_snapshot_read_failed",
                        age_secs,
                        stale_by_ttl,
                        identity,
                        None,
                    );
                    let _ = telemetry.emit(
                        EventKind::MendClaimOwnershipUnknown {
                            bead_id: bead.id.clone(),
                            assignee: assignee.to_string(),
                            evidence: UndeterminedHeartbeat::ClaimSnapshotUnknown
                                .as_str()
                                .to_string(),
                            registry: registry_evidence.as_str().to_string(),
                            age_secs,
                            stale_by_ttl,
                        },
                        Utc::now(),
                    );
                    tracing::warn!(
                        bead_id = %bead.id,
                        error = %error,
                        "failed to read live claim snapshot; leaving the claim untouched"
                    );
                    continue;
                }
            }
        } else {
            None
        };

        let ownership = classify_claim_with_policy(
            &policy,
            bead,
            heartbeat_evidence,
            observed.as_ref(),
            ClaimIdentityContext {
                registry: registry_evidence,
                heartbeat_ttl,
                stale_by_claim_ttl: stale_by_ttl,
                now,
            },
        );
        let (classified_verdict, classified_evidence) = ownership.telemetry_fields(&policy);

        let (reason, pending_verdict) = match ownership {
            ClaimIdentityVerdict::Current => {
                emit_claim_identity_verdict(
                    &policy,
                    telemetry,
                    bead,
                    assignee,
                    classified_verdict,
                    classified_evidence,
                    age_secs,
                    stale_by_ttl,
                    identity,
                    observed.as_ref(),
                );
                continue;
            }
            ClaimIdentityVerdict::Unknown {
                heartbeat,
                registry,
            } => {
                emit_claim_identity_verdict(
                    &policy,
                    telemetry,
                    bead,
                    assignee,
                    classified_verdict,
                    classified_evidence,
                    age_secs,
                    stale_by_ttl,
                    identity,
                    observed.as_ref(),
                );
                let _ = telemetry.emit(
                    EventKind::MendClaimOwnershipUnknown {
                        bead_id: bead.id.clone(),
                        assignee: assignee.to_string(),
                        evidence: heartbeat.as_str().to_string(),
                        registry: registry.as_str().to_string(),
                        age_secs,
                        stale_by_ttl,
                    },
                    Utc::now(),
                );
                continue;
            }
            ClaimIdentityVerdict::FencedConflict => {
                emit_claim_identity_verdict(
                    &policy,
                    telemetry,
                    bead,
                    assignee,
                    classified_verdict,
                    classified_evidence,
                    age_secs,
                    stale_by_ttl,
                    identity,
                    observed.as_ref(),
                );
                continue;
            }
            ClaimIdentityVerdict::Superseded { named } => (
                match named {
                    Some(named) => {
                        format!("superseded: fresh heartbeat advertises bead {named}")
                    }
                    None => "superseded: fresh heartbeat reports idle".to_string(),
                },
                Some((classified_verdict, classified_evidence)),
            ),
            ClaimIdentityVerdict::Dead { evidence } => (
                format!("orphaned: claiming process is dead ({})", evidence.as_str()),
                Some((classified_verdict, classified_evidence)),
            ),
            ClaimIdentityVerdict::Expired => (
                "expired: exact claim identity reports its lease expired".to_string(),
                Some((classified_verdict, classified_evidence)),
            ),
            ClaimIdentityVerdict::ExpiredWithoutEpoch => (
                "expired: legacy claim has no epoch and no live heartbeat advertises it"
                    .to_string(),
                Some((classified_verdict, classified_evidence)),
            ),
        };

        tracing::info!(
            event_type = "mend.bead_released",
            bead_id = %bead.id,
            assignee = %assignee,
            age_secs,
            stale_by_ttl,
            reason = %reason,
            workspace = %bead.workspace.display(),
            "releasing in-progress claim on confirmed ownership evidence"
        );

        let observed = match observed {
            Some(observed) => observed,
            None => match store.claim_status(&bead.id).await {
                Ok(observed) => observed,
                Err(error) => {
                    if let Some((verdict, evidence)) = pending_verdict {
                        emit_claim_identity_verdict(
                            &policy,
                            telemetry,
                            bead,
                            assignee,
                            verdict,
                            evidence,
                            age_secs,
                            stale_by_ttl,
                            identity,
                            None,
                        );
                    }
                    tracing::warn!(
                        event_type = "mend.bead_release_failed",
                        bead_id = %bead.id,
                        assignee = %assignee,
                        error = %error,
                        "failed to re-read stale claim before recovery release"
                    );
                    let _ = telemetry.emit(
                        EventKind::MendBeadReleaseFailed {
                            bead_id: bead.id.to_string(),
                            assignee: assignee.to_string(),
                            error: error.to_string(),
                        },
                        Utc::now(),
                    );
                    continue;
                }
            },
        };

        if observed.status != BeadStatus::InProgress
            || observed.assignee.as_deref() != Some(assignee)
        {
            tracing::info!(
                event_type = "mend.bead_release_conflict",
                bead_id = %bead.id,
                stale_assignee = %assignee,
                observed_status = ?observed.status,
                observed_assignee = ?observed.assignee,
                "stale claim changed before recovery release; deferring to the next mend cycle"
            );
            emit_claim_identity_verdict(
                &policy,
                telemetry,
                bead,
                assignee,
                "fenced_conflict",
                "claim_changed_before_recovery_release",
                age_secs,
                stale_by_ttl,
                identity,
                Some(&observed),
            );
            continue;
        }

        match store.release_recovery(&bead.id, &observed).await {
            Ok(RecoveryReleaseOutcome::Released) => {
                if let Some((verdict, evidence)) = pending_verdict {
                    emit_claim_identity_verdict(
                        &policy,
                        telemetry,
                        bead,
                        assignee,
                        verdict,
                        evidence,
                        age_secs,
                        stale_by_ttl,
                        identity,
                        Some(&observed),
                    );
                }
                tracing::info!(
                    event_type = "mend.bead_released",
                    bead_id = %bead.id,
                    assignee = %assignee,
                    claim_epoch = ?observed.claim_epoch,
                    revision = ?observed.revision,
                    "released stale in-progress bead with observed recovery guards"
                );
                let _ = telemetry.emit(
                    EventKind::BeadReleased {
                        bead_id: bead.id.clone(),
                        reason,
                    },
                    chrono::Utc::now(),
                );
                let _ = telemetry.emit(
                    EventKind::StuckReleased {
                        bead_id: bead.id.clone(),
                        peer_worker: assignee.to_string(),
                    },
                    chrono::Utc::now(),
                );
                released += 1;
            }
            Ok(RecoveryReleaseOutcome::Conflict) => {
                tracing::info!(
                    event_type = "mend.bead_release_conflict",
                    bead_id = %bead.id,
                    assignee = %assignee,
                    claim_epoch = ?observed.claim_epoch,
                    revision = ?observed.revision,
                    "claim changed during recovery release; deferring to the next mend cycle"
                );
                emit_claim_identity_verdict(
                    &policy,
                    telemetry,
                    bead,
                    assignee,
                    "fenced_conflict",
                    "recovery_release_compare_and_swap_conflict",
                    age_secs,
                    stale_by_ttl,
                    identity,
                    Some(&observed),
                );
            }
            Err(error) => {
                if let Some((verdict, evidence)) = pending_verdict {
                    emit_claim_identity_verdict(
                        &policy,
                        telemetry,
                        bead,
                        assignee,
                        verdict,
                        evidence,
                        age_secs,
                        stale_by_ttl,
                        identity,
                        Some(&observed),
                    );
                }
                tracing::warn!(
                    event_type = "mend.bead_release_failed",
                    bead_id = %bead.id,
                    assignee = %assignee,
                    error = %error,
                    "failed to release orphaned in-progress bead"
                );
                let _ = telemetry.emit(
                    EventKind::MendBeadReleaseFailed {
                        bead_id: bead.id.to_string(),
                        assignee: assignee.to_string(),
                        error: error.to_string(),
                    },
                    chrono::Utc::now(),
                );
            }
        }
    }

    Ok(released)
}

/// Summary of work performed during one Mend evaluation cycle.
#[derive(Debug, Default)]
struct MendSummary {
    beads_released: u32,
    locks_removed: u32,
    deps_cleaned: u32,
    cycles_broken: u32,
    db_repaired: bool,
    db_rebuilt: bool,
    agent_logs_cleaned: u32,
    zero_activity_logs_cleaned: u32,
    traces_pruned: u32,
    traces_cleaned: u32,
    learnings_pruned: u32,
    learnings_consolidated: u32,
    orphaned_heartbeats_removed: u32,
    workers_deregistered: u32,
    idle_workers_flagged: u32,
    rate_limits_cleaned: u32,
    rate_limit_providers_removed: u32,
    rate_limit_providers_reset: u32,
    assignees_cleared: u32,
    triage_orphans_closed: u32,
    triage_stale_deferred: u32,
    triage_stale_reported: u32,
}

impl MendSummary {
    /// Whether mend performed work that changes bead store state.
    ///
    /// Only operations that add or release claimable beads should return true.
    /// A strand MUST return `WorkCreated` only when it inserts a claimable bead
    /// into the store that the waterfall will re-scan. No-op cleanup (pruning
    /// traces, removing stale locks, repairing DB) should return `NoWork`.
    ///
    /// Operations that return `WorkCreated`:
    /// - `beads_released > 0`: Orphaned beads were released back to Open status.
    /// - `deps_cleaned > 0`: Stale dependency links were removed (beads become claimable).
    /// - `cycles_broken > 0`: Dependency cycles were broken (beads may become claimable).
    /// - `assignees_cleared > 0`: Stale assignees were cleared (beads become claimable).
    /// - `triage_orphans_closed > 0`: Orphaned split-children were closed.
    /// - `triage_stale_deferred > 0`: Stale worker-created P3/P4 beads were deferred.
    ///
    /// Operations that return `NoWork` (maintenance, not work creation):
    /// - `locks_removed > 0`: Lock file cleanup (doesn't add beads to queue).
    /// - `db_repaired`: Doctor repair fixed index corruption (doesn't add beads).
    /// - `db_rebuilt`: Full rebuild from JSONL (doesn't add beads).
    /// - `traces_pruned`, `agent_logs_cleaned`, `learnings_*`: File cleanup.
    /// - `triage_stale_reported > 0`: Human-authored stale beads were reported (read-only).
    ///
    /// A `WorkCreated` return must be paired with a telemetry event identifying
    /// the created bead(s) so operators can see what the restart is chasing.
    fn did_work(&self) -> bool {
        // Bead release, dependency removal, cycle breaking, assignee clearing, and triage add claimable items to the queue.
        // Lock removal, DB repair, and DB rebuild are maintenance operations
        // that don't create new work and must not trigger a waterfall restart.
        self.beads_released > 0
            || self.deps_cleaned > 0
            || self.cycles_broken > 0
            || self.assignees_cleared > 0
            || self.triage_orphans_closed > 0
            || self.triage_stale_deferred > 0
    }
}

/// The Mend strand — maintenance and self-healing.
pub struct MendStrand {
    config: MendConfig,
    heartbeat_dir: PathBuf,
    heartbeat_ttl: Duration,
    lock_dir: PathBuf,
    /// Fully-qualified worker identity ({adapter}-{worker_id}).
    /// Used for heartbeat file lookups and registry comparisons to prevent
    /// collisions when workers from different adapter pools share a NATO name.
    qualified_id: String,
    registry: Registry,
    telemetry: Telemetry,
    log_dir: PathBuf,
    retention_days: u32,
    traces_dir: PathBuf,
    trace_retention_failed_days: u32,
    trace_retention_success_days: u32,
    attempt_archive_enabled: bool,
    prune_local_after_spool: bool,
    workspace: PathBuf,
    max_learnings: usize,
    /// Base state directory (contains `rate_limits/` subdirectory).
    state_dir: PathBuf,
    /// Provider/model limits configuration for rate limiter cleanup.
    limits_config: LimitsConfig,
}

impl MendStrand {
    /// Create a new MendStrand.
    ///
    /// - `config`: mend strand configuration
    /// - `heartbeat_dir`: path to `~/.needle/state/heartbeats/`
    /// - `heartbeat_ttl`: how long before a heartbeat is considered stale
    /// - `lock_dir`: directory where claim lock files live (default: `/tmp`)
    /// - `qualified_id`: fully-qualified worker identity ({adapter}-{worker_id})
    /// - `registry`: worker state registry
    /// - `telemetry`: telemetry emitter
    /// - `log_dir`: directory where agent log files live
    /// - `retention_days`: number of days to retain agent log files (0 = disabled)
    /// - `traces_dir`: directory where trace files live (`.beads/traces`)
    /// - `trace_retention_failed_days`: retention days for failed bead traces
    /// - `trace_retention_success_days`: retention days for successful bead traces
    /// - `workspace`: workspace root path for learning consolidation
    /// - `max_learnings`: maximum number of learning entries before consolidation
    /// - `state_dir`: base state directory (contains `rate_limits/` subdirectory)
    /// - `limits_config`: provider/model limits configuration for rate limiter cleanup
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: MendConfig,
        heartbeat_dir: PathBuf,
        heartbeat_ttl: Duration,
        lock_dir: PathBuf,
        qualified_id: String,
        registry: Registry,
        telemetry: Telemetry,
        log_dir: PathBuf,
        retention_days: u32,
        traces_dir: PathBuf,
        trace_retention_failed_days: u32,
        trace_retention_success_days: u32,
        workspace: PathBuf,
        max_learnings: usize,
        state_dir: PathBuf,
        limits_config: LimitsConfig,
    ) -> Self {
        MendStrand {
            config,
            heartbeat_dir,
            heartbeat_ttl,
            lock_dir,
            qualified_id,
            registry,
            telemetry,
            log_dir,
            retention_days,
            traces_dir,
            trace_retention_failed_days,
            trace_retention_success_days,
            attempt_archive_enabled: false,
            prune_local_after_spool: false,
            workspace,
            max_learnings,
            state_dir,
            limits_config,
        }
    }

    /// Configure the retention gate for locally spooled attempt traces.
    pub fn with_attempt_archive_retention(
        mut self,
        enabled: bool,
        prune_local_after_spool: bool,
    ) -> Self {
        self.attempt_archive_enabled = enabled;
        self.prune_local_after_spool = prune_local_after_spool;
        self
    }

    // ── Step 1: Stale claim cleanup via peer monitoring ──────────────────────

    /// Check for crashed workers and release their orphaned beads.
    async fn cleanup_stale_claims(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        let peer_monitor = PeerMonitor::new(
            self.heartbeat_dir.clone(),
            self.heartbeat_ttl,
            self.qualified_id.clone(),
            store,
            &self.registry,
            self.telemetry.clone(),
        );

        let peer_result = peer_monitor.check_peers().await?;
        summary.beads_released += peer_result.beads_released;

        Ok(())
    }

    // ── Step 1.5: Orphaned in-progress bead recovery ────────────────────────

    /// Scan all in-progress beads and release any whose claim ownership is
    /// positively confirmed to have ended (an exact expired claim lease or a
    /// positively dead claiming process). Undetermined evidence holds the
    /// claim and emits telemetry; see [`cleanup_orphaned_in_progress`] for the
    /// full contract.
    async fn cleanup_orphaned_in_progress(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        let released = cleanup_in_progress(
            store,
            &self.registry,
            &self.telemetry,
            Some(Duration::from_secs(self.config.stale_claim_ttl)),
            Some(&self.heartbeat_dir),
            self.heartbeat_ttl,
            ClaimCleanupPolicy::MendExact {
                workspace_identity: canonical_workspace_identity(&self.workspace),
            },
        )
        .await?;
        summary.beads_released += released;
        Ok(())
    }

    // ── Step 1.6: Stale assignee cleanup on open beads ─────────────────────────

    /// Scan all open beads and clear assignees whose workers have no live heartbeat
    /// or are not actively working on this specific bead.
    ///
    /// This heals beads that became permanently unclaimable with a stale assignee.
    /// An open bead with an assignee is invisible to all workers because ready()
    /// filters out assigned beads. Clearing the assignee makes it claimable again.
    ///
    /// Note: As of 2026-08-24 (ADR-018), `bead reopen` clears the assignee, so
    /// this cleanup primarily addresses other cases where beads become stuck
    /// (e.g., manual assignment changes, race conditions, or the
    /// assigned-but-open state that `bead release` cannot fix).
    ///
    /// Staleness detection strategy:
    /// - An assignee is stale if the worker has no heartbeat or is dead
    /// - An assignee is ALSO stale if a live worker exists but is not working
    ///   on THIS specific bead (current_bead != bead.id)
    /// - This handles the --count 1 relaunch case where a worker name is reused
    async fn cleanup_stale_assignees_on_open_beads(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        let all_beads = store.list_all().await?;
        let _workers = self.registry.list()?;

        // Build a map of live worker IDs to their current_bead from heartbeats.
        // This tells us which bead each live worker is actively working on.
        use std::collections::HashMap;
        let mut worker_current_beads: HashMap<String, Option<BeadId>> = HashMap::new();

        // Read all heartbeats to find current_bead for each live worker.
        let heartbeats = match HealthMonitor::read_all_heartbeats(&self.heartbeat_dir) {
            Ok(h) => h,
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    "mend: failed to read heartbeats for stale assignee cleanup"
                );
                // Proceed without heartbeat data - we'll fall back to registry checks.
                vec![]
            }
        };

        for hb in &heartbeats {
            // Only track workers that are actually alive (PID check).
            if !HealthMonitor::check_pid_alive(hb.pid) {
                continue;
            }

            // Index under BOTH identities. A heartbeat carries a qualified_id
            // ("<adapter>-<worker>") while a bead's assignee may be written in either
            // form depending on which code path claimed it. Indexing only the
            // qualified form made every lookup miss for a plain-name assignee, so the
            // code fell through to the registry branch, saw the worker alive, and
            // declared the assignee fresh -- leaving the bead assigned forever.
            if !hb.qualified_id.is_empty() {
                worker_current_beads.insert(hb.qualified_id.clone(), hb.current_bead.clone());
            }
            if !hb.worker_id.is_empty() {
                worker_current_beads.insert(hb.worker_id.clone(), hb.current_bead.clone());
            }
        }

        for bead in &all_beads {
            // Only check open beads with an assignee.
            if bead.status != BeadStatus::Open {
                continue;
            }

            let assignee = match &bead.assignee {
                Some(a) if !a.is_empty() => a,
                _ => continue,
            };

            // Skip if the assignee matches our own qualified identity (we're running).
            if assignee == &self.qualified_id {
                continue;
            }

            // Check if this assignee is stale.
            // An assignee is ONLY stale if:
            // 1. The worker has a heartbeat and is explicitly working on a DIFFERENT bead, OR
            // 2. The worker has no heartbeat (missing heartbeat means stale)
            //
            // This handles the --count 1 relaunch case where a worker name is reused:
            // - If the worker is idle (no current bead), clear the stale assignee
            // - If the worker is working on THIS bead, keep the assignee
            // - If the worker is working on a DIFFERENT bead, clear the stale assignee
            // - If no heartbeat, treat as stale (registry liveness is not sufficient)
            let is_stale = match worker_current_beads.get(assignee.as_str()) {
                Some(Some(active_bead_id)) => {
                    // Worker is actively working on some bead
                    active_bead_id != &bead.id
                }
                Some(None) => {
                    // Worker is alive but idle (no current bead).
                    //
                    // This IS stale. An assignee on an OPEN bead is not an
                    // active claim -- claiming sets in_progress -- so an idle
                    // worker holding one has already finished or abandoned it
                    // and will not "resume" it. Treating it as fresh is what
                    // let these accumulate: `--count 1` workers relaunch under
                    // the same name forever, so the name stays alive and the
                    // assignee was never reaped, while the bead stayed
                    // invisible to the ready frontier and could never be
                    // claimed by anyone.
                    true
                }
                None => {
                    // No heartbeat found for this worker.
                    //
                    // Treat as stale regardless of registry liveness. A missing heartbeat
                    // is a strong signal that the assignee is stale. Using the registry
                    // as a fallback (checking if the worker name is alive) fails for
                    // --count 1 workers that relaunch under the same name indefinitely:
                    // the name stays in the registry forever, so the assignee would never
                    // be cleared, causing accumulation of open+assigned beads.
                    true
                }
            };

            if !is_stale {
                // Worker is alive and actively working on this bead - skip
                continue;
            }

            // Stale assignee: clear it so the bead becomes claimable again.
            tracing::info!(
                bead_id = %bead.id,
                assignee = %assignee,
                workspace = %bead.workspace.display(),
                "clearing stale assignee from open bead (worker not actively working on this bead)"
            );

            match store.clear_assignee(&bead.id).await {
                Ok(()) => {
                    let _ = self.telemetry.emit(
                        EventKind::MendStaleAssigneeCleared {
                            bead_id: bead.id.clone(),
                            assignee: assignee.clone(),
                        },
                        chrono::Utc::now(),
                    );
                    summary.assignees_cleared += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        bead_id = %bead.id,
                        assignee = %assignee,
                        error = %e,
                        "failed to clear stale assignee from open bead"
                    );
                    let _ = self.telemetry.emit(
                        EventKind::MendAssigneeClearFailed {
                            bead_id: bead.id.to_string(),
                            assignee: assignee.clone(),
                            error: e.to_string(),
                        },
                        chrono::Utc::now(),
                    );
                }
            }
        }

        Ok(())
    }

    // ── Step 2.4: Migrate legacy manual blocks ─────────────────────────────

    /// Convert bead-rs's legacy manual-block overlay into an expiring ADR-022
    /// quarantine and then clear the overlay. The store query is intentionally
    /// performed once per Mend cycle so older backends can cache their
    /// per-bead `why` lookups.
    async fn migrate_manual_blocked(
        &self,
        store: &dyn BeadStore,
        _summary: &mut MendSummary,
    ) -> Result<()> {
        const MIGRATION_NOTE: &str = "migrated from manual_blocked (ADR-022)";

        let beads = store.manually_blocked_open().await?;
        for bead in beads {
            let until = Utc::now();
            let until_label = format!("quarantine-until:{}", until.to_rfc3339());
            let labels = [
                (
                    "quarantined",
                    !bead.labels.iter().any(|label| label == "quarantined"),
                ),
                (
                    "quarantine-round:1",
                    !bead
                        .labels
                        .iter()
                        .any(|label| label == "quarantine-round:1"),
                ),
            ];

            let mut failed = false;
            for (label, missing) in labels {
                if missing {
                    if let Err(error) = store.add_label(&bead.id, label).await {
                        tracing::warn!(
                            bead_id = %bead.id,
                            label,
                            error = %error,
                            "mend: failed to add manual-block migration label"
                        );
                        failed = true;
                    }
                }
            }
            if !bead
                .labels
                .iter()
                .any(|label| label.starts_with("quarantine-until:"))
            {
                if let Err(error) = store.add_label(&bead.id, &until_label).await {
                    tracing::warn!(
                        bead_id = %bead.id,
                        error = %error,
                        "mend: failed to add manual-block migration expiry"
                    );
                    failed = true;
                }
            }
            if failed {
                continue;
            }

            let note_present = match store.notes(&bead.id).await {
                Ok(notes) => notes
                    .as_deref()
                    .is_some_and(|notes| notes.lines().any(|line| line.trim() == MIGRATION_NOTE)),
                Err(error) => {
                    tracing::warn!(
                        bead_id = %bead.id,
                        error = %error,
                        "mend: failed to read notes before manual-block migration"
                    );
                    continue;
                }
            };
            if !note_present {
                if let Err(error) = store.append_notes(&bead.id, MIGRATION_NOTE).await {
                    tracing::warn!(
                        bead_id = %bead.id,
                        error = %error,
                        "mend: failed to append manual-block migration note"
                    );
                    continue;
                }
            }

            if let Err(error) = store.clear_manual_block(&bead.id).await {
                tracing::warn!(
                    bead_id = %bead.id,
                    error = %error,
                    "mend: failed to clear manual-block overlay after migration"
                );
                continue;
            }

            let _ = self.telemetry.emit(
                EventKind::QuarantineMigrated {
                    bead_id: bead.id,
                    until: until.to_rfc3339(),
                },
                Utc::now(),
            );
        }

        Ok(())
    }

    // ── Step 1.75: Orphaned heartbeat file removal ────────────────────────────

    /// Remove heartbeat files that have no matching entry in the worker registry.
    ///
    /// This can happen due to:
    /// - Manual deletion of registry entries
    /// - Registry corruption
    /// - Worker crash between registry write and heartbeat file creation
    ///
    /// Only removes heartbeat files older than heartbeat_ttl to avoid deleting
    /// recently orphaned files that might still be in use.
    fn cleanup_orphaned_heartbeats(&self, summary: &mut MendSummary) -> Result<()> {
        // Read all heartbeat files.
        let heartbeats = match HealthMonitor::read_all_heartbeats(&self.heartbeat_dir) {
            Ok(h) => h,
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    "mend: failed to read heartbeat directory for orphaned heartbeat cleanup"
                );
                return Ok(());
            }
        };

        // Get all registered worker IDs.
        let registered_ids = match self.registry.list() {
            Ok(workers) => {
                let mut ids = std::collections::HashSet::new();
                for w in workers {
                    ids.insert(w.id);
                }
                ids
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "mend: failed to read worker registry for orphaned heartbeat cleanup"
                );
                return Ok(());
            }
        };

        for hb in heartbeats {
            // Use qualified_id for comparison; fall back to worker_id for old heartbeats.
            let worker_key = if hb.qualified_id.is_empty() {
                &hb.worker_id
            } else {
                &hb.qualified_id
            };

            // Skip if this heartbeat has a matching registry entry.
            if registered_ids.contains(worker_key) {
                continue;
            }

            // Skip our own heartbeat (shouldn't happen, but be safe).
            if worker_key == &self.qualified_id {
                continue;
            }

            // Check if the heartbeat is stale (older than TTL).
            // Only remove stale heartbeats to avoid deleting recently orphaned files.
            if !HealthMonitor::is_stale(&hb, self.heartbeat_ttl) {
                continue;
            }

            // Heartbeat is orphaned and stale — remove it.
            let heartbeat_path = hb
                .heartbeat_file
                .clone()
                .unwrap_or_else(|| self.heartbeat_dir.join(format!("{}.json", worker_key)));

            let age_secs = match file_age(&heartbeat_path) {
                Some(age) => age.as_secs(),
                None => continue,
            };

            match std::fs::remove_file(&heartbeat_path) {
                Ok(()) => {
                    tracing::info!(
                        worker_id = %worker_key,
                        path = %heartbeat_path.display(),
                        age_secs,
                        "removed orphaned heartbeat file"
                    );

                    let _ = self.telemetry.emit(
                        EventKind::MendOrphanedHeartbeatRemoved {
                            worker_id: worker_key.clone(),
                            age_secs,
                        },
                        chrono::Utc::now(),
                    );

                    summary.orphaned_heartbeats_removed += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        path = %heartbeat_path.display(),
                        error = %e,
                        "failed to remove orphaned heartbeat file"
                    );
                }
            }
        }

        Ok(())
    }

    // ── Step 2: Orphaned lock file removal ───────────────────────────────────

    /// Remove claim lock files that are not actively held by any process.
    ///
    /// This function immediately cleans up lock files whose holding process
    /// has died, without waiting for an age-based timeout. The flock(2) lock
    /// is automatically released by the kernel when the holder process dies,
    /// so try_acquire_flock() will succeed immediately and we can remove the
    /// stale metadata file.
    ///
    /// Lock files older than lock_ttl_secs are also cleaned up as a fallback
    /// to handle edge cases where the flock probe might fail.
    fn cleanup_orphaned_locks(&self, summary: &mut MendSummary) -> Result<()> {
        let lock_ttl = Duration::from_secs(self.config.lock_ttl_secs);

        let entries = match std::fs::read_dir(&self.lock_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                tracing::warn!(
                    dir = %self.lock_dir.display(),
                    error = %e,
                    "failed to read lock directory"
                );
                return Ok(());
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            let path = entry.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };

            // Only consider needle claim lock files.
            if !name.starts_with("needle-claim-") || !name.ends_with(".lock") {
                continue;
            }

            // Check file age for logging/fallback cleanup.
            let age = match file_age(&path) {
                Some(age) => age,
                None => continue,
            };

            // Try to acquire flock (non-blocking). If we can acquire it,
            // no one is holding it — safe to delete immediately.
            //
            // The kernel releases flocks when the holder process dies, so this
            // probe succeeds immediately for dead PIDs regardless of file age.
            match try_acquire_flock(&path) {
                Ok(Some(_file)) => {
                    // Lock acquired — no one holds it. Remove the file.
                    let age_secs = age.as_secs();
                    if let Err(e) = std::fs::remove_file(&path) {
                        tracing::warn!(
                            path = %path.display(),
                            error = %e,
                            "failed to remove orphaned lock file"
                        );
                        let _ = self.telemetry.emit(
                            EventKind::MendLockRemoveFailed {
                                lock_path: path.display().to_string(),
                                error: e.to_string(),
                            },
                            chrono::Utc::now(),
                        );
                        continue;
                    }

                    tracing::info!(
                        path = %path.display(),
                        age_secs,
                        "removed orphaned lock file"
                    );

                    let _ = self.telemetry.emit(
                        EventKind::MendOrphanedLockRemoved {
                            lock_path: path.display().to_string(),
                            age_secs,
                        },
                        chrono::Utc::now(),
                    );

                    summary.locks_removed += 1;
                }
                Ok(None) => {
                    // Lock is actively held — skip.
                    // Only log if the file is old; otherwise it's just a normal active lock.
                    if age > lock_ttl {
                        tracing::debug!(
                            path = %path.display(),
                            age_secs = age.as_secs(),
                            "lock file is old but actively held, skipping"
                        );
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        path = %path.display(),
                        error = %e,
                        "failed to probe lock file"
                    );
                }
            }
        }

        Ok(())
    }

    // ── Step 3: Dependency link repair ───────────────────────────────────────

    /// Find open beads that have closed blockers and clean up the stale
    /// dependency links.
    ///
    /// br does not automatically resolve dependency links on bead closure,
    /// so a bead can remain blocked even after its blocker is closed.
    async fn cleanup_stale_dependencies(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        let all_beads = store.list_all().await?;

        for bead in &all_beads {
            // Only check open beads that have dependencies.
            if bead.status != BeadStatus::Open || bead.dependencies.is_empty() {
                continue;
            }

            for dep in &bead.dependencies {
                // Only check "blocks" type dependencies where the blocker is closed.
                if dep.dependency_type != "blocks" {
                    continue;
                }

                // The canonical bead-rs backend does not carry a per-dependency status
                // in its JSON, so `dep.status` is the serde default of "" and this check
                // could never fire -- stale-dependency cleanup was dead code there.
                // Resolve the blocker's status directly when the edge does not carry one.
                // See needle-ab52a15a.
                let blocker_closed = if dep.status.is_empty() {
                    match store.show(&dep.id).await {
                        Ok(blocker) => blocker.status.is_done(),
                        Err(e) => {
                            tracing::debug!(
                                bead_id = %bead.id,
                                blocker_id = %dep.id,
                                error = %e,
                                "mend: could not resolve blocker status; leaving dependency in place"
                            );
                            false
                        }
                    }
                } else {
                    dep.status == "closed"
                };

                if blocker_closed {
                    tracing::info!(
                        bead_id = %bead.id,
                        blocker_id = %dep.id,
                        "removing stale dependency link (closed blocker on open bead)"
                    );

                    // Remove the stale dependency link.
                    match store.remove_dependency(&bead.id, &dep.id).await {
                        Ok(()) => {
                            // Emit telemetry for the removed dependency.
                            let _ = self.telemetry.emit(
                                EventKind::MendDependencyRemoved {
                                    bead_id: bead.id.clone(),
                                    blocker_id: dep.id.clone(),
                                },
                                chrono::Utc::now(),
                            );
                            summary.deps_cleaned += 1;
                        }
                        Err(e) => {
                            tracing::warn!(
                                bead_id = %bead.id,
                                blocker_id = %dep.id,
                                error = %e,
                                "failed to remove stale dependency link"
                            );
                            let _ = self.telemetry.emit(
                                EventKind::MendDependencyCleanupFailed {
                                    bead_id: bead.id.to_string(),
                                    blocker_id: dep.id.to_string(),
                                    error: e.to_string(),
                                },
                                chrono::Utc::now(),
                            );
                        }
                    }
                }
            }
        }

        Ok(())
    }

    // ── Step 3.5: Dead worker registry cleanup ───────────────────────────────

    /// Scan the worker registry and remove entries for dead PIDs.
    ///
    /// This proactive cleanup ensures that dead worker entries don't accumulate
    /// in the registry. The registry's list() method already filters dead PIDs,
    /// but that only happens when rate limit checks run. This step ensures
    /// cleanup happens every mend cycle.
    fn cleanup_dead_workers(&self, summary: &mut MendSummary) -> Result<()> {
        // Read the raw registry file to find entries that need cleanup.
        let raw_content = match std::fs::read_to_string(self.registry.path()) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "failed to read registry file");
                return Ok(());
            }
        };

        let raw_reg: crate::registry::RegistryFile = match serde_json::from_str(&raw_content) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "failed to parse registry file");
                return Ok(());
            }
        };

        for entry in &raw_reg.workers {
            // Skip our own entry.
            if entry.id == self.qualified_id {
                continue;
            }

            // Check if the PID is dead.
            if crate::registry::is_pid_alive(entry.pid) {
                continue;
            }

            // Dead worker found — deregister it.
            match self.registry.deregister(&entry.id) {
                Ok(()) => {
                    tracing::info!(
                        worker_id = %entry.id,
                        pid = entry.pid,
                        "removed dead worker from registry"
                    );

                    let _ = self.telemetry.emit(
                        EventKind::MendWorkerDeregistered {
                            worker_id: entry.id.clone(),
                            pid: entry.pid,
                        },
                        chrono::Utc::now(),
                    );

                    summary.workers_deregistered += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        worker_id = %entry.id,
                        error = %e,
                        "failed to deregister dead worker"
                    );
                }
            }
        }

        Ok(())
    }

    // ── Step 4: Agent log file cleanup ──────────────────────────────────────

    /// Delete `.agent.jsonl` files in `log_dir` that are older than
    /// `retention_days` and do not belong to a currently-executing bead.
    ///
    /// Also deletes logs from workers that processed 0 beads immediately,
    /// regardless of age. This cleans up logs from workers that crashed
    /// before processing any beads.
    ///
    /// Files are matched by the `.agent.jsonl` suffix. The bead ID is parsed
    /// from the stem (`<worker>-<bead>`): a file is considered active if the
    /// stem ends with `-<bead_id}` for any in-progress bead.
    async fn cleanup_old_agent_logs(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        if self.retention_days == 0 {
            return Ok(());
        }

        let entries = match std::fs::read_dir(&self.log_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                tracing::warn!(
                    dir = %self.log_dir.display(),
                    error = %e,
                    "mend: failed to read log directory for agent log cleanup"
                );
                return Ok(());
            }
        };

        // Collect all .agent.jsonl paths first so we can bail early if none.
        let agent_log_paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.ends_with(".agent.jsonl"))
                    .unwrap_or(false)
            })
            .collect();

        if agent_log_paths.is_empty() {
            return Ok(());
        }

        let cutoff = Duration::from_secs(u64::from(self.retention_days) * 86400);

        // Build the set of currently in-progress bead IDs.
        let in_progress_ids: std::collections::HashSet<String> = store
            .list_all()
            .await?
            .into_iter()
            .filter(|b| b.status == BeadStatus::InProgress)
            .map(|b| b.id.as_ref().to_string())
            .collect();

        // Get the registry workers for zero-activity detection.
        let registry_workers = self.registry.list()?;

        for path in &agent_log_paths {
            // Skip if this log belongs to an in-progress bead.
            let stem = match path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".agent.jsonl"))
            {
                Some(s) => s.to_string(),
                None => continue,
            };

            let is_active = in_progress_ids
                .iter()
                .any(|bead_id| stem == *bead_id || stem.ends_with(&format!("-{bead_id}")));

            if is_active {
                tracing::debug!(
                    path = %path.display(),
                    "skipping agent log for in-progress bead"
                );
                continue;
            }

            // Extract worker ID from stem. Format is "{worker_id}-{bead_id}".
            // Worker IDs may contain dashes, so we try to find a match in the registry
            // by checking if any registered worker_id is a prefix of the stem.
            let worker = registry_workers.iter().find(|w| {
                // Stem format: "{worker_id}-{bead_id}"
                // If worker_id is a prefix of stem followed by a dash, it's a match.
                stem.starts_with(&format!("{}-", w.id))
            });
            let worker_id = worker.map(|w| w.id.clone());

            // Check if this is a zero-activity worker log.
            let is_zero_activity = match worker {
                // A freshly started or re-execed worker legitimately has zero
                // completed beads while its first agent is still executing.
                // Other workspaces' Mend strands cannot see that bead in
                // their local store, so PID liveness is the cross-workspace
                // guard that prevents them unlinking its live log.
                Some(entry) => {
                    entry.beads_processed == 0 && !crate::registry::is_pid_alive(entry.pid)
                }
                None => {
                    // Worker not in registry — treat as zero-activity (crashed before registering).
                    true
                }
            };

            if is_zero_activity {
                // Delete immediately regardless of age.
                if let Err(e) = std::fs::remove_file(path) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "mend: failed to remove zero-activity agent log"
                    );
                    continue;
                }

                tracing::info!(
                    path = %path.display(),
                    worker_id = ?worker_id,
                    "mend: removed zero-activity agent log"
                );
                summary.zero_activity_logs_cleaned += 1;

                let _ = self.telemetry.emit(
                    EventKind::MendZeroActivityLogCleaned {
                        worker_id: worker_id.clone().unwrap_or_else(|| "unknown".to_string()),
                        log_path: path.display().to_string(),
                    },
                    chrono::Utc::now(),
                );
                continue;
            }

            // Check file age for retention-based cleanup.
            let age = match file_age(path) {
                Some(a) => a,
                None => continue,
            };

            if age <= cutoff {
                continue;
            }

            if let Err(e) = std::fs::remove_file(path) {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "mend: failed to remove stale agent log"
                );
                continue;
            }

            tracing::info!(
                path = %path.display(),
                age_secs = age.as_secs(),
                "mend: removed stale agent log"
            );
            summary.agent_logs_cleaned += 1;
        }

        Ok(())
    }

    // ── Step 4.5: Trace retention cleanup ───────────────────────────────────────

    /// Clean up old traces based on retention policy.
    ///
    /// - Failed beads (non-zero exit): delete after trace_retention_failed_days
    /// - Successful beads (exit 0): prune data after trace_retention_success_days, keep metadata only
    fn cleanup_old_traces(&self, summary: &mut MendSummary) -> Result<()> {
        if !self.traces_dir.exists() {
            return Ok(());
        }

        // Worker identities whose owning process is alive. An unfinished
        // capture owned by one of them stays protected while its siblings
        // age out; an abandoned capture (dead owner, untouched beyond the
        // abandonment window) is treated as a failed capture for retention.
        // A registry read failure must not disable cleanup: the file-
        // activity bound alone still protects any plausibly-live capture.
        let live_worker_ids: HashSet<String> = self
            .registry
            .list_all()
            .map(|workers| {
                workers
                    .into_iter()
                    .filter(|worker| is_pid_alive(worker.pid))
                    .map(|worker| worker.id)
                    .collect()
            })
            .unwrap_or_else(|error| {
                tracing::warn!(error = %error, "mend: registry unavailable for trace retention liveness");
                HashSet::new()
            });

        match cleanup_traces_with_live_workers(
            &self.traces_dir,
            self.trace_retention_failed_days,
            self.trace_retention_success_days,
            TraceCleanupOptions {
                archive_enabled: self.attempt_archive_enabled,
                prune_local_after_spool: self.prune_local_after_spool,
            },
            &live_worker_ids,
        ) {
            Ok(cleanup_summary) => {
                summary.traces_pruned = cleanup_summary.traces_pruned;
                summary.traces_cleaned = cleanup_summary.traces_deleted;

                if cleanup_summary.traces_pruned > 0 || cleanup_summary.traces_deleted > 0 {
                    let _ = self.telemetry.emit(
                        EventKind::MendTraceCleanup {
                            traces_pruned: cleanup_summary.traces_pruned,
                            traces_deleted: cleanup_summary.traces_deleted,
                        },
                        chrono::Utc::now(),
                    );

                    tracing::info!(
                        traces_pruned = cleanup_summary.traces_pruned,
                        traces_deleted = cleanup_summary.traces_deleted,
                        "mend: cleaned up old traces"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "mend: trace cleanup failed");
            }
        }

        Ok(())
    }

    // ── Step 4.75: Learning consolidation ───────────────────────────────────────

    /// Clean up and consolidate workspace learnings.
    ///
    /// 1. Prune stale entries (>90 days without reinforcement)
    /// 2. Consolidate if entries exceed max_learnings
    fn cleanup_learnings(&self, summary: &mut MendSummary) -> Result<()> {
        let mut learnings = match LearningsFile::load(&self.workspace) {
            Ok(l) => l,
            Err(e) => {
                tracing::debug!(error = %e, "mend: no learnings file to clean up");
                return Ok(());
            }
        };

        let _original_count = learnings.entries().len();

        // Step 1: Prune stale entries
        match learnings.prune_stale() {
            Ok(pruned) => {
                if pruned > 0 {
                    tracing::info!(pruned, "mend: pruned stale learning entries");
                    summary.learnings_pruned = pruned as u32;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "mend: failed to prune stale learnings");
            }
        }

        // Step 2: Consolidate if over limit
        if learnings.entries().len() > self.max_learnings {
            match learnings.consolidate(self.max_learnings) {
                Ok(removed) => {
                    if removed > 0 {
                        tracing::info!(
                            removed,
                            max_count = self.max_learnings,
                            "mend: consolidated learning entries"
                        );
                        summary.learnings_consolidated = removed as u32;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "mend: failed to consolidate learnings");
                }
            }
        }

        if summary.learnings_pruned > 0 || summary.learnings_consolidated > 0 {
            let _ = self.telemetry.emit(
                EventKind::MendLearningCleanup {
                    pruned: summary.learnings_pruned,
                    consolidated: summary.learnings_consolidated,
                },
                chrono::Utc::now(),
            );
        }

        Ok(())
    }

    // ── Step 5: Database health check with auto-recovery ────────────────────

    // ── Step 4.8: Idle worker flagging ─────────────────────────────────────────

    /// Flag workers that have been registered longer than `idle_timeout` with
    /// zero beads processed. This helps identify workers that may have failed
    /// to start, are stuck in dispatch, or have agent adapter problems.
    ///
    /// This is a warning/telemetry-only operation — idle workers are NOT
    /// deregistered (they may be genuinely waiting for work).
    fn flag_idle_workers(&self, summary: &mut MendSummary) -> Result<()> {
        let workers = self.registry.list()?;

        for worker in workers {
            // Skip workers that have processed at least one bead.
            if worker.beads_processed > 0 {
                continue;
            }

            // Calculate worker age from started_at.
            let age = match Utc::now().signed_duration_since(worker.started_at).to_std() {
                Ok(d) => d,
                Err(_) => {
                    tracing::warn!(
                        worker_id = %worker.id,
                        "worker started_at is in the future, skipping idle check"
                    );
                    continue;
                }
            };

            let idle_timeout = Duration::from_secs(self.config.idle_timeout);

            if age > idle_timeout {
                let age_secs = age.as_secs();
                tracing::warn!(
                    worker_id = %worker.id,
                    pid = worker.pid,
                    age_secs,
                    idle_timeout_secs = self.config.idle_timeout,
                    "flagging idle worker (0 beads processed for longer than idle_timeout)"
                );

                let _ = self.telemetry.emit(
                    EventKind::MendIdleWorkerFlagged {
                        worker_id: worker.id.clone(),
                        pid: worker.pid,
                        age_secs,
                    },
                    chrono::Utc::now(),
                );

                summary.idle_workers_flagged += 1;
            }
        }

        Ok(())
    }

    // ── Step 4.9: Rate limiter state cleanup ─────────────────────────────────────

    /// Clean up rate limiter state files.
    ///
    /// - Remove token bucket files for providers no longer in config
    /// - Reset token buckets with stale last_refill (> 1 hour old) to full capacity
    fn cleanup_rate_limit_state(&self, summary: &mut MendSummary) -> Result<()> {
        use crate::rate_limit::TokenBucket;

        let rate_limits_dir = self.state_dir.join("rate_limits");

        let entries = match std::fs::read_dir(&rate_limits_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                tracing::debug!(
                    dir = %rate_limits_dir.display(),
                    error = %e,
                    "mend: failed to read rate_limits directory for cleanup"
                );
                return Ok(());
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            let path = entry.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };

            // Only consider JSON files (token bucket files).
            if !name.ends_with(".json") {
                continue;
            }

            // Extract provider name from filename (e.g., "anthropic.json" -> "anthropic").
            let provider = match name.strip_suffix(".json") {
                Some(p) => p,
                None => continue,
            };

            // Check if provider exists in config.
            let provider_in_config = self.limits_config.providers.contains_key(provider);

            if !provider_in_config {
                // Provider no longer in config — remove the file.
                let age_secs = match file_age(&path) {
                    Some(age) => age.as_secs(),
                    None => continue,
                };

                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        tracing::info!(
                            provider,
                            path = %path.display(),
                            age_secs,
                            "removed rate limit state file for provider not in config"
                        );

                        let _ = self.telemetry.emit(
                            EventKind::MendRateLimitCleaned {
                                provider: provider.to_string(),
                                age_secs,
                            },
                            chrono::Utc::now(),
                        );

                        summary.rate_limit_providers_removed += 1;
                        summary.rate_limits_cleaned += 1;
                    }
                    Err(e) => {
                        tracing::warn!(
                            provider,
                            path = %path.display(),
                            error = %e,
                            "failed to remove rate limit state file"
                        );
                    }
                }
                continue;
            }

            // Provider is in config — check if last_refill is stale (> 1 hour old).
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!(
                        provider,
                        path = %path.display(),
                        error = %e,
                        "failed to read rate limit state file"
                    );
                    continue;
                }
            };

            let mut bucket: TokenBucket = match serde_json::from_str(&content) {
                Ok(b) => b,
                Err(e) => {
                    tracing::debug!(
                        provider,
                        path = %path.display(),
                        error = %e,
                        "failed to parse rate limit state file"
                    );
                    continue;
                }
            };

            let last_refill_age = match Utc::now()
                .signed_duration_since(bucket.last_refill)
                .to_std()
            {
                Ok(d) => d,
                Err(_) => {
                    tracing::debug!(provider, "last_refill is in the future, skipping reset");
                    continue;
                }
            };

            const STALE_THRESHOLD: Duration = Duration::from_secs(3600); // 1 hour

            if last_refill_age > STALE_THRESHOLD {
                // Stale token bucket — reset to full capacity.
                let age_secs = last_refill_age.as_secs();
                bucket.tokens = bucket.capacity as f64;
                bucket.last_refill = Utc::now();

                match serde_json::to_string_pretty(&bucket) {
                    Ok(json) => {
                        if let Err(e) = std::fs::write(&path, &json) {
                            tracing::warn!(
                                provider,
                                path = %path.display(),
                                error = %e,
                                "failed to write reset rate limit state file"
                            );
                            continue;
                        }

                        tracing::info!(
                            provider,
                            age_secs,
                            capacity = bucket.capacity,
                            "reset stale rate limit state to full capacity"
                        );

                        let _ = self.telemetry.emit(
                            EventKind::MendRateLimitProviderReset {
                                provider: provider.to_string(),
                                age_secs,
                            },
                            chrono::Utc::now(),
                        );

                        summary.rate_limit_providers_reset += 1;
                        summary.rate_limits_cleaned += 1;
                    }
                    Err(e) => {
                        tracing::warn!(
                            provider,
                            error = %e,
                            "failed to serialize reset rate limit state"
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// Run `br doctor` to check database health. If issues are found,
    /// escalate through the recovery pipeline:
    ///
    /// 1. `br doctor` (check only) → if warnings found:
    /// 2. `br doctor --repair` → if fails:
    /// 3. Full rebuild (rm .beads/beads.db + br sync --import + verify)
    ///
    /// If the full rebuild also fails, the JSONL itself may be corrupt.
    async fn check_db_health(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        // Step 1: Probe with `br doctor` (no repair).
        let check_result = store.doctor_check().await;

        let needs_repair = match check_result {
            Ok(report) => {
                // Doctor succeeded. If there are warnings, escalate to repair.
                !report.warnings.is_empty()
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if store.is_corruption_error(&msg) {
                    tracing::warn!(error = %e, "bead backend doctor detected corruption");
                    true
                } else {
                    // Non-corruption error (e.g., br not found). Propagate.
                    return Err(e);
                }
            }
        };

        if !needs_repair {
            return Ok(());
        }

        // Step 2: Try `br doctor --repair`.
        tracing::info!("database health check found issues, attempting repair");
        match store.doctor_repair().await {
            Ok(report) => {
                let warnings = report.warnings.len() as u32;
                let fixed = report.fixed.len() as u32;
                tracing::info!(warnings, fixed, "br doctor --repair completed");

                let _ = self.telemetry.emit(
                    EventKind::MendDbRepaired { warnings, fixed },
                    chrono::Utc::now(),
                );

                // Only mark as repaired if actual fixes were applied.
                // If warnings persist without fixes, returning WorkCreated would
                // cause an infinite restart loop without making progress.
                if fixed > 0 {
                    summary.db_repaired = true;
                    return Ok(());
                }

                // If doctor_repair succeeded but warnings persist without fixes,
                // escalate to full rebuild. This prevents repeated Mend cycles
                // where each evaluation calls doctor_repair which returns the
                // same unfixed warnings without making progress.
                if !report.warnings.is_empty() {
                    tracing::warn!(
                        warnings,
                        "doctor --repair succeeded but warnings persist without fixes, escalating to full rebuild"
                    );
                } else {
                    // No warnings and no fixes - DB is clean, no work needed.
                    return Ok(());
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "br doctor --repair failed, attempting full rebuild"
                );
            }
        }

        // Step 3: Full rebuild — rm db + br sync --import + verify.
        match store.full_rebuild().await {
            Ok(()) => {
                tracing::info!("database fully rebuilt from JSONL");

                let timestamp = Utc::now();
                tracing::debug!(
                    event_type = "mend.db_rebuilt",
                    timestamp = %timestamp.format("%Y-%m-%dT%H:%M:%S%.3fZ"),
                    "captured timestamp for database rebuild telemetry event"
                );
                let _ = self.telemetry.emit(EventKind::MendDbRebuilt, timestamp);

                summary.db_rebuilt = true;
                Ok(())
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "full database rebuild failed — JSONL may be corrupt"
                );
                Err(e)
            }
        }
    }

    // ── Step 0.5: Dependency cycle breaking ─────────────────────────────────────

    /// Detect and break dependency cycles in the bead store.
    ///
    /// This function runs as Step 0.5 in the Mend strand, BEFORE the stale-claim
    /// sweep (Step 1). This ordering ensures that beads freed by cycle breaking
    /// are ranked in the same cycle as beads freed by stale-claim cleanup.
    ///
    /// The cycle-breaking algorithm:
    /// 1. Build a directed graph from all "blocks" dependencies
    /// 2. Detect cycles using depth-first search
    /// 3. For each cycle, select the edge to break by newest timestamp
    /// 4. Remove that edge and append notes to both beads
    /// 5. Emit telemetry for the broken cycle
    ///
    /// The algorithm is idempotent: running it multiple times on the same cycle
    /// will produce the same result (the same edge is removed each time).
    ///
    /// # Arguments
    /// * `store` - The bead store to query and modify
    /// * `summary` - Mend summary to update with cycle count
    ///
    /// # Returns
    /// * `Ok(())` - All detected cycles were processed
    /// * `Err(anyhow::Error)` - Store read/write failure
    async fn break_dependency_cycles(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        let all_beads = store.list_all().await?;

        // Build a lookup for bead timestamps
        let mut bead_timestamps: std::collections::HashMap<BeadId, DateTime<Utc>> =
            std::collections::HashMap::new();

        for bead in &all_beads {
            bead_timestamps.insert(bead.id.clone(), bead.updated_at);
        }

        // Detect cycles using DFS over the "blocks" graph (blocked → blocker)
        let cycles = detect_cycles(&blocks_graph(&all_beads));

        if cycles.is_empty() {
            return Ok(());
        }

        tracing::info!(
            cycle_count = cycles.len(),
            "mend: detected dependency cycles, breaking edges"
        );

        // For each cycle, select and remove the newest edge
        for cycle in &cycles {
            if cycle.len() < 2 {
                continue; // Skip invalid cycles
            }

            // Find the edge to break: newest timestamp (ties: lexically largest blocked_id)
            let mut newest_edge: Option<(BeadId, BeadId)> = None;
            let mut newest_timestamp = DateTime::<Utc>::MIN_UTC;

            // For each edge in the cycle (blocked -> blocker)
            for i in 0..cycle.len() {
                let blocked_id = &cycle[i];
                let blocker_id = &cycle[(i + 1) % cycle.len()];

                if let Some(&timestamp) = bead_timestamps.get(blocked_id) {
                    // Update if this edge is newer, or same timestamp but lexically larger blocked_id
                    let is_newer = timestamp > newest_timestamp
                        || (timestamp == newest_timestamp
                            && newest_edge
                                .as_ref()
                                .map(|(id, _): &(BeadId, _)| id.as_ref() < blocked_id.as_ref())
                                .unwrap_or(true));

                    if is_newer {
                        newest_timestamp = timestamp;
                        newest_edge = Some((blocked_id.clone(), blocker_id.clone()));
                    }
                }
            }

            if let Some((blocked_id, blocker_id)) = newest_edge {
                tracing::info!(
                    blocked_id = %blocked_id,
                    blocker_id = %blocker_id,
                    cycle_len = cycle.len(),
                    "mend: breaking dependency cycle by removing edge"
                );

                // Remove the dependency
                match store.remove_dependency(&blocked_id, &blocker_id).await {
                    Ok(()) => {
                        // Emit telemetry for the broken cycle
                        let _ = self.telemetry.emit(
                            EventKind::MendCycleBroken {
                                blocked_id: blocked_id.clone(),
                                blocker_id: blocker_id.clone(),
                                cycle_len: cycle.len(),
                            },
                            chrono::Utc::now(),
                        );

                        // Append notes to both beads
                        let note = format!(
                            "cycle broken (Phase 19.7): removed {} ← {}",
                            blocked_id, blocker_id
                        );

                        // Try to add notes to both beads (best-effort - don't fail if notes update fails)
                        for bead_id in [&blocked_id, &blocker_id] {
                            if let Err(e) = self.append_bead_notes(store, bead_id, &note).await {
                                tracing::debug!(
                                    bead_id = %bead_id,
                                    error = %e,
                                    "mend: failed to append notes for broken cycle"
                                );
                            }
                        }

                        summary.cycles_broken += 1;
                    }
                    Err(e) => {
                        tracing::warn!(
                            blocked_id = %blocked_id,
                            blocker_id = %blocker_id,
                            error = %e,
                            "mend: failed to remove dependency edge for cycle breaking"
                        );
                        // Continue processing other cycles
                    }
                }
            }
        }

        Ok(())
    }

    /// Append a note through the configured bead store.
    ///
    /// This is a best-effort operation - failures are logged but not treated
    /// as fatal errors since note attachment is not critical to cycle breaking.
    ///
    /// # Arguments
    /// * `store` - The configured bead store
    /// * `bead_id` - The bead to update
    /// * `note` - The note text to append
    ///
    /// # Returns
    /// * `Ok(())` - Note was appended successfully
    /// * `Err(anyhow::Error)` - Note append failed
    async fn append_bead_notes(
        &self,
        store: &dyn BeadStore,
        bead_id: &BeadId,
        note: &str,
    ) -> Result<()> {
        store.append_notes(bead_id, note).await
    }

    // ── Step 6.5: Autonomous triage - orphaned split-children cleanup ──────────────

    /// Close open `split-child` beads whose labeled parent and every dependent are closed.
    ///
    /// This cleans up split-children that became orphaned when their parents were closed.
    /// A child without dependents is only eligible once its `parent-<id>` target
    /// is done. During auto-split, children are created before the parent back-edge.
    async fn triage_orphaned_split_children(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        let all_beads = store.list_all().await?;

        // Build a map of bead statuses for quick lookup
        use std::collections::HashMap;
        let bead_statuses: HashMap<BeadId, BeadStatus> = all_beads
            .iter()
            .map(|b| (b.id.clone(), b.status.clone()))
            .collect();

        // Build a map of beads to their dependents
        let mut dependents_map: HashMap<BeadId, Vec<BeadId>> = HashMap::new();
        for bead in &all_beads {
            for dep in &bead.dependencies {
                if dep.dependency_type == "blocks" {
                    dependents_map
                        .entry(dep.id.clone())
                        .or_default()
                        .push(bead.id.clone());
                }
            }
        }

        for bead in &all_beads {
            // Only check open beads with the split-child label
            if bead.status != BeadStatus::Open {
                continue;
            }

            if !bead.labels.iter().any(|l| l == "split-child") {
                continue;
            }

            // The parent back-edge is wired only after all children are created.
            // Until the labeled parent is done, a child with no dependents may
            // simply be waiting for that edge (or for the next child in the chain).
            let Some(parent_id) = bead
                .labels
                .iter()
                .find_map(|label| label.strip_prefix("parent-"))
            else {
                continue;
            };
            if !bead_statuses
                .get(&BeadId::from(parent_id))
                .is_some_and(BeadStatus::is_done)
            {
                continue;
            }

            // Get all dependents of this bead
            let dependents = dependents_map
                .get(&bead.id)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);

            // Once the parent is done, zero dependents are safe to clean up too.
            let all_dependents_closed = dependents.is_empty()
                || dependents.iter().all(|dep_id| {
                    bead_statuses
                        .get(dep_id)
                        .map(|s| s.is_done())
                        .unwrap_or(false)
                });

            if all_dependents_closed {
                // This is an orphaned split-child - close it
                tracing::info!(
                    bead_id = %bead.id,
                    dependents_count = dependents.len(),
                    "closing orphaned split-child (all dependents are closed)"
                );

                match store
                    .close(&bead.id, "orphaned split-child (Phase 19.7)")
                    .await
                {
                    Ok(()) => {
                        let _ = self.telemetry.emit(
                            EventKind::MendTriageOrphanClosed {
                                bead_id: bead.id.clone(),
                            },
                            chrono::Utc::now(),
                        );
                        summary.triage_orphans_closed += 1;
                    }
                    Err(e) => {
                        tracing::warn!(
                            bead_id = %bead.id,
                            error = %e,
                            "failed to close orphaned split-child"
                        );
                    }
                }
            }
        }

        Ok(())
    }

    // ── Step 6.6: Autonomous triage - stale worker-created P3/P4 bead cleanup ───────

    /// Defer P3/P4 beads created by worker identities with no update for 30 days.
    ///
    /// Worker-created beads are identified by their actor matching the pattern
    /// `<agent>-<identifier>`. Human-authored beads (created by users) are only
    /// reported in a `mend.stale_report` event and are NOT deferred.
    ///
    /// Staleness threshold: 30 days without an `updated_at` change.
    async fn triage_stale_worker_created_beads(
        &self,
        store: &dyn BeadStore,
        summary: &mut MendSummary,
    ) -> Result<()> {
        let all_beads = store.list_all().await?;
        let now = Utc::now();
        let stale_threshold = chrono::Duration::days(30);

        // Separate worker-created and human-authored stale beads
        let mut worker_stale_beads: Vec<&Bead> = Vec::new();
        let mut human_stale_beads: Vec<String> = Vec::new();

        // Regex to match worker identities: <agent>-<identifier>
        // This matches patterns like "claude-test-worker", "echo-test-worker", etc.
        let worker_identity_regex = regex::Regex::new(r"^[a-z]+-[a-z0-9]+(-[a-z0-9]+)*$")
            .map_err(|e| anyhow::anyhow!("failed to compile worker identity regex: {}", e))?;

        for bead in &all_beads {
            // Only check open P3 or P4 beads
            if bead.status != BeadStatus::Open {
                continue;
            }

            if bead.priority != 3 && bead.priority != 4 {
                continue;
            }

            // Check if bead is stale (no update for 30 days)
            let age = now.signed_duration_since(bead.updated_at);
            if age < stale_threshold {
                continue;
            }

            // Check if this is a worker-created or human-authored bead
            // Worker-created beads have comments with author matching <agent>-<identifier>
            let is_worker_created = bead.comments.iter().any(|comment| {
                // Comments from workers typically have author matching the pattern
                worker_identity_regex.is_match(&comment.author)
            });

            if is_worker_created {
                worker_stale_beads.push(bead);
            } else {
                human_stale_beads.push(bead.id.as_ref().to_string());
            }
        }

        // Process worker-created stale beads - defer them and add 'stale' label
        for bead in worker_stale_beads {
            let age_days = now.signed_duration_since(bead.updated_at).num_days().max(0) as u64;

            tracing::info!(
                bead_id = %bead.id,
                age_days,
                priority = bead.priority,
                "deferring stale worker-created P3/P4 bead"
            );

            // Defer the bead
            // Note: We need to implement bead deferral in the BeadStore trait
            // For now, we'll add a 'stale' label and note
            match store.add_label(&bead.id, "stale").await {
                Ok(()) => {
                    // Add a note about the deferral
                    let note = format!(
                        "Stale worker-created P{0} bead: no update for {1} days (Phase 19.7)",
                        bead.priority, age_days
                    );

                    if let Err(e) = self.append_bead_notes(store, &bead.id, &note).await {
                        tracing::debug!(
                            bead_id = %bead.id,
                            error = %e,
                            "mend: failed to append notes for stale bead"
                        );
                    }

                    let _ = self.telemetry.emit(
                        EventKind::MendTriageStaleDeferred {
                            bead_id: bead.id.clone(),
                            age_days,
                        },
                        chrono::Utc::now(),
                    );

                    summary.triage_stale_deferred += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        bead_id = %bead.id,
                        error = %e,
                        "failed to add stale label to worker-created bead"
                    );
                }
            }
        }

        // Emit a report for human-authored stale beads (read-only, no changes)
        if !human_stale_beads.is_empty() {
            tracing::info!(
                count = human_stale_beads.len(),
                "human-authored stale P3/P4 beads detected (reported only, not deferred)"
            );

            let _ = self.telemetry.emit(
                EventKind::MendTriageStaleReport {
                    human_authored_count: human_stale_beads.len() as u32,
                    stale_beads: human_stale_beads.clone(),
                },
                chrono::Utc::now(),
            );

            summary.triage_stale_reported += human_stale_beads.len() as u32;
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl super::Strand for MendStrand {
    fn name(&self) -> &str {
        "mend"
    }

    #[tracing::instrument(
        name = "strand.mend",
        skip(self, store),
        fields(
            needle.strand.name = "mend",
            needle.strand.result = tracing::field::Empty,
            needle.strand.duration_ms = tracing::field::Empty,
        )
    )]
    async fn evaluate(&self, store: &dyn BeadStore, exclusions: &HashSet<BeadId>) -> StrandResult {
        let start = std::time::Instant::now();
        let mut summary = MendSummary::default();

        // Check if the home bead store exists. If not, skip this strand.
        // This distinguishes between "no home store configured" (expected for
        // roam-only workers) and "home store is broken" (unexpected error).
        if !store.has_valid_store() {
            tracing::info!(
                "Home workspace has no .beads/ directory — skipping Mend strand \
                 (expected for roam-only workers)"
            );
            return StrandResult::Skipped {
                reason: "no_home_store".to_string(),
            };
        }

        // Step 0.5: Dependency cycle breaking.
        // Must run BEFORE stale-claim sweep so freed roots are ranked in the same cycle.
        if let Err(e) = self.break_dependency_cycles(store, &mut summary).await {
            tracing::warn!(error = %e, "mend: dependency cycle breaking failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 1: Stale claim cleanup via peer monitoring.
        if let Err(e) = self.cleanup_stale_claims(store, &mut summary).await {
            tracing::warn!(error = %e, "mend: stale claim cleanup failed");
            return StrandResult::Error(StrandError::StoreError(e));
        }

        // Step 1.5: Agent log file cleanup.
        // Must run BEFORE orphaned in-progress cleanup so that logs for in-progress
        // beads are preserved (they're still InProgress when we check).
        if let Err(e) = self.cleanup_old_agent_logs(store, &mut summary).await {
            tracing::warn!(error = %e, "mend: agent log cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 2: Orphaned in-progress bead recovery (registry-based).
        if let Err(e) = self.cleanup_orphaned_in_progress(store, &mut summary).await {
            tracing::warn!(error = %e, "mend: orphaned in-progress cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 2.3: Stale assignee cleanup on open beads.
        if let Err(e) = self
            .cleanup_stale_assignees_on_open_beads(store, &mut summary)
            .await
        {
            tracing::warn!(error = %e, "mend: stale assignee cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 2.4: Migrate legacy manual-blocked open beads to ADR-022
        // quarantine labels and clear the backend overlay.
        if let Err(e) = self.migrate_manual_blocked(store, &mut summary).await {
            tracing::warn!(error = %e, "mend: manual-block migration failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 2.5: Orphaned heartbeat file removal.
        if let Err(e) = self.cleanup_orphaned_heartbeats(&mut summary) {
            tracing::warn!(error = %e, "mend: orphaned heartbeat cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 3: Orphaned lock file removal.
        if let Err(e) = self.cleanup_orphaned_locks(&mut summary) {
            tracing::warn!(error = %e, "mend: orphaned lock cleanup failed");
            return StrandResult::Error(StrandError::StoreError(e));
        }

        // Step 4: Dependency link repair.
        if let Err(e) = self.cleanup_stale_dependencies(store, &mut summary).await {
            tracing::warn!(error = %e, "mend: dependency cleanup failed");
            return StrandResult::Error(StrandError::StoreError(e));
        }

        // Step 4.5: Dead worker registry cleanup.
        if let Err(e) = self.cleanup_dead_workers(&mut summary) {
            tracing::warn!(error = %e, "mend: dead worker cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 5: Trace retention cleanup.
        if let Err(e) = self.cleanup_old_traces(&mut summary) {
            tracing::warn!(error = %e, "mend: trace cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 5.5: Learning consolidation.
        if let Err(e) = self.cleanup_learnings(&mut summary) {
            tracing::warn!(error = %e, "mend: learning cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 5.75: Idle worker flagging.
        if let Err(e) = self.flag_idle_workers(&mut summary) {
            tracing::warn!(error = %e, "mend: idle worker flagging failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 5.875: Rate limiter state cleanup.
        if let Err(e) = self.cleanup_rate_limit_state(&mut summary) {
            tracing::warn!(error = %e, "mend: rate limit state cleanup failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 6: Database health check.
        if let Err(e) = self.check_db_health(store, &mut summary).await {
            tracing::warn!(error = %e, "mend: database health check failed");
            // DB check failure is non-fatal — continue with the summary.
        }

        // Step 6.5: Autonomous triage - orphaned split-children cleanup.
        if let Err(e) = self
            .triage_orphaned_split_children(store, &mut summary)
            .await
        {
            tracing::warn!(error = %e, "mend: orphaned split-child triage failed");
            // Non-fatal — continue with remaining steps.
        }

        // Step 6.6: Autonomous triage - stale worker-created P3/P4 bead cleanup.
        if let Err(e) = self
            .triage_stale_worker_created_beads(store, &mut summary)
            .await
        {
            tracing::warn!(error = %e, "mend: stale worker-created bead triage failed");
            // Non-fatal — continue with remaining steps.
        }

        // Emit cycle summary telemetry.
        let _ = self.telemetry.emit(
            EventKind::MendCycleSummary {
                beads_released: summary.beads_released,
                locks_removed: summary.locks_removed,
                deps_cleaned: summary.deps_cleaned,
                cycles_broken: summary.cycles_broken,
                db_repaired: summary.db_repaired,
                db_rebuilt: summary.db_rebuilt,
                agent_logs_cleaned: summary.agent_logs_cleaned,
                zero_activity_logs_cleaned: summary.zero_activity_logs_cleaned,
                traces_pruned: summary.traces_pruned,
                traces_deleted: summary.traces_cleaned,
                workers_deregistered: summary.workers_deregistered,
                idle_workers_flagged: summary.idle_workers_flagged,
                rate_limits_cleaned: summary.rate_limits_cleaned,
                assignees_cleared: summary.assignees_cleared,
                triage_orphans_closed: summary.triage_orphans_closed,
                triage_stale_deferred: summary.triage_stale_deferred,
                triage_stale_reported: summary.triage_stale_reported,
            },
            chrono::Utc::now(),
        );

        let result = if summary.did_work() {
            tracing::info!(
                beads_released = summary.beads_released,
                locks_removed = summary.locks_removed,
                deps_cleaned = summary.deps_cleaned,
                cycles_broken = summary.cycles_broken,
                db_repaired = summary.db_repaired,
                db_rebuilt = summary.db_rebuilt,
                agent_logs_cleaned = summary.agent_logs_cleaned,
                traces_pruned = summary.traces_pruned,
                traces_deleted = summary.traces_cleaned,
                "mend performed cleanup — restarting waterfall"
            );
            StrandResult::WorkCreated
        } else {
            tracing::debug!("mend found nothing to clean");
            StrandResult::NoWork
        };

        // Record result and duration on the span
        let duration_ms = start.elapsed().as_millis() as u64;
        tracing::Span::current().record("needle.strand.result", format!("{:?}", result));
        tracing::Span::current().record("needle.strand.duration_ms", duration_ms);

        result
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Build the directed "blocks" graph from bead dependency records.
///
/// Each bead's `dependencies` lists its blockers (`BrDependency::id` carries
/// the serde alias `blocker`), so every `blocks` record yields an edge
/// blocked → blocker. Non-`blocks` records (e.g. `related`) carry no
/// readiness semantics and are not graph edges.
fn blocks_graph(all_beads: &[Bead]) -> std::collections::HashMap<BeadId, Vec<BeadId>> {
    let mut graph: std::collections::HashMap<BeadId, Vec<BeadId>> =
        std::collections::HashMap::new();

    for bead in all_beads {
        for dep in &bead.dependencies {
            if dep.dependency_type == "blocks" {
                graph
                    .entry(bead.id.clone())
                    .or_default()
                    .push(dep.id.clone());
            }
        }
    }

    graph
}

/// Detect cycles in a dependency graph.
///
/// Returns a list of cycles, where each cycle is a vector of bead IDs in order.
fn detect_cycles(graph: &std::collections::HashMap<BeadId, Vec<BeadId>>) -> Vec<Vec<BeadId>> {
    let mut cycles = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut rec_stack = std::collections::HashSet::new();
    let mut path = Vec::new();
    let mut path_set = std::collections::HashSet::new();

    // HashMap iteration order is randomized per process, and the DFS root
    // order decides which back edges surface as cycles — iterate roots in
    // lexicographic order so the same graph always yields the same cycles.
    let mut roots: Vec<&BeadId> = graph.keys().collect();
    roots.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));

    for node in roots {
        if !visited.contains(node) {
            dfs_cycle_detection(
                node,
                graph,
                &mut visited,
                &mut rec_stack,
                &mut path,
                &mut path_set,
                &mut cycles,
            );
        }
    }

    cycles
}

/// Depth-first search helper for cycle detection.
fn dfs_cycle_detection<'a>(
    node: &'a BeadId,
    graph: &'a std::collections::HashMap<BeadId, Vec<BeadId>>,
    visited: &mut std::collections::HashSet<&'a BeadId>,
    rec_stack: &mut std::collections::HashSet<&'a BeadId>,
    path: &mut Vec<&'a BeadId>,
    path_set: &mut std::collections::HashSet<&'a BeadId>,
    cycles: &mut Vec<Vec<BeadId>>,
) {
    visited.insert(node);
    rec_stack.insert(node);
    path.push(node);
    path_set.insert(node);

    if let Some(neighbors) = graph.get(node) {
        for neighbor in neighbors {
            if !visited.contains(neighbor) {
                dfs_cycle_detection(neighbor, graph, visited, rec_stack, path, path_set, cycles);
            } else if rec_stack.contains(neighbor) {
                // Found a cycle - extract it from the path
                let cycle_start = path.iter().position(|n| *n == neighbor).unwrap();
                let cycle: Vec<BeadId> = path[cycle_start..].iter().map(|&id| id.clone()).collect();

                // Only add unique cycles
                if !cycles.iter().any(|c| c == &cycle) {
                    cycles.push(cycle);
                }
            }
        }
    }

    path.pop();
    path_set.remove(node);
    rec_stack.remove(node);
}

// ──────────────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Get the age of a file based on its modification time.
fn file_age(path: &Path) -> Option<Duration> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

/// Try to acquire an exclusive flock on a file (non-blocking).
///
/// Returns `Ok(Some(file))` if acquired, `Ok(None)` if held by another process.
fn try_acquire_flock(path: &Path) -> Result<Option<std::fs::File>> {
    use fs2::FileExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;

    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bead_store::{Filters, RepairReport};
    use crate::health::{BeadExecution, ExecutorLookup, HeartbeatData};
    use crate::telemetry::test_utils::{MemorySink, TestHelper};
    use crate::test_fixtures::fixture_root;
    use crate::types::{Bead, BeadId, BrDependency, ClaimResult, ClaimStatus, WorkerState};

    use async_trait::async_trait;
    use chrono::{DateTime, TimeZone, Utc};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    // ── Mock bead store ─────────────────────────────────────────────────────

    struct MockBeadStore {
        all_beads: Mutex<Vec<Bead>>,
        notes: Mutex<HashMap<BeadId, String>>,
        release_count: Arc<AtomicU32>,
        clear_assignee_count: Arc<AtomicU32>,
        recovery_conflicts: Mutex<HashSet<BeadId>>,
        claim_status_errors: Mutex<HashSet<BeadId>>,
        claim_snapshots: Mutex<HashMap<BeadId, ClaimStatus>>,
        recovery_current: Mutex<HashMap<BeadId, ClaimStatus>>,
        recovery_observed: Mutex<Vec<(BeadId, ClaimStatus)>>,
        /// Warnings returned by doctor_check (probe-only).
        check_warnings: Vec<String>,
        /// If Some, doctor_repair succeeds with this report. If None, it fails.
        repair_report: Option<RepairReport>,
        /// Whether full_rebuild() should fail.
        rebuild_fails: bool,
    }

    impl MockBeadStore {
        fn new(beads: Vec<Bead>) -> (Self, Arc<AtomicU32>, Arc<AtomicU32>) {
            let release_count = Arc::new(AtomicU32::new(0));
            let clear_assignee_count = Arc::new(AtomicU32::new(0));
            (
                MockBeadStore {
                    all_beads: Mutex::new(beads),
                    notes: Mutex::new(HashMap::new()),
                    release_count: release_count.clone(),
                    clear_assignee_count: clear_assignee_count.clone(),
                    recovery_conflicts: Mutex::new(HashSet::new()),
                    claim_status_errors: Mutex::new(HashSet::new()),
                    claim_snapshots: Mutex::new(HashMap::new()),
                    recovery_current: Mutex::new(HashMap::new()),
                    recovery_observed: Mutex::new(Vec::new()),
                    check_warnings: vec![],
                    repair_report: Some(RepairReport::default()),
                    rebuild_fails: false,
                },
                release_count,
                clear_assignee_count,
            )
        }

        fn set_claim_snapshot(&self, id: BeadId, snapshot: ClaimStatus) {
            self.claim_snapshots.lock().unwrap().insert(id, snapshot);
        }

        fn set_claim_status_error(&self, id: BeadId) {
            self.claim_status_errors.lock().unwrap().insert(id);
        }

        fn set_recovery_current(&self, id: BeadId, snapshot: ClaimStatus) {
            self.recovery_current.lock().unwrap().insert(id, snapshot);
        }

        fn recovery_observed(&self) -> Vec<(BeadId, ClaimStatus)> {
            self.recovery_observed.lock().unwrap().clone()
        }

        /// doctor_check returns warnings → escalates to repair (which succeeds).
        fn with_doctor_report(mut self, report: RepairReport) -> Self {
            self.check_warnings = report.warnings.clone();
            self.repair_report = Some(report);
            self
        }

        /// doctor_check returns warnings, doctor_repair fails → full rebuild.
        fn with_repair_failure(mut self) -> Self {
            self.check_warnings = vec!["corruption detected".to_string()];
            self.repair_report = None;
            self.rebuild_fails = false;
            self
        }

        /// Everything fails → persistent corruption (ERRORED state).
        fn with_all_recovery_failure(mut self) -> Self {
            self.check_warnings = vec!["corruption detected".to_string()];
            self.repair_report = None;
            self.rebuild_fails = true;
            self
        }
    }

    #[async_trait]
    impl BeadStore for MockBeadStore {
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(self.all_beads.lock().unwrap().clone())
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented in mock")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented in mock")
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented in mock")
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("mend recovery must not use claimant-owned release")
        }
        async fn claim_status(&self, id: &BeadId) -> Result<ClaimStatus> {
            if self.claim_status_errors.lock().unwrap().contains(id) {
                anyhow::bail!("claim status unavailable for {id}");
            }
            if let Some(snapshot) = self.claim_snapshots.lock().unwrap().get(id).cloned() {
                return Ok(snapshot);
            }
            let beads = self.all_beads.lock().unwrap();
            let bead = beads
                .iter()
                .find(|bead| &bead.id == id)
                .ok_or_else(|| anyhow::anyhow!("bead not found: {id}"))?;
            Ok(ClaimStatus {
                status: bead.status.clone(),
                assignee: bead.assignee.clone(),
                revision: Some(1),
                claim_epoch: Some(1),
            })
        }
        async fn release_recovery(
            &self,
            id: &BeadId,
            expected: &ClaimStatus,
        ) -> Result<RecoveryReleaseOutcome> {
            self.recovery_observed
                .lock()
                .unwrap()
                .push((id.clone(), expected.clone()));
            if self.recovery_conflicts.lock().unwrap().contains(id) {
                return Ok(RecoveryReleaseOutcome::Conflict);
            }
            // Find and update the bead's status, simulating real bead store behavior.
            let mut beads = self.all_beads.lock().unwrap();
            if let Some(bead) = beads.iter_mut().find(|b| &b.id == id) {
                let current = self
                    .recovery_current
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| ClaimStatus {
                        status: bead.status.clone(),
                        assignee: bead.assignee.clone(),
                        revision: Some(1),
                        claim_epoch: Some(1),
                    });
                if current != *expected {
                    return Ok(RecoveryReleaseOutcome::Conflict);
                }
                // Only count releases for InProgress beads (real behavior).
                if bead.status == BeadStatus::InProgress {
                    bead.status = BeadStatus::Open;
                    bead.assignee = None;
                    self.release_count.fetch_add(1, Ordering::Relaxed);
                }
                Ok(RecoveryReleaseOutcome::Released)
            } else {
                anyhow::bail!("bead not found: {}", id)
            }
        }
        async fn close(&self, id: &BeadId, _reason: &str) -> Result<()> {
            // BeadStore::close defaults to an error ("configured bead backend
            // does not implement close"), so a mock that does not override it
            // silently turns every close-driven code path into a no-op — which
            // is why orphaned-split-child triage counted nothing.
            let mut beads = self.all_beads.lock().unwrap();
            match beads.iter_mut().find(|b| &b.id == id) {
                Some(bead) => {
                    bead.status = BeadStatus::Closed;
                    bead.assignee = None;
                    Ok(())
                }
                None => anyhow::bail!("bead not found: {}", id),
            }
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
            let beads = self.all_beads.lock().unwrap();
            beads
                .iter()
                .find(|bead| &bead.id == id)
                .map(|bead| bead.labels.clone())
                .ok_or_else(|| anyhow::anyhow!("bead not found: {}", id))
        }
        async fn add_label(&self, id: &BeadId, label: &str) -> Result<()> {
            let mut beads = self.all_beads.lock().unwrap();
            if let Some(bead) = beads.iter_mut().find(|bead| &bead.id == id) {
                if !bead.labels.iter().any(|existing| existing == label) {
                    bead.labels.push(label.to_string());
                }
                Ok(())
            } else {
                anyhow::bail!("bead not found: {}", id)
            }
        }
        async fn remove_label(&self, id: &BeadId, label: &str) -> Result<()> {
            let mut beads = self.all_beads.lock().unwrap();
            if let Some(bead) = beads.iter_mut().find(|bead| &bead.id == id) {
                bead.labels.retain(|existing| existing != label);
                Ok(())
            } else {
                anyhow::bail!("bead not found: {}", id)
            }
        }
        async fn create_bead(&self, _title: &str, _body: &str, _labels: &[&str]) -> Result<BeadId> {
            Ok(BeadId::from("mock-bead"))
        }
        async fn notes(&self, id: &BeadId) -> Result<Option<String>> {
            Ok(self.notes.lock().unwrap().get(id).cloned())
        }
        async fn append_notes(&self, id: &BeadId, note: &str) -> Result<()> {
            let mut notes = self.notes.lock().unwrap();
            let entry = notes.entry(id.clone()).or_default();
            if !entry.is_empty() {
                entry.push('\n');
            }
            entry.push_str(note);
            Ok(())
        }
        async fn doctor_repair(&self) -> Result<RepairReport> {
            match &self.repair_report {
                Some(r) => Ok(RepairReport {
                    warnings: r.warnings.clone(),
                    fixed: r.fixed.clone(),
                }),
                None => anyhow::bail!("database disk image is malformed"),
            }
        }
        async fn doctor_check(&self) -> Result<RepairReport> {
            Ok(RepairReport {
                warnings: self.check_warnings.clone(),
                fixed: vec![],
            })
        }
        async fn full_rebuild(&self) -> Result<()> {
            if self.rebuild_fails {
                anyhow::bail!("full rebuild failed: JSONL corrupt")
            } else {
                Ok(())
            }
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
        async fn clear_assignee(&self, id: &BeadId) -> Result<()> {
            // Find and update the bead's assignee, simulating real bead store behavior.
            let mut beads = self.all_beads.lock().unwrap();
            if let Some(bead) = beads.iter_mut().find(|b| &b.id == id) {
                bead.assignee = None;
                self.clear_assignee_count.fetch_add(1, Ordering::Relaxed);
                Ok(())
            } else {
                anyhow::bail!("bead not found: {}", id)
            }
        }

        async fn clear_manual_block(&self, id: &BeadId) -> Result<()> {
            let mut beads = self.all_beads.lock().unwrap();
            if let Some(bead) = beads.iter_mut().find(|bead| &bead.id == id) {
                bead.labels.retain(|label| label != "manual_blocked");
                Ok(())
            } else {
                anyhow::bail!("bead not found: {}", id)
            }
        }

        fn has_valid_store(&self) -> bool {
            true
        }
    }

    /// Failing bead store for error-path tests.
    struct FailingStore;

    #[async_trait]
    impl BeadStore for FailingStore {
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            anyhow::bail!("store error")
        }
        async fn list_all(&self) -> Result<Vec<Bead>> {
            anyhow::bail!("store error")
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("store error")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("store error")
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("store error")
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("store error")
        }
        async fn block(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("store error")
        }
        async fn flush(&self) -> Result<()> {
            Ok(())
        }
        async fn reopen(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn labels(&self, _id: &BeadId) -> Result<Vec<String>> {
            anyhow::bail!("store error")
        }
        async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            anyhow::bail!("store error")
        }
        async fn remove_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            anyhow::bail!("store error")
        }
        async fn create_bead(&self, _title: &str, _body: &str, _labels: &[&str]) -> Result<BeadId> {
            anyhow::bail!("store error")
        }
        async fn doctor_repair(&self) -> Result<RepairReport> {
            anyhow::bail!("store error")
        }
        async fn doctor_check(&self) -> Result<RepairReport> {
            anyhow::bail!("store error")
        }
        async fn full_rebuild(&self) -> Result<()> {
            anyhow::bail!("store error")
        }
        async fn add_dependency(&self, _blocker_id: &BeadId, _blocked_id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn remove_dependency(
            &self,
            _blocked_id: &BeadId,
            _blocker_id: &BeadId,
        ) -> Result<()> {
            anyhow::bail!("store error")
        }
        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("store error")
        }

        fn has_valid_store(&self) -> bool {
            true
        }
    }

    // ── Helpers ──────────────────────────────────────────────────────────────

    fn make_mend_strand(hb_dir: &Path, lock_dir: &Path, reg_dir: &Path) -> MendStrand {
        make_mend_strand_with_state(
            hb_dir,
            lock_dir,
            reg_dir,
            tempfile::tempdir().unwrap().path(),
        )
    }

    fn make_mend_strand_with_state(
        hb_dir: &Path,
        lock_dir: &Path,
        reg_dir: &Path,
        state_dir: &Path,
    ) -> MendStrand {
        MendStrand::new(
            MendConfig::default(),
            hb_dir.to_path_buf(),
            Duration::from_secs(300),
            lock_dir.to_path_buf(),
            "claude-test-worker".to_string(),
            Registry::new(reg_dir),
            Telemetry::new("claude-test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            state_dir.to_path_buf(),
            LimitsConfig::default(),
        )
    }

    fn make_bead_with_deps(id: &str, status: BeadStatus, deps: Vec<BrDependency>) -> Bead {
        let dt = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        Bead {
            id: BeadId::from(id),
            title: format!("Bead {id}"),
            body: None,
            priority: 1,
            status,
            assignee: None,
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: deps,
            dependents: vec![],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        }
    }

    fn make_dep(id: &str, status: &str, dep_type: &str) -> BrDependency {
        BrDependency {
            id: BeadId::from(id),
            title: format!("Dep {id}"),
            status: status.to_string(),
            priority: 1,
            dependency_type: dep_type.to_string(),
        }
    }

    fn make_in_progress_bead(id: &str, assignee: &str) -> Bead {
        let dt = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        Bead {
            id: BeadId::from(id),
            title: format!("Bead {id}"),
            body: None,
            priority: 1,
            status: BeadStatus::InProgress,
            assignee: Some(assignee.to_string()),
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        }
    }

    fn make_recent_in_progress_bead(id: &str, assignee: &str) -> Bead {
        let mut bead = make_in_progress_bead(id, assignee);
        bead.updated_at = Utc::now();
        bead
    }

    fn make_open_bead_with_assignee(id: &str, assignee: &str) -> Bead {
        let dt = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        Bead {
            id: BeadId::from(id),
            title: format!("Bead {id}"),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: Some(assignee.to_string()),
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        }
    }

    fn write_heartbeat(dir: &Path, data: &HeartbeatData) {
        let name = if data.qualified_id.is_empty() {
            &data.worker_id
        } else {
            &data.qualified_id
        };
        let path = dir.join(format!("{}.json", name));
        let json = serde_json::to_string(data).unwrap();
        std::fs::write(path, json).unwrap();
    }

    fn make_stale_heartbeat(worker_id: &str, pid: u32, bead_id: Option<&str>) -> HeartbeatData {
        let current_bead = bead_id.map(BeadId::from);
        HeartbeatData {
            worker_id: worker_id.to_string(),
            qualified_id: format!("claude-{}", worker_id),
            pid,
            state: WorkerState::Executing,
            current_bead,
            workspace: fixture_root("test"),
            last_heartbeat: Utc::now() - chrono::Duration::seconds(600),
            started_at: Utc::now() - chrono::Duration::seconds(3600),
            beads_processed: 0,
            beads_completed: 0,
            session: worker_id.to_string(),
            is_idle: false,
            current_task: bead_id.map(|s| s.to_string()),
            model: "claude-sonnet-4".to_string(),
            heartbeat_file: None,
            // This fixture models an adapter that does not report activity.
            activity: None,
            claim_identity: None,
        }
    }

    fn heartbeat_for_claim(
        bead: &Bead,
        claim_bead_id: &str,
        session: &str,
        claim_epoch: Option<u64>,
        lease_expires_at: Option<DateTime<Utc>>,
    ) -> HeartbeatData {
        let assignee = bead.assignee.clone().unwrap();
        let workspace_identity = canonical_workspace_identity(&bead.workspace).unwrap();
        HeartbeatData {
            worker_id: assignee.clone(),
            qualified_id: assignee.clone(),
            pid: std::process::id(),
            state: WorkerState::Executing,
            current_bead: Some(BeadId::from(claim_bead_id)),
            workspace: bead.workspace.clone(),
            last_heartbeat: Utc::now(),
            started_at: Utc::now() - chrono::Duration::minutes(5),
            beads_processed: 1,
            beads_completed: 0,
            // `HeartbeatData.session` is the legacy reusable worker name;
            // unique process identity lives in `claim_identity`.
            session: "worker-name".to_string(),
            is_idle: false,
            current_task: Some(claim_bead_id.to_string()),
            model: "test-model".to_string(),
            heartbeat_file: None,
            activity: None,
            claim_identity: Some(HeartbeatClaimIdentity {
                worker_session_id: session.to_string(),
                attempt_id: format!("attempt-{session}"),
                bead_id: BeadId::from(claim_bead_id),
                workspace_identity,
                assignee,
                claim_epoch,
                lease_expires_at,
            }),
        }
    }

    use super::super::Strand;

    // ── Stale claim cleanup tests ────────────────────────────────────────────

    #[tokio::test]
    async fn crashed_peer_bead_released_returns_work_created() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Write a stale heartbeat with dead PID.
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat("dead-worker", 99_999_999, Some("nd-orphan")),
        );

        // Create an in-progress bead assigned to the dead worker.
        let bead = make_in_progress_bead("nd-orphan", "dead-worker");
        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after releasing crashed peer's bead, got: {result:?}"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn no_stale_peers_returns_no_work() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when nothing to clean, got: {result:?}"
        );
    }

    // ── Orphaned in-progress bead tests ─────────────────────────────────────

    /// Full unit matrix of [`classify_claim_ownership`], the classification
    /// needle-26205003 made Mend's only release authority for in-progress
    /// claims. Every (heartbeat, registry) evidence pair maps to exactly one
    /// verdict; in particular, no column of the matrix turns claim age into a
    /// release — the classifier never sees age, so it cannot promote an
    /// Unknown into a confirmed verdict.
    #[test]
    fn claim_ownership_evidence_matrix() {
        let claim = BeadId::from("nd-matrix-claim");
        let other = BeadId::from("nd-matrix-other");
        let now = Utc::now();

        /// Build heartbeat evidence exactly as the health lookup would:
        /// `heartbeat_fresh` mirrors the lookup's TTL verdict on
        /// `last_heartbeat`, so the pair stays self-consistent.
        fn hb(
            current_bead: Option<&BeadId>,
            last_heartbeat: DateTime<Utc>,
            heartbeat_fresh: bool,
            pid_alive: bool,
        ) -> Option<ExecutorLookup> {
            Some(ExecutorLookup::Present(BeadExecution {
                current_bead: current_bead.cloned(),
                last_heartbeat,
                heartbeat_fresh,
                pid_alive,
            }))
        }

        // ── ConfirmedCurrent: a fresh live heartbeat names this exact bead ──
        // Current wins against every registry view, including a registry that
        // says the assignee is dead — the registry is a lagging projection,
        // the heartbeat is the worker itself speaking.
        for registry in [
            RegistryLiveness::RegisteredAlive,
            RegistryLiveness::RegisteredDead,
            RegistryLiveness::Unregistered,
            RegistryLiveness::Unread,
        ] {
            let evidence = hb(Some(&claim), now, true, true);
            assert_eq!(
                classify_claim_ownership(&claim, evidence.as_ref(), registry, now),
                ClaimOwnership::ConfirmedCurrent,
                "fresh live heartbeat naming the claim is current regardless of {registry:?}"
            );
        }

        // Fresh idle/other-work heartbeats are not bound to this claim. Even
        // a dead registry entry cannot override positive heartbeat liveness.
        for current_bead in [None, Some(&other)] {
            for registry in [
                RegistryLiveness::RegisteredAlive,
                RegistryLiveness::RegisteredDead,
                RegistryLiveness::Unregistered,
                RegistryLiveness::Unread,
            ] {
                let evidence = hb(current_bead, now, true, true);
                assert_eq!(
                    classify_claim_ownership(&claim, evidence.as_ref(), registry, now),
                    ClaimOwnership::Unknown {
                        heartbeat: UndeterminedHeartbeat::ClaimIdentityUnknown,
                        registry,
                    },
                    "live nonmatching heartbeat must stay Unknown: {current_bead:?}, {registry:?}"
                );
            }
        }

        // ── ConfirmedDead: positive process evidence ────────────────────────
        // A dead heartbeat PID is authoritative regardless of the heartbeat's
        // timestamp — even a heartbeat naming this very claim, and even when
        // the registry still lists the assignee as alive.
        let dead_pid_stale_naming_claim = hb(
            Some(&claim),
            now - chrono::Duration::seconds(600),
            false,
            false,
        );
        for registry in [
            RegistryLiveness::RegisteredAlive,
            RegistryLiveness::RegisteredDead,
            RegistryLiveness::Unregistered,
            RegistryLiveness::Unread,
        ] {
            assert_eq!(
                classify_claim_ownership(
                    &claim,
                    dead_pid_stale_naming_claim.as_ref(),
                    registry,
                    now
                ),
                ClaimOwnership::ConfirmedDead {
                    evidence: DeadProcessEvidence::HeartbeatPid
                },
                "dead heartbeat PID is release evidence regardless of {registry:?}"
            );
        }
        // With no readable heartbeat at all, a registry entry whose PID was
        // positively verified dead is the remaining death confirmation.
        for evidence in [
            None,
            Some(ExecutorLookup::Missing),
            Some(ExecutorLookup::Unparseable),
        ] {
            assert_eq!(
                classify_claim_ownership(
                    &claim,
                    evidence.as_ref(),
                    RegistryLiveness::RegisteredDead,
                    now
                ),
                ClaimOwnership::ConfirmedDead {
                    evidence: DeadProcessEvidence::RegistryPid
                },
                "no heartbeat + dead registry PID confirms death ({evidence:?})"
            );
        }

        // ── Unknown: everything that does not prove ownership ended ────────
        // Each row pins both discriminants — they are the decisive evidence
        // the Unknown telemetry emits.
        let unknown_cases: Vec<(
            Option<ExecutorLookup>,
            UndeterminedHeartbeat,
            RegistryLiveness,
        )> = vec![
            // Lookup unavailable (not configured or the read itself failed).
            (
                None,
                UndeterminedHeartbeat::LookupUnavailable,
                RegistryLiveness::RegisteredAlive,
            ),
            (
                None,
                UndeterminedHeartbeat::LookupUnavailable,
                RegistryLiveness::Unregistered,
            ),
            (
                None,
                UndeterminedHeartbeat::LookupUnavailable,
                RegistryLiveness::Unread,
            ),
            // No heartbeat file for the assignee — absence of evidence,
            // including the classic "unregistered assignee" that used to be
            // reaped as an orphan.
            (
                Some(ExecutorLookup::Missing),
                UndeterminedHeartbeat::Missing,
                RegistryLiveness::RegisteredAlive,
            ),
            (
                Some(ExecutorLookup::Missing),
                UndeterminedHeartbeat::Missing,
                RegistryLiveness::Unregistered,
            ),
            (
                Some(ExecutorLookup::Missing),
                UndeterminedHeartbeat::Missing,
                RegistryLiveness::Unread,
            ),
            // A heartbeat file exists but will not parse.
            (
                Some(ExecutorLookup::Unparseable),
                UndeterminedHeartbeat::Unparseable,
                RegistryLiveness::RegisteredAlive,
            ),
            (
                Some(ExecutorLookup::Unparseable),
                UndeterminedHeartbeat::Unparseable,
                RegistryLiveness::Unregistered,
            ),
            // Stale heartbeat from a live PID: a live-but-silent worker under
            // the assignee's name is the stuck-peer state Mend must not reap.
            // It stays unknown even naming this claim, even past any age, and
            // even when the registry says the assignee is dead.
            (
                hb(
                    Some(&claim),
                    now - chrono::Duration::seconds(600),
                    false,
                    true,
                ),
                UndeterminedHeartbeat::Stale,
                RegistryLiveness::RegisteredAlive,
            ),
            (
                hb(
                    Some(&claim),
                    now - chrono::Duration::seconds(600),
                    false,
                    true,
                ),
                UndeterminedHeartbeat::Stale,
                RegistryLiveness::RegisteredDead,
            ),
            (
                hb(None, now - chrono::Duration::seconds(600), false, true),
                UndeterminedHeartbeat::Stale,
                RegistryLiveness::Unregistered,
            ),
            // A heartbeat timestamped beyond the skew tolerance cannot be
            // ordered against the claim at all — also not when the registry
            // says dead, and not even though it names this claim.
            (
                hb(
                    Some(&claim),
                    now + chrono::Duration::seconds(MAX_HEARTBEAT_CLOCK_SKEW_SECS + 60),
                    true,
                    true,
                ),
                UndeterminedHeartbeat::ClockSkewed,
                RegistryLiveness::RegisteredAlive,
            ),
            (
                hb(
                    Some(&claim),
                    now + chrono::Duration::seconds(MAX_HEARTBEAT_CLOCK_SKEW_SECS + 60),
                    true,
                    true,
                ),
                UndeterminedHeartbeat::ClockSkewed,
                RegistryLiveness::RegisteredDead,
            ),
        ];
        for (evidence, expected_heartbeat, expected_registry) in unknown_cases {
            assert_eq!(
                classify_claim_ownership(&claim, evidence.as_ref(), expected_registry, now),
                ClaimOwnership::Unknown {
                    heartbeat: expected_heartbeat,
                    registry: expected_registry,
                },
                "undetermined evidence must stay Unknown and carry its decisive reason"
            );
        }

        // A heartbeat just inside the skew tolerance is still orderable: it
        // decides rather than degrading to Unknown. (The boundary itself is
        // exercised above through the stale and fresh rows.)
        let slight_future = hb(
            Some(&claim),
            now + chrono::Duration::seconds(MAX_HEARTBEAT_CLOCK_SKEW_SECS / 2),
            true,
            true,
        );
        assert_eq!(
            classify_claim_ownership(
                &claim,
                slight_future.as_ref(),
                RegistryLiveness::RegisteredAlive,
                now
            ),
            ClaimOwnership::ConfirmedCurrent,
            "small forward skew stays decidable evidence"
        );
    }

    #[tokio::test]
    async fn shared_recovery_preserves_live_claims_with_nonmatching_heartbeats() {
        let state_dir = tempfile::tempdir().unwrap();
        let heartbeat_dir = state_dir.path().join("heartbeats");
        std::fs::create_dir(&heartbeat_dir).unwrap();
        let registry = Registry::new(state_dir.path());
        let now = Utc::now();
        let cases = [
            ("nd-preclaim-idle", "idle-worker", None, std::process::id()),
            (
                "nd-reused-worker",
                "reused-worker",
                Some("nd-other-work"),
                std::process::id(),
            ),
            ("nd-dead-worker", "dead-worker", None, 99_999_999),
        ];
        let mut beads = Vec::new();
        for (id, assignee, current_bead, pid) in cases {
            let mut heartbeat = make_stale_heartbeat(assignee, pid, current_bead);
            heartbeat.qualified_id = assignee.to_string();
            // The latest heartbeat can still advertise pre-claim idle/other
            // work when Explore observes the newly acquired claim.
            heartbeat.last_heartbeat = now - chrono::Duration::seconds(2);
            write_heartbeat(&heartbeat_dir, &heartbeat);
            let mut bead = make_recent_in_progress_bead(id, assignee);
            bead.updated_at = now;
            beads.push(bead);
        }
        let (store, release_count, _) = MockBeadStore::new(beads);
        let telemetry = TestHelper::new("shared-recovery-claim-race");

        let released = cleanup_orphaned_in_progress(
            &store,
            &registry,
            telemetry.telemetry(),
            Some(Duration::ZERO),
            Duration::from_secs(300),
        )
        .await
        .unwrap();

        assert_eq!(
            released, 1,
            "only the positively dead worker is recoverable"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 1);
        let remaining = store.all_beads.lock().unwrap();
        for bead in remaining.iter() {
            if bead.id == BeadId::from("nd-dead-worker") {
                assert_eq!(bead.status, BeadStatus::Open);
                assert_eq!(bead.assignee, None);
            } else {
                assert_eq!(bead.status, BeadStatus::InProgress);
                assert!(bead.assignee.is_some(), "live claim must remain assigned");
            }
        }
    }

    fn claim_identity_test_snapshot(bead: &Bead, claim_epoch: Option<u64>) -> ClaimStatus {
        ClaimStatus {
            status: BeadStatus::InProgress,
            assignee: bead.assignee.clone(),
            revision: Some(4),
            claim_epoch,
        }
    }

    fn assert_claim_identity_exact_match_normalizes_canonical_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut bead = make_in_progress_bead("nd-identity-exact", "claude-worker-name");
        bead.workspace = workspace.clone();
        let workspace_identity = canonical_workspace_identity(&workspace).unwrap();
        let mut heartbeat =
            heartbeat_for_claim(&bead, bead.id.as_ref(), "session-unique-1", Some(7), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let workspace_alias = temp.path().join("workspace-alias");
            symlink(&workspace, &workspace_alias).unwrap();
            heartbeat.workspace = workspace_alias;
        }

        let snapshot = claim_identity_test_snapshot(&bead, Some(7));
        let correlated =
            correlate_mend_claim_identity(&bead, &heartbeat, &snapshot, Some(&workspace_identity));

        assert_eq!(
            correlated,
            ClaimIdentityCorrelation::Exact(MendClaimIdentity {
                workspace: CanonicalWorkspaceIdentity(workspace_identity),
                bead_id: bead.id.clone(),
                assignee: QualifiedAssignee("claude-worker-name".to_string()),
                worker_session: WorkerSessionId("session-unique-1".to_string()),
                attempt: ClaimAttemptId("attempt-session-unique-1".to_string()),
                claim_epoch: ClaimEpoch(7),
            })
        );
    }

    fn assert_claim_identity_mismatch_in_any_field_is_not_exact() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut bead = make_in_progress_bead("nd-identity-target", "claude-worker-name");
        bead.workspace = workspace.clone();
        let workspace_identity = canonical_workspace_identity(&workspace).unwrap();
        let snapshot = claim_identity_test_snapshot(&bead, Some(7));
        let base = heartbeat_for_claim(&bead, bead.id.as_ref(), "session-unique-1", Some(7), None);

        let cases = [
            {
                let mut heartbeat = base.clone();
                heartbeat
                    .claim_identity
                    .as_mut()
                    .unwrap()
                    .workspace_identity = "sha256:wrong-workspace".to_string();
                (heartbeat, ClaimIdentityField::Workspace)
            },
            {
                let mut heartbeat = base.clone();
                heartbeat.claim_identity.as_mut().unwrap().bead_id = BeadId::from("nd-other-bead");
                (heartbeat, ClaimIdentityField::BeadId)
            },
            {
                let mut heartbeat = base.clone();
                heartbeat.claim_identity.as_mut().unwrap().assignee =
                    "claude-other-worker".to_string();
                (heartbeat, ClaimIdentityField::QualifiedAssignee)
            },
            {
                let mut heartbeat = base.clone();
                heartbeat.claim_identity.as_mut().unwrap().worker_session_id =
                    heartbeat.session.clone();
                (heartbeat, ClaimIdentityField::WorkerSession)
            },
            {
                let mut heartbeat = base.clone();
                heartbeat.activity = Some(crate::health::AdapterActivity {
                    attempt_id: "attempt-from-another-dispatch".to_string(),
                    bead_id: bead.id.clone(),
                    seq: 1,
                    kind: crate::health::ActivityKind::ToolCall,
                    observed_at: Utc::now(),
                });
                (heartbeat, ClaimIdentityField::Attempt)
            },
            {
                let mut heartbeat = base.clone();
                heartbeat.claim_identity.as_mut().unwrap().claim_epoch = Some(8);
                (heartbeat, ClaimIdentityField::ClaimEpoch)
            },
        ];

        for (heartbeat, field) in cases {
            assert_eq!(
                correlate_mend_claim_identity(
                    &bead,
                    &heartbeat,
                    &snapshot,
                    Some(&workspace_identity),
                ),
                ClaimIdentityCorrelation::Mismatched(field),
                "a mismatched {field:?} must not correlate as exact"
            );
        }
    }

    fn assert_claim_identity_missing_or_reused_worker_identity_is_non_authoritative() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut bead = make_in_progress_bead("nd-identity-missing", "claude-worker-name");
        bead.workspace = workspace.clone();
        let workspace_identity = canonical_workspace_identity(&workspace).unwrap();
        let snapshot = claim_identity_test_snapshot(&bead, Some(7));
        let mut heartbeat =
            heartbeat_for_claim(&bead, bead.id.as_ref(), "session-unique-1", Some(7), None);

        heartbeat.claim_identity = None;
        assert_eq!(
            correlate_mend_claim_identity(&bead, &heartbeat, &snapshot, Some(&workspace_identity),),
            ClaimIdentityCorrelation::Missing(ClaimIdentityField::Identity),
            "matching assignee/current_bead and a reusable worker name cannot replace identity"
        );

        heartbeat.claim_identity = Some(HeartbeatClaimIdentity {
            worker_session_id: heartbeat.session.clone(),
            attempt_id: "attempt-session-unique-1".to_string(),
            bead_id: bead.id.clone(),
            workspace_identity: workspace_identity.clone(),
            assignee: bead.assignee.clone().unwrap(),
            claim_epoch: Some(7),
            lease_expires_at: None,
        });
        assert_eq!(
            correlate_mend_claim_identity(&bead, &heartbeat, &snapshot, Some(&workspace_identity),),
            ClaimIdentityCorrelation::Mismatched(ClaimIdentityField::WorkerSession),
            "a reused worker name is not a process-session identity"
        );
    }

    #[tokio::test]
    async fn mend_requires_exact_claim_identity() {
        let heartbeat_dir = tempfile::tempdir().unwrap();
        let registry_dir = tempfile::tempdir().unwrap();
        let workspace = fixture_root("mend-exact-claim-workspace");
        let ids = [
            "nd-exact-current",
            "nd-exact-new-session",
            "nd-exact-expired",
            "nd-exact-dead",
            "nd-exact-missing",
            "nd-exact-old-attempt",
            "nd-exact-old-epoch",
            "nd-exact-fenced-conflict",
            "nd-exact-wrong-workspace",
        ];
        let mut beads: Vec<_> = ids
            .iter()
            .map(|id| make_in_progress_bead(id, &format!("claude-{id}")))
            .collect();
        for bead in &mut beads {
            bead.workspace = workspace.clone();
        }

        let now = Utc::now();
        let mut heartbeats = vec![
            heartbeat_for_claim(&beads[0], ids[0], "session-current", Some(1), None),
            // A different process can reuse the qualified name; without the
            // old claim's session binding, its active claim is not
            // supersession evidence for this bead.
            heartbeat_for_claim(&beads[1], "nd-next-claim", "session-reused", Some(2), None),
            heartbeat_for_claim(
                &beads[2],
                ids[2],
                "session-expired",
                Some(1),
                Some(now - chrono::Duration::seconds(1)),
            ),
            heartbeat_for_claim(&beads[4], ids[4], "session-missing", Some(1), None),
            heartbeat_for_claim(&beads[5], ids[5], "session-new-attempt", Some(1), None),
            heartbeat_for_claim(&beads[6], ids[6], "session-old-epoch", Some(2), None),
            heartbeat_for_claim(
                &beads[7],
                ids[7],
                "session-fenced-conflict",
                Some(1),
                Some(now - chrono::Duration::seconds(1)),
            ),
            heartbeat_for_claim(&beads[8], ids[8], "session-wrong-workspace", Some(1), None),
        ];
        heartbeats[3].claim_identity = None;
        heartbeats[4].activity = Some(crate::health::AdapterActivity {
            attempt_id: "different-attempt".to_string(),
            bead_id: BeadId::from(ids[5]),
            seq: 1,
            kind: crate::health::ActivityKind::ToolCall,
            observed_at: now,
        });
        heartbeats[7].workspace = registry_dir.path().to_path_buf();
        for heartbeat in &heartbeats {
            write_heartbeat(heartbeat_dir.path(), heartbeat);
        }

        let mut dead = make_stale_heartbeat("dead", 99_999_999, Some(ids[3]));
        dead.qualified_id = beads[3].assignee.clone().unwrap();
        dead.workspace = workspace.clone();
        dead.session = "dead-session".to_string();
        write_heartbeat(heartbeat_dir.path(), &dead);

        let (store, release_count, _) = MockBeadStore::new(beads.clone());
        store
            .recovery_conflicts
            .lock()
            .unwrap()
            .insert(beads[7].id.clone());
        let registry = Registry::new(registry_dir.path());
        let telemetry = TestHelper::new("mend-exact-identity-test");

        let released = cleanup_in_progress(
            &store,
            &registry,
            telemetry.telemetry(),
            None,
            Some(heartbeat_dir.path()),
            Duration::from_secs(300),
            ClaimCleanupPolicy::MendExact {
                workspace_identity: canonical_workspace_identity(&workspace),
            },
        )
        .await
        .unwrap();
        telemetry.sync().await;

        assert_eq!(
            released, 2,
            "only the positively dead and exact expired claims are released"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 2);

        let verdict = |id: &str| {
            telemetry
                .events_by_type("log.entry")
                .into_iter()
                .rev()
                .find(|event| {
                    event
                        .bead_id
                        .as_ref()
                        .is_some_and(|bead_id| bead_id.as_ref() == id)
                })
                .and_then(|event| {
                    event.data["context"]["verdict"]
                        .as_str()
                        .map(str::to_string)
                })
                .unwrap_or_else(|| panic!("missing Mend verdict for {id}"))
        };
        assert_eq!(verdict(ids[0]), "current");
        assert_eq!(verdict(ids[1]), "unknown", "bead {}", ids[1]);
        assert_eq!(verdict(ids[2]), "expired");
        assert_eq!(verdict(ids[3]), "dead");
        assert_eq!(verdict(ids[4]), "unknown", "bead {}", ids[4]);
        assert_eq!(verdict(ids[5]), "unknown", "bead {}", ids[5]);
        assert_eq!(verdict(ids[6]), "unknown", "bead {}", ids[6]);
        assert_eq!(verdict(ids[7]), "fenced_conflict");
        assert_eq!(verdict(ids[8]), "unknown", "bead {}", ids[8]);
    }

    #[tokio::test]
    async fn mend_emits_claim_identity_verdicts() {
        let heartbeat_dir = tempfile::tempdir().unwrap();
        let registry_dir = tempfile::tempdir().unwrap();
        let workspace = fixture_root("mend-verdicts-workspace");
        let cases = [
            ("current", "current", "heartbeat_matches_live_claim"),
            ("dead", "dead", "heartbeat_pid_dead"),
            ("expired", "expired", "exact_claim_lease_expired"),
            ("unknown", "unknown", "heartbeat_missing"),
            (
                "snapshot-conflict",
                "fenced_conflict",
                "live_claim_no_longer_matches_inventory",
            ),
            (
                "release-conflict",
                "fenced_conflict",
                "recovery_release_compare_and_swap_conflict",
            ),
        ];
        let beads: Vec<_> = cases
            .iter()
            .map(|(name, ..)| {
                let mut bead = make_in_progress_bead(
                    &format!("nd-verdict-{name}"),
                    &format!("worker-verdict-{name}"),
                );
                bead.workspace = workspace.clone();
                bead
            })
            .collect();
        let now = Utc::now();
        for (index, bead) in beads.iter().enumerate() {
            let heartbeat = match index {
                0 => Some(heartbeat_for_claim(
                    bead,
                    bead.id.as_ref(),
                    "session-current-secret",
                    Some(1),
                    None,
                )),
                1 => {
                    let mut heartbeat =
                        make_stale_heartbeat("dead", 99_999_999, Some(bead.id.as_ref()));
                    heartbeat.qualified_id = bead.assignee.clone().unwrap();
                    heartbeat.workspace = workspace.clone();
                    Some(heartbeat)
                }
                2 | 5 => Some(heartbeat_for_claim(
                    bead,
                    bead.id.as_ref(),
                    "session-expired-secret",
                    Some(1),
                    Some(now - chrono::Duration::seconds(1)),
                )),
                3 | 4 => None,
                _ => unreachable!(),
            };
            if let Some(heartbeat) = heartbeat {
                write_heartbeat(heartbeat_dir.path(), &heartbeat);
            }
        }

        let (store, release_count, _) = MockBeadStore::new(beads.clone());
        store.set_claim_snapshot(
            beads[4].id.clone(),
            ClaimStatus {
                status: BeadStatus::InProgress,
                assignee: Some("new-worker".to_string()),
                revision: Some(2),
                claim_epoch: Some(2),
            },
        );
        store
            .recovery_conflicts
            .lock()
            .unwrap()
            .insert(beads[5].id.clone());

        let telemetry = TestHelper::new("mend-claim-identity-verdicts");
        let policy = ClaimCleanupPolicy::MendExact {
            workspace_identity: canonical_workspace_identity(&workspace),
        };
        let released = cleanup_in_progress(
            &store,
            &Registry::new(registry_dir.path()),
            telemetry.telemetry(),
            None,
            Some(heartbeat_dir.path()),
            Duration::from_secs(300),
            policy.clone(),
        )
        .await
        .unwrap();
        assert_eq!(released, 2, "only dead and expired claims are released");
        assert_eq!(release_count.load(Ordering::Relaxed), 2);

        // The backend does not yet retain the old claim's session binding, so
        // the exact classifier cannot authorize supersession. Exercise its
        // reserved telemetry arm without inventing that missing authority.
        let (superseded_verdict, superseded_evidence) = ClaimIdentityVerdict::Superseded {
            named: Some(BeadId::from("nd-next-claim")),
        }
        .telemetry_fields(&policy);
        let mut superseded_bead =
            make_in_progress_bead("nd-verdict-superseded", "worker-verdict-superseded");
        superseded_bead.workspace = workspace;
        emit_claim_identity_verdict(
            &policy,
            telemetry.telemetry(),
            &superseded_bead,
            superseded_bead.assignee.as_deref().unwrap(),
            superseded_verdict,
            superseded_evidence,
            301,
            true,
            None,
            None,
        );
        telemetry.sync().await;

        let events = telemetry.events_by_type("mend.claim_identity_verdict");
        assert_eq!(events.len(), cases.len() + 1);
        for ((_, expected_verdict, expected_evidence), bead) in cases.iter().zip(&beads) {
            let matching: Vec<_> = events
                .iter()
                .filter(|event| event.bead_id.as_ref() == Some(&bead.id))
                .collect();
            assert_eq!(matching.len(), 1, "one decision for {}", bead.id);
            assert_eq!(matching[0].data["verdict"], *expected_verdict);
            assert_eq!(matching[0].data["evidence"], *expected_evidence);
        }
        let superseded: Vec<_> = events
            .iter()
            .filter(|event| event.data["verdict"] == "superseded")
            .collect();
        assert_eq!(superseded.len(), 1);
        assert_eq!(
            superseded[0].data["evidence"],
            "same_session_has_another_active_claim"
        );
        let decision_for = |bead: &Bead| {
            &events
                .iter()
                .find(|event| event.bead_id.as_ref() == Some(&bead.id))
                .unwrap()
                .data["verdict"]
        };
        assert_ne!(
            decision_for(&beads[3]),
            decision_for(&beads[4]),
            "unknown must stay distinct from a fenced snapshot"
        );
        assert_eq!(telemetry.events_by_type("bead.released").len(), 2);
        assert_eq!(telemetry.events_by_type("peer.crashed").len(), 2);
        assert_eq!(
            telemetry
                .events_by_type("mend.claim_ownership_unknown")
                .len(),
            1
        );

        for event in events
            .into_iter()
            .chain(telemetry.events_by_type("log.entry"))
        {
            let serialized = serde_json::to_string(&event).unwrap();
            assert!(!serialized.contains("session-current-secret"));
            assert!(!serialized.contains("attempt-session-current-secret"));
            assert!(!serialized.contains("session-expired-secret"));
            assert!(!serialized.contains("attempt-session-expired-secret"));
        }

        mend_releases_stale_epochless_claim_only_when_heartbeat_is_idle().await;
    }

    async fn mend_releases_stale_epochless_claim_only_when_heartbeat_is_idle() {
        // Legacy bead-rs claims can retain a revision while projecting no
        // claim epoch. Only a successful live snapshot with that shape, a
        // fresh heartbeat that does not name the bead, and an expired claim
        // may use revision-only recovery. The neighboring cases pin the
        // fail-closed boundaries for the regression.
        let cases = [
            ("legacy-expired", true, false, false, false),
            ("heartbeat-names-claim", true, true, false, false),
            ("claim-within-ttl", false, false, false, false),
            ("snapshot-read-error", true, false, true, false),
            ("revision-missing", true, false, false, true),
        ];

        for (name, stale_by_ttl, heartbeat_names_claim, snapshot_error, missing_revision) in cases {
            let heartbeat_dir = tempfile::tempdir().unwrap();
            let registry_dir = tempfile::tempdir().unwrap();
            let workspace = fixture_root("mend-epochless-legacy-workspace");
            let assignee = format!("worker-epochless-{name}");
            let mut bead = make_in_progress_bead(&format!("nd-epochless-{name}"), &assignee);
            bead.workspace = workspace.clone();
            bead.updated_at = if stale_by_ttl {
                Utc::now() - chrono::Duration::seconds(90)
            } else {
                Utc::now()
            };

            let registry = Registry::new(registry_dir.path());
            registry
                .register(crate::registry::WorkerEntry {
                    id: assignee.clone(),
                    pid: std::process::id(),
                    workspace: workspace.clone(),
                    agent: "test".to_string(),
                    model: None,
                    provider: None,
                    started_at: Utc::now(),
                    beads_processed: 0,
                    beads_completed: 0,
                    config_reload_generation: 0,
                    otlp_degraded: None,
                    state: None,
                })
                .unwrap();

            let current_bead = heartbeat_names_claim.then(|| bead.id.as_ref());
            let mut heartbeat = make_stale_heartbeat(&assignee, std::process::id(), current_bead);
            heartbeat.qualified_id = assignee.clone();
            heartbeat.workspace = workspace.clone();
            heartbeat.last_heartbeat = Utc::now();
            write_heartbeat(heartbeat_dir.path(), &heartbeat);

            let (store, release_count, _) = MockBeadStore::new(vec![bead.clone()]);
            let snapshot = ClaimStatus {
                status: BeadStatus::InProgress,
                assignee: bead.assignee.clone(),
                revision: (!missing_revision).then_some(4),
                claim_epoch: None,
            };
            if snapshot_error {
                store.set_claim_status_error(bead.id.clone());
            } else {
                store.set_claim_snapshot(bead.id.clone(), snapshot.clone());
                store.set_recovery_current(bead.id.clone(), snapshot);
            }

            let telemetry = TestHelper::new("mend-epochless-legacy");
            let released = cleanup_in_progress(
                &store,
                &registry,
                telemetry.telemetry(),
                Some(Duration::from_secs(60)),
                Some(heartbeat_dir.path()),
                Duration::from_secs(300),
                ClaimCleanupPolicy::MendExact {
                    workspace_identity: canonical_workspace_identity(&workspace),
                },
            )
            .await
            .unwrap();
            telemetry.sync().await;

            let should_release = name == "legacy-expired";
            assert_eq!(released, u32::from(should_release), "{name}");
            assert_eq!(
                release_count.load(Ordering::Relaxed),
                u32::from(should_release),
                "{name}: release mutation count"
            );
            assert_eq!(
                store.recovery_observed().len(),
                usize::from(should_release),
                "{name}: release_recovery call count"
            );

            let unknown = telemetry.events_by_type("mend.claim_ownership_unknown");
            assert_eq!(
                unknown.is_empty(),
                should_release,
                "{name}: unknown telemetry"
            );
            if should_release {
                let verdicts = telemetry.events_by_type("mend.claim_identity_verdict");
                assert_eq!(verdicts.len(), 1, "{name}: one ownership verdict");
                assert_eq!(verdicts[0].data["verdict"], "expired_without_epoch");
                assert_eq!(verdicts[0].data["evidence"], "legacy_claim_ttl_expired");
            }
        }
    }

    /// needle-f9a0dd86 regression: a claim made before bead-rs began fencing
    /// carries neither a claim epoch nor a lease, so no exact-identity lease
    /// can ever expire, and because every `--count 1` relaunch reuses the
    /// assignee name, positive process death is never provable either. Such a
    /// claim is unrecoverable by construction — 127 lab beads were held ~60
    /// days this way. Mend now reaps that shape once the claim is older than
    /// its TTL and no live same-workspace heartbeat advertises the bead as
    /// current work; every other evidence shape keeps the claim untouched.
    #[tokio::test]
    async fn mend_reaps_legacy_unfenced_claim() {
        /// Heartbeat evidence shapes for one claim under test.
        #[derive(Clone, Copy)]
        enum HeartbeatFixture {
            /// A heartbeat file exists but is stale past the heartbeat TTL and
            /// does not name the bead — the silent worker the lab incident
            /// actually had.
            StaleSilent,
            /// No heartbeat file at all.
            Missing,
            /// A fresh heartbeat from a live process whose current bead is the
            /// claimed bead in the claim's workspace.
            LiveAdvertisesBead,
        }

        // (name, heartbeat fixture, claim stale by TTL, snapshot claim epoch,
        //  release expected, evidence on the unknown verdict when kept)
        /// One evidence-shape case: (name, heartbeat fixture, claim stale by
        /// TTL, snapshot claim epoch, release expected, evidence on the
        /// unknown verdict when kept).
        type LegacyClaimCase = (
            &'static str,
            HeartbeatFixture,
            bool,
            Option<u64>,
            bool,
            &'static str,
        );

        let cases: [LegacyClaimCase; 5] = [
            // (a) Legacy-unfenced claim, TTL expired, only a stale silent
            // heartbeat: reaped through revision-fenced recovery.
            (
                "legacy-stale-silent-heartbeat",
                HeartbeatFixture::StaleSilent,
                true,
                None,
                true,
                "",
            ),
            // (a') Same shape with no heartbeat file at all: also reaped.
            (
                "legacy-missing-heartbeat",
                HeartbeatFixture::Missing,
                true,
                None,
                true,
                "",
            ),
            // (b) The same legacy claim younger than the claim TTL: kept.
            (
                "claim-within-ttl",
                HeartbeatFixture::StaleSilent,
                false,
                None,
                false,
                "heartbeat_stale",
            ),
            // (c) Legacy claim advertised by a live heartbeat's current bead:
            // kept — the advertisement holds the claim open.
            (
                "live-heartbeat-advertises",
                HeartbeatFixture::LiveAdvertisesBead,
                true,
                None,
                false,
                "claim_identity_unknown",
            ),
            // (d) A claim carrying an epoch with no heartbeat keeps the exact
            // gate and stays unknown: the epoch could still expire.
            (
                "epoch-claim-no-heartbeat",
                HeartbeatFixture::Missing,
                true,
                Some(9),
                false,
                "heartbeat_missing",
            ),
        ];

        for (
            name,
            heartbeat_fixture,
            stale_by_ttl,
            claim_epoch,
            expect_release,
            unknown_evidence,
        ) in cases
        {
            let heartbeat_dir = tempfile::tempdir().unwrap();
            let registry_dir = tempfile::tempdir().unwrap();
            let workspace = fixture_root("mend-legacy-unfenced-workspace");
            let assignee = format!("worker-unfenced-{name}");
            let mut bead = make_in_progress_bead(&format!("nd-unfenced-{name}"), &assignee);
            bead.workspace = workspace.clone();
            bead.updated_at = if stale_by_ttl {
                Utc::now() - chrono::Duration::seconds(90)
            } else {
                Utc::now()
            };

            let registry = Registry::new(registry_dir.path());
            registry
                .register(crate::registry::WorkerEntry {
                    id: assignee.clone(),
                    pid: std::process::id(),
                    workspace: workspace.clone(),
                    agent: "test".to_string(),
                    model: None,
                    provider: None,
                    started_at: Utc::now(),
                    beads_processed: 0,
                    beads_completed: 0,
                    config_reload_generation: 0,
                    otlp_degraded: None,
                    state: None,
                })
                .unwrap();

            match heartbeat_fixture {
                // The PID is deliberately alive here: a dead PID is positive
                // process-death evidence that releases the claim through its
                // own gate, which would mask the claim-TTL dimension this
                // fixture isolates. A stale heartbeat from a live process is
                // exactly the silent-worker shape the lab incident had.
                HeartbeatFixture::StaleSilent => {
                    let mut heartbeat = make_stale_heartbeat(&assignee, std::process::id(), None);
                    heartbeat.qualified_id = assignee.clone();
                    heartbeat.workspace = workspace.clone();
                    write_heartbeat(heartbeat_dir.path(), &heartbeat);
                }
                HeartbeatFixture::Missing => {}
                HeartbeatFixture::LiveAdvertisesBead => {
                    let mut heartbeat =
                        make_stale_heartbeat(&assignee, std::process::id(), Some(bead.id.as_ref()));
                    heartbeat.qualified_id = assignee.clone();
                    heartbeat.workspace = workspace.clone();
                    heartbeat.last_heartbeat = Utc::now();
                    write_heartbeat(heartbeat_dir.path(), &heartbeat);
                }
            }

            let (store, release_count, _) = MockBeadStore::new(vec![bead.clone()]);
            let snapshot = ClaimStatus {
                status: BeadStatus::InProgress,
                assignee: bead.assignee.clone(),
                revision: Some(4),
                claim_epoch,
            };
            store.set_claim_snapshot(bead.id.clone(), snapshot.clone());
            store.set_recovery_current(bead.id.clone(), snapshot);

            let telemetry = TestHelper::new("mend-legacy-unfenced");
            let released = cleanup_in_progress(
                &store,
                &registry,
                telemetry.telemetry(),
                Some(Duration::from_secs(60)),
                Some(heartbeat_dir.path()),
                Duration::from_secs(300),
                ClaimCleanupPolicy::MendExact {
                    workspace_identity: canonical_workspace_identity(&workspace),
                },
            )
            .await
            .unwrap();
            telemetry.sync().await;

            assert_eq!(
                released,
                u32::from(expect_release),
                "{name}: released count"
            );
            assert_eq!(
                release_count.load(Ordering::Relaxed),
                u32::from(expect_release),
                "{name}: release mutation count"
            );
            assert_eq!(
                store.recovery_observed().len(),
                usize::from(expect_release),
                "{name}: release_recovery call count"
            );

            let verdicts = telemetry.events_by_type("mend.claim_identity_verdict");
            assert_eq!(verdicts.len(), 1, "{name}: one ownership verdict");
            if expect_release {
                assert_eq!(
                    verdicts[0].data["verdict"], "expired_without_epoch",
                    "{name}"
                );
                assert_eq!(
                    verdicts[0].data["evidence"], "legacy_claim_ttl_expired",
                    "{name}"
                );
            } else {
                assert_eq!(verdicts[0].data["verdict"], "unknown", "{name}");
                assert_eq!(verdicts[0].data["evidence"], unknown_evidence, "{name}");
            }
            let unknown = telemetry.events_by_type("mend.claim_ownership_unknown");
            assert_eq!(
                unknown.len(),
                usize::from(!expect_release),
                "{name}: unknown telemetry"
            );
        }
    }

    async fn mend_recovery_release_is_fenced_cases() {
        let heartbeat_dir = tempfile::tempdir().unwrap();
        let registry_dir = tempfile::tempdir().unwrap();
        let workspace = fixture_root("mend-recovery-fenced-workspace");
        let cases = [
            // A permitted recovery must submit the exact live snapshot.
            ("success", 42, 7, 42, 7, None, false),
            // A renewal wins between the snapshot and the compare-and-release.
            ("renewal", 42, 7, 43, 8, None, false),
            // A reassignment wins, even though the old claim is still in progress.
            ("reassignment", 50, 9, 51, 9, Some("new-worker"), false),
            // Each fencing component is independently required by recovery.
            ("stale-revision", 60, 10, 61, 10, None, false),
            ("stale-epoch", 70, 11, 70, 12, None, false),
            // The backend can report a fenced conflict even when its snapshot
            // has not changed by the time the command reaches it.
            ("fenced-conflict", 80, 13, 80, 13, None, true),
        ];

        let mut beads = Vec::new();
        for (id, ..) in cases {
            let mut bead =
                make_in_progress_bead(&format!("nd-recovery-{id}"), &format!("old-worker-{id}"));
            bead.workspace = workspace.clone();
            bead.updated_at = Utc::now();
            beads.push(bead);
        }

        let (store, release_count, _) = MockBeadStore::new(beads.clone());
        for (
            (
                _,
                observed_revision,
                observed_epoch,
                current_revision,
                current_epoch,
                reassigned_to,
                backend_conflict,
            ),
            bead,
        ) in cases.iter().zip(&beads)
        {
            let assignee = bead.assignee.clone();
            let observed = ClaimStatus {
                status: BeadStatus::InProgress,
                assignee: assignee.clone(),
                revision: Some(*observed_revision),
                claim_epoch: Some(*observed_epoch),
            };
            let current = ClaimStatus {
                status: BeadStatus::InProgress,
                assignee: reassigned_to
                    .as_ref()
                    .map(|value| (*value).to_string())
                    .or_else(|| assignee.clone()),
                revision: Some(*current_revision),
                claim_epoch: Some(*current_epoch),
            };
            store.set_claim_snapshot(bead.id.clone(), observed);
            store.set_recovery_current(bead.id.clone(), current);
            if *backend_conflict {
                store
                    .recovery_conflicts
                    .lock()
                    .unwrap()
                    .insert(bead.id.clone());
            }

            let mut heartbeat = make_stale_heartbeat(
                bead.assignee.as_deref().unwrap(),
                99_999_999,
                Some(bead.id.as_ref()),
            );
            heartbeat.qualified_id = bead.assignee.clone().unwrap();
            heartbeat.workspace = workspace.clone();
            write_heartbeat(heartbeat_dir.path(), &heartbeat);
        }

        let telemetry = TestHelper::new("mend-recovery-release-is-fenced");
        let released = cleanup_in_progress(
            &store,
            &Registry::new(registry_dir.path()),
            telemetry.telemetry(),
            None,
            Some(heartbeat_dir.path()),
            Duration::from_secs(300),
            ClaimCleanupPolicy::MendExact {
                workspace_identity: canonical_workspace_identity(&workspace),
            },
        )
        .await
        .unwrap();

        assert_eq!(released, 1, "only the unchanged claim may be released");
        assert_eq!(release_count.load(Ordering::Relaxed), 1);

        let observed = store.recovery_observed();
        assert_eq!(observed.len(), cases.len());
        for ((id, observed_revision, observed_epoch, ..), bead) in cases.iter().zip(&beads) {
            let expected_id = BeadId::from(format!("nd-recovery-{id}"));
            let (_, claim) = observed
                .iter()
                .find(|(observed_id, _)| observed_id == &expected_id)
                .unwrap_or_else(|| panic!("missing recovery submission for {expected_id}"));
            assert_eq!(claim.revision, Some(*observed_revision), "{id}");
            assert_eq!(claim.claim_epoch, Some(*observed_epoch), "{id}");
            assert_eq!(&claim.assignee, &bead.assignee, "{id}");
        }

        let remaining = store.all_beads.lock().unwrap();
        assert_eq!(
            remaining
                .iter()
                .filter(|bead| bead.status == BeadStatus::Open)
                .count(),
            1,
            "renewal, reassignment, stale revision, stale epoch, and fenced conflict stay held"
        );
    }

    /// A missing heartbeat plus an unregistered assignee is absence of
    /// evidence, not proof of death: since needle-26205003 such a claim is
    /// held (ownership unknown) rather than released as an orphan.
    #[tokio::test]
    async fn mend_recovery_release_is_fenced() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An in-progress bead assigned to a worker that doesn't exist: no
        // heartbeat file, no registry entry.
        let bead = make_in_progress_bead("nd-orphan", "dead-worker");

        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork — undetermined ownership must not release, got: {result:?}"
        );
        assert_eq!(
            release_count.load(Ordering::Relaxed),
            0,
            "missing heartbeat + unregistered assignee is unknown ownership, not an orphan verdict"
        );

        mend_recovery_release_is_fenced_cases().await;
    }

    #[tokio::test]
    async fn in_progress_bead_with_live_worker_not_released() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An in-progress bead assigned to a worker that is registered and alive.
        let bead = make_recent_in_progress_bead("nd-active", "alive-worker");

        // Register the worker with our own PID (which is alive).
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "alive-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when assignee is a live worker, got: {result:?}"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn stale_in_progress_bead_preserved_when_live_heartbeat_names_it() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // The worker is alive and its heartbeat names this exact bead. A long
        // dispatch may legitimately exceed Mend's claim TTL.
        let bead = make_in_progress_bead("nd-stale-live", "alive-worker");

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "alive-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 1,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let mut heartbeat =
            make_stale_heartbeat("alive-worker", std::process::id(), Some("nd-stale-live"));
        heartbeat.qualified_id = "alive-worker".to_string();
        heartbeat.last_heartbeat = Utc::now();
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig {
                stale_claim_ttl: 60,
                ..MendConfig::default()
            },
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork while a live heartbeat names the old claim, got: {result:?}"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn superseding_heartbeats_without_identity_hold_the_claim() {
        // A fresh live heartbeat that names other work or idles is not enough
        // when it lacks the exact claim identity. A reused qualified worker
        // name must not turn the legacy projection into release authority.
        #[derive(Clone, Copy, Debug)]
        enum HeartbeatCase {
            DifferentBead,
            Idle,
        }

        for case in [HeartbeatCase::DifferentBead, HeartbeatCase::Idle] {
            let hb_dir = tempfile::tempdir().unwrap();
            let lock_dir = tempfile::tempdir().unwrap();
            let reg_dir = tempfile::tempdir().unwrap();
            let assignee = "claude-alive-worker";
            let bead = make_in_progress_bead("nd-stale-candidate", assignee);

            let registry = Registry::new(reg_dir.path());
            registry
                .register(crate::registry::WorkerEntry {
                    id: assignee.to_string(),
                    pid: std::process::id(),
                    workspace: fixture_root("test"),
                    agent: "test".to_string(),
                    model: None,
                    provider: None,
                    started_at: Utc::now(),
                    beads_processed: 1,
                    beads_completed: 0,
                    config_reload_generation: 0,
                    otlp_degraded: None,
                    state: None,
                })
                .unwrap();

            let current_bead = match case {
                HeartbeatCase::DifferentBead => Some("nd-other"),
                HeartbeatCase::Idle => None,
            };
            let mut heartbeat =
                make_stale_heartbeat("alive-worker", std::process::id(), current_bead);
            heartbeat.qualified_id = assignee.to_string();
            heartbeat.last_heartbeat = Utc::now();
            write_heartbeat(hb_dir.path(), &heartbeat);

            let (store, release_count, _) = MockBeadStore::new(vec![bead]);
            let mend = MendStrand::new(
                MendConfig {
                    stale_claim_ttl: 60,
                    ..MendConfig::default()
                },
                hb_dir.path().to_path_buf(),
                Duration::from_secs(300),
                lock_dir.path().to_path_buf(),
                "test-worker".to_string(),
                registry,
                Telemetry::new("test-worker".to_string()),
                fixture_root("needle-test-logs"),
                0,
                fixture_root("test-traces"),
                30,
                7,
                fixture_root("test-workspace"),
                80,
                tempfile::tempdir().unwrap().path().to_path_buf(),
                LimitsConfig::default(),
            );

            let result = mend.evaluate(&store, &HashSet::new()).await;
            assert!(
                matches!(result, StrandResult::NoWork),
                "{case:?} must hold a claim without exact identity: got: {result:?}"
            );
            assert_eq!(
                release_count.load(Ordering::Relaxed),
                0,
                "{case:?} must not release without exact identity"
            );
        }
    }

    #[tokio::test]
    async fn undetermined_heartbeats_hold_the_claim_at_any_age() {
        // Stale, missing, and unparseable heartbeats are undetermined
        // ownership evidence: the claim is held, nothing is mutated, and the
        // decisive evidence is emitted — even when the claim is far older
        // than the configured TTL. Claim age never promotes Unknown to a
        // release (needle-26205003).
        #[derive(Clone, Copy, Debug)]
        enum HeartbeatCase {
            Stale,
            Missing,
            Unparseable,
        }

        for (case, expected_evidence) in [
            (HeartbeatCase::Stale, "heartbeat_stale"),
            (HeartbeatCase::Missing, "heartbeat_missing"),
            (HeartbeatCase::Unparseable, "heartbeat_unparseable"),
        ] {
            let hb_dir = tempfile::tempdir().unwrap();
            let lock_dir = tempfile::tempdir().unwrap();
            let reg_dir = tempfile::tempdir().unwrap();
            let assignee = "claude-alive-worker";
            // updated_at is 2026-01-01, so the claim is far older than the
            // 60s TTL below: age must still not release it.
            let bead = make_in_progress_bead("nd-stale-candidate", assignee);

            let registry = Registry::new(reg_dir.path());
            registry
                .register(crate::registry::WorkerEntry {
                    id: assignee.to_string(),
                    pid: std::process::id(),
                    workspace: fixture_root("test"),
                    agent: "test".to_string(),
                    model: None,
                    provider: None,
                    started_at: Utc::now(),
                    beads_processed: 1,
                    beads_completed: 0,
                    config_reload_generation: 0,
                    otlp_degraded: None,
                    state: None,
                })
                .unwrap();

            match case {
                HeartbeatCase::Missing => {}
                HeartbeatCase::Unparseable => {
                    std::fs::write(hb_dir.path().join(format!("{assignee}.json")), "{not json")
                        .unwrap();
                }
                HeartbeatCase::Stale => {
                    // make_stale_heartbeat leaves last_heartbeat 600s in the
                    // past — beyond the 300s heartbeat TTL.
                    let heartbeat = make_stale_heartbeat(
                        "alive-worker",
                        std::process::id(),
                        Some("nd-stale-candidate"),
                    );
                    let mut heartbeat = heartbeat;
                    heartbeat.qualified_id = assignee.to_string();
                    write_heartbeat(hb_dir.path(), &heartbeat);
                }
            }

            let (store, release_count, _) = MockBeadStore::new(vec![bead]);
            let helper = TestHelper::new("test-worker");
            let mend = MendStrand::new(
                MendConfig {
                    stale_claim_ttl: 60,
                    ..MendConfig::default()
                },
                hb_dir.path().to_path_buf(),
                Duration::from_secs(300),
                lock_dir.path().to_path_buf(),
                "test-worker".to_string(),
                registry,
                helper.telemetry_handle(),
                fixture_root("needle-test-logs"),
                0,
                fixture_root("test-traces"),
                30,
                7,
                fixture_root("test-workspace"),
                80,
                tempfile::tempdir().unwrap().path().to_path_buf(),
                LimitsConfig::default(),
            );

            let result = mend.evaluate(&store, &HashSet::new()).await;
            assert!(
                matches!(result, StrandResult::NoWork),
                "{case:?} is undetermined ownership and must hold the claim: {result:?}"
            );
            assert_eq!(
                release_count.load(Ordering::Relaxed),
                0,
                "{case:?} must not mutate a claim with undetermined ownership"
            );

            // Deterministically drain the telemetry writer before asserting.
            helper.sync().await;
            let unknown = helper.events_by_type("mend.claim_ownership_unknown");
            assert_eq!(
                unknown.len(),
                1,
                "{case:?} must emit exactly one unknown-ownership event"
            );
            let event = &unknown[0];
            assert_eq!(event.data["evidence"], expected_evidence);
            assert_eq!(event.data["registry"], "registered_alive");
            assert_eq!(
                event.data["stale_by_ttl"],
                serde_json::json!(true),
                "{case:?}: the age diagnostic must be visible without releasing"
            );
        }
    }

    #[tokio::test]
    async fn stale_claim_ttl_spelling_reaches_the_age_diagnostic() {
        // `stale_claim_ttl` is the canonical key and `stuck_threshold_secs`
        // its deprecated alias. Both spellings must reach the cleanup as the
        // claim TTL. Since needle-26205003 the TTL no longer authorizes a
        // release on its own, so both spellings are verified through the
        // `stale_by_ttl` diagnostic on the emitted unknown-ownership event:
        // the same 90s-old claim from a live, registered worker reports true
        // under a 60s TTL and false under a 600s one. A silently ignored
        // spelling would report false in both. The claim is held either way.
        for (yaml, expect_stale_by_ttl) in [
            ("stale_claim_ttl: 60", true),
            ("stale_claim_ttl: 600", false),
            ("stuck_threshold_secs: 60", true),
            ("stuck_threshold_secs: 600", false),
        ] {
            let hb_dir = tempfile::tempdir().unwrap();
            let lock_dir = tempfile::tempdir().unwrap();
            let reg_dir = tempfile::tempdir().unwrap();
            let assignee = "claude-alive-worker";

            let mut bead = make_in_progress_bead("nd-alias-ttl", assignee);
            bead.updated_at = Utc::now() - chrono::Duration::seconds(90);

            let registry = Registry::new(reg_dir.path());
            registry
                .register(crate::registry::WorkerEntry {
                    id: assignee.to_string(),
                    pid: std::process::id(),
                    workspace: fixture_root("test"),
                    agent: "test".to_string(),
                    model: None,
                    provider: None,
                    started_at: Utc::now(),
                    beads_processed: 1,
                    beads_completed: 0,
                    config_reload_generation: 0,
                    otlp_degraded: None,
                    state: None,
                })
                .unwrap();

            // No heartbeat file: ownership is Unknown regardless of age.
            let (store, release_count, _) = MockBeadStore::new(vec![bead]);
            let config: MendConfig = serde_yaml::from_str(yaml).unwrap();
            let helper = TestHelper::new("test-worker");
            let mend = MendStrand::new(
                config,
                hb_dir.path().to_path_buf(),
                Duration::from_secs(300),
                lock_dir.path().to_path_buf(),
                "test-worker".to_string(),
                registry,
                helper.telemetry_handle(),
                fixture_root("needle-test-logs"),
                0,
                fixture_root("test-traces"),
                30,
                7,
                fixture_root("test-workspace"),
                80,
                tempfile::tempdir().unwrap().path().to_path_buf(),
                LimitsConfig::default(),
            );

            let result = mend.evaluate(&store, &HashSet::new()).await;
            assert!(
                matches!(result, StrandResult::NoWork),
                "{yaml}: undetermined ownership must hold the claim: {result:?}"
            );
            assert_eq!(
                release_count.load(Ordering::Relaxed),
                0,
                "{yaml}: the TTL must not mutate the claim"
            );

            // Deterministically drain the telemetry writer before asserting.
            helper.sync().await;
            let unknown = helper.events_by_type("mend.claim_ownership_unknown");
            assert_eq!(
                unknown.len(),
                1,
                "{yaml}: exactly one unknown-ownership event must be emitted"
            );
            assert_eq!(
                unknown[0].data["stale_by_ttl"],
                serde_json::json!(expect_stale_by_ttl),
                "{yaml}: the TTL spelling must reach the age diagnostic"
            );
        }
    }

    #[tokio::test]
    async fn config_yaml_stale_claim_ttl_reaches_the_age_diagnostic() {
        // The spelling an operator writes in config.yaml — under the
        // `strands.mend` section, not the bare `MendConfig` fragment — must
        // be the value the cleanup applies. Since needle-26205003 the TTL is
        // a diagnostic carried on the unknown-ownership event, so a silently
        // dropped key would report `stale_by_ttl: false` at the 600s default
        // instead of the configured 60s.
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let assignee = "claude-alive-worker";

        let full_config: crate::config::Config = serde_yaml::from_str(
            "strands:\n  mend:\n    stale_claim_ttl: 60\n  explore:\n    stale_claim_ttl: 60\n",
        )
        .unwrap();
        assert_eq!(full_config.strands.mend.stale_claim_ttl, 60);
        assert_eq!(full_config.strands.explore.stale_claim_ttl, 60);

        let mut bead = make_in_progress_bead("nd-yaml-ttl", assignee);
        bead.updated_at = Utc::now() - chrono::Duration::seconds(90);

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: assignee.to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 1,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // No heartbeat file: ownership is Unknown regardless of age.
        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let helper = TestHelper::new("test-worker");
        let mend = MendStrand::new(
            full_config.strands.mend.clone(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            helper.telemetry_handle(),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "undetermined ownership must hold the claim: {result:?}"
        );
        assert_eq!(
            release_count.load(Ordering::Relaxed),
            0,
            "the config.yaml TTL must not mutate the claim"
        );

        // Deterministically drain the telemetry writer before asserting.
        helper.sync().await;
        let unknown = helper.events_by_type("mend.claim_ownership_unknown");
        assert_eq!(
            unknown.len(),
            1,
            "exactly one unknown-ownership event must be emitted"
        );
        assert_eq!(
            unknown[0].data["stale_by_ttl"],
            serde_json::json!(true),
            "the config.yaml TTL must reach the age diagnostic"
        );
    }

    #[tokio::test]
    async fn in_progress_bead_own_worker_not_released() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An in-progress bead assigned to ourselves (using qualified_id).
        let bead = make_recent_in_progress_bead("nd-mine", "claude-test-worker");

        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when bead is assigned to ourselves, got: {result:?}"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn in_progress_bead_with_dead_registered_worker_released() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An in-progress bead assigned to a worker that is registered but dead.
        let bead = make_in_progress_bead("nd-stale", "dead-registered");

        // Register the worker with a dead PID.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "dead-registered".to_string(),
                pid: 99_999_999,
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after releasing bead from dead registered worker, got: {result:?}"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 1);
    }

    // ── Superseded claim tests ───────────────────────────────────────────────────

    /// Multiple in_progress beads for the same assignee are not enough to
    /// prove that the older claims were superseded. Without an exact
    /// heartbeat identity for each claim, Mend must leave them untouched.
    #[tokio::test]
    async fn overlapping_claims_without_exact_identity_are_held() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let assignee = "claude-code-glm-5-commitgraph-2";

        // Create 3 recent in_progress beads for the same assignee with distinct
        // timestamps, so the stale-age path cannot account for the releases.
        let mut bead_old = make_in_progress_bead("nd-old", assignee);
        bead_old.updated_at = Utc::now() - chrono::Duration::seconds(3);

        let mut bead_medium = make_in_progress_bead("nd-medium", assignee);
        bead_medium.updated_at = Utc::now() - chrono::Duration::seconds(2);

        let mut bead_new = make_in_progress_bead("nd-new", assignee);
        bead_new.updated_at = Utc::now() - chrono::Duration::seconds(1);

        // Register the worker as alive (current PID).
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: assignee.to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now() - chrono::Duration::seconds(7200),
                beads_processed: 10,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let mut heartbeat = make_stale_heartbeat(assignee, std::process::id(), Some("nd-new"));
        heartbeat.qualified_id = assignee.to_string();
        heartbeat.last_heartbeat = Utc::now();
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, release_count, _) = MockBeadStore::new(vec![bead_old, bead_medium, bead_new]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            assignee.to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when overlap lacks exact claim identity, got: {result:?}"
        );
        assert_eq!(
            release_count.load(Ordering::Relaxed),
            0,
            "timestamp overlap must not release claims without exact identity"
        );
    }

    /// A heartbeat naming the older bead is not enough to reap a newer claim
    /// when it carries no exact claim identity. The old assignee projection
    /// must not bypass Mend's current identity gate.
    #[tokio::test]
    async fn claim_identity_heartbeat_claim_wins_over_newer_overlapping_claim() {
        assert_claim_identity_exact_match_normalizes_canonical_workspace();
        assert_claim_identity_mismatch_in_any_field_is_not_exact();
        assert_claim_identity_missing_or_reused_worker_identity_is_non_authoritative();

        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let assignee = "claude-code-glm-5-active";

        let mut active = make_in_progress_bead("nd-active-older", assignee);
        active.updated_at = Utc::now() - chrono::Duration::minutes(20);
        let mut leaked = make_recent_in_progress_bead("nd-leaked-newer", assignee);
        leaked.updated_at = Utc::now() - chrono::Duration::seconds(1);

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: assignee.to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 1,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let mut heartbeat =
            make_stale_heartbeat(assignee, std::process::id(), Some("nd-active-older"));
        heartbeat.qualified_id = assignee.to_string();
        heartbeat.last_heartbeat = Utc::now();
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, release_count, _) = MockBeadStore::new(vec![active, leaked]);
        let mend = MendStrand::new(
            MendConfig {
                stale_claim_ttl: 60,
                ..MendConfig::default()
            },
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
        assert_eq!(release_count.load(Ordering::Relaxed), 0);

        let beads = store.all_beads.lock().unwrap();
        let active = beads
            .iter()
            .find(|b| b.id.as_ref() == "nd-active-older")
            .unwrap();
        let leaked = beads
            .iter()
            .find(|b| b.id.as_ref() == "nd-leaked-newer")
            .unwrap();
        assert_eq!(active.status, BeadStatus::InProgress);
        assert_eq!(active.assignee.as_deref(), Some(assignee));
        assert_eq!(leaked.status, BeadStatus::InProgress);
        assert_eq!(leaked.assignee.as_deref(), Some(assignee));
    }

    /// Single in_progress bead for assignee: NOT reaped if worker alive.
    /// Verifies the superseded check doesn't regress the normal liveness path.
    #[tokio::test]
    async fn single_claim_not_reaped_when_worker_alive() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let assignee = "claude-active-worker";

        // Single in_progress bead, not stale.
        let bead = make_recent_in_progress_bead("nd-single", assignee);

        // Register the worker as alive.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: assignee.to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 1,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when single claim is from live worker, got: {result:?}"
        );
        assert_eq!(
            release_count.load(Ordering::Relaxed),
            0,
            "single claim should NOT be reaped when worker is alive"
        );
    }

    // ── Stale assignee on open bead tests ────────────────────────────────────

    /// Open bead with stale assignee → assignee cleared, bead becomes claimable.
    #[tokio::test]
    async fn open_bead_with_stale_assignee_assignee_cleared() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An open bead assigned to a worker that doesn't exist.
        let bead = make_open_bead_with_assignee("nd-stale-open", "dead-worker");

        let (store, _release_count, clear_count) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after clearing stale assignee from open bead, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 1);
    }

    /// Open bead with live worker assignee → assignee NOT touched.
    #[tokio::test]
    async fn open_bead_with_live_worker_assignee_not_cleared() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An open bead assigned to a worker that is registered and alive.
        let bead = make_open_bead_with_assignee("nd-live-open", "alive-worker");

        // Register the worker with our own PID (which is alive).
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "alive-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 5,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Create a heartbeat file showing this worker is actively working on this bead.
        // Without this, Mend's stale-assignee cleanup will treat the assignee as stale
        // (no heartbeat = stale) and clear it, causing the test to fail.
        let mut heartbeat =
            make_stale_heartbeat("alive-worker", std::process::id(), Some(bead.id.as_ref()));
        heartbeat.qualified_id = "alive-worker".to_string();
        heartbeat.last_heartbeat = Utc::now();
        heartbeat.started_at = Utc::now();
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, _release_count, clear_count) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when assignee is a live worker, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 0);
    }

    /// Open bead with our own assignee → assignee NOT touched.
    #[tokio::test]
    async fn open_bead_with_own_assignee_not_cleared() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An open bead assigned to ourselves (using qualified_id).
        let bead = make_open_bead_with_assignee("nd-own-open", "claude-test-worker");

        let (store, _release_count, clear_count) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when bead is assigned to ourselves, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 0);
    }

    /// Open bead with dead registered worker → assignee cleared.
    #[tokio::test]
    async fn open_bead_with_dead_registered_worker_assignee_cleared() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An open bead assigned to a worker that is registered but dead.
        let bead = make_open_bead_with_assignee("nd-dead-reg-open", "dead-registered");

        // Register the worker with a dead PID.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "dead-registered".to_string(),
                pid: 99_999_999,
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 10,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, _release_count, clear_count) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after clearing assignee from dead registered worker, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 1);
    }

    /// Open bead with no assignee → no action.
    #[tokio::test]
    async fn open_bead_with_no_assignee_no_action() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An open bead with no assignee.
        let dt = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let bead = Bead {
            id: BeadId::from("nd-unassigned"),
            title: "Bead nd-unassigned".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        };

        let (store, _release_count, clear_count) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when bead has no assignee, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 0);
    }

    // ── Qualified ID collision tests ────────────────────────────────────────

    /// When two workers from different adapter pools share a NATO name (e.g.
    /// "foxtrot"), their qualified IDs differ (e.g. "glm-5-foxtrot" vs
    /// "glm-4_7-foxtrot"). A bead assigned to one must NOT be treated as
    /// orphaned just because the other worker of the same NATO name is alive.
    #[tokio::test]
    async fn collision_same_nato_different_adapter_live_worker_not_released() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Two workers share NATO name "foxtrot" but have different adapters.
        let glm5_foxtrot = "claude-code-glm-5-foxtrot";
        let glm47_foxtrot = "claude-code-glm-4_7-foxtrot";

        // A bead assigned to glm-5-foxtrot.
        let bead = make_recent_in_progress_bead("nd-collision-a", glm5_foxtrot);

        // Register BOTH workers as alive.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: glm5_foxtrot.to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "claude-code-glm-5".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();
        registry
            .register(crate::registry::WorkerEntry {
                id: glm47_foxtrot.to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "claude-code-glm-4_7".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 100,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Run mend as glm-4_7-foxtrot.
        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            glm47_foxtrot.to_string(),
            registry,
            Telemetry::new(glm47_foxtrot.to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork — bead assigned to glm-5-foxtrot should NOT be orphaned, got: {result:?}"
        );
        assert_eq!(
            release_count.load(Ordering::Relaxed),
            0,
            "bead must not be released when its owner (glm-5-foxtrot) is alive"
        );
    }

    /// When only one worker of a shared NATO name is dead, the bead assigned
    /// to the dead worker's qualified ID should be released even though the
    /// other worker with the same NATO name is alive.
    #[tokio::test]
    async fn collision_same_nato_different_adapter_dead_worker_released() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let glm5_foxtrot = "claude-code-glm-5-foxtrot";
        let glm47_foxtrot = "claude-code-glm-4_7-foxtrot";

        // A bead assigned to glm-5-foxtrot (which is dead).
        let bead = make_in_progress_bead("nd-collision-b", glm5_foxtrot);

        // Register glm-5-foxtrot as DEAD and glm-4_7-foxtrot as alive.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: glm5_foxtrot.to_string(),
                pid: 99_999_999, // dead PID
                workspace: fixture_root("test"),
                agent: "claude-code-glm-5".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 342,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();
        registry
            .register(crate::registry::WorkerEntry {
                id: glm47_foxtrot.to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "claude-code-glm-4_7".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Run mend as glm-4_7-foxtrot.
        let (store, release_count, _) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            glm47_foxtrot.to_string(),
            registry,
            Telemetry::new(glm47_foxtrot.to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated — bead assigned to dead glm-5-foxtrot should be orphaned, got: {result:?}"
        );
        assert_eq!(
            release_count.load(Ordering::Relaxed),
            1,
            "bead must be released when its owner (glm-5-foxtrot) is dead"
        );
    }

    // ── Orphaned lock file tests ─────────────────────────────────────────────

    #[tokio::test]
    async fn orphaned_lock_file_removed() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create a lock file with no holder (simulating a dead process).
        // Since no process holds the flock, try_acquire_flock() will succeed
        // immediately and the file will be removed regardless of age.
        let lock_path = lock_dir.path().join("needle-claim-abc123.lock");
        std::fs::write(&lock_path, "").unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            Telemetry::new("test-worker".to_string()),
            hb_dir.path().to_path_buf(),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // Lock file removal is maintenance, not work creation — it doesn't add
        // claimable beads to the queue, so it should return NoWork.
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after removing orphaned lock (maintenance doesn't create work), got: {result:?}"
        );
        assert!(
            !lock_path.exists(),
            "orphaned lock file should have been removed"
        );
    }

    #[tokio::test]
    async fn non_needle_lock_files_ignored() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create a non-needle lock file.
        let path = lock_dir.path().join("other-app.lock");
        std::fs::write(&path, "").unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            Telemetry::new("test-worker".to_string()),
            hb_dir.path().to_path_buf(),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
        assert!(path.exists(), "non-needle lock file should NOT be removed");
    }

    // ── Dependency cleanup tests ─────────────────────────────────────────────

    #[tokio::test]
    async fn stale_dependency_link_detected() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An open bead with a closed blocker — stale dependency.
        let bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![make_dep("closed-blocker", "closed", "blocks")],
        );

        let (store, _, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // Stale dependency links are removed, which creates work.
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated when removing stale dependencies, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn open_blocker_not_cleaned() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // An open bead with an open blocker — NOT stale.
        let bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![make_dep("open-blocker", "open", "blocks")],
        );

        let (store, _, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when blocker is still open, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn closed_bead_deps_not_checked() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // A closed bead with a closed blocker — should be ignored entirely.
        let bead = make_bead_with_deps(
            "done-bead",
            BeadStatus::Done,
            vec![make_dep("closed-blocker", "closed", "blocks")],
        );

        let (store, _, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
    }

    // ── Database health tests ────────────────────────────────────────────────

    #[tokio::test]
    async fn db_repair_returns_no_work() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let report = RepairReport {
            warnings: vec!["index corruption".to_string()],
            fixed: vec!["rebuilt index".to_string()],
        };
        let (store, _, _) = MockBeadStore::new(vec![]);
        let store = store.with_doctor_report(report);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after db repair (maintenance doesn't add claimable beads), got: {result:?}"
        );
    }

    #[tokio::test]
    async fn clean_db_no_work() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
    }

    // ── Error handling tests ─────────────────────────────────────────────────

    #[tokio::test]
    async fn store_error_returns_strand_error() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // PeerMonitor needs heartbeat files to trigger store interaction.
        // With no heartbeat files, it succeeds. The error comes from list_all
        // in dependency cleanup.
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&FailingStore, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::Error(StrandError::StoreError(_))),
            "expected StrandError::StoreError, got: {result:?}"
        );
    }

    // ── Name test ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn strand_name_is_mend() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());
        assert_eq!(mend.name(), "mend");
    }

    #[tokio::test]
    async fn migrates_manual_blocked_open_bead_idempotently() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let mut bead = make_bead_with_deps("legacy-manual-block", BeadStatus::Open, vec![]);
        bead.labels = vec!["manual_blocked".to_string(), "existing-label".to_string()];
        let (store, _, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let first = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(first, StrandResult::NoWork));

        let migrated = store.all_beads.lock().unwrap().first().cloned().unwrap();
        assert!(!migrated
            .labels
            .iter()
            .any(|label| label == "manual_blocked"));
        assert!(migrated
            .labels
            .iter()
            .any(|label| label == "existing-label"));
        assert!(migrated.labels.iter().any(|label| label == "quarantined"));
        assert!(migrated
            .labels
            .iter()
            .any(|label| label == "quarantine-round:1"));
        assert!(migrated
            .labels
            .iter()
            .any(|label| label.starts_with("quarantine-until:")));
        assert_eq!(
            store
                .notes
                .lock()
                .unwrap()
                .get(&migrated.id)
                .map(String::as_str),
            Some("migrated from manual_blocked (ADR-022)")
        );

        let labels_after_first = migrated.labels.clone();
        let second = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(second, StrandResult::NoWork));
        let labels_after_second = store.all_beads.lock().unwrap()[0].labels.clone();
        assert_eq!(labels_after_second, labels_after_first);
    }

    // ── Combined cleanup test ────────────────────────────────────────────────

    #[tokio::test]
    async fn multiple_cleanups_combined() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Stale heartbeat with dead PID.
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat("dead-worker", 99_999_999, Some("nd-orphan")),
        );

        // In-progress bead assigned to dead worker (for peer cleanup).
        let orphan_bead = make_in_progress_bead("nd-orphan", "dead-worker");

        // Stale dependency link.
        let blocked_bead = make_bead_with_deps(
            "blocked-bead",
            BeadStatus::Open,
            vec![make_dep("done-blocker", "closed", "blocks")],
        );

        let (store, release_count, _) = MockBeadStore::new(vec![orphan_bead, blocked_bead]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after combined cleanup, got: {result:?}"
        );
        assert_eq!(release_count.load(Ordering::Relaxed), 1);
    }

    // ── file_age helper test ─────────────────────────────────────────────────

    #[test]
    fn file_age_returns_some_for_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::write(&path, "hello").unwrap();

        let age = file_age(&path);
        assert!(age.is_some());
        // File was just created, age should be very small.
        assert!(age.unwrap() < Duration::from_secs(5));
    }

    #[test]
    fn file_age_returns_none_for_missing_file() {
        let age = file_age(Path::new("/nonexistent/file.txt"));
        assert!(age.is_none());
    }

    // ── try_acquire_flock tests ──────────────────────────────────────────────

    #[test]
    fn try_acquire_flock_on_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.lock");
        std::fs::write(&path, "").unwrap();

        let result = try_acquire_flock(&path);
        assert!(result.is_ok());
        assert!(result.unwrap().is_some(), "should acquire unheld lock");
    }

    #[test]
    fn try_acquire_flock_nonexistent_file_errors() {
        let result = try_acquire_flock(Path::new("/nonexistent/dir/test.lock"));
        assert!(result.is_err());
    }

    // ── Database recovery pipeline tests ────────────────────────────────────

    #[tokio::test]
    async fn db_check_warnings_escalate_to_repair() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // doctor_check returns warnings, doctor_repair succeeds.
        let report = RepairReport {
            warnings: vec!["index corruption".to_string()],
            fixed: vec!["rebuilt index".to_string()],
        };
        let (store, _, _) = MockBeadStore::new(vec![]);
        let store = store.with_doctor_report(report);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // DB repair is maintenance, not work creation — it doesn't add claimable
        // beads to the queue, so it should return NoWork.
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after db repair (maintenance doesn't create work), got: {result:?}"
        );
    }

    #[tokio::test]
    async fn db_repair_failure_triggers_full_rebuild() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // doctor_check warns, doctor_repair fails, full_rebuild succeeds.
        let (store, _, _) = MockBeadStore::new(vec![]);
        let store = store.with_repair_failure();
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // DB rebuild is maintenance, not work creation — it doesn't add claimable
        // beads to the queue, so it should return NoWork.
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after full rebuild (maintenance doesn't create work), got: {result:?}"
        );
    }

    #[tokio::test]
    async fn persistent_corruption_is_non_fatal() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Everything fails — doctor_check warns, repair fails, rebuild fails.
        let (store, _, _) = MockBeadStore::new(vec![]);
        let store = store.with_all_recovery_failure();
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // DB check failure is non-fatal — continues with NoWork.
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when recovery fails (non-fatal), got: {result:?}"
        );
    }

    #[tokio::test]
    async fn clean_db_check_no_repair() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // doctor_check returns no warnings — no repair needed.
        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when db is clean, got: {result:?}"
        );
    }

    // ── Agent log cleanup tests ──────────────────────────────────────────────

    /// Set a file's mtime to `days_ago` days in the past.
    fn set_mtime_days_ago(path: &Path, days_ago: u64) {
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(days_ago * 86400);
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(past)).unwrap();
    }

    fn make_mend_strand_with_logs(
        hb_dir: &Path,
        lock_dir: &Path,
        reg_dir: &Path,
        log_dir: &Path,
        retention_days: u32,
    ) -> MendStrand {
        make_mend_strand_with_logs_and_registry(
            hb_dir,
            lock_dir,
            reg_dir,
            log_dir,
            retention_days,
            None,
        )
    }

    fn make_mend_strand_with_logs_and_registry(
        hb_dir: &Path,
        lock_dir: &Path,
        reg_dir: &Path,
        log_dir: &Path,
        retention_days: u32,
        registry: Option<Registry>,
    ) -> MendStrand {
        MendStrand::new(
            MendConfig::default(),
            hb_dir.to_path_buf(),
            Duration::from_secs(300),
            lock_dir.to_path_buf(),
            "test-worker".to_string(),
            registry.unwrap_or_else(|| Registry::new(reg_dir)),
            Telemetry::new("test-worker".to_string()),
            log_dir.to_path_buf(),
            retention_days,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            hb_dir.to_path_buf(),
            LimitsConfig::default(),
        )
    }

    #[tokio::test]
    async fn agent_log_cleanup_deletes_old_file() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // Create a stale agent log (2 days old, retention = 1 day).
        let log_path = log_dir.path().join("worker-abc-nd-bead1.agent.jsonl");
        std::fs::write(&log_path, b"{}").unwrap();
        set_mtime_days_ago(&log_path, 2);

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            1,
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after cleaning old agent log (maintenance, not work creation), got: {result:?}"
        );
        assert!(
            !log_path.exists(),
            "stale agent log should have been deleted"
        );
    }

    #[tokio::test]
    async fn agent_log_cleanup_skips_recent_file() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // Register a worker with beads_processed > 0 (active worker).
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "workerabc".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 5,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Create a fresh agent log (0 days old, retention = 1 day).
        let log_path = log_dir.path().join("workerabc-nd-fresh.agent.jsonl");
        std::fs::write(&log_path, b"{}").unwrap();
        // No mtime change — file is brand-new.

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs_and_registry(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            1,
            Some(registry),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork for recent log, got: {result:?}"
        );
        assert!(log_path.exists(), "recent agent log should not be deleted");
    }

    #[tokio::test]
    async fn agent_log_cleanup_skips_in_progress_bead() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // Create an old log for a bead that is still in-progress.
        let active_bead_id = "nd-active1";
        let log_path = log_dir
            .path()
            .join(format!("worker-abc-{active_bead_id}.agent.jsonl"));
        std::fs::write(&log_path, b"{}").unwrap();
        set_mtime_days_ago(&log_path, 5);

        let bead = make_in_progress_bead(active_bead_id, "some-worker");
        let (store, _, _) = MockBeadStore::new(vec![bead]);
        let mend = make_mend_strand_with_logs(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            1,
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // The in-progress bead is also "orphaned" by our mock (some-worker isn't
        // registered), so mend will release it. The log must survive though.
        assert!(
            log_path.exists(),
            "agent log for in-progress bead must not be deleted"
        );
        let _ = result; // outcome depends on whether orphan cleanup fires
    }

    #[tokio::test]
    async fn agent_log_cleanup_disabled_when_retention_zero() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // Old file, but retention_days = 0 means cleanup is disabled.
        let log_path = log_dir.path().join("worker-abc-nd-old.agent.jsonl");
        std::fs::write(&log_path, b"{}").unwrap();
        set_mtime_days_ago(&log_path, 60);

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            0, // disabled
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when retention is disabled, got: {result:?}"
        );
        assert!(
            log_path.exists(),
            "agent log should not be deleted when retention is disabled"
        );
    }

    #[tokio::test]
    async fn agent_log_cleanup_no_files_skips_scan() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // Log dir exists but has no .agent.jsonl files.
        let unrelated = log_dir.path().join("worker.orchestration.jsonl");
        std::fs::write(&unrelated, b"{}").unwrap();
        set_mtime_days_ago(&unrelated, 5);

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            1,
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when no agent log files present, got: {result:?}"
        );
        assert!(
            unrelated.exists(),
            "non-agent log files must not be touched"
        );
    }

    #[tokio::test]
    async fn agent_log_cleanup_preserves_live_zero_activity_log() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // Register a worker with beads_processed = 0 (zero-activity worker).
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "claude-zero-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Create a FRESH agent log for the zero-activity worker.
        let log_path = log_dir
            .path()
            .join("claude-zero-worker-nd-test.agent.jsonl");
        std::fs::write(&log_path, b"{}").unwrap();
        // No mtime change — file is brand-new (would normally be kept).

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            7,
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork while preserving live worker log, got: {result:?}"
        );
        assert!(
            log_path.exists(),
            "a live worker's first agent log must not be unlinked"
        );
    }

    #[tokio::test]
    async fn agent_log_cleanup_deletes_dead_zero_activity_log_immediately() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "claude-dead-zero-worker".to_string(),
                pid: 99_999_999,
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let log_path = log_dir
            .path()
            .join("claude-dead-zero-worker-nd-test.agent.jsonl");
        std::fs::write(&log_path, b"{}").unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            7,
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
        assert!(
            !log_path.exists(),
            "a dead zero-activity worker log should still be cleaned immediately"
        );
    }

    #[tokio::test]
    async fn agent_log_cleanup_preserves_active_worker_log() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // Register a worker with beads_processed > 0 (active worker).
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "claudeactiveworker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 10,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Create a FRESH agent log for the active worker.
        let log_path = log_dir
            .path()
            .join("claudeactiveworker-nd-active.agent.jsonl");
        std::fs::write(&log_path, b"{}").unwrap();
        // No mtime change — file is brand-new.

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs_and_registry(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            7,
            Some(registry),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
        assert!(
            log_path.exists(),
            "active worker log should be preserved (not zero-activity)"
        );
    }

    #[tokio::test]
    async fn agent_log_cleanup_deletes_unregistered_worker_log() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();
        let log_dir = tempfile::tempdir().unwrap();

        // No worker registered — worker crashed before registering.
        // Create an agent log for an unregistered worker.
        let log_path = log_dir
            .path()
            .join("claude-crashed-worker-nd-crash.agent.jsonl");
        std::fs::write(&log_path, b"{}").unwrap();
        // No mtime change — file is brand-new.

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand_with_logs(
            hb_dir.path(),
            lock_dir.path(),
            reg_dir.path(),
            log_dir.path(),
            7,
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after cleaning unregistered worker log, got: {result:?}"
        );
        assert!(
            !log_path.exists(),
            "unregistered worker log should be deleted immediately (treated as zero-activity)"
        );
    }

    // ── Orphaned heartbeat cleanup tests ───────────────────────────────────────

    #[tokio::test]
    async fn orphaned_heartbeat_removed() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Write a stale heartbeat for a worker that is NOT registered.
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat("ghost-worker", 99_999_999, Some("nd-ghost")),
        );

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // Orphaned heartbeat cleanup is maintenance, not work creation.
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after removing orphaned heartbeat (maintenance), got: {result:?}"
        );

        // Heartbeat file should be removed.
        let hb_path = hb_dir.path().join("claude-ghost-worker.json");
        assert!(
            !hb_path.exists(),
            "orphaned heartbeat file should have been removed"
        );
    }

    #[tokio::test]
    async fn registered_heartbeat_not_removed() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Register a worker.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "claude-registered-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Write a stale heartbeat for the registered worker.
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat(
                "registered-worker",
                std::process::id(),
                Some("nd-registered"),
            ),
        );

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // Heartbeat file should NOT be removed (worker is registered).
        let hb_path = hb_dir.path().join("claude-registered-worker.json");
        assert!(
            hb_path.exists(),
            "registered worker's heartbeat file should NOT be removed"
        );
    }

    #[tokio::test]
    async fn fresh_orphaned_heartbeat_not_removed() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Write a FRESH (non-stale) heartbeat for a worker that is NOT registered.
        let fresh_hb = HeartbeatData {
            worker_id: "fresh-ghost".to_string(),
            qualified_id: "claude-fresh-ghost".to_string(),
            pid: 99_999_999,
            state: WorkerState::Executing,
            current_bead: Some(BeadId::from("nd-fresh")),
            workspace: fixture_root("test"),
            last_heartbeat: Utc::now(), // Fresh heartbeat
            started_at: Utc::now(),
            beads_processed: 0,
            beads_completed: 0,
            session: "fresh-ghost".to_string(),
            is_idle: false,
            current_task: Some("nd-fresh".to_string()),
            model: "claude-sonnet-4".to_string(),
            heartbeat_file: None,
            // This fixture models an adapter that does not report activity.
            activity: None,
            claim_identity: None,
        };
        write_heartbeat(hb_dir.path(), &fresh_hb);

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // Fresh orphaned heartbeat should NOT be removed (only stale ones).
        let hb_path = hb_dir.path().join("claude-fresh-ghost.json");
        assert!(
            hb_path.exists(),
            "fresh orphaned heartbeat should not be removed (only stale ones)"
        );
    }

    #[tokio::test]
    async fn multiple_orphaned_heartbeats_removed() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Write multiple stale heartbeats for unregistered workers.
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat("ghost-1", 99_999_998, Some("nd-g1")),
        );
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat("ghost-2", 99_999_997, Some("nd-g2")),
        );
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat("ghost-3", 99_999_996, Some("nd-g3")),
        );

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // All orphaned heartbeat files should be removed.
        assert!(!hb_dir.path().join("claude-ghost-1.json").exists());
        assert!(!hb_dir.path().join("claude-ghost-2.json").exists());
        assert!(!hb_dir.path().join("claude-ghost-3.json").exists());
    }

    #[tokio::test]
    async fn orphaned_heartbeat_with_qualified_id_removed() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Write a heartbeat with a fully-qualified ID (as written by current workers).
        let hb = HeartbeatData {
            worker_id: "nato-name".to_string(),
            qualified_id: "claude-code-glm-5-nato-name".to_string(),
            pid: 99_999_999,
            state: WorkerState::Executing,
            current_bead: Some(BeadId::from("nd-qualified")),
            workspace: fixture_root("test"),
            last_heartbeat: Utc::now() - chrono::Duration::seconds(600),
            started_at: Utc::now(),
            beads_processed: 0,
            beads_completed: 0,
            session: "nato-name".to_string(),
            is_idle: false,
            current_task: Some("nd-qualified".to_string()),
            model: "claude-sonnet-4".to_string(),
            heartbeat_file: None,
            // This fixture models an adapter that does not report activity.
            activity: None,
            claim_identity: None,
        };
        write_heartbeat(hb_dir.path(), &hb);

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // Heartbeat file keyed by qualified ID should be removed.
        let hb_path = hb_dir.path().join("claude-code-glm-5-nato-name.json");
        assert!(
            !hb_path.exists(),
            "orphaned heartbeat file (qualified ID) should have been removed"
        );
    }

    #[tokio::test]
    async fn own_heartbeat_not_removed_as_orphan() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Write a stale heartbeat for ourselves (should NOT be removed as orphan).
        write_heartbeat(
            hb_dir.path(),
            &make_stale_heartbeat("test-worker", 99_999_999, Some("nd-own")),
        );

        let (store, _, _) = MockBeadStore::new(vec![]);
        // Run as claude-test-worker (matches heartbeat qualified_id).
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // Our own heartbeat should NOT be removed even if it appears orphaned.
        let hb_path = hb_dir.path().join("claude-test-worker.json");
        assert!(
            hb_path.exists(),
            "own heartbeat should not be removed as orphaned"
        );
    }

    // ── Dead worker registry cleanup tests ───────────────────────────────────────

    #[tokio::test]
    async fn dead_worker_removed_from_registry() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());

        // Register a worker with a dead PID.
        registry
            .register(crate::registry::WorkerEntry {
                id: "dead-worker".to_string(),
                pid: 99_999_999,
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 5,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            hb_dir.path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork after registry cleanup (maintenance), got: {result:?}"
        );

        // Verify the dead worker was removed from the registry file.
        let reg_content = std::fs::read_to_string(reg_dir.path().join("workers.json")).unwrap();
        let reg_file: crate::registry::RegistryFile = serde_json::from_str(&reg_content).unwrap();
        assert!(
            reg_file.workers.is_empty(),
            "dead worker should have been removed from registry"
        );
    }

    #[tokio::test]
    async fn live_worker_not_removed_from_registry() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());

        // Register a live worker with current PID.
        registry
            .register(crate::registry::WorkerEntry {
                id: "live-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 10,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry.clone(),
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // Verify the live worker is still in the registry.
        let workers = registry.list().unwrap();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].id, "live-worker");
    }

    #[tokio::test]
    async fn own_worker_entry_not_removed_from_registry() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());

        // Register ourselves as a worker.
        registry
            .register(crate::registry::WorkerEntry {
                id: "claude-test-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "claude-test-worker".to_string(),
            registry.clone(),
            Telemetry::new("claude-test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // Verify our own entry is still in the registry.
        let workers = registry.list().unwrap();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].id, "claude-test-worker");
    }

    #[tokio::test]
    async fn multiple_dead_workers_removed_from_registry() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());

        // Register multiple dead workers.
        for i in 0..5 {
            registry
                .register(crate::registry::WorkerEntry {
                    id: format!("dead-worker-{}", i),
                    pid: 99_999_999 - i,
                    workspace: fixture_root("test"),
                    agent: "test".to_string(),
                    model: None,
                    provider: None,
                    started_at: Utc::now(),
                    beads_processed: i as u64,
                    beads_completed: 0,
                    config_reload_generation: 0,
                    otlp_degraded: None,
                    state: None,
                })
                .unwrap();
        }

        // Register one live worker.
        registry
            .register(crate::registry::WorkerEntry {
                id: "live-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 100,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry.clone(),
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        // Verify only the live worker remains.
        let workers = registry.list().unwrap();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].id, "live-worker");
    }

    #[tokio::test]
    async fn registry_cleanup_handles_missing_file() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Don't create any registry file.

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // Should not error — missing registry file is handled gracefully.
        assert!(matches!(result, StrandResult::NoWork));
    }

    #[tokio::test]
    async fn registry_cleanup_handles_corrupt_file() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Write invalid JSON to the registry file.
        let reg_path = reg_dir.path().join("workers.json");
        std::fs::write(&reg_path, "not valid json").unwrap();

        let (store, _, _) = MockBeadStore::new(vec![]);
        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

        let result = mend.evaluate(&store, &HashSet::new()).await;
        // Should not error — corrupt registry file is handled gracefully.
        assert!(matches!(result, StrandResult::NoWork));
    }

    // ── Rate limit state cleanup tests ────────────────────────────────────────

    #[test]
    fn rate_limit_cleanup_removes_orphaned_provider_files() {
        use crate::rate_limit::TokenBucket;
        use std::collections::BTreeMap;

        let state_dir = tempfile::tempdir().unwrap();
        let rate_limits_dir = state_dir.path().join("rate_limits");
        std::fs::create_dir_all(&rate_limits_dir).unwrap();

        // Create token bucket files for providers that are NOT in config.
        let orphaned_provider = rate_limits_dir.join("old-provider.json");
        let bucket = TokenBucket::new(100);
        std::fs::write(&orphaned_provider, serde_json::to_string(&bucket).unwrap()).unwrap();

        // Create limits config with only "anthropic" provider (not "old-provider").
        let mut providers = BTreeMap::new();
        providers.insert(
            "anthropic".to_string(),
            crate::config::ProviderLimits {
                max_concurrent: Some(5),
                requests_per_minute: Some(100),
            },
        );
        let limits_config = crate::config::LimitsConfig {
            providers,
            models: BTreeMap::new(),
            attempt: Default::default(),
        };

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_rate_limit_state(&mut summary).unwrap();

        // Orphaned provider file should be removed.
        assert!(!orphaned_provider.exists());
        assert_eq!(summary.rate_limit_providers_removed, 1);
        assert_eq!(summary.rate_limits_cleaned, 1);
    }

    #[test]
    fn rate_limit_cleanup_resets_stale_buckets() {
        use crate::rate_limit::TokenBucket;
        use std::collections::BTreeMap;

        let state_dir = tempfile::tempdir().unwrap();
        let rate_limits_dir = state_dir.path().join("rate_limits");
        std::fs::create_dir_all(&rate_limits_dir).unwrap();

        // Create a token bucket with a stale last_refill (> 1 hour old).
        let provider_file = rate_limits_dir.join("anthropic.json");
        let mut bucket = TokenBucket::new(100);
        bucket.tokens = 10.0; // Partially depleted
        bucket.last_refill = Utc::now() - chrono::Duration::seconds(7200); // 2 hours ago
        std::fs::write(&provider_file, serde_json::to_string(&bucket).unwrap()).unwrap();

        // Create limits config with the provider.
        let mut providers = BTreeMap::new();
        providers.insert(
            "anthropic".to_string(),
            crate::config::ProviderLimits {
                max_concurrent: Some(5),
                requests_per_minute: Some(100),
            },
        );
        let limits_config = crate::config::LimitsConfig {
            providers,
            models: BTreeMap::new(),
            attempt: Default::default(),
        };

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_rate_limit_state(&mut summary).unwrap();

        // File should still exist, but bucket should be reset to full capacity.
        assert!(provider_file.exists());
        let updated: TokenBucket =
            serde_json::from_str(&std::fs::read_to_string(&provider_file).unwrap()).unwrap();
        assert_eq!(updated.tokens, 100.0); // Reset to full capacity
        assert_eq!(summary.rate_limit_providers_reset, 1);
        assert_eq!(summary.rate_limits_cleaned, 1);
    }

    #[test]
    fn rate_limit_cleanup_noop_when_directory_missing() {
        use std::collections::BTreeMap;

        let state_dir = tempfile::tempdir().unwrap();
        // Don't create the rate_limits directory.

        let limits_config = crate::config::LimitsConfig {
            providers: BTreeMap::new(),
            models: BTreeMap::new(),
            attempt: Default::default(),
        };

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        // Should not error when directory doesn't exist.
        mend.cleanup_rate_limit_state(&mut summary).unwrap();

        // No files cleaned.
        assert_eq!(summary.rate_limits_cleaned, 0);
    }

    #[test]
    fn rate_limit_cleanup_preserves_active_provider_files() {
        use crate::rate_limit::TokenBucket;
        use std::collections::BTreeMap;

        let state_dir = tempfile::tempdir().unwrap();
        let rate_limits_dir = state_dir.path().join("rate_limits");
        std::fs::create_dir_all(&rate_limits_dir).unwrap();

        // Create a token bucket with a recent last_refill (< 1 hour old).
        let provider_file = rate_limits_dir.join("anthropic.json");
        let mut bucket = TokenBucket::new(100);
        bucket.tokens = 50.0;
        bucket.last_refill = Utc::now() - chrono::Duration::seconds(300); // 5 minutes ago
        std::fs::write(&provider_file, serde_json::to_string(&bucket).unwrap()).unwrap();

        // Create limits config with the provider.
        let mut providers = BTreeMap::new();
        providers.insert(
            "anthropic".to_string(),
            crate::config::ProviderLimits {
                max_concurrent: Some(5),
                requests_per_minute: Some(100),
            },
        );
        let limits_config = crate::config::LimitsConfig {
            providers,
            models: BTreeMap::new(),
            attempt: Default::default(),
        };

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_rate_limit_state(&mut summary).unwrap();

        // File should still exist with unchanged state.
        assert!(provider_file.exists());
        let updated: TokenBucket =
            serde_json::from_str(&std::fs::read_to_string(&provider_file).unwrap()).unwrap();
        assert_eq!(updated.tokens, 50.0); // Unchanged
        assert_eq!(summary.rate_limits_cleaned, 0);
    }

    // ── Idle worker flagging tests ─────────────────────────────────────────────

    #[test]
    fn idle_worker_flagging_flags_worker_with_zero_beads_past_timeout() {
        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Register an idle worker (0 beads, started long ago).
        let idle_entry = crate::registry::WorkerEntry {
            id: "idle-worker".to_string(),
            pid: std::process::id(),
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() - chrono::Duration::seconds(300), // 5 minutes ago
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(idle_entry).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 1);
    }

    #[test]
    fn idle_worker_flagging_skips_active_worker_with_beads_processed() {
        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Register an active worker (beads_processed > 0).
        let active_entry = crate::registry::WorkerEntry {
            id: "active-worker".to_string(),
            pid: std::process::id(),
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() - chrono::Duration::seconds(300),
            beads_processed: 10,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(active_entry).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[test]
    fn idle_worker_flagging_skips_recent_worker_under_timeout() {
        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Register a worker with 0 beads but started recently (under timeout).
        let recent_entry = crate::registry::WorkerEntry {
            id: "recent-worker".to_string(),
            pid: std::process::id(),
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() - chrono::Duration::seconds(30), // 30 seconds ago
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(recent_entry).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[test]
    fn idle_worker_flagging_counts_multiple_idle_workers() {
        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Register multiple idle workers.
        for i in 0..3 {
            let entry = crate::registry::WorkerEntry {
                id: format!("idle-worker-{}", i),
                pid: std::process::id(),
                workspace: fixture_root("workspace"),
                agent: "claude".to_string(),
                model: Some("sonnet".to_string()),
                provider: Some("anthropic".to_string()),
                started_at: Utc::now() - chrono::Duration::seconds(300),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            };
            registry.register(entry).unwrap();
        }

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 3);
    }

    #[test]
    fn idle_worker_flagging_mixed_workers() {
        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Active worker (should be skipped).
        let active_entry = crate::registry::WorkerEntry {
            id: "active-worker".to_string(),
            pid: std::process::id(),
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() - chrono::Duration::seconds(300),
            beads_processed: 10,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(active_entry).unwrap();

        // Recent worker (should be skipped).
        let recent_entry = crate::registry::WorkerEntry {
            id: "recent-worker".to_string(),
            pid: std::process::id(),
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() - chrono::Duration::seconds(30),
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(recent_entry).unwrap();

        // Idle worker (should be flagged).
        let idle_entry = crate::registry::WorkerEntry {
            id: "idle-worker".to_string(),
            pid: std::process::id(),
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() - chrono::Duration::seconds(300),
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(idle_entry).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        // Only the idle worker should be flagged.
        assert_eq!(summary.idle_workers_flagged, 1);
    }

    #[test]
    fn idle_worker_flagging_empty_registry() {
        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[test]
    fn idle_worker_flagging_skips_future_started_at() {
        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Register a worker with a future started_at timestamp (clock skew or bug).
        let future_entry = crate::registry::WorkerEntry {
            id: "future-worker".to_string(),
            pid: 12345,
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() + chrono::Duration::seconds(300), // 5 minutes in the future
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(future_entry).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        // Worker with future started_at should be skipped (not flagged).
        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[tokio::test]
    async fn idle_worker_flagging_emits_telemetry_event() {
        use crate::telemetry::test_utils::MemorySink;

        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Register an idle worker that should be flagged.
        let idle_entry = crate::registry::WorkerEntry {
            id: "idle-worker".to_string(),
            pid: std::process::id(),
            workspace: fixture_root("workspace"),
            agent: "claude".to_string(),
            model: Some("sonnet".to_string()),
            provider: Some("anthropic".to_string()),
            started_at: Utc::now() - chrono::Duration::seconds(300), // 5 minutes ago
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(idle_entry).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        // Create telemetry with MemorySink to capture events.
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        // Verify the idle worker was flagged.
        assert_eq!(summary.idle_workers_flagged, 1);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify the MendIdleWorkerFlagged telemetry event was emitted.
        let captured_events = events.lock().unwrap();
        let idle_worker_events: Vec<_> = captured_events
            .iter()
            .filter(|e| e.event_type == "mend.idle_worker_flagged")
            .collect();

        assert_eq!(idle_worker_events.len(), 1);
        let event = &idle_worker_events[0];
        assert_eq!(event.data["worker_id"], "idle-worker");
        assert_eq!(event.data["pid"], std::process::id());
        // age_secs should be approximately 300 (5 minutes), give or take a few seconds.
        let age_secs = event.data["age_secs"]
            .as_u64()
            .expect("age_secs should be u64");
        assert!((295..=305).contains(&age_secs));
    }

    // ── Stale dependency cleanup tests ─────────────────────────────────────────

    /// Type alias for the removed dependencies tracking vector.
    type RemovedDeps = Arc<std::sync::Mutex<Vec<(BeadId, BeadId)>>>;

    /// Type alias for the appended-notes tracking vector.
    type AppendedNotes = Arc<std::sync::Mutex<Vec<(BeadId, String)>>>;

    /// Mock bead store that tracks remove_dependency calls.
    ///
    /// `remove_dependency` mutates the stored graph (so a second pass observes
    /// the post-removal state, like the real backend) and `append_notes`
    /// records `(bead_id, note)` pairs verbatim.
    struct DepTrackingMockStore {
        all_beads: Mutex<Vec<Bead>>,
        /// Records (blocked_id, blocker_id) pairs for remove_dependency calls.
        removed_deps: RemovedDeps,
        /// Records (bead_id, note text) pairs for append_notes calls.
        appended_notes: AppendedNotes,
        /// If true, remove_dependency fails.
        removal_fails: bool,
    }

    impl DepTrackingMockStore {
        fn new(beads: Vec<Bead>) -> (Self, RemovedDeps) {
            let (store, removed_deps, _appended_notes) = Self::new_with_notes(beads);
            (store, removed_deps)
        }

        /// Stateful variant that also exposes append_notes recording —
        /// cycle-breaking tests assert on both the mutated graph and the
        /// note text written to each bead.
        fn new_with_notes(beads: Vec<Bead>) -> (Self, RemovedDeps, AppendedNotes) {
            let removed_deps = Arc::new(std::sync::Mutex::new(Vec::new()));
            let appended_notes = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                DepTrackingMockStore {
                    all_beads: Mutex::new(beads),
                    removed_deps: removed_deps.clone(),
                    appended_notes: appended_notes.clone(),
                    removal_fails: false,
                },
                removed_deps,
                appended_notes,
            )
        }

        fn with_removal_failure(mut self) -> Self {
            self.removal_fails = true;
            self
        }
    }

    #[async_trait]
    impl BeadStore for DepTrackingMockStore {
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(self.all_beads.lock().unwrap().clone())
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented in mock")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented in mock")
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented in mock")
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("not implemented in mock")
        }
        async fn block(&self, _id: &BeadId) -> Result<()> {
            anyhow::bail!("not implemented in mock")
        }
        async fn flush(&self) -> Result<()> {
            Ok(())
        }
        async fn reopen(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn labels(&self, _id: &BeadId) -> Result<Vec<String>> {
            Ok(vec![])
        }
        async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            Ok(())
        }
        async fn remove_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            Ok(())
        }
        async fn create_bead(&self, _title: &str, _body: &str, _labels: &[&str]) -> Result<BeadId> {
            Ok(BeadId::from("mock-bead"))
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

        fn has_valid_store(&self) -> bool {
            true
        }

        async fn add_dependency(&self, _blocker_id: &BeadId, _blocked_id: &BeadId) -> Result<()> {
            Ok(())
        }
        async fn remove_dependency(&self, blocked_id: &BeadId, blocker_id: &BeadId) -> Result<()> {
            if self.removal_fails {
                anyhow::bail!("failed to remove dependency")
            }
            self.removed_deps
                .lock()
                .unwrap()
                .push((blocked_id.clone(), blocker_id.clone()));
            // Mutate the stored graph so a re-list observes the removal,
            // mirroring the real backend. The blocked bead carries the
            // dependency record, so the edge must exist there.
            let mut beads = self.all_beads.lock().unwrap();
            let bead = beads
                .iter_mut()
                .find(|bead| &bead.id == blocked_id)
                .ok_or_else(|| anyhow::anyhow!("bead not found: {}", blocked_id))?;
            match bead.dependencies.iter().position(|d| &d.id == blocker_id) {
                Some(pos) => {
                    bead.dependencies.remove(pos);
                    Ok(())
                }
                None => anyhow::bail!("dependency edge not found: {} → {}", blocked_id, blocker_id),
            }
        }
        async fn append_notes(&self, id: &BeadId, note: &str) -> Result<()> {
            self.appended_notes
                .lock()
                .unwrap()
                .push((id.clone(), note.to_string()));
            Ok(())
        }
        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_removes_single_closed_blocker() {
        let open_bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![make_dep("closed-blocker", "closed", "blocks")],
        );

        let (store, removed_deps) = DepTrackingMockStore::new(vec![open_bead]);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());
        let mut summary = MendSummary::default();

        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // Verify the dependency was removed.
        let removed = removed_deps.lock().unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, BeadId::from("open-bead"));
        assert_eq!(removed[0].1, BeadId::from("closed-blocker"));

        // Verify summary was updated.
        assert_eq!(summary.deps_cleaned, 1);
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_removes_multiple_closed_blockers() {
        let open_bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![
                make_dep("closed-blocker-1", "closed", "blocks"),
                make_dep("closed-blocker-2", "closed", "blocks"),
                make_dep("closed-blocker-3", "closed", "blocks"),
            ],
        );

        let (store, removed_deps) = DepTrackingMockStore::new(vec![open_bead]);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());
        let mut summary = MendSummary::default();

        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // Verify all three dependencies were removed.
        let removed = removed_deps.lock().unwrap();
        assert_eq!(removed.len(), 3);

        let blocker_ids: Vec<_> = removed.iter().map(|(_, b)| b.to_string()).collect();
        assert!(blocker_ids.contains(&"closed-blocker-1".to_string()));
        assert!(blocker_ids.contains(&"closed-blocker-2".to_string()));
        assert!(blocker_ids.contains(&"closed-blocker-3".to_string()));

        // Verify summary was updated.
        assert_eq!(summary.deps_cleaned, 3);
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_skips_open_blockers() {
        let open_bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![
                make_dep("closed-blocker", "closed", "blocks"),
                make_dep("open-blocker", "open", "blocks"),
            ],
        );

        let (store, removed_deps) = DepTrackingMockStore::new(vec![open_bead]);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());
        let mut summary = MendSummary::default();

        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // Only the closed blocker should be removed.
        let removed = removed_deps.lock().unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, BeadId::from("open-bead"));
        assert_eq!(removed[0].1, BeadId::from("closed-blocker"));

        // Verify summary was updated.
        assert_eq!(summary.deps_cleaned, 1);
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_skips_non_blocks_types() {
        let open_bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![
                make_dep("closed-blocker", "closed", "blocks"),
                make_dep("closed-relates", "closed", "relates_to"),
            ],
        );

        let (store, removed_deps) = DepTrackingMockStore::new(vec![open_bead]);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());
        let mut summary = MendSummary::default();

        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // Only the "blocks" type dependency should be removed.
        let removed = removed_deps.lock().unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, BeadId::from("open-bead"));
        assert_eq!(removed[0].1, BeadId::from("closed-blocker"));

        // Verify summary was updated.
        assert_eq!(summary.deps_cleaned, 1);
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_skips_closed_beads() {
        let closed_bead = make_bead_with_deps(
            "closed-bead",
            BeadStatus::Closed,
            vec![make_dep("closed-blocker", "closed", "blocks")],
        );

        let (store, removed_deps) = DepTrackingMockStore::new(vec![closed_bead]);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());
        let mut summary = MendSummary::default();

        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // No dependencies should be removed (bead is closed).
        let removed = removed_deps.lock().unwrap();
        assert_eq!(removed.len(), 0);

        // Verify summary was not updated.
        assert_eq!(summary.deps_cleaned, 0);
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_skips_beads_without_dependencies() {
        let open_bead = make_bead_with_deps("open-bead", BeadStatus::Open, vec![]);

        let (store, removed_deps) = DepTrackingMockStore::new(vec![open_bead]);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());
        let mut summary = MendSummary::default();

        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // No dependencies should be removed (bead has none).
        let removed = removed_deps.lock().unwrap();
        assert_eq!(removed.len(), 0);

        // Verify summary was not updated.
        assert_eq!(summary.deps_cleaned, 0);
    }

    // ── Dependency cycle breaking tests (Step 0.5, Phase 19.7) ──────────────────

    /// Open bead with `blocks` dependencies and an `updated_at` set to
    /// 2026-01-01T`hour`:00:00Z — the hour orders the records by age.
    fn make_cycle_bead(id: &str, hour: u32, deps: Vec<BrDependency>) -> Bead {
        let mut bead = make_bead_with_deps(id, BeadStatus::Open, deps);
        bead.updated_at = Utc.with_ymd_and_hms(2026, 1, 1, hour, 0, 0).unwrap();
        bead
    }

    /// The canonical A→B→C→A cycle (A blocked by B, B by C, C by A) with
    /// per-bead update hours.
    fn cycle_beads_with_hours(a: u32, b: u32, c: u32) -> Vec<Bead> {
        vec![
            make_cycle_bead("needle-a", a, vec![make_dep("needle-b", "open", "blocks")]),
            make_cycle_bead("needle-b", b, vec![make_dep("needle-c", "open", "blocks")]),
            make_cycle_bead("needle-c", c, vec![make_dep("needle-a", "open", "blocks")]),
        ]
    }

    /// MendStrand wired to a MemorySink telemetry so emitted EventKinds are
    /// assertable.
    fn mend_with_telemetry(telemetry: Telemetry) -> MendStrand {
        MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "claude-test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        )
    }

    /// Cycles remaining in the store's live `blocks` graph — the in-process
    /// equivalent of `bead doctor`'s dependency_graph check.
    async fn remaining_blocks_graph_cycles(store: &dyn BeadStore) -> Vec<Vec<BeadId>> {
        let all = store.list_all().await.unwrap();
        detect_cycles(&blocks_graph(&all))
    }

    #[tokio::test]
    async fn break_dependency_cycles_removes_newest_edge_and_notes_both_beads() {
        // A→B→C→A with A updated most recently (hour 3): the dependency
        // record on A (A ← B) is the newest, so exactly that edge is removed.
        let (store, removed_deps, appended_notes) =
            DepTrackingMockStore::new_with_notes(cycle_beads_with_hours(3, 2, 1));
        let (telemetry, events) = make_test_telemetry();
        let mend = mend_with_telemetry(telemetry);
        let mut summary = MendSummary::default();

        mend.break_dependency_cycles(&store, &mut summary)
            .await
            .unwrap();

        // Exactly one edge removed: needle-a ← needle-b. Snapshot under the
        // lock so the guard drops before the awaits below.
        let removed = removed_deps.lock().unwrap().clone();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, BeadId::from("needle-a"));
        assert_eq!(removed[0].1, BeadId::from("needle-b"));

        // Both endpoint beads carry the Phase 19.7 note.
        let notes = appended_notes.lock().unwrap().clone();
        assert_eq!(notes.len(), 2);
        let expected = "cycle broken (Phase 19.7): removed needle-a ← needle-b";
        assert!(notes.iter().all(|(id, text)| {
            text == expected && (id.as_ref() == "needle-a" || id.as_ref() == "needle-b")
        }));

        // Summary and telemetry agree.
        assert_eq!(summary.cycles_broken, 1);
        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let events = events.lock().unwrap().clone();
        let cycle_events: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "mend.cycle_broken")
            .collect();
        assert_eq!(cycle_events.len(), 1);
        assert_eq!(
            cycle_events[0].data["blocked_id"].as_str(),
            Some("needle-a")
        );
        assert_eq!(
            cycle_events[0].data["blocker_id"].as_str(),
            Some("needle-b")
        );
        assert_eq!(cycle_events[0].data["cycle_len"].as_u64(), Some(3));

        // The store graph itself was mutated: needle-a's record is gone,
        // needle-b's edge to needle-c survives, and no cycle remains.
        let all = store.list_all().await.unwrap();
        let a = all
            .iter()
            .find(|bead| bead.id.as_ref() == "needle-a")
            .unwrap();
        assert!(a.dependencies.is_empty());
        let b = all
            .iter()
            .find(|bead| bead.id.as_ref() == "needle-b")
            .unwrap();
        assert_eq!(b.dependencies.len(), 1);
        assert!(remaining_blocks_graph_cycles(&store).await.is_empty());
    }

    #[tokio::test]
    async fn break_dependency_cycles_is_idempotent() {
        // A second pass over the mutated store must find an acyclic graph:
        // no further removals, notes, or summary counts.
        let (store, removed_deps, appended_notes) =
            DepTrackingMockStore::new_with_notes(cycle_beads_with_hours(3, 2, 1));
        let (telemetry, _events) = make_test_telemetry();
        let mend = mend_with_telemetry(telemetry);

        let mut first = MendSummary::default();
        mend.break_dependency_cycles(&store, &mut first)
            .await
            .unwrap();
        assert_eq!(first.cycles_broken, 1);

        let mut second = MendSummary::default();
        mend.break_dependency_cycles(&store, &mut second)
            .await
            .unwrap();
        assert_eq!(second.cycles_broken, 0);
        assert_eq!(removed_deps.lock().unwrap().len(), 1);
        assert_eq!(appended_notes.lock().unwrap().len(), 2);
        assert!(remaining_blocks_graph_cycles(&store).await.is_empty());
    }

    #[tokio::test]
    async fn break_dependency_cycles_tie_breaks_on_lexically_largest_blocked_id() {
        // Equal updated_at on every bead: the tie-break must pick the edge
        // whose blocked id is lexically largest — needle-c ← needle-a.
        let (store, removed_deps, _appended_notes) =
            DepTrackingMockStore::new_with_notes(cycle_beads_with_hours(2, 2, 2));
        let (telemetry, _events) = make_test_telemetry();
        let mend = mend_with_telemetry(telemetry);
        let mut summary = MendSummary::default();

        mend.break_dependency_cycles(&store, &mut summary)
            .await
            .unwrap();

        let removed = removed_deps.lock().unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, BeadId::from("needle-c"));
        assert_eq!(removed[0].1, BeadId::from("needle-a"));
    }

    #[tokio::test]
    async fn break_dependency_cycles_leaves_acyclic_graph_untouched() {
        // A ← B ← C chain plus a non-blocks record: no cycle, so no removal,
        // no note, no telemetry, and every original edge survives.
        let beads = vec![
            make_cycle_bead("needle-a", 1, vec![make_dep("needle-b", "open", "blocks")]),
            make_cycle_bead(
                "needle-b",
                1,
                vec![
                    make_dep("needle-c", "open", "blocks"),
                    make_dep("needle-x", "open", "related"),
                ],
            ),
            make_cycle_bead("needle-c", 1, vec![]),
        ];
        let (store, removed_deps, appended_notes) = DepTrackingMockStore::new_with_notes(beads);
        let (telemetry, events) = make_test_telemetry();
        let mend = mend_with_telemetry(telemetry);
        let mut summary = MendSummary::default();

        mend.break_dependency_cycles(&store, &mut summary)
            .await
            .unwrap();

        assert_eq!(summary.cycles_broken, 0);
        assert!(removed_deps.lock().unwrap().is_empty());
        assert!(appended_notes.lock().unwrap().is_empty());
        // Wait for background task to process telemetry events before
        // asserting none were emitted.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "mend.cycle_broken"));

        let all = store.list_all().await.unwrap();
        let b = all
            .iter()
            .find(|bead| bead.id.as_ref() == "needle-b")
            .unwrap();
        assert_eq!(b.dependencies.len(), 2);
    }

    #[test]
    fn detect_cycles_finds_each_distinct_cycle() {
        // Two disjoint 2-cycles and an isolated node: both cycles surface
        // regardless of HashMap iteration order (roots are sorted).
        let graph: std::collections::HashMap<BeadId, Vec<BeadId>> = [
            ("needle-a", vec!["needle-b"]),
            ("needle-b", vec!["needle-a"]),
            ("needle-c", vec!["needle-d"]),
            ("needle-d", vec!["needle-c"]),
            ("needle-e", vec![]),
        ]
        .into_iter()
        .map(|(k, v)| {
            (
                BeadId::from(k),
                v.into_iter().map(BeadId::from).collect::<Vec<_>>(),
            )
        })
        .collect();

        let cycles = detect_cycles(&graph);
        assert_eq!(cycles.len(), 2);
        assert!(cycles.iter().all(|cycle| cycle.len() == 2));
    }

    // ── Telemetry event tests ───────────────────────────────────────────────────

    /// Mock telemetry that captures emitted events.
    #[allow(dead_code)]
    struct MockTelemetry {
        events: Arc<std::sync::Mutex<Vec<EventKind>>>,
    }

    #[allow(dead_code)]
    impl MockTelemetry {
        fn new() -> (Self, Arc<std::sync::Mutex<Vec<EventKind>>>) {
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                MockTelemetry {
                    events: events.clone(),
                },
                events,
            )
        }

        fn make_mend_strand_with_mock_telemetry(
            &self,
            hb_dir: &Path,
            lock_dir: &Path,
            reg_dir: &Path,
        ) -> MendStrand {
            MendStrand::new(
                MendConfig::default(),
                hb_dir.to_path_buf(),
                Duration::from_secs(300),
                lock_dir.to_path_buf(),
                "claude-test-worker".to_string(),
                Registry::new(reg_dir),
                Telemetry::new("claude-test-worker".to_string()),
                fixture_root("needle-test-logs"),
                0,
                fixture_root("test-traces"),
                30,
                7,
                fixture_root("test-workspace"),
                80,
                tempfile::tempdir().unwrap().path().to_path_buf(),
                LimitsConfig::default(),
            )
        }
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_emits_telemetry_on_removal() {
        let open_bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![make_dep("closed-blocker", "closed", "blocks")],
        );

        let (store, _removed_deps) = DepTrackingMockStore::new(vec![open_bead]);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );
        let mut summary = MendSummary::default();

        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // Verify the dependency was counted as cleaned.
        assert_eq!(summary.deps_cleaned, 1);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendDependencyRemoved telemetry event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.dependency_removed"),
            "expected MendDependencyRemoved event to be emitted"
        );
    }

    #[tokio::test]
    async fn cleanup_stale_dependencies_emits_failure_telemetry_on_error() {
        let open_bead = make_bead_with_deps(
            "open-bead",
            BeadStatus::Open,
            vec![make_dep("closed-blocker", "closed", "blocks")],
        );

        let (store, _removed_deps) = DepTrackingMockStore::new(vec![open_bead]);
        let store = store.with_removal_failure();
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );
        let mut summary = MendSummary::default();

        // The function should handle the error gracefully and not fail.
        mend.cleanup_stale_dependencies(&store, &mut summary)
            .await
            .unwrap();

        // Verify no dependency was counted as cleaned (removal failed).
        assert_eq!(summary.deps_cleaned, 0);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendDependencyCleanupFailed telemetry event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.dependency_cleanup_failed"),
            "expected MendDependencyCleanupFailed event to be emitted"
        );
    }

    // ── cleanup_orphaned_locks tests ───────────────────────────────────────────

    /// Create a test telemetry with a memory sink for event capture.
    fn make_test_telemetry() -> (
        Telemetry,
        Arc<std::sync::Mutex<Vec<crate::telemetry::TelemetryEvent>>>,
    ) {
        use crate::telemetry::test_utils::MemorySink;
        let (sink, events) = MemorySink::new();
        (
            Telemetry::with_sink("test-worker".to_string(), sink),
            events,
        )
    }

    #[tokio::test]
    async fn cleanup_orphaned_locks_empty_directory() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let (telemetry, _events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.cleanup_orphaned_locks(&mut summary).unwrap();

        assert_eq!(summary.locks_removed, 0);
    }

    #[tokio::test]
    async fn cleanup_orphaned_locks_removes_orphaned_lock() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create an orphaned lock file (not held by any process).
        let lock_file = lock_dir.path().join("needle-claim-test123.lock");
        std::fs::write(&lock_file, "").unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.cleanup_orphaned_locks(&mut summary).unwrap();

        // Lock should be removed.
        assert!(!lock_file.exists());
        assert_eq!(summary.locks_removed, 1);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify telemetry event was emitted.
        let captured = events.lock().unwrap();
        assert!(captured
            .iter()
            .any(|e| e.event_type == "mend.orphaned_lock_removed"));
    }

    #[tokio::test]
    async fn cleanup_orphaned_locks_skips_actively_held_lock() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create a lock file and actively hold it.
        let lock_file = lock_dir.path().join("needle-claim-active.lock");
        std::fs::write(&lock_file, "").unwrap();

        use fs2::FileExt;
        let file = std::fs::File::open(&lock_file).unwrap();
        file.lock_exclusive().unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.cleanup_orphaned_locks(&mut summary).unwrap();

        // Lock should still exist (not removed).
        assert!(lock_file.exists());
        assert_eq!(summary.locks_removed, 0);

        // Verify no MendOrphanedLockRemoved event was emitted.
        let captured = events.lock().unwrap();
        assert!(!captured
            .iter()
            .any(|e| e.event_type == "mend.orphaned_lock_removed"));

        // Release the lock before cleanup.
        drop(file);
    }

    #[tokio::test]
    async fn cleanup_orphaned_locks_ignores_non_lock_files() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create files that should be ignored (not needle claim locks).
        std::fs::write(lock_dir.path().join("other-file.txt"), "").unwrap();
        std::fs::write(lock_dir.path().join("claim-123.lock"), "").unwrap(); // Missing needle- prefix
        std::fs::write(lock_dir.path().join("needle-claim-123.txt"), "").unwrap(); // Wrong extension

        let (telemetry, _events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.cleanup_orphaned_locks(&mut summary).unwrap();

        // No locks should be removed (non-lock files ignored).
        assert_eq!(summary.locks_removed, 0);

        // All files should still exist.
        assert!(lock_dir.path().join("other-file.txt").exists());
        assert!(lock_dir.path().join("claim-123.lock").exists());
        assert!(lock_dir.path().join("needle-claim-123.txt").exists());
    }

    #[tokio::test]
    async fn cleanup_orphaned_locks_emits_failure_on_removal_error() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create an orphaned lock file.
        let lock_file = lock_dir.path().join("needle-claim-error.lock");
        std::fs::write(&lock_file, "").unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        // Make the lock directory non-writable to trigger a removal error.
        let mut dir_perms = std::fs::metadata(lock_dir.path()).unwrap().permissions();
        dir_perms.set_readonly(true);
        std::fs::set_permissions(lock_dir.path(), dir_perms).unwrap();

        // Verify the directory is actually unwritable. When running as root
        // (e.g., in CI containers), set_readonly(true) doesn't block writes and
        // the removal would succeed, making the assertion below wrong.
        let probe = lock_dir.path().join(".write-probe");
        let unwritable = std::fs::write(&probe, b"x").is_err();
        let _ = std::fs::remove_file(&probe);
        if !unwritable {
            // Root bypasses permission checks — skip this test.
            use std::os::unix::fs::PermissionsExt;
            let mut dir_perms = std::fs::metadata(lock_dir.path()).unwrap().permissions();
            dir_perms.set_mode(0o755);
            std::fs::set_permissions(lock_dir.path(), dir_perms).unwrap();
            return;
        }

        let mut summary = MendSummary::default();
        mend.cleanup_orphaned_locks(&mut summary).unwrap();

        // Lock should not be counted as removed (error occurred).
        assert_eq!(summary.locks_removed, 0);

        // Restore directory permissions before waiting/cleanup.
        use std::os::unix::fs::PermissionsExt;
        let mut dir_perms = std::fs::metadata(lock_dir.path()).unwrap().permissions();
        dir_perms.set_mode(0o755);
        std::fs::set_permissions(lock_dir.path(), dir_perms).unwrap();

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendLockRemoveFailed event was emitted.
        let captured = events.lock().unwrap();
        assert!(captured
            .iter()
            .any(|e| e.event_type == "mend.lock_remove_failed"));
    }

    #[tokio::test]
    async fn cleanup_orphaned_locks_removes_multiple_orphaned_locks() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create multiple orphaned lock files.
        let lock1 = lock_dir.path().join("needle-claim-aaa.lock");
        let lock2 = lock_dir.path().join("needle-claim-bbb.lock");
        let lock3 = lock_dir.path().join("needle-claim-ccc.lock");
        std::fs::write(&lock1, "").unwrap();
        std::fs::write(&lock2, "").unwrap();
        std::fs::write(&lock3, "").unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.cleanup_orphaned_locks(&mut summary).unwrap();

        // All orphaned locks should be removed.
        assert!(!lock1.exists());
        assert!(!lock2.exists());
        assert!(!lock3.exists());
        assert_eq!(summary.locks_removed, 3);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify multiple MendOrphanedLockRemoved events were emitted.
        let captured = events.lock().unwrap();
        let orphan_removed_count = captured
            .iter()
            .filter(|e| e.event_type == "mend.orphaned_lock_removed")
            .count();
        assert_eq!(orphan_removed_count, 3);
    }

    #[tokio::test]
    async fn cleanup_orphaned_locks_mixed_orphaned_and_held() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create orphaned locks.
        let orphan1 = lock_dir.path().join("needle-claim-orphan1.lock");
        let orphan2 = lock_dir.path().join("needle-claim-orphan2.lock");
        std::fs::write(&orphan1, "").unwrap();
        std::fs::write(&orphan2, "").unwrap();

        // Create actively held locks.
        let held1 = lock_dir.path().join("needle-claim-held1.lock");
        let held2 = lock_dir.path().join("needle-claim-held2.lock");
        std::fs::write(&held1, "").unwrap();
        std::fs::write(&held2, "").unwrap();

        use fs2::FileExt;
        let file1 = std::fs::File::open(&held1).unwrap();
        file1.lock_exclusive().unwrap();
        let file2 = std::fs::File::open(&held2).unwrap();
        file2.lock_exclusive().unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(reg_dir.path()),
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.cleanup_orphaned_locks(&mut summary).unwrap();

        // Orphaned locks should be removed.
        assert!(!orphan1.exists());
        assert!(!orphan2.exists());

        // Actively held locks should still exist.
        assert!(held1.exists());
        assert!(held2.exists());

        // Only orphaned locks counted.
        assert_eq!(summary.locks_removed, 2);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify two MendOrphanedLockRemoved events were emitted.
        let captured = events.lock().unwrap();
        let orphan_removed_count = captured
            .iter()
            .filter(|e| e.event_type == "mend.orphaned_lock_removed")
            .count();
        assert_eq!(orphan_removed_count, 2);

        // Release locks before cleanup.
        drop(file1);
        drop(file2);
    }

    // ── flag_idle_workers tests ───────────────────────────────────────────────

    #[tokio::test]
    async fn flag_idle_workers_skips_worker_with_beads_processed() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "active-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now() - chrono::Duration::seconds(600),
                beads_processed: 5,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (telemetry, _events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[tokio::test]
    async fn flag_idle_workers_skips_worker_younger_than_idle_timeout() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "new-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now() - chrono::Duration::seconds(60),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (telemetry, _events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[tokio::test]
    async fn flag_idle_workers_flags_idle_worker() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "idle-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now() - chrono::Duration::seconds(600),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (telemetry, _events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 1);
    }

    #[tokio::test]
    async fn flag_idle_workers_skips_worker_with_future_started_at() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "future-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now() + chrono::Duration::seconds(60),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (telemetry, _events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[tokio::test]
    async fn flag_idle_workers_emits_telemetry_when_flagging() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "stuck-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "claude".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now() - chrono::Duration::seconds(600),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        let (telemetry, events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 1);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendIdleWorkerFlagged event was emitted.
        let captured = events.lock().unwrap();
        assert!(captured
            .iter()
            .any(|e| e.event_type == "mend.idle_worker_flagged"));
    }

    #[tokio::test]
    async fn flag_idle_workers_boundary_age_equals_timeout_not_flagged() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let registry = Registry::new(reg_dir.path());

        // Create a worker with age exactly equal to idle_timeout (60 seconds).
        // This should NOT be flagged since the condition is `age > idle_timeout`.
        let entry = crate::registry::WorkerEntry {
            id: "boundary-worker".to_string(),
            pid: 12345,
            workspace: fixture_root("test"),
            agent: "claude".to_string(),
            model: None,
            provider: None,
            started_at: Utc::now() - chrono::Duration::seconds(60), // Exactly at timeout
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };
        registry.register(entry).unwrap();

        let (telemetry, _events) = make_test_telemetry();
        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60, // 60 second timeout
                ..Default::default()
            },
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.flag_idle_workers(&mut summary).unwrap();

        // Worker at exact boundary should NOT be flagged.
        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[test]
    fn flag_idle_workers_returns_error_when_registry_list_fails() {
        // Create a registry directory with corrupted/unreadable state.
        let reg_dir = tempfile::tempdir().unwrap();

        // Create an invalid registry file that will cause list() to fail.
        let registry_path = reg_dir.path().join("workers.json");
        std::fs::write(&registry_path, "invalid json content {{{").unwrap();

        let registry = Registry::new(reg_dir.path());
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();

        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        let result = mend.flag_idle_workers(&mut summary);

        // Should return an error when registry.list() fails.
        assert!(result.is_err());
        assert_eq!(summary.idle_workers_flagged, 0);
    }

    #[tokio::test]
    async fn flag_idle_workers_emits_telemetry_for_each_idle_worker() {
        use crate::telemetry::test_utils::MemorySink;

        let reg_dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(reg_dir.path());

        // Register multiple idle workers.
        for i in 0..3 {
            let entry = crate::registry::WorkerEntry {
                id: format!("idle-worker-{}", i),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "claude".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now() - chrono::Duration::seconds(300),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            };
            registry.register(entry).unwrap();
        }

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        // Create telemetry with MemorySink to capture events.
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();

        let mend = MendStrand::new(
            MendConfig {
                idle_timeout: 60,
                ..Default::default()
            },
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.flag_idle_workers(&mut summary).unwrap();

        // All three workers should be flagged.
        assert_eq!(summary.idle_workers_flagged, 3);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify three MendIdleWorkerFlagged telemetry events were emitted.
        let captured_events = events.lock().unwrap();
        let idle_worker_events: Vec<_> = captured_events
            .iter()
            .filter(|e| e.event_type == "mend.idle_worker_flagged")
            .collect();

        assert_eq!(idle_worker_events.len(), 3);

        // Verify each event has unique worker_id and correct age_secs.
        let worker_ids: Vec<_> = idle_worker_events
            .iter()
            .map(|e| e.data["worker_id"].as_str().unwrap())
            .collect();

        assert!(worker_ids.contains(&"idle-worker-0"));
        assert!(worker_ids.contains(&"idle-worker-1"));
        assert!(worker_ids.contains(&"idle-worker-2"));

        // Verify age_secs is approximately 300 for all workers.
        for event in &idle_worker_events {
            let age_secs = event.data["age_secs"]
                .as_u64()
                .expect("age_secs should be u64");
            assert!((295..=305).contains(&age_secs));
        }
    }

    // ── Trace cleanup tests ───────────────────────────────────────────────────────

    #[test]
    fn cleanup_old_traces_deletes_old_failed_trace() {
        use crate::trace::{TraceFormat, TraceMetadata};

        let traces_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();

        // Create an old failed bead trace (more than 30 days ago).
        let bead_id = crate::types::BeadId::from("needle-failed");
        let trace_dir = traces_dir.path().join(bead_id.as_ref());
        std::fs::create_dir_all(&trace_dir).unwrap();

        // Write metadata for failed bead (exit_code = 1, old timestamp).
        let metadata = TraceMetadata {
            bead_id: bead_id.clone(),
            agent: "claude-sonnet".to_string(),
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-4-6".to_string()),
            requested_model: None,
            effective_model: None,
            model_resolution_source: None,
            exit_code: 1, // Failed
            outcome: "failure".to_string(),
            duration_ms: 1000,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            captured_at: Utc::now() - chrono::Duration::days(31), // Old enough to delete
            trace_format: TraceFormat::ClaudeJson,
            pruned: false,
            template_version: None,
            timeout_reason: None,
            // An outage casualty carries the envelope fields even when
            // classified as failed; retention must keep classifying on
            // exit_code alone and ignore them.
            terminal_reason: Some("api_error".to_string()),
            api_error_status: Some(503),
            ..TraceMetadata::default()
        };
        let metadata_path = trace_dir.join("metadata.json");
        std::fs::write(
            metadata_path,
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .unwrap();

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            traces_dir.path().to_path_buf(),
            30, // retention_failed_days
            7,  // retention_success_days
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_old_traces(&mut summary).unwrap();

        assert_eq!(summary.traces_cleaned, 1);
        assert_eq!(summary.traces_pruned, 0);
        assert!(
            !trace_dir.exists(),
            "failed trace directory should be deleted"
        );
    }

    #[test]
    fn cleanup_old_traces_prunes_old_success_trace() {
        use crate::trace::{TraceFormat, TraceMetadata};

        let traces_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();

        // Create an old success bead trace (more than 7 days ago).
        let bead_id = crate::types::BeadId::from("needle-success");
        let trace_dir = traces_dir.path().join(bead_id.as_ref());
        std::fs::create_dir_all(&trace_dir).unwrap();

        // Write trace data files.
        std::fs::write(trace_dir.join("stdout.txt"), "stdout content").unwrap();
        std::fs::write(trace_dir.join("stderr.txt"), "stderr content").unwrap();
        std::fs::write(trace_dir.join("trace.jsonl"), r#"{"event":"test"}"#).unwrap();

        // Write metadata for successful bead (exit_code = 0, old timestamp).
        let metadata = TraceMetadata {
            bead_id: bead_id.clone(),
            agent: "claude-sonnet".to_string(),
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-4-6".to_string()),
            requested_model: None,
            effective_model: None,
            model_resolution_source: None,
            exit_code: 0, // Success
            outcome: "success".to_string(),
            duration_ms: 1000,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            captured_at: Utc::now() - chrono::Duration::days(8), // Old enough to prune
            trace_format: TraceFormat::ClaudeJson,
            pruned: false,
            template_version: None,
            timeout_reason: None,
            terminal_reason: None,
            api_error_status: None,
            ..TraceMetadata::default()
        };
        let metadata_path = trace_dir.join("metadata.json");
        std::fs::write(
            metadata_path,
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .unwrap();

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            traces_dir.path().to_path_buf(),
            30, // retention_failed_days
            7,  // retention_success_days
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_old_traces(&mut summary).unwrap();

        assert_eq!(summary.traces_cleaned, 0);
        assert_eq!(summary.traces_pruned, 1);
        assert!(trace_dir.exists(), "trace directory should be kept");

        // Verify data files removed, metadata remains.
        assert!(!trace_dir.join("stdout.txt").exists());
        assert!(!trace_dir.join("stderr.txt").exists());
        assert!(!trace_dir.join("trace.jsonl").exists());
        assert!(trace_dir.join("metadata.json").exists());

        // Verify metadata marked as pruned.
        let content = std::fs::read_to_string(trace_dir.join("metadata.json")).unwrap();
        let parsed: TraceMetadata = serde_json::from_str(&content).unwrap();
        assert!(parsed.pruned);
    }

    #[test]
    fn cleanup_old_traces_skips_recent_trace() {
        use crate::trace::{TraceFormat, TraceMetadata};

        let traces_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();

        // Create a recent trace (less than 7 days ago).
        let bead_id = crate::types::BeadId::from("needle-recent");
        let trace_dir = traces_dir.path().join(bead_id.as_ref());
        std::fs::create_dir_all(&trace_dir).unwrap();

        std::fs::write(trace_dir.join("stdout.txt"), "stdout content").unwrap();

        let metadata = TraceMetadata {
            bead_id: bead_id.clone(),
            agent: "claude-sonnet".to_string(),
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-4-6".to_string()),
            requested_model: None,
            effective_model: None,
            model_resolution_source: None,
            exit_code: 0,
            outcome: "success".to_string(),
            duration_ms: 1000,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            captured_at: Utc::now() - chrono::Duration::days(1), // Too recent to clean
            trace_format: TraceFormat::ClaudeJson,
            pruned: false,
            template_version: None,
            timeout_reason: None,
            terminal_reason: None,
            api_error_status: None,
            ..TraceMetadata::default()
        };
        let metadata_path = trace_dir.join("metadata.json");
        std::fs::write(
            metadata_path,
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .unwrap();

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            traces_dir.path().to_path_buf(),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_old_traces(&mut summary).unwrap();

        assert_eq!(summary.traces_cleaned, 0);
        assert_eq!(summary.traces_pruned, 0);
        assert!(
            trace_dir.join("stdout.txt").exists(),
            "recent trace should be unchanged"
        );
    }

    #[tokio::test]
    async fn cleanup_old_traces_emits_telemetry_on_cleanup() {
        use crate::telemetry::test_utils::MemorySink;
        use crate::trace::{TraceFormat, TraceMetadata};

        let traces_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();

        // Create an old failed trace that will be deleted.
        let failed_id = crate::types::BeadId::from("needle-failed");
        let failed_trace_dir = traces_dir.path().join(failed_id.as_ref());
        std::fs::create_dir_all(&failed_trace_dir).unwrap();
        let failed_metadata = TraceMetadata {
            bead_id: failed_id.clone(),
            agent: "claude-sonnet".to_string(),
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-4-6".to_string()),
            requested_model: None,
            effective_model: None,
            model_resolution_source: None,
            exit_code: 1,
            outcome: "failure".to_string(),
            duration_ms: 1000,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            captured_at: Utc::now() - chrono::Duration::days(31),
            trace_format: TraceFormat::ClaudeJson,
            pruned: false,
            template_version: None,
            timeout_reason: None,
            terminal_reason: None,
            api_error_status: None,
            ..TraceMetadata::default()
        };
        std::fs::write(
            failed_trace_dir.join("metadata.json"),
            serde_json::to_string_pretty(&failed_metadata).unwrap(),
        )
        .unwrap();

        // Create an old success trace that will be pruned.
        let success_id = crate::types::BeadId::from("needle-success");
        let success_trace_dir = traces_dir.path().join(success_id.as_ref());
        std::fs::create_dir_all(&success_trace_dir).unwrap();
        std::fs::write(success_trace_dir.join("stdout.txt"), "stdout").unwrap();
        let success_metadata = TraceMetadata {
            bead_id: success_id.clone(),
            agent: "claude-sonnet".to_string(),
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-4-6".to_string()),
            requested_model: None,
            effective_model: None,
            model_resolution_source: None,
            exit_code: 0,
            outcome: "success".to_string(),
            duration_ms: 1000,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            captured_at: Utc::now() - chrono::Duration::days(8),
            trace_format: TraceFormat::ClaudeJson,
            pruned: false,
            template_version: None,
            timeout_reason: None,
            terminal_reason: None,
            api_error_status: None,
            ..TraceMetadata::default()
        };
        std::fs::write(
            success_trace_dir.join("metadata.json"),
            serde_json::to_string_pretty(&success_metadata).unwrap(),
        )
        .unwrap();

        // Create telemetry with MemorySink.
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);

        let mut summary = MendSummary::default();
        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            telemetry,
            fixture_root("logs"),
            0,
            traces_dir.path().to_path_buf(),
            30,
            7,
            fixture_root("workspace"),
            80,
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_old_traces(&mut summary).unwrap();

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendTraceCleanup event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.trace_cleanup"),
            "MendTraceCleanup event should be emitted"
        );

        // Verify the event data contains the counts.
        let trace_event = captured
            .iter()
            .find(|e| e.event_type == "mend.trace_cleanup")
            .expect("trace_cleanup event should exist");
        assert_eq!(trace_event.data["traces_deleted"], 1);
        assert_eq!(trace_event.data["traces_pruned"], 1);
    }

    // ── Learning cleanup tests ────────────────────────────────────────────────────

    #[test]
    fn cleanup_learnings_prunes_stale_entries() {
        let workspace = tempfile::tempdir().unwrap();
        let beads_dir = workspace.path().join(".beads");
        std::fs::create_dir_all(&beads_dir).unwrap();

        // Create learnings file with stale entries (>90 days old).
        let learnings_path = beads_dir.join("learnings.md");
        let stale_date = (Utc::now() - chrono::Duration::days(91))
            .format("%Y-%m-%d")
            .to_string();
        let recent_date = Utc::now().format("%Y-%m-%d").to_string();

        let content = format!(
            "# Workspace Learnings\n\n\
            This file is automatically managed by NEEDLE. Learnings from completed beads are captured here.\n\n\
            ### {} | bead: nd-stale | worker: alpha | type: bug-fix | reinforced: 0\n\
            - **Observation:** Stale learning entry\n\
            - **Confidence:** high\n\
            - **Source:** retrospective from bead nd-stale\n\
            \n\
            ### {} | bead: nd-recent | worker: alpha | type: bug-fix | reinforced: 0\n\
            - **Observation:** Recent learning entry\n\
            - **Confidence:** high\n\
            - **Source:** retrospective from bead nd-recent\n",
            stale_date, recent_date
        );
        std::fs::write(&learnings_path, content).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            workspace.path().to_path_buf(),
            80, // max_learnings
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_learnings(&mut summary).unwrap();

        assert_eq!(summary.learnings_pruned, 1);
        assert_eq!(summary.learnings_consolidated, 0);

        // Verify stale entry was removed, recent entry remains.
        let updated_content = std::fs::read_to_string(&learnings_path).unwrap();
        assert!(
            !updated_content.contains("nd-stale"),
            "stale entry should be removed"
        );
        assert!(
            updated_content.contains("nd-recent"),
            "recent entry should remain"
        );
    }

    #[test]
    fn cleanup_learnings_consolidates_when_over_limit() {
        let workspace = tempfile::tempdir().unwrap();
        let beads_dir = workspace.path().join(".beads");
        std::fs::create_dir_all(&beads_dir).unwrap();

        // Create learnings file with entries exceeding max_learnings.
        let learnings_path = beads_dir.join("learnings.md");
        let date = Utc::now().format("%Y-%m-%d").to_string();

        let mut content = String::from(
            "# Workspace Learnings\n\n\
            This file is automatically managed by NEEDLE. Learnings from completed beads are captured here.\n\n"
        );

        // Create 5 entries (more than max_learnings = 3).
        for i in 0..5 {
            content.push_str(&format!(
                "### {} | bead: nd-{} | worker: alpha | type: bug-fix | reinforced: 0\n\
                - **Observation:** Learning entry {}\n\
                - **Confidence:** low\n\
                - **Source:** retrospective from bead nd-{}\n\
                \n",
                date, i, i, i
            ));
        }

        std::fs::write(&learnings_path, content).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            workspace.path().to_path_buf(),
            3, // max_learnings (less than 5 entries)
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_learnings(&mut summary).unwrap();

        assert_eq!(summary.learnings_pruned, 0);
        assert_eq!(
            summary.learnings_consolidated, 2,
            "should consolidate down to max_learnings"
        );

        // Verify only max_learnings entries remain.
        let updated_content = std::fs::read_to_string(&learnings_path).unwrap();
        let entry_count = updated_content.matches("### ").count();
        assert_eq!(entry_count, 3, "should have exactly max_learnings entries");
    }

    #[test]
    fn cleanup_learnings_skips_when_under_limit() {
        let workspace = tempfile::tempdir().unwrap();
        let beads_dir = workspace.path().join(".beads");
        std::fs::create_dir_all(&beads_dir).unwrap();

        // Create learnings file with entries under max_learnings.
        let learnings_path = beads_dir.join("learnings.md");
        let date = Utc::now().format("%Y-%m-%d").to_string();

        let content = format!(
            "# Workspace Learnings\n\n\
            This file is automatically managed by NEEDLE. Learnings from completed beads are captured here.\n\n\
            ### {} | bead: nd-1 | worker: alpha | type: bug-fix | reinforced: 0\n\
            - **Observation:** Learning entry 1\n\
            - **Confidence:** high\n\
            - **Source:** retrospective from bead nd-1\n",
            date
        );
        std::fs::write(&learnings_path, content).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            Telemetry::new("test-worker".to_string()),
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            workspace.path().to_path_buf(),
            80, // max_learnings (higher than entry count)
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_learnings(&mut summary).unwrap();

        assert_eq!(summary.learnings_pruned, 0);
        assert_eq!(summary.learnings_consolidated, 0);

        // Verify entry remains unchanged.
        let updated_content = std::fs::read_to_string(&learnings_path).unwrap();
        assert!(
            updated_content.contains("nd-1"),
            "entry should remain unchanged"
        );
    }

    #[tokio::test]
    async fn cleanup_learnings_emits_telemetry_on_cleanup() {
        use crate::telemetry::test_utils::MemorySink;

        let workspace = tempfile::tempdir().unwrap();
        let beads_dir = workspace.path().join(".beads");
        std::fs::create_dir_all(&beads_dir).unwrap();

        // Create learnings file with both stale and excessive entries.
        let learnings_path = beads_dir.join("learnings.md");
        let stale_date = (Utc::now() - chrono::Duration::days(91))
            .format("%Y-%m-%d")
            .to_string();
        let recent_date = Utc::now().format("%Y-%m-%d").to_string();

        let mut content = String::from(
            "# Workspace Learnings\n\n\
            This file is automatically managed by NEEDLE. Learnings from completed beads are captured here.\n\n"
        );

        // Add one stale entry.
        content.push_str(&format!(
            "### {} | bead: nd-stale | worker: alpha | type: bug-fix | reinforced: 0\n\
            - **Observation:** Stale learning entry\n\
            - **Confidence:** high\n\
            - **Source:** retrospective from bead nd-stale\n\
            \n",
            stale_date
        ));

        // Add 5 recent entries (will trigger consolidation).
        for i in 0..5 {
            content.push_str(&format!(
                "### {} | bead: nd-{} | worker: alpha | type: bug-fix | reinforced: 0\n\
                - **Observation:** Learning entry {}\n\
                - **Confidence:** low\n\
                - **Source:** retrospective from bead nd-{}\n\
                \n",
                recent_date, i, i, i
            ));
        }

        std::fs::write(&learnings_path, content).unwrap();

        // Create telemetry with MemorySink.
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);

        let state_dir = tempfile::tempdir().unwrap();
        let limits_config = LimitsConfig::default();
        let mut summary = MendSummary::default();

        let mend = MendStrand::new(
            MendConfig::default(),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            Registry::new(tempfile::tempdir().unwrap().path()),
            telemetry,
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            workspace.path().to_path_buf(),
            3, // max_learnings (triggers consolidation)
            state_dir.path().to_path_buf(),
            limits_config,
        );

        mend.cleanup_learnings(&mut summary).unwrap();

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendLearningCleanup event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.learning_cleanup"),
            "MendLearningCleanup event should be emitted"
        );

        // Verify the event data contains the counts.
        let learning_event = captured
            .iter()
            .find(|e| e.event_type == "mend.learning_cleanup")
            .expect("learning_cleanup event should exist");
        assert_eq!(learning_event.data["pruned"], 1);
        assert_eq!(learning_event.data["consolidated"], 2);
    }

    // ── Idle worker flagging tests ───────────────────────────────────────────────

    use crate::registry::WorkerEntry;

    fn make_worker_entry(
        id: &str,
        pid: u32,
        started_at: DateTime<Utc>,
        beads_processed: u64,
    ) -> WorkerEntry {
        WorkerEntry {
            id: id.to_string(),
            pid,
            workspace: fixture_root("test"),
            agent: "claude".to_string(),
            model: Some("claude-sonnet-4".to_string()),
            provider: Some("anthropic".to_string()),
            started_at,
            beads_processed,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        }
    }

    #[tokio::test]
    async fn flag_idle_workers_flags_idle_worker_with_zero_beads() {
        use crate::telemetry::test_utils::MemorySink;

        let reg_dir = tempfile::tempdir().unwrap();
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let registry = Registry::new(reg_dir.path());

        // Register a worker with 0 beads processed, started 90 seconds ago
        // (exceeds default 60 second idle_timeout).
        let started_at = Utc::now() - chrono::Duration::seconds(90);
        let worker_pid = std::process::id();
        let worker = make_worker_entry("claude-idle", worker_pid, started_at, 0);
        registry.register(worker).unwrap();

        let state_dir = tempfile::tempdir().unwrap();
        let config = MendConfig {
            idle_timeout: 60,
            ..Default::default()
        };

        let mend = MendStrand::new(
            config,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            Duration::from_secs(300),
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("logs"),
            0,
            fixture_root("traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            state_dir.path().to_path_buf(),
            LimitsConfig::default(),
        );

        let mut summary = MendSummary::default();
        mend.flag_idle_workers(&mut summary).unwrap();

        assert_eq!(summary.idle_workers_flagged, 1);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendIdleWorkerFlagged event was emitted.
        let captured = events.lock().unwrap();
        let idle_event = captured
            .iter()
            .find(|e| e.event_type == "mend.idle_worker_flagged")
            .expect("MendIdleWorkerFlagged event should be emitted");

        assert_eq!(idle_event.data["worker_id"], "claude-idle");
        assert_eq!(idle_event.data["pid"], worker_pid);
        assert!(idle_event.data["age_secs"].as_u64().unwrap() >= 85); // Allow some timing tolerance
    }

    // ── Stale assignee cleanup on open beads tests ─────────────────────────────────

    /// REGRESSION TEST for needle-44e7e5cd: Open beads with stale assignees accumulate
    /// when `--count 1` workers relaunch under the same name forever.
    ///
    /// Failure case (2026-08-16): 583 beads became assigned+open but unclaimable
    /// because workers reused the same name after relaunch, making the assignee
    /// appear "alive" to Mend even though the worker was no longer working on that
    /// bead.
    ///
    /// This test verifies the fix: Mend now clears the assignee from an open bead
    /// when a live worker with that name is working on a DIFFERENT bead.
    #[tokio::test]
    async fn open_bead_with_stale_assignee_cleared_when_worker_alive_but_working_on_different_bead()
    {
        use crate::telemetry::test_utils::MemorySink;

        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create an open bead with an assignee.
        let bead = make_open_bead_with_assignee("nd-open-stale", "alive-worker");

        // Register the worker as alive.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "alive-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 1,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Write a heartbeat for the worker, but working on a DIFFERENT bead.
        // This simulates the --count 1 relaunch case where the worker name is reused
        // but is working on a different bead.
        let mut heartbeat =
            make_stale_heartbeat("alive-worker", std::process::id(), Some("different-bead"));
        heartbeat.last_heartbeat = Utc::now(); // Make it recent
        heartbeat.started_at = Utc::now() - chrono::Duration::seconds(3600);
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, _, clear_count) = MockBeadStore::new(vec![bead]);
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after clearing stale assignee from open bead, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 1);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendStaleAssigneeCleared event was emitted.
        let captured = events.lock().unwrap();
        let cleared_event = captured
            .iter()
            .find(|e| e.event_type == "mend.stale_assignee_cleared")
            .expect("MendStaleAssigneeCleared event should be emitted");
        assert_eq!(cleared_event.data["bead_id"], "nd-open-stale");
        assert_eq!(cleared_event.data["assignee"], "alive-worker");
    }

    #[tokio::test]
    async fn open_bead_with_live_assignee_not_cleared_when_worker_actively_working_on_bead() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create an open bead with an assignee.
        let bead = make_open_bead_with_assignee("nd-open-active", "active-worker");

        // Register the worker as alive.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "active-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 1,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Write a heartbeat for the worker, actively working on THIS bead.
        let mut heartbeat =
            make_stale_heartbeat("active-worker", std::process::id(), Some("nd-open-active"));
        heartbeat.last_heartbeat = Utc::now(); // Make it recent
        heartbeat.started_at = Utc::now() - chrono::Duration::seconds(3600);
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, _, clear_count) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when assignee is alive and actively working on this bead, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn open_bead_with_dead_worker_assignee_cleared() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create an open bead with an assignee.
        let bead = make_open_bead_with_assignee("nd-open-dead", "dead-worker");

        // Register the worker with a dead PID.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "dead-worker".to_string(),
                pid: 99_999_999,
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 0,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Write a heartbeat for the dead worker (even though PID is dead).
        let heartbeat = make_stale_heartbeat("dead-worker", 99_999_999, Some("nd-open-dead"));
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, _, clear_count) = MockBeadStore::new(vec![bead]);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            Telemetry::new("test-worker".to_string()),
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after clearing assignee from dead worker, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn open_bead_with_idle_worker_assignee_cleared() {
        use crate::telemetry::test_utils::MemorySink;

        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create an open bead with an assignee.
        let bead = make_open_bead_with_assignee("nd-open-idle", "idle-worker");

        // Register the worker as alive.
        let registry = Registry::new(reg_dir.path());
        registry
            .register(crate::registry::WorkerEntry {
                id: "idle-worker".to_string(),
                pid: std::process::id(),
                workspace: fixture_root("test"),
                agent: "test".to_string(),
                model: None,
                provider: None,
                started_at: Utc::now(),
                beads_processed: 1,
                beads_completed: 0,
                config_reload_generation: 0,
                otlp_degraded: None,
                state: None,
            })
            .unwrap();

        // Write a heartbeat for the worker with NO current bead (idle).
        let mut heartbeat = make_stale_heartbeat("idle-worker", std::process::id(), None);
        heartbeat.last_heartbeat = Utc::now(); // Make it recent
        heartbeat.started_at = Utc::now() - chrono::Duration::seconds(3600);
        write_heartbeat(hb_dir.path(), &heartbeat);

        let (store, _, clear_count) = MockBeadStore::new(vec![bead]);
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after clearing assignee from idle worker, got: {result:?}"
        );
        assert_eq!(clear_count.load(Ordering::Relaxed), 1);

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendStaleAssigneeCleared event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.stale_assignee_cleared"),
            "MendStaleAssigneeCleared event should be emitted for idle worker"
        );
    }

    // ── Autonomous triage tests ────────────────────────────────────────────────────

    #[tokio::test]
    async fn triage_waits_for_labeled_parent_during_split_wiring() {
        for (parent_status, closed_dependent, should_close) in [
            (Some(BeadStatus::Open), false, false),
            (Some(BeadStatus::Open), true, false),
            (Some(BeadStatus::InProgress), false, false),
            (None, false, false),
            (Some(BeadStatus::Closed), false, true),
        ] {
            let hb_dir = tempfile::tempdir().unwrap();
            let lock_dir = tempfile::tempdir().unwrap();
            let reg_dir = tempfile::tempdir().unwrap();
            let mend = make_mend_strand(hb_dir.path(), lock_dir.path(), reg_dir.path());

            let mut child = make_bead_with_deps("child", BeadStatus::Open, vec![]);
            child.labels = vec!["split-child".to_string(), "parent-parent-1".to_string()];
            let mut beads = vec![child];
            if let Some(status) = parent_status {
                beads.push(make_bead_with_deps("parent-1", status, vec![]));
            }
            if closed_dependent {
                beads.push(make_bead_with_deps(
                    "next-child",
                    BeadStatus::Closed,
                    vec![BrDependency {
                        id: BeadId::from("child"),
                        title: "Child".to_string(),
                        status: "open".to_string(),
                        priority: 1,
                        dependency_type: "blocks".to_string(),
                    }],
                ));
            }

            let (store, _, _) = MockBeadStore::new(beads);
            let mut summary = MendSummary::default();
            mend.triage_orphaned_split_children(&store, &mut summary)
                .await
                .unwrap();

            assert_eq!(summary.triage_orphans_closed, u32::from(should_close));
            let child_after = store
                .list_all()
                .await
                .unwrap()
                .into_iter()
                .find(|bead| bead.id == BeadId::from("child"))
                .unwrap();
            assert_eq!(
                child_after.status,
                if should_close {
                    BeadStatus::Closed
                } else {
                    BeadStatus::Open
                }
            );
        }
    }

    #[tokio::test]
    async fn triage_closes_orphaned_split_child() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        // Create a split-child bead with closed dependents
        let dt = Utc::now();
        let split_child = Bead {
            id: BeadId::from("split-child-1"),
            title: "Split Child".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec!["split-child".to_string(), "parent-parent-1".to_string()],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![BrDependency {
                id: BeadId::from("dependent-1"),
                title: "Dependent 1".to_string(),
                status: "closed".to_string(),
                priority: 1,
                dependency_type: "blocks".to_string(),
            }],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        };

        let closed_dependent = Bead {
            id: BeadId::from("dependent-1"),
            title: "Dependent 1".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::Closed,
            assignee: None,
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![BrDependency {
                id: BeadId::from("split-child-1"),
                title: "Split Child".to_string(),
                status: "".to_string(),
                priority: 1,
                dependency_type: "blocks".to_string(),
            }],
            dependents: vec![],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        };

        let parent = make_bead_with_deps("parent-1", BeadStatus::Closed, vec![]);
        let (store, _release_count, _) =
            MockBeadStore::new(vec![split_child, closed_dependent, parent]);
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let registry = Registry::new(reg_dir.path());

        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after closing orphaned split-child, got: {result:?}"
        );

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendTriageOrphanClosed event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.triage.orphan_closed"),
            "MendTriageOrphanClosed event should be emitted for orphaned split-child"
        );
    }

    #[tokio::test]
    async fn triage_skips_split_child_with_open_dependents() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let dt = Utc::now();
        let split_child = Bead {
            id: BeadId::from("split-child-1"),
            title: "Split Child".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec!["split-child".to_string(), "parent-parent-1".to_string()],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![BrDependency {
                id: BeadId::from("dependent-1"),
                title: "Dependent 1".to_string(),
                status: "".to_string(),
                priority: 1,
                dependency_type: "blocks".to_string(),
            }],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        };

        let open_dependent = Bead {
            id: BeadId::from("dependent-1"),
            title: "Dependent 1".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![BrDependency {
                id: BeadId::from("split-child-1"),
                title: "Split Child".to_string(),
                status: "".to_string(),
                priority: 1,
                dependency_type: "blocks".to_string(),
            }],
            dependents: vec![],
            comments: vec![],
            created_at: dt,
            updated_at: dt,
        };

        let parent = make_bead_with_deps("parent-1", BeadStatus::Closed, vec![]);
        let (store, _, _) = MockBeadStore::new(vec![split_child, open_dependent, parent]);
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let registry = Registry::new(reg_dir.path());

        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when split-child has open dependents, got: {result:?}"
        );

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify NO orphan_closed event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            !captured
                .iter()
                .any(|e| e.event_type == "mend.triage.orphan_closed"),
            "MendTriageOrphanClosed event should NOT be emitted for split-child with open dependents"
        );
    }

    #[tokio::test]
    async fn triage_defers_stale_worker_created_p3_bead() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let now = Utc::now();
        let stale_dt = now - chrono::Duration::days(35); // 35 days old

        // Create a stale P3 bead created by a worker
        let stale_worker_bead = Bead {
            id: BeadId::from("stale-worker-bead"),
            title: "Stale Worker Bead".to_string(),
            body: None,
            priority: 3,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![crate::types::Comment {
                id: 1,
                bead_id: "stale-worker-bead".to_string(),
                text: "Created by worker".to_string(),
                author: "claude-test-worker".to_string(),
                created_at: stale_dt,
            }],
            created_at: stale_dt,
            updated_at: stale_dt,
        };

        let (store, _, _) = MockBeadStore::new(vec![stale_worker_bead]);
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let registry = Registry::new(reg_dir.path());

        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::WorkCreated),
            "expected WorkCreated after deferring stale worker-created bead, got: {result:?}"
        );

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendTriageStaleDeferred event was emitted.
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.triage.stale_deferred"),
            "MendTriageStaleDeferred event should be emitted for stale worker-created bead"
        );
    }

    #[tokio::test]
    async fn triage_reports_human_authored_stale_p4_bead() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let now = Utc::now();
        let stale_dt = now - chrono::Duration::days(35); // 35 days old

        // Create a stale P4 bead created by a human
        let stale_human_bead = Bead {
            id: BeadId::from("stale-human-bead"),
            title: "Stale Human Bead".to_string(),
            body: None,
            priority: 4,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![crate::types::Comment {
                id: 1,
                bead_id: "stale-human-bead".to_string(),
                text: "Created by human".to_string(),
                author: "user@example.com".to_string(),
                created_at: stale_dt,
            }],
            created_at: stale_dt,
            updated_at: stale_dt,
        };

        let (store, _, _) = MockBeadStore::new(vec![stale_human_bead]);
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let registry = Registry::new(reg_dir.path());

        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when only human-authored stale beads exist, got: {result:?}"
        );

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify MendTriageStaleReport event was emitted (read-only, no changes).
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| e.event_type == "mend.triage.stale_report"),
            "MendTriageStaleReport event should be emitted for human-authored stale beads"
        );

        // Verify NO stale_deferred event was emitted (human beads are not deferred).
        assert!(
            !captured
                .iter()
                .any(|e| e.event_type == "mend.triage.stale_deferred"),
            "MendTriageStaleDeferred event should NOT be emitted for human-authored beads"
        );
    }

    #[tokio::test]
    async fn triage_skips_recent_p3_bead() {
        let hb_dir = tempfile::tempdir().unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let reg_dir = tempfile::tempdir().unwrap();

        let now = Utc::now();
        let recent_dt = now - chrono::Duration::days(15); // 15 days old (not stale)

        // Create a recent P3 bead created by a worker
        let recent_worker_bead = Bead {
            id: BeadId::from("recent-worker-bead"),
            title: "Recent Worker Bead".to_string(),
            body: None,
            priority: 3,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: fixture_root("test"),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![crate::types::Comment {
                id: 1,
                bead_id: "recent-worker-bead".to_string(),
                text: "Created by worker".to_string(),
                author: "claude-test-worker".to_string(),
                created_at: recent_dt,
            }],
            created_at: recent_dt,
            updated_at: recent_dt,
        };

        let (store, _, _) = MockBeadStore::new(vec![recent_worker_bead]);
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let registry = Registry::new(reg_dir.path());

        let mend = MendStrand::new(
            MendConfig::default(),
            hb_dir.path().to_path_buf(),
            Duration::from_secs(300),
            lock_dir.path().to_path_buf(),
            "test-worker".to_string(),
            registry,
            telemetry,
            fixture_root("needle-test-logs"),
            0,
            fixture_root("test-traces"),
            30,
            7,
            fixture_root("test-workspace"),
            80,
            tempfile::tempdir().unwrap().path().to_path_buf(),
            LimitsConfig::default(),
        );

        let result = mend.evaluate(&store, &HashSet::new()).await;
        assert!(
            matches!(result, StrandResult::NoWork),
            "expected NoWork when recent P3 beads exist, got: {result:?}"
        );

        // Wait for background task to process telemetry events.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Verify NO stale_deferred event was emitted (bead is too recent).
        let captured = events.lock().unwrap();
        assert!(
            !captured
                .iter()
                .any(|e| e.event_type == "mend.triage.stale_deferred"),
            "MendTriageStaleDeferred event should NOT be emitted for recent beads"
        );
    }
}
