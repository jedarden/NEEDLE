//! Structured telemetry — JSONL event stream, never on stdout/stderr.
//!
//! Every state transition, claim attempt, dispatch, and outcome emits a typed
//! event. The emitter is non-blocking: events are queued and written by a
//! background task. A broken sink never blocks or panics the worker.
//!
//! ## Architecture
//! ```text
//! worker → emit() → mpsc::Sender → [background task] → TelemetryBus → Vec<Box<dyn Sink>>
//! ```
//!
//! Depends on: `types`.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::config::{ColorMode, HookConfig, StdoutFormat, StdoutSinkConfig, TelemetryConfig};
use crate::types::{BeadId, WorkerId, WorkerState};
use crate::wip::WipPatch;

// ─── OTLP Sink (feature-gated) ───────────────────────────────────────────────────

#[cfg(feature = "otlp")]
pub mod otlp;

#[cfg(feature = "otlp")]
pub use otlp::{create_tracing_layer, OtlpSink};

// ─── Test Utilities ────────────────────────────────────────────────────────────

/// Test helper infrastructure for capturing and inspecting telemetry events.
///
/// This module provides `MemorySink` for collecting events in memory and
/// `TestHelper` for convenient event querying and assertions in tests.
pub mod test_utils;

// ─── File Sink ───────────────────────────────────────────────────────────────

/// File-based JSONL telemetry sink.
///
/// Writes structured events to `<log_dir>/<worker>-<session>.jsonl`.
pub mod file_sink;

pub use file_sink::FileSink;

// ─── Query & Stats ─────────────────────────────────────────────────────────────

/// Query and aggregation for stored telemetry logs.
pub mod query;

pub use query::{
    compute_stats, discover_log_files, query_logs, AggregateStats, QueryFilter, QueryResult,
};

// ─── TelemetryEvent ──────────────────────────────────────────────────────────

/// A single structured telemetry record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryEvent {
    /// UTC timestamp with millisecond precision.
    pub timestamp: DateTime<Utc>,
    /// Discriminant string, e.g. `"state_transition"`.
    pub event_type: String,
    /// The worker that emitted this event.
    pub worker_id: WorkerId,
    /// Session identifier (8 hex chars, unique per worker boot).
    pub session_id: String,
    /// Monotonically increasing counter within the session.
    pub sequence: u64,
    /// Bead context when relevant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bead_id: Option<BeadId>,
    /// Workspace directory when relevant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// Event-specific payload as a JSON value.
    pub data: serde_json::Value,
    /// Optional duration in milliseconds for timed operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// W3C trace-id hex (32 lowercase hex chars). Present only when emitted inside an OTel span.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// W3C span-id hex (16 lowercase hex chars). Present only when emitted inside an OTel span.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    /// Attempt ID (UUIDv7) of the dispatch this event belongs to. Present only
    /// on events emitted inside a dispatch cycle, mirroring the span-context
    /// fields above; the ledger's `provisional` flag says whether this identity
    /// is backed by accepted claim-time provenance (plan section 4.4 step 1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
}

// ─── Starvation Diagnostic Types ───────────────────────────────────────────────

/// Snapshot of a single open bead for starvation diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenBeadSnapshot {
    /// Bead ID
    pub id: String,
    /// Bead title
    pub title: String,
    /// Current status
    pub status: String,
    /// Assignee (if any)
    pub assignee: Option<String>,
    /// Priority
    pub priority: i32,
    /// Labels
    pub labels: Vec<String>,
    /// Workspace path
    pub workspace: String,
    /// Whether this bead is ready (unassigned and not blocked)
    pub is_ready: bool,
    /// Number of blocking dependencies
    pub blocking_count: usize,
    /// List of blocking bead IDs (if any)
    pub blocking_dependencies: Vec<String>,
    /// Reason why this bead is not ready (empty if is_ready=true)
    pub exclusion_reason: String,
}

/// Snapshot of worker constraints for starvation diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConstraintsSnapshot {
    /// Maximum worker limit
    pub max_workers: u32,
    /// Currently active workers
    pub active_workers: u32,
    /// Worker label filters (if any)
    pub label_filters: Vec<String>,
    /// Worker priority filters (if any)
    pub priority_filters: Vec<i32>,
    /// Workspace filters (if any)
    pub workspace_filters: Vec<String>,
}

/// Snapshot of fleet state for starvation diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetStateSnapshot {
    /// Total workers in fleet
    pub total_workers: u32,
    /// Active workers
    pub active_workers: u32,
    /// Draining workers
    pub draining_workers: u32,
    /// Supervisor poll interval (seconds)
    pub poll_interval_secs: u64,
}

// ─── EventKind ───────────────────────────────────────────────────────────────

/// Gate result entry for AttemptResolved events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateResultEntry {
    pub name: String,
    pub status: String,
    pub duration_ms: u64,
}

/// Payload of [`EventKind::AttemptResolved`], boxed inside the variant.
///
/// Held behind a `Box` because these fields make up the largest event payload,
/// as large as its largest variant: inlining them made every `EventKind` value
/// — including the one-word ones on the worker's hot path — pay that cost, and
/// tripped `clippy::large_enum_variant` under `-D warnings`.
#[derive(Debug, Clone)]
pub struct AttemptResolvedFields {
    pub attempt_id: String,
    pub provisional: bool,
    /// The workspace was gate-degraded when this row resolved (N-T21).
    /// Serialized only when `true`: marked rows stay in the ledger as
    /// health/recovery evidence, while learning evidence windows exclude
    /// them by default — a red gate carries no information about adapters
    /// or prompt variants.
    pub gate_degraded: bool,
    /// The adapter's provider was degraded when this attempt resolved
    /// (N-T27). Serialized only when `true`; provider-outage attempts remain
    /// visible for health accounting but are excluded from learning windows.
    pub provider_degraded: bool,
    pub bead_id: BeadId,
    pub workspace: String,
    pub bead_revision_start: Option<String>,
    /// Backend revision observed immediately after the claim landed.
    pub claim_revision: Option<u64>,
    /// Assignee/fencing identity captured at claim time.
    pub assignee: Option<String>,
    pub claim_epoch: Option<u64>,
    /// Credential-free claim handle snapshot at attempt resolution.
    pub claim_handle: Option<crate::claim::ClaimHandleMetadata>,
    /// Negotiated backend capability snapshot used by the attempt.
    pub backend_capabilities: Option<serde_json::Value>,
    pub worker: String,
    pub adapter: String,
    pub harness: Option<String>,
    /// Compatibility alias for `requested_model`; never provider-returned.
    pub model: Option<String>,
    /// Adapter model requested for this attempt.
    pub requested_model: Option<String>,
    /// Model returned by provider metadata. Missing evidence remains unknown.
    pub effective_model: Option<String>,
    /// Provider response field that supplied `effective_model`.
    pub model_resolution_source: Option<String>,
    pub provider: Option<String>,
    pub prompt_template: String,
    pub template_version: String,
    pub context_manifest_hash: Option<String>,
    /// Declared `profile.version` of the adapter's managed profile block
    /// (needle-0810eb14). `None` for unmanaged adapters; serialized only
    /// when present, so absence reads as unmanaged without a version bump.
    pub profile_version: Option<String>,
    /// Declared context mode (`standard`/`1m`) of the adapter's profile.
    pub context_mode: Option<String>,
    /// Declared reasoning effort of the adapter's profile.
    pub effort: Option<String>,
    /// Agent turn ceiling passed by the adapter's invocation.
    pub max_turns: Option<u64>,
    /// Timeout policy description in force for the attempt (for example
    /// `idle 900s / hard 3600s`).
    pub timeout_policy: Option<String>,
    pub gate_results: Vec<GateResultEntry>,
    /// Wire string of one [`AttemptOutcome`] variant — the schema fixture's
    /// `outcome` enum. Stored as `String` so emitters can pass their mapped
    /// `&'static str` directly; [`AttemptOutcome::try_from`] parses it back.
    pub outcome: String,
    pub requested_action: String,
    pub confirmed_state: Option<String>,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub estimated_cost_usd: Option<f64>,
    /// Counted provider-error observations from the Claude stream.
    pub provider_errors: u32,
    /// Provider error classes and counts; no raw provider body is retained.
    pub provider_error_classes: std::collections::BTreeMap<String, u32>,
    /// Longest gap between consecutive assistant records in the stream.
    pub max_response_gap_ms: Option<u64>,
    /// Whether `estimated_cost_usd` was established (N-T47, ADR-030): `false`
    /// means the attempt's cost is unknown, never that it was free.
    pub costed: bool,
    pub commits: Vec<String>,
    /// Commits landed before 75% of the adapter's wall-clock deadline. `None`
    /// means there was no cap or commit timestamps were unavailable.
    pub commits_before_deadline: Option<usize>,
    pub duration_ms: u64,
    pub terminal_reason: Option<String>,
    pub exit_code: i32,
    /// Operator correction attached to this terminal attempt, if any.
    pub override_kind: Option<String>,
    /// Durable working-tree recovery patch captured before a timeout, crash,
    /// or interruption released the bead.
    pub wip_patch: Option<WipPatch>,
}

/// The semantic outcome vocabulary of an `attempt.resolved` ledger row
/// (plan section 3.2): what the work did, independent of what the lifecycle
/// will do about it.
///
/// The wire form is snake_case and matches the `outcome` enum of
/// `tests/fixtures/attempt-resolved-v3.schema.json`, which is the versioned
/// contract consumers validate against — a variant added here without a
/// fixture version bump (or vice versa) is caught by
/// `attempt_outcome_wire_vocabulary_matches_the_schema_fixture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    /// The work passed every gate.
    VerifiedSuccess,
    /// A gate ran and rejected the work, or the agent reported failure;
    /// attributable to the attempt.
    WorkFailure,
    /// Nothing judged the work: the agent binary was missing or crashed, or a
    /// gate could not run / could never pass. Feeds workspace health, not the
    /// bead's failure count.
    InfrastructureFailure,
    /// The worker was interrupted before a verdict.
    Cancelled,
    /// Ownership was re-checked at resolution time and lost (ADR-024).
    StaleOwnership,
    /// The attempt ended without a verdict: the time budget expired while the
    /// work was still running.
    Indeterminate,
    /// The attempt split its bead into children instead of delivering the
    /// work (ADR-030 decision 1): no verified credit and no failure. Work
    /// delivered on the children earns credit on their own attempts. See
    /// [`crate::attempt_accounting`].
    Decomposed,
    /// The attempt reached an operator-only handoff and parked the bead
    /// behind the `human` label without counting a work failure.
    NeedsHuman,
}

impl AttemptOutcome {
    /// Every variant, for exhaustive iteration.
    pub const ALL: [AttemptOutcome; 8] = [
        AttemptOutcome::VerifiedSuccess,
        AttemptOutcome::WorkFailure,
        AttemptOutcome::InfrastructureFailure,
        AttemptOutcome::Cancelled,
        AttemptOutcome::StaleOwnership,
        AttemptOutcome::Indeterminate,
        AttemptOutcome::Decomposed,
        AttemptOutcome::NeedsHuman,
    ];

    /// The wire string stored in ledger rows.
    pub fn as_str(&self) -> &'static str {
        match self {
            AttemptOutcome::VerifiedSuccess => "verified_success",
            AttemptOutcome::WorkFailure => "work_failure",
            AttemptOutcome::InfrastructureFailure => "infrastructure_failure",
            AttemptOutcome::Cancelled => "cancelled",
            AttemptOutcome::StaleOwnership => "stale_ownership",
            AttemptOutcome::Indeterminate => "indeterminate",
            AttemptOutcome::Decomposed => "decomposed",
            AttemptOutcome::NeedsHuman => "needs_human",
        }
    }
}

impl std::fmt::Display for AttemptOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<&str> for AttemptOutcome {
    type Error = String;

    fn try_from(value: &str) -> std::result::Result<Self, Self::Error> {
        Self::ALL
            .iter()
            .find(|outcome| outcome.as_str() == value)
            .copied()
            .ok_or_else(|| {
                format!(
                    "unknown attempt outcome {value:?}; expected one of {:?}",
                    Self::ALL.map(|outcome| outcome.as_str())
                )
            })
    }
}

impl TryFrom<String> for AttemptOutcome {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        AttemptOutcome::try_from(value.as_str())
    }
}

/// Why a claim verification could not complete.
///
/// Every category is a failed precondition: dispatch aborts before child
/// process creation regardless of which one fired. The category names the
/// failure so telemetry can distinguish "the store said the claim moved"
/// ([`EventKind::ClaimVerifyFailed`]) from "we could not ask the store"
/// ([`EventKind::ClaimVerifyError`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimVerifyErrorCategory {
    /// The bead could not be found in the queried store.
    Lookup,
    /// The live claim answered, but did not match the held claim identity.
    ClaimMismatch,
    /// The store's response could not be parsed.
    Parse,
    /// The claim identity or the store to verify against could not be
    /// resolved (no claim-time identity, no resolved target store, no
    /// worker identity to compare against).
    Identity,
    /// The verifier itself was unavailable: no store wired into the
    /// dispatcher, or the bead CLI binary is missing or not executable.
    Capability,
    /// The verification query timed out.
    Timeout,
    /// Any other backend error.
    Backend,
}

impl ClaimVerifyErrorCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            ClaimVerifyErrorCategory::Lookup => "lookup",
            ClaimVerifyErrorCategory::ClaimMismatch => "claim_mismatch",
            ClaimVerifyErrorCategory::Parse => "parse",
            ClaimVerifyErrorCategory::Identity => "identity",
            ClaimVerifyErrorCategory::Capability => "capability",
            ClaimVerifyErrorCategory::Timeout => "timeout",
            ClaimVerifyErrorCategory::Backend => "backend",
        }
    }

    /// Classify a verification failure by its error chain.
    ///
    /// Classification is best-effort on the flattened error text; anything
    /// unrecognised is [`ClaimVerifyErrorCategory::Backend`], never a reason
    /// to proceed.
    pub fn classify(error: &anyhow::Error) -> Self {
        let text = format!("{error:#}").to_lowercase();
        if text.contains("timed out") || text.contains("timeout") {
            ClaimVerifyErrorCategory::Timeout
        } else if text.contains("no claim-time identity")
            || text.contains("no resolved store context")
            || text.contains("no worker identity")
            || text.contains("backend identity")
            || text.contains("identity mismatch")
            || text.contains("identity validation")
        {
            ClaimVerifyErrorCategory::Identity
        } else if text.contains("unsupported capability")
            || text.contains("capability mismatch")
            || text.contains("capability validation")
            || text.contains("unsupported target backend")
            || text.contains("no such file or directory")
            || text.contains("failed to spawn")
            || text.contains("failed to execute")
            || text.contains("command not found")
            || text.contains("permission denied")
        {
            ClaimVerifyErrorCategory::Capability
        } else if text.contains("not found") || text.contains("no such bead") {
            ClaimVerifyErrorCategory::Lookup
        } else if text.contains("parse")
            || text.contains("expected value")
            || text.contains("serde")
            || text.contains("malformed")
            || text.contains("eof while")
        {
            ClaimVerifyErrorCategory::Parse
        } else {
            ClaimVerifyErrorCategory::Backend
        }
    }
}

/// Remove claim credentials from free-form verification diagnostics before
/// they enter telemetry. The structured category, workspace, and mismatch
/// fields remain useful without making a fencing token recoverable from logs.
pub(crate) fn redact_claim_credentials(detail: &str) -> String {
    let pattern = regex::Regex::new(
        r"(?i)(--fencing-token|fencing[_-]token|claim[_-]epoch|NEEDLE_BEAD_FENCING_TOKEN)(\s*=\s*|\s*:\s*|\s+)([^\s,;]+)",
    );
    match pattern {
        Ok(pattern) => pattern.replace_all(detail, "$1$2[REDACTED]").into_owned(),
        Err(_) => "[REDACTED VERIFICATION DETAIL]".to_string(),
    }
}

/// The validation failure class for an agent closing work that NEEDLE reopens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FalseCloseClass {
    NeverCompiled,
    UncommittedDependency,
    NamedTestRed,
    NoEvidence,
    DeliverableBlocked,
}

impl FalseCloseClass {
    pub const ALL: [Self; 5] = [
        Self::NeverCompiled,
        Self::UncommittedDependency,
        Self::NamedTestRed,
        Self::NoEvidence,
        Self::DeliverableBlocked,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeverCompiled => "never_compiled",
            Self::UncommittedDependency => "uncommitted_dependency",
            Self::NamedTestRed => "named_test_red",
            Self::NoEvidence => "no_evidence",
            Self::DeliverableBlocked => "deliverable_blocked",
        }
    }
}

impl std::fmt::Display for FalseCloseClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed event variants emitted by all NEEDLE components.
///
/// Every variant maps to a a `TelemetryEvent` with `event_type` matching
/// the snake_case discriminant name.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EventKind {
    // ── Worker lifecycle ──
    WorkerBooting {
        worker_name: String,
        version: String,
    },
    WorkerStarted {
        worker_name: String,
        version: String,
    },
    WorkerStopped {
        reason: String,
        beads_processed: u64,
        uptime_secs: u64,
    },
    WorkerErrored {
        error_type: String,
        error_message: String,
        beads_processed: u64,
    },
    WorkerExhausted {
        cycle_count: u64,
        last_strand: String,
        /// How many times the waterfall restarted before exhausting.
        waterfall_restarts: u32,
        /// Name of each strand that returned WorkCreated (one entry per restart).
        restart_triggers: Vec<String>,
        /// All strand evaluations in order, across all waterfall passes.
        /// Each entry is (strand_name, result, duration_ms) for diagnostic visibility.
        strand_evaluations: Vec<(String, String, u64)>,
    },
    WorkerIdle {
        backoff_seconds: u64,
    },
    /// Worker found candidates but all were excluded (short retry case).
    WorkerFoundButExcluded {
        total_candidates: usize,
        excluded_count: usize,
        backoff_seconds: u64,
    },
    IdleSleepCompleted {
        backoff_secs: u64,
        elapsed_secs: u64,
        shutdown_checks: u64,
    },
    IdleSleepEntered {
        backoff_secs: u64,
        beads_processed: u64,
        uptime_secs: u64,
    },
    /// Event-driven wakeup triggered by workspace mtime change.
    EventDrivenWakeup {
        workspace: String,
        mtime_age_secs: u64,
    },
    StateTransition {
        from: WorkerState,
        to: WorkerState,
        /// Optional timestamp of when the state was entered (e.g., for watchdog monitoring)
        entered_at: Option<std::time::Instant>,
    },
    InitStepStarted {
        step: String,
    },
    InitStepCompleted {
        step: String,
        duration_ms: u64,
    },
    WorkerBootTimeout {
        elapsed_ms: u64,
    },
    /// Gate command path validation detected missing paths at worker boot.
    GatePathMissing {
        count: usize,
        paths: Vec<String>,
    },
    /// A dispatch was accepted with no verifier at all (`gate.no_verifier`):
    /// the bead's workspace declares no gates and no language default
    /// applied, so the verdict rested on the agent's exit code alone. The
    /// dispatch still passes — there is nothing to fail it on — but the
    /// event counts how much of the fleet runs unverified, which is the
    /// number an operator needs before declaring gates worth the effort.
    GateNoVerifier {
        /// The workspace that resolved to nothing.
        workspace: String,
        /// Why nothing ran. The fallback gate uses `not_detected` when no
        /// `scripts/definition-of-done.sh` or recognized build file exists.
        reason: String,
        gates_source: String,
        command_gates_resolved: u32,
    },
    /// Worker launch was deferred due to resource saturation.
    WorkerLaunchDeferred {
        deferred_count: u64,
        total_wait_secs: u64,
        reason: String,
    },
    /// Launch admission is refusing this worker: the host is above CPU or
    /// memory policy (plan revision 24 §4.6, N-T33).
    ///
    /// Emitted when the hold begins and then rate-bounded while it continues —
    /// one event per `heartbeat_interval`, not one per retry, so a
    /// hours-long saturation produces tens of events rather than thousands.
    WorkerAdmissionBlocked {
        /// `cpu` or `memory`.
        resource: String,
        /// Observed value, formatted (normalized load, or available MB).
        actual: String,
        /// The configured threshold that was crossed.
        threshold: String,
        /// One-line human-readable reason.
        reason: String,
        /// How many admission checks have run since the hold began.
        attempt: u64,
        /// `holding` (resident retry) or `one_shot_unavailable` (caller that
        /// cannot stay resident was told to come back later).
        disposition: String,
    },
    /// Admission recovered and normal selection is about to resume.
    ///
    /// Always emitted before the next selection pass, never after it.
    WorkerAdmissionRestored {
        /// How long the hold lasted.
        blocked_secs: u64,
        /// How many admission checks ran during the hold.
        attempts: u64,
    },
    /// Configuration validation warning.
    ConfigWarning {
        warning_type: String,
        message: String,
    },

    // ── Strand evaluation ──
    StrandEvaluated {
        strand_name: String,
        result: String,
        duration_ms: u64,
    },
    StrandSkipped {
        strand_name: String,
        reason: String,
    },
    /// A workspace was not considered for a claim because its workspace-owned
    /// live-worker cap was already reached.
    WorkspaceAtCapacity {
        workspace: String,
        max_workers: u32,
        active_workers: usize,
        /// In-progress holders not counted because their fresh heartbeat
        /// shows them on another bead or workspace (abandoned claims).
        excluded_elsewhere: usize,
    },
    ResolveEvaluated {
        bead_id: BeadId,
        decision: String,
        evidence: String,
        duration_ms: u64,
    },
    /// A post-Pluck Resolve decision was applied and the bead reached the
    /// expected terminal lifecycle state.
    ResolutionApplied {
        bead_id: BeadId,
        decision: String,
        action: String,
        duration_ms: u64,
    },
    /// A post-Pluck Resolve attempt could not be applied. The claim may have
    /// been released by the failure path, or ownership may have changed.
    ResolutionFailed {
        bead_id: BeadId,
        reason: String,
        duration_ms: u64,
    },
    /// The low-water generation gate resolved a generator's permit for this
    /// waterfall pass. Emitted once per generator per pass while the gate is
    /// enabled, including the passes where the generator must not run.
    GenerationGateEvaluated {
        strand_name: String,
        workspace: String,
        /// Why the permit resolved the way it did: `low_water`, `contended`,
        /// `backlog_healthy`, `proposal_backlog` (the workspace already holds
        /// `proposal_backlog_cap` unadmitted generated proposals), or
        /// `gate_disabled`.
        reason: String,
        eligible_ready: usize,
        low_water_reserve: usize,
    },
    /// A generator produced real work rather than leaving the worker to
    /// manufacture an alert. The waterfall restarts so the new bead can be
    /// claimed in the same cycle.
    GenerationWorkCreated {
        strand_name: String,
        workspace: String,
        detail: String,
    },
    /// A generator failed recoverably. Recorded so creator failures are
    /// distinguishable from idle, then the waterfall falls through to the
    /// next generator.
    GenerationCreatorFailed {
        strand_name: String,
        workspace: String,
        error: String,
    },
    /// A generator discarded one candidate instead of filing it.
    GenerationCandidateDropped {
        strand_name: String,
        workspace: String,
        /// `duplicate` (same title, or near-duplicate of an open bead, a bead
        /// closed within the lookback window, or a candidate filed earlier in
        /// the pass), `no_evidence` (nothing cited, or documentation only), or
        /// `evidence_unverified` (a citation is malformed or the checkout
        /// contradicts it).
        reason: String,
        title: String,
        /// The bead a near-duplicate matched.
        matched_bead: Option<String>,
        /// Jaccard similarity to `matched_bead`.
        similarity: Option<f64>,
        detail: String,
    },
    /// Terminal classification of one selection cycle. Exactly one is emitted
    /// per cycle, so the five outcomes are directly comparable as a single
    /// metric with a label rather than five unrelated counters.
    CycleOutcome {
        outcome: CycleOutcome,
        /// Workspace the cycle ran against, when the emitter knows it.
        workspace: Option<String>,
        /// The strand that produced the candidate, when one did.
        strand_name: Option<String>,
    },
    BeadStoreError {
        strand_name: String,
        operation: String,
        error_message: String,
        stderr: String,
        exit_code: i32,
        workspace: Option<String>,
    },
    QueueEmpty,
    /// Pluck-local starvation diagnostic for open work excluded from its
    /// candidate frontier. Knot remains responsible for the terminal
    /// starvation verdict after the complete strand waterfall.
    PluckStarvationDetected {
        workspace: String,
        open_count: usize,
        excluded_count: usize,
        candidate_exclusion_reasons: Vec<String>,
    },
    /// Pluck found no candidate in its local store. This is diagnostic only;
    /// the remaining strands still have an opportunity to find or create work.
    PluckNoCandidate {
        workspace: String,
        open_count: usize,
        excluded_count: usize,
        candidate_exclusion_reasons: Vec<String>,
    },
    /// A reserved-lane worker's lane held no claimable bead. `fallback` names
    /// what the worker did about it: `idle` (no candidate, the default) or
    /// `normal` (ordinary selection for this cycle).
    PluckLaneEmpty {
        lane: String,
        workspace: String,
        fallback: String,
    },
    /// Pluck automatic bypass activated: returned oldest open bead despite all filters.
    PluckBypassActivated {
        workspace: String,
        bead_id: String,
        bead_title: String,
        open_count: usize,
        created_at: String,
        dropped_constraints: Vec<String>,
    },
    /// The complete strand waterfall reached Knot with open work still
    /// invisible. This is the sole terminal starvation verdict.
    KnotStarvationDetected {
        workspace: String,
        open_count: usize,
        excluded_count: usize,
        candidate_exclusion_reasons: Vec<String>,
    },
    /// One `needle audit` finding, emitted per finding under
    /// `--emit-telemetry`. Informational findings are emitted too: they are
    /// reported states, and suppressing them here would make the telemetry
    /// disagree with the report.
    AuditFinding {
        rule: String,
        severity: String,
        scope: String,
        subject: String,
        count: u64,
    },
    /// One `needle audit` run finished. Carries what the run actually checked
    /// alongside what it found, so a reader can tell a clean estate from an
    /// audit that reconciled nothing.
    AuditCompleted {
        predicates_run: usize,
        violation_findings: usize,
        informational_findings: usize,
        beads_filed: usize,
        beads_noted: usize,
        /// Findings whose bead could not be filed or noted. Never part of the
        /// exit code: a filing error is reported beside the verdict.
        filing_errors: usize,
        /// The subset of `filing_errors` refused because another claimant
        /// holds the bead's lease.
        filing_blocked: usize,
        exit_code: i32,
    },
    /// Pluck ordering degraded due to large queue size.
    PluckOrderingDegraded {
        open_bead_count: usize,
        threshold: usize,
    },
    /// File-contention coverage resolved for one dispatch (Phase 20):
    /// `enabled`, `supported_disabled`, `unsupported`, or `degraded` when the
    /// workspace opted in but markers could not be made safe.
    FileContentionCoverage {
        bead_id: BeadId,
        adapter: String,
        coverage: String,
        reason: Option<String>,
    },
    /// Markers owned by a finished attempt were released. A non-empty
    /// `committed_markers` means the attempt's commits carry marker files.
    FileContentionReleased {
        bead_id: BeadId,
        released: Vec<String>,
        committed_markers: Vec<String>,
    },
    /// Alert bead was deduplicated - an existing bead was updated instead of creating a new one.
    AlertDeduplicated {
        fingerprint: String,
        bead_id: BeadId,
        kind: String,
    },

    // ── Bead claim ──
    ClaimAttempt {
        bead_id: BeadId,
        attempt: u32,
    },
    ClaimSuccess {
        bead_id: BeadId,
        priority: i32,
        strand: String,
    },
    ClaimRaceLost {
        bead_id: BeadId,
    },
    ClaimFailed {
        bead_id: BeadId,
        reason: String,
    },
    /// A claim was refused because the workspace's build circuit is open: the
    /// newest run of the workspace's CI workflow failed, and the bead carries
    /// none of the circuit-breaker bypass labels.
    ClaimBlockedCircuitOpen {
        bead_id: BeadId,
        /// Workspace whose CI is red.
        workspace: String,
        /// CI workflow template whose newest run failed (for example `needle-ci`).
        template: String,
        /// Phase the failing run ended in (`Failed`, `Error`).
        phase: String,
    },
    /// Pluck or Explore skipped an ordinary candidate because the workspace's
    /// main branch is red.
    StrandCircuitOpen {
        /// Workspace whose main branch is failing.
        workspace: String,
        /// SHA carrying the failing status.
        sha: String,
    },
    ClaimRaceLostSkipped {
        consecutive_losses: u32,
        threshold: u32,
    },
    ClaimErrorThreshold {
        bead_id: BeadId,
        consecutive_errors: u32,
        last_error: String,
    },
    ClaimVerifyStarted {
        bead_id: BeadId,
        expected_actor: String,
    },
    ClaimVerifySuccess {
        bead_id: BeadId,
        expected_actor: String,
        /// Workspace whose store the claim identity was verified against.
        workspace: String,
        /// Claim epoch observed in the verified store (`None` when the
        /// backend does not expose claim epochs).
        claim_epoch: Option<u64>,
    },
    ClaimVerifyFailed {
        bead_id: BeadId,
        expected_actor: String,
        actual_status: String,
        actual_assignee: String,
        /// Workspace whose store answered with the mismatching claim.
        target_workspace: String,
        /// All live-state mismatches are claim-mismatch failures.
        category: ClaimVerifyErrorCategory,
        /// Identity fields that failed: a subset of `status`, `assignee`,
        /// `revision`, `claim_epoch`.
        failed_fields: Vec<String>,
    },
    /// A stage-local claim re-check passed.
    ///
    /// The dispatch pipeline re-reads the live claim twice more around the
    /// canonical `bead.claim.verify_*` verification: once when leaving the
    /// DISPATCHING state (`stage: "dispatching"`) and once immediately before
    /// the agent process is spawned (`stage: "pre_spawn"`). These re-checks
    /// deliberately do not emit `bead.claim.verify_success` — that name is
    /// reserved for the canonical verification so `verify_started` and
    /// `verify_success` stay 1:1 and the stream can be aggregated (issue #20).
    ClaimRecheckSucceeded {
        bead_id: BeadId,
        expected_actor: String,
        /// Pipeline stage that ran the re-check (`dispatching`, `pre_spawn`).
        stage: String,
    },
    /// A stage-local claim re-check failed; the dispatch aborted at that stage.
    ClaimRecheckFailed {
        bead_id: BeadId,
        expected_actor: String,
        /// Pipeline stage that ran the re-check (`dispatching`, `pre_spawn`).
        stage: String,
        /// Workspace whose store answered with the mismatching claim.
        target_workspace: Option<String>,
        /// A live response that does not match the held identity.
        category: ClaimVerifyErrorCategory,
        actual_status: String,
        actual_assignee: String,
    },
    /// The final pre-spawn claim check was blocked. This event carries the
    /// target-store facts (or the store error) in one structured record so a
    /// failed verification is distinguishable from a process-launch failure.
    ClaimVerificationBlocked {
        bead_id: BeadId,
        workspace: String,
        expected_actor: String,
        expected_epoch: Option<u64>,
        store_error: Option<String>,
        actual_status: String,
        actual_assignee: String,
        actual_revision: Option<u64>,
        failure_kind: String,
        detail: String,
    },
    /// The final pre-spawn claim check passed against the carried target
    /// store. The following child spawn is authorized by these facts.
    ClaimVerificationPassed {
        bead_id: BeadId,
        workspace: String,
        expected_actor: String,
        epoch: Option<u64>,
        revision: Option<u64>,
    },
    /// A claim verification could not complete: the store could not be
    /// queried, or the verifier itself was unavailable.
    ///
    /// Distinct from [`EventKind::ClaimVerifyFailed`], which records a
    /// verification that *ran* and found the live claim did not match the
    /// captured identity. Here the live state is unknown — lookup, parse,
    /// identity, capability, timeout, or backend failure — and dispatch must
    /// abort before child process creation. One emission per failed
    /// verification; never emitted alongside `ClaimVerifyFailed` for the same
    /// verification attempt.
    ClaimVerifyError {
        bead_id: BeadId,
        expected_actor: String,
        /// Pipeline stage that ran the verification (`dispatching`,
        /// `dispatch_time`, `pre_spawn`).
        stage: String,
        /// Workspace whose store was queried, when it was resolved.
        target_workspace: Option<String>,
        /// Why the verification could not complete.
        category: ClaimVerifyErrorCategory,
        /// The error chain, flattened for grep-ability.
        detail: String,
    },
    /// Cleanup of an unverifiable claim was deliberately skipped.
    ///
    /// Skipping is fail-safe: when the target store or held credential is not
    /// usable, the claim remains untouched and lease expiry is responsible for
    /// recovery. This event makes that choice observable.
    ClaimCleanupSkipped {
        bead_id: BeadId,
        expected_actor: String,
        stage: String,
        target_workspace: Option<String>,
        reason: String,
    },

    // ── Version verification ──
    VersionVerifyStarted {
        binary: String,
        expected_backend: String,
    },
    VersionVerifySuccess {
        binary: String,
        expected_backend: String,
        actual_backend: String,
    },
    VersionVerifyFailed {
        binary: String,
        expected_backend: String,
        actual_backend: Option<String>,
        error_type: String,
        error_message: String,
    },

    // ── Bead lifecycle ──
    BeadReleased {
        bead_id: BeadId,
        reason: String,
    },
    BeadReleaseFailed {
        bead_id: BeadId,
        reason: String,
    },
    BeadCompleted {
        bead_id: BeadId,
        duration_ms: u64,
    },
    BeadOrphaned {
        bead_id: BeadId,
    },
    BeadQuarantined {
        bead_id: BeadId,
        round: u32,
        until: String,
        failure_count: u32,
    },
    /// A legacy bead-rs manual block was converted to an ADR-022 quarantine.
    QuarantineMigrated {
        bead_id: BeadId,
        until: String,
    },
    QuarantineExpired {
        bead_id: BeadId,
    },
    /// A bead moved down the escalation ladder to `rung` (Phase 19, ADR-022).
    /// Rung 4 is the plan-grounded analysis dispatch; rung 5 is `human`.
    BeadEscalated {
        bead_id: BeadId,
        rung: u32,
    },
    /// A bead reached the human rung (rung 5) carrying the rung-4 `analysis:`
    /// note that justifies it (Phase 19, Principle 7). A `human` label without
    /// that note is a defect, so the note travels with the event.
    HumanRung {
        bead_id: BeadId,
        analysis: String,
    },
    /// A validation gate reopened a bead that the agent had already closed.
    FalseCloseDetected {
        bead_id: BeadId,
        workspace: String,
        adapter: String,
        model: Option<String>,
        class: FalseCloseClass,
    },

    // ── Agent dispatch ──
    DispatchStarted {
        bead_id: BeadId,
        agent: String,
        prompt_len: usize,
        /// Template name used to build the prompt (e.g., `"pluck"`).
        template_name: String,
        /// Version tag identifying which variant was used (e.g., `"pluck-default"`, `"pluck-v2"`).
        template_version: String,
        /// SHA-256 hex digest of the rendered prompt content.
        prompt_hash: String,
    },
    DispatchCompleted {
        bead_id: BeadId,
        exit_code: i32,
        duration_ms: u64,
        agent: String,
        model: Option<String>,
        provider: Option<String>,
    },
    AgentTimeout {
        bead_id: BeadId,
        reason: crate::dispatch::TimeoutReason,
        /// Wall-clock time from process spawn until the timeout fired.
        elapsed_ms: u64,
        /// Effective idle limit for this dispatch (zero means disabled).
        idle_timeout_secs: u64,
        /// Effective hard limit for this dispatch (zero means disabled).
        hard_timeout_secs: u64,
    },
    RoutingDecision {
        bead_id: BeadId,
        /// The model name that was matched (e.g., "claude-sonnet-4-6").
        model: String,
        /// The routing rule pattern that matched (e.g., "sonnet"), or "default" if no rules matched.
        matched_rule: String,
        /// The adapter that was selected (e.g., "claude-print").
        chosen_adapter: String,
    },
    RoutingFailed {
        bead_id: BeadId,
        model: String,
        rules_tried: u32,
    },
    BuildTimeout {
        bead_id: BeadId,
        timeout_secs: u64,
    },
    BuildHeartbeat {
        bead_id: BeadId,
        elapsed_ms: u64,
    },

    // ── Outcome ──
    OutcomeClassified {
        bead_id: BeadId,
        outcome: String,
        exit_code: i32,
        timeout_reason: Option<crate::dispatch::TimeoutReason>,
    },
    OutcomeHandled {
        bead_id: BeadId,
        outcome: String,
        action: String,
    },
    /// Single canonical record of a dispatch attempt with its verified outcome.
    /// Emitted exactly once per dispatch from OutcomeHandler::handle.
    /// Provisional attempt IDs are UUIDv7; replaced by real IDs when needle-cafdd3af lands.
    AttemptResolved(Box<AttemptResolvedFields>),
    /// A human correction linked to an in-flight or previously resolved attempt.
    AttemptOverridden {
        attempt_id: String,
        kind: String,
        actor: String,
        reference: String,
    },
    /// A finalized attempt bundle and sidecar were published to the local
    /// archive spool.
    AttemptSpooled {
        attempt_id: String,
        bundle_bytes: u64,
        duration_ms: u64,
    },
    /// The optional archive handoff failed; the attempt outcome is unchanged.
    AttemptArchiveFailed {
        attempt_id: String,
        error: String,
    },
    WorkerHandlingTimeout {
        bead_id: BeadId,
        outcome: String,
        operation: String,
        error: String,
    },

    // ── Health ──
    HeartbeatEmitted {
        bead_id: Option<BeadId>,
        state: String,
    },
    StuckDetected {
        bead_id: BeadId,
        age_secs: u64,
    },
    StuckReleased {
        bead_id: BeadId,
        peer_worker: String,
    },
    HealthCheck {
        db_healthy: bool,
        disk_free_mb: u64,
        peer_count: u32,
    },
    FleetCpuSaturated {
        load_average: f64,
        threshold: f64,
        core_count: usize,
    },
    FleetMemoryLow {
        free_mb: u64,
        threshold_mb: u64,
    },

    // ── Mend strand ──
    MendOrphanedLockRemoved {
        lock_path: String,
        age_secs: u64,
    },
    MendDependencyCleaned {
        bead_id: BeadId,
        blocker_id: BeadId,
    },
    MendDbRepaired {
        warnings: u32,
        fixed: u32,
    },
    MendDbRebuilt,
    MendCycleSummary {
        beads_released: u32,
        locks_removed: u32,
        deps_cleaned: u32,
        cycles_broken: u32,
        db_repaired: bool,
        db_rebuilt: bool,
        agent_logs_cleaned: u32,
        zero_activity_logs_cleaned: u32,
        traces_pruned: u32,
        traces_deleted: u32,
        workers_deregistered: u32,
        idle_workers_flagged: u32,
        rate_limits_cleaned: u32,
        assignees_cleared: u32,
        triage_orphans_closed: u32,
        triage_stale_deferred: u32,
        triage_stale_reported: u32,
    },
    MendTraceCleanup {
        traces_pruned: u32,
        traces_deleted: u32,
    },
    MendLearningCleanup {
        pruned: u32,
        consolidated: u32,
    },
    MendIdleWorkerFlagged {
        worker_id: String,
        pid: u32,
        age_secs: u64,
    },
    MendWorkerDeregistered {
        worker_id: String,
        pid: u32,
    },
    MendOrphanedHeartbeatRemoved {
        worker_id: String,
        age_secs: u64,
    },
    MendDependencyRemoved {
        bead_id: BeadId,
        blocker_id: BeadId,
    },
    MendCycleBroken {
        blocked_id: BeadId,
        blocker_id: BeadId,
        cycle_len: usize,
    },
    MendBeadReleaseFailed {
        bead_id: String,
        assignee: String,
        error: String,
    },
    /// An in-progress claim's ownership could not be determined, so Mend left
    /// it untouched (needle-26205003). Carries the decisive evidence — why the
    /// heartbeat projection was undetermined and what the registry said — plus
    /// the claim age and whether it exceeds the configured claim TTL, both
    /// diagnostic only.
    ///
    /// `evidence` and `registry` are the string forms of closed sets —
    /// `heartbeat_{lookup_unavailable,missing,unparseable,stale,clock_skewed}`
    /// and `{registry_unread,unregistered,registry_pid_dead,registered_alive}`
    /// respectively — matching the reason a confirmed verdict was impossible.
    MendClaimOwnershipUnknown {
        bead_id: BeadId,
        assignee: String,
        evidence: String,
        registry: String,
        age_secs: u64,
        stale_by_ttl: bool,
    },
    /// The exact-identity Mend gate's decision for an in-progress claim.
    ///
    /// This is deliberately separate from the legacy Unknown-only event so
    /// operators can distinguish a claim that is current, recoverable, or
    /// fenced without inferring a verdict from a release or terminal event.
    /// The payload contains only credential-free decision metadata; claim
    /// handles and claim-bound session credentials are never emitted.
    MendClaimIdentityVerdict {
        bead_id: BeadId,
        assignee: String,
        verdict: String,
        evidence: String,
        age_secs: u64,
        stale_by_ttl: bool,
        claim_epoch: Option<u64>,
        revision: Option<u64>,
    },
    MendDependencyCleanupFailed {
        bead_id: String,
        blocker_id: String,
        error: String,
    },
    MendLockRemoveFailed {
        lock_path: String,
        error: String,
    },
    MendRateLimitCleaned {
        provider: String,
        age_secs: u64,
    },
    MendRateLimitProviderRemoved {
        provider: String,
    },
    MendRateLimitProviderReset {
        provider: String,
        age_secs: u64,
    },
    MendZeroActivityLogCleaned {
        worker_id: String,
        log_path: String,
    },
    MendStaleAssigneeCleared {
        bead_id: BeadId,
        assignee: String,
    },
    MendAssigneeClearFailed {
        bead_id: String,
        assignee: String,
        error: String,
    },
    MendTriageOrphanClosed {
        bead_id: BeadId,
    },
    MendTriageStaleDeferred {
        bead_id: BeadId,
        age_days: u64,
    },
    MendTriageStaleReport {
        human_authored_count: u32,
        stale_beads: Vec<String>,
    },

    // ── Post-dispatch audit (Phase 19.4) ──
    /// Verification-shaped bead was closed and folded into parent.
    AuditBeadClosedAsVerification {
        bead_id: BeadId,
        parent_id: BeadId,
    },
    /// Bead was deferred for exceeding generation budget.
    AuditBeadDeferredOverBudget {
        bead_id: BeadId,
        position: u32,
        budget: u32,
    },

    // ── Effort tracking ──
    EffortRecorded {
        bead_id: BeadId,
        elapsed_ms: u64,
        agent_name: String,
        /// Compatibility alias for `requested_model`.
        model: Option<String>,
        /// Adapter model identifier requested for this attempt.
        requested_model: Option<String>,
        /// Model identifier returned by provider metadata, when known.
        effective_model: Option<String>,
        /// Provider response metadata field that supplied `effective_model`.
        model_resolution_source: Option<String>,
        provider: Option<String>,
        tokens_in: Option<u64>,
        tokens_out: Option<u64>,
        estimated_cost_usd: Option<f64>,
    },
    /// Provider response metadata reported a different model than requested.
    ProviderModelSubstituted {
        attempt_id: String,
        requested_model: String,
        effective_model: String,
        model_resolution_source: String,
        provider: Option<String>,
    },
    BudgetWarning {
        daily_cost: f64,
        threshold: f64,
    },
    BudgetStop {
        daily_cost: f64,
        threshold: f64,
    },

    // ── Rate limiting ──
    RateLimitWait {
        provider: String,
        model: Option<String>,
        reason: String,
    },
    RateLimitAllowed {
        provider: String,
        model: Option<String>,
    },

    // ── Mitosis ──
    MitosisEvaluated {
        bead_id: BeadId,
        splittable: bool,
        proposed_children: u32,
    },
    MitosisSplit {
        parent_id: BeadId,
        children_created: u32,
        children_skipped: u32,
        child_ids: Vec<BeadId>,
    },
    MitosisSkipped {
        parent_id: BeadId,
        existing_children: u32,
    },
    /// A parent's cumulative child count crossed the configured warning
    /// threshold. Fired at the split that pushes the parent from below the
    /// threshold to at or above it — once per crossing, not once per split
    /// beyond it — so runaway decomposition is observable while it is
    /// happening rather than only at the `max_depth` x `max_children` cap.
    MitosisChildCountWarning {
        parent_id: BeadId,
        /// Direct children now under the parent (existing + just created).
        child_count: u32,
        /// The configured threshold that was crossed.
        threshold: u32,
    },
    MitosisOutOfScope {
        bead_id: BeadId,
    },
    /// A prompt-driven auto-split parent reached its terminal lifecycle state
    /// after every verified child in the split chain closed.
    SplitParentReconciled {
        parent_id: BeadId,
        child_ids: Vec<BeadId>,
        provenance: String,
    },

    // ── Split (worker BUILDING phase) ──
    SplitSkipped {
        bead_id: BeadId,
        reason: String,
    },

    // ── Validation gates ──
    VerificationFailed {
        bead_id: BeadId,
        command: String,
        exit_code: Option<i32>,
        output: String,
        gates_source: String,
        command_gates_resolved: u32,
    },
    VerificationPassed {
        bead_id: BeadId,
        gates_run: u32,
        gates_source: String,
        command_gates_resolved: u32,
    },
    /// Gate execution error — the gate could not run (ENOENT/EACCES/missing directory/timeout).
    GateExecutionError {
        bead_id: BeadId,
        workspace: String,
        gate: String,
        command: String,
        reason: String,
        gates_source: String,
        command_gates_resolved: u32,
    },
    /// Workspace degraded after consecutive gate execution errors.
    WorkspaceGateDegraded {
        workspace: String,
        gate: String,
        command: String,
        reason: String,
        consecutive_errors: u32,
        bead_id: BeadId,
        gates_source: String,
        command_gates_resolved: u32,
    },
    /// Workspace restored after successful gate run following degradation.
    WorkspaceGateRestored {
        workspace: String,
        bead_id: BeadId,
        degraded_duration_secs: u64,
        gates_source: String,
        command_gates_resolved: u32,
    },
    /// An adapter's recent non-gate failures are dominated by one fingerprint
    /// across several beads (N-T23): the provider/adapter is degraded, and
    /// failures carrying that fingerprint are infrastructure, not the bead's.
    /// `provider` is the health key the degradation is filed under and
    /// `adapters` carries every adapter known to share it (N-T51) — the
    /// adapter's own name when it declares no provider.
    ProviderDegraded {
        adapter: String,
        provider: String,
        adapters: Vec<String>,
        fingerprint: String,
        summary: String,
        failures: u32,
        distinct_beads: u32,
        bead_id: BeadId,
    },
    /// A degraded adapter produced a verified success again. `provider` and
    /// `adapters` identify the health group the success restored (N-T51).
    ProviderRestored {
        adapter: String,
        provider: String,
        adapters: Vec<String>,
        bead_id: BeadId,
        degraded_duration_secs: u64,
    },
    /// Prior fixes were retrieved and injected into a retry's prompt (plan
    /// 4.4 step 7). `ids` is the exposure record: exactly which memory
    /// entries this attempt saw.
    PromptMemoryRetrieved {
        bead_id: BeadId,
        attempt: u32,
        ids: Vec<String>,
        bytes: usize,
    },
    /// Evidence-based adapter selection made a choice (N-T18). `considered`
    /// carries every candidate's evidence in the deciding scope so the
    /// receipt explains itself; `scope` names that scope, and both the
    /// workspace and fleet evidence sets are recorded (N-T48).
    EvidenceRoutingDecision {
        bead_id: BeadId,
        task_class: Option<String>,
        metric: String,
        static_adapter: String,
        chosen_adapter: String,
        reason: String,
        explored: bool,
        retry_bias: bool,
        considered: Vec<serde_json::Value>,
        scope: String,
        workspace: Option<String>,
        considered_workspace: Vec<serde_json::Value>,
        considered_fleet: Vec<serde_json::Value>,
    },
    /// Every routing candidate in a workspace has enough evidence and every
    /// one verifies below the poor-workspace threshold (N-T48): a workspace
    /// signal, emitted once per window across the fleet, never a routing
    /// change.
    WorkspaceAdapterEvidencePoor {
        workspace: String,
        threshold: f64,
        window_days: u32,
        candidates: Vec<serde_json::Value>,
    },
    /// A prompt-variant canary regressed past the margin and was stopped
    /// (N-T19); the receipt file carries the same numbers.
    ExperimentStopped {
        template: String,
        variant: String,
        variant_rate: f64,
        baseline_rate: f64,
        variant_attempts: u64,
        baseline_attempts: u64,
    },

    // ── Unravel ──
    UnravelAnalyzed {
        bead_id: BeadId,
        alternatives_proposed: u32,
    },
    UnravelSkipped {
        bead_id: BeadId,
        reason: String,
    },

    // ── Reflect ──
    ReflectStarted {
        beads_since_last: usize,
    },
    ReflectConsolidated {
        learnings_added: usize,
        learnings_pruned: usize,
        skills_promoted: usize,
        beads_processed: usize,
    },
    ReflectSkipped {
        reason: String,
    },
    ReflectTranscriptsRead {
        sessions_count: usize,
        entries_count: usize,
        parse_errors: usize,
    },
    ReflectDriftDetected {
        cluster_size: usize,
        category: String,
        sessions: Vec<String>,
    },
    ReflectDriftPromoted {
        pattern: String,
        category: String,
    },
    ReflectDecisionExtracted {
        bead_id: BeadId,
        has_alternatives: bool,
        rationale_length: usize,
    },
    ReflectAdrCreated {
        bead_id: BeadId,
        path: String,
    },
    ReflectLearningPromoted {
        learning_id: String,
        target_path: String,
        workspace_count: usize,
        is_decision: bool,
    },
    ReflectLearningDeduplicated {
        learning_id: String,
        existing_entry: String,
    },
    ReflectClaudeMdWritten {
        path: String,
        entries_added: usize,
        entries_updated: usize,
    },

    // ── Drift detection ──
    DriftDetectionStarted {
        sessions_analyzed: usize,
    },
    DriftDetectionCompleted {
        sessions_analyzed: usize,
        clusters_found: usize,
        evolved_count: usize,
        inconsistent_count: usize,
    },
    DriftDetectionSkipped {
        reason: String,
    },
    DriftReportWritten {
        report_path: String,
        clusters: usize,
    },

    // ── Decision detection (ADR) ──
    DecisionDetectionStarted {
        sessions_analyzed: usize,
    },
    DecisionDetectionCompleted {
        sessions_analyzed: usize,
        decisions_found: usize,
    },
    DecisionDetectionSkipped {
        reason: String,
    },

    // ── Pulse ──
    PulseScannerStarted {
        scanner_name: String,
    },
    PulseScannerCompleted {
        scanner_name: String,
        findings_count: u32,
    },
    PulseScannerFailed {
        scanner_name: String,
        error: String,
    },
    PulseBeadCreated {
        bead_id: BeadId,
        scanner_name: String,
        severity: u8,
    },
    PulseSkipped {
        reason: String,
    },

    // ── Hot-reload ──
    UpgradeDetected {
        old_hash: String,
        new_hash: String,
    },
    UpgradeCompleted {
        new_hash: String,
    },
    RollbackCompleted {
        rolled_back_hash: String,
        restored_hash: String,
    },
    /// Emitted when a worker exits cleanly due to detecting a stale binary.
    /// This signals the supervisor to relaunch with the new binary.
    BinaryFreshnessExit {
        /// Hash of the current (stale) binary.
        old_hash: String,
        /// Hash of the new binary on disk.
        new_hash: String,
        /// Whether the current binary was deleted/unlinked.
        was_deleted: bool,
    },

    // ── Configuration reload ──
    /// A change to the resolved configuration was detected.
    ///
    /// This event deliberately carries no configuration content.
    ConfigReloadDetected,
    /// A valid configuration change was applied at the cycle boundary.
    ConfigReloadApplied {
        /// Dot-separated key paths that changed. Values are deliberately omitted.
        changed_keys: Vec<String>,
    },
    /// A candidate configuration failed validation and was not applied.
    ConfigReloadRejected {
        /// Secret-free validation diagnostics. Raw configuration values and
        /// resolved header values must never be included.
        validation_errors: Vec<String>,
    },
    /// Configuration changes were detected that require a process restart.
    ConfigReloadRestartRequired {
        /// Dot-separated key paths that cannot be applied live. Values are
        /// deliberately omitted.
        keys: Vec<String>,
    },

    // ── Upgrade checks ──
    /// Emitted when an upgrade check begins
    UpgradeCheckStarted {
        /// Source of the check (e.g., "cli", "worker", "download_to_testing")
        source: String,
    },
    /// Emitted when an upgrade check completes successfully
    UpgradeCheckCompleted {
        /// Source of the check
        source: String,
        /// Current version
        current_version: String,
        /// Latest available version
        latest_version: String,
        /// Whether an update is available
        update_available: bool,
        /// Whether release notes were included
        has_release_notes: bool,
    },
    /// Emitted when an upgrade check fails
    UpgradeCheckFailed {
        /// Source of the check
        source: String,
        /// Error message describing what went wrong
        error_message: String,
        /// Error type/category (e.g., "network", "parse", "api")
        error_type: String,
    },

    // ── Canary testing ──
    CanaryStarted {
        suite: String,
    },
    CanarySuiteCompleted {
        suite: String,
        passed: u32,
        failed: u32,
    },
    /// Fleet metric: beads created divided by beads closed per day.
    ///
    /// Emits per-workspace and fleet-wide ratios. Tracking this over time
    /// indicates whether backlog is growing (ratio > 1.0) or shrinking (ratio < 1.0).
    GenerationRatio {
        /// Date (YYYY-MM-DD) for which this ratio is computed.
        date: String,
        /// Workspace name (empty string for fleet-wide metric).
        workspace: String,
        /// Number of beads created on this date.
        created: u64,
        /// Number of beads closed on this date.
        closed: u64,
        /// Computed ratio (created / closed), or 0 if closed == 0.
        ratio: f64,
    },
    CanaryPromoted {
        hash: String,
    },
    CanaryRejected {
        reason: String,
    },

    // ── Spawn-path binary integrity ──
    /// The spawn-path binary was modified in place without re-exec.
    SpawnPathModifiedInPlace {
        /// Path to the modified binary.
        path: String,
        /// Original binary metadata before modification.
        old_metadata: serde_json::Value,
        /// New binary metadata after modification.
        new_metadata: serde_json::Value,
        /// Type of modification.
        modification_type: String,
        /// Human-readable description.
        description: String,
    },

    // ── Cargo testing ──
    /// A test command is about to be spawned.
    TestExecutionStarted {
        /// ISO 8601 UTC timestamp captured before the spawn attempt.
        start_timestamp: String,
    },
    CargoTestStarted {
        test_name: String,
    },
    CargoTestCompleted {
        test_name: String,
        exit_code: Option<i32>,
        duration_ms: u64,
        timed_out: bool,
        stdout_len: usize,
        stderr_len: usize,
    },

    // ── Output transform ──
    OutputTransformSpawned {
        bead_id: BeadId,
        transform_cmd: String,
        log_path: String,
    },
    OutputTransformExited {
        bead_id: BeadId,
        exit_code: i32,
    },
    OutputTransformSkipped {
        bead_id: BeadId,
        reason: String,
    },

    // ── Transform lifecycle ──
    TransformStarted {
        bead_id: BeadId,
        transform_binary: String,
        agent: String,
    },
    TransformCompleted {
        bead_id: BeadId,
        events_written: u64,
        duration_ms: u64,
    },
    TransformFailed {
        bead_id: BeadId,
        error: String,
        exit_code: i32,
    },
    TransformSkipped {
        bead_id: BeadId,
        reason: String,
    },

    // ── Supervisor ──
    SupervisorStarted {
        max_workers: u32,
        workspace: String,
    },
    SupervisorSpawnDecision {
        to_spawn: u32,
        ready_beads: u32,
        max_workers: u32,
    },
    SupervisorSpawnFailed {
        error: String,
    },
    SupervisorBackoff {
        backoff_secs: u64,
        consecutive_failures: u32,
    },
    SupervisorSummary {
        polls: u64,
        spawned: u64,
        total_workers: u32,
        ready_beads: u32,
    },
    SupervisorStopped {
        reason: String,
    },
    SupervisorWorkerSpawned {
        ready_count: usize,
        total_spawned: u32,
    },
    SupervisorIdleCycle {
        consecutive_empty: u32,
        fleet_idle: String,
    },
    SupervisorBinaryResolved {
        worker_binary: String,
        source: String,
    },
    /// Emitted when the supervisor detects a new worker binary
    SupervisorBinaryRotationDetected {
        /// Path to the old binary
        old_binary: String,
        /// Path to the new binary
        new_binary: String,
        /// Hash of the old binary
        old_hash: String,
        /// Hash of the new binary
        new_hash: String,
    },
    /// Emitted when the supervisor begins draining workers for binary rotation
    SupervisorWorkerDrainStarted {
        /// Number of workers being drained
        active_workers: u32,
        /// Timeout for graceful drain
        drain_timeout_secs: u64,
    },
    /// Emitted when worker drain completes successfully
    SupervisorWorkerDrainCompleted {
        /// Number of workers that were drained
        workers_drained: u32,
        /// Time taken for drain to complete
        duration_secs: u64,
    },
    /// Emitted when the supervisor relaunches workers with a new binary
    SupervisorWorkerRelaunched {
        /// Number of workers relaunched
        workers_count: u32,
        /// Path to the new binary
        new_binary: String,
    },
    /// Emitted when the supervisor detects starvation: no ready beads but open beads exist
    SupervisorStarvationDetected {
        /// Total number of open beads across all workspaces
        open_beads_count: usize,
        /// Number of ready beads (should be 0 when this event is emitted)
        ready_beads_count: usize,
        /// Detailed snapshot of all open beads with their state
        open_beads_snapshot: Vec<OpenBeadSnapshot>,
        /// Active worker constraints
        worker_constraints: WorkerConstraintsSnapshot,
        /// Timestamp of detection (ISO 8601)
        detected_at: String,
        /// Fleet state at detection time
        fleet_state: FleetStateSnapshot,
    },

    // ── Explore strand telemetry ──
    ExploreScanSummary {
        workspaces_visited: Vec<String>,
        workspaces_with_candidates: Vec<String>,
        total_candidates: usize,
        exclusion_reasons: Vec<String>,
        duration_ms: u64,
        /// Timestamp when scan started (ISO 8601)
        scan_start_at: String,
    },
    /// Duration of one workspace's portion of an Explore evaluation.
    ExploreWorkspaceTiming {
        workspace: String,
        phase: String,
        outcome: String,
        duration_ms: u64,
    },
    ExploreStarvationAlarm {
        minutes_without_claim: u64,
        threshold_minutes: u64,
        ready_beads_count: usize,
        workspaces_with_ready: Vec<String>,
    },
    /// Workspace quarantined by Explore discovery after failing health
    /// validation. The workspace is excluded from fleet counts and scanning
    /// until it validates healthy again; this event is the operator's signal
    /// to repair or remove it.
    ExploreWorkspaceQuarantined {
        /// Workspace path that failed validation.
        workspace: String,
        /// Machine-readable quarantine reason.
        reason: String,
        /// Human-readable explanation of what failed and why.
        explanation: String,
        /// For duplicate repositories: the canonical path that stays in
        /// rotation, so the stale checkout can be identified and removed.
        canonical_path: Option<String>,
        /// How many consecutive validations have failed for this workspace.
        consecutive_failures: u32,
    },

    // ── Internal ──
    SinkError {
        message: String,
    },
    OtlpDropped {
        signal: String,
        dropped_count: u64,
        queue_full: bool,
    },
    OtlpShutdownTimeout {
        flushed_batches: u64,
        remaining_batches: u64,
    },

    // ── Structured logging ──
    Log {
        /// Phase identifier (e.g., "dispatch", "claim", "outcome")
        phase: String,
        /// Structured context data as JSON value
        context: serde_json::Value,
        /// Log level (e.g., "info", "warn", "error", "debug")
        level: String,
        /// Optional bead context when relevant
        bead_id: Option<BeadId>,
    },
}

/// The five terminal classifications of a selection cycle.
///
/// Emitted as `cycle.outcome` with this value as the label so that selected
/// work, generated work, creator failure, idle, and genuine starvation are
/// all slices of one comparable metric instead of five unrelated counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleOutcome {
    /// A strand selected an existing eligible bead; no generation happened.
    Selected,
    /// A generator created real work and the waterfall restarted to claim it.
    Generated,
    /// A strand completed external work without selecting a local bead.
    WorkPerformed,
    /// A generator failed recoverably and the cycle fell through.
    CreatorFailed,
    /// Every strand ran, nothing was selected or generated, and no store
    /// defect was found — the worker is idle against a genuinely empty or
    /// ineligible frontier.
    TerminalIdle,
    /// Open work exists but is invisible to every filter. This is the
    /// starvation verdict, distinct from a genuinely empty frontier.
    TerminalStarvation,
}

impl CycleOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            CycleOutcome::Selected => "selected",
            CycleOutcome::Generated => "generated",
            CycleOutcome::WorkPerformed => "work_performed",
            CycleOutcome::CreatorFailed => "creator_failed",
            CycleOutcome::TerminalIdle => "terminal_idle",
            CycleOutcome::TerminalStarvation => "terminal_starvation",
        }
    }
}

impl EventKind {
    /// Return the dotted event type string.
    pub fn event_type(&self) -> &'static str {
        match self {
            EventKind::WorkerBooting { .. } => "worker.booting",
            EventKind::WorkerStarted { .. } => "worker.started",
            EventKind::WorkerStopped { .. } => "worker.stopped",
            EventKind::WorkerErrored { .. } => "worker.errored",
            EventKind::WorkerExhausted { .. } => "worker.exhausted",
            EventKind::WorkerIdle { .. } => "worker.idle",
            EventKind::WorkerFoundButExcluded { .. } => "worker.found_but_excluded",
            EventKind::IdleSleepCompleted { .. } => "worker.idle_sleep_completed",
            EventKind::IdleSleepEntered { .. } => "worker.idle_sleep_entered",
            EventKind::EventDrivenWakeup { .. } => "worker.event_driven_wakeup",
            EventKind::StateTransition { .. } => "worker.state_transition",
            EventKind::InitStepStarted { .. } => "init.step.started",
            EventKind::InitStepCompleted { .. } => "init.step.completed",
            EventKind::WorkerBootTimeout { .. } => "worker.boot.timeout",
            EventKind::GatePathMissing { .. } => "gate.command_missing",
            EventKind::GateNoVerifier { .. } => "gate.no_verifier",
            EventKind::WorkerLaunchDeferred { .. } => "worker.launch.deferred",
            EventKind::WorkerAdmissionBlocked { .. } => "worker.admission_blocked",
            EventKind::WorkerAdmissionRestored { .. } => "worker.admission_restored",
            EventKind::ConfigWarning { .. } => "config.warning",
            EventKind::StrandEvaluated { .. } => "strand.evaluated",
            EventKind::StrandSkipped { .. } => "strand.skipped",
            EventKind::WorkspaceAtCapacity { .. } => "strand.workspace_at_capacity",
            EventKind::GenerationGateEvaluated { .. } => "generation.gate_evaluated",
            EventKind::GenerationWorkCreated { .. } => "generation.work_created",
            EventKind::GenerationCreatorFailed { .. } => "generation.creator_failed",
            EventKind::GenerationCandidateDropped { .. } => "generation.candidate_dropped",
            EventKind::CycleOutcome { .. } => "cycle.outcome",
            EventKind::ResolveEvaluated { .. } => "strand.resolve.evaluated",
            EventKind::ResolutionApplied { .. } => "bead.resolution.applied",
            EventKind::ResolutionFailed { .. } => "bead.resolution.failed",
            EventKind::BeadStoreError { .. } => "bead_store.error",
            EventKind::QueueEmpty => "worker.queue_empty",
            EventKind::PluckStarvationDetected { .. } => "strand.pluck.starvation_detected",
            EventKind::PluckNoCandidate { .. } => "strand.pluck.no_candidate",
            EventKind::PluckLaneEmpty { .. } => "strand.pluck.lane_empty",
            EventKind::PluckBypassActivated { .. } => "strand.pluck.bypass_activated",
            EventKind::KnotStarvationDetected { .. } => "strand.knot.starvation_detected",
            EventKind::AuditFinding { .. } => "audit.finding",
            EventKind::AuditCompleted { .. } => "audit.completed",
            EventKind::PluckOrderingDegraded { .. } => "strand.pluck.ordering_degraded",
            EventKind::FileContentionCoverage { .. } => "file_contention.coverage",
            EventKind::FileContentionReleased { .. } => "file_contention.released",
            EventKind::MendCycleBroken { .. } => "mend.cycle_broken",
            EventKind::AuditBeadClosedAsVerification { .. } => "audit.bead_closed_as_verification",
            EventKind::AuditBeadDeferredOverBudget { .. } => "audit.bead_deferred_over_budget",
            EventKind::AlertDeduplicated { .. } => "alert.deduplicated",
            EventKind::ClaimAttempt { .. } => "bead.claim.attempted",
            EventKind::ClaimSuccess { .. } => "bead.claim.succeeded",
            EventKind::ClaimRaceLost { .. } => "bead.claim.race_lost",
            EventKind::ClaimRaceLostSkipped { .. } => "bead.claim.race_lost_skipped",
            EventKind::ClaimFailed { .. } => "bead.claim.failed",
            EventKind::ClaimBlockedCircuitOpen { .. } => "bead.claim.circuit_open",
            EventKind::StrandCircuitOpen { .. } => "strand.circuit_open",
            EventKind::ClaimErrorThreshold { .. } => "bead.claim.error_threshold",
            EventKind::ClaimVerifyStarted { .. } => "bead.claim.verify_started",
            EventKind::ClaimVerifySuccess { .. } => "bead.claim.verify_success",
            EventKind::ClaimVerifyFailed { .. } => "bead.claim.verify_failed",
            EventKind::ClaimRecheckSucceeded { .. } => "bead.claim.recheck_succeeded",
            EventKind::ClaimRecheckFailed { .. } => "bead.claim.recheck_failed",
            EventKind::ClaimVerificationBlocked { .. } => "bead.claim.verification_blocked",
            EventKind::ClaimVerificationPassed { .. } => "bead.claim.verification_passed",
            EventKind::ClaimVerifyError { .. } => "bead.claim.verify_error",
            EventKind::ClaimCleanupSkipped { .. } => "bead.claim.cleanup_skipped",
            EventKind::VersionVerifyStarted { .. } => "version.verify.started",
            EventKind::VersionVerifySuccess { .. } => "version.verify.success",
            EventKind::VersionVerifyFailed { .. } => "version.verify.failed",
            EventKind::BeadReleased { .. } => "bead.released",
            EventKind::BeadReleaseFailed { .. } => "bead.release.failed",
            EventKind::BeadCompleted { .. } => "bead.completed",
            EventKind::BeadOrphaned { .. } => "bead.orphaned",
            EventKind::BeadQuarantined { .. } => "bead.quarantined",
            EventKind::QuarantineMigrated { .. } => "bead.quarantine_migrated",
            EventKind::QuarantineExpired { .. } => "bead.quarantine_expired",
            EventKind::BeadEscalated { .. } => "bead.escalated",
            EventKind::HumanRung { .. } => "bead.human_rung",
            EventKind::FalseCloseDetected { .. } => "bead.false_close_detected",
            EventKind::DispatchStarted { .. } => "agent.dispatched",
            EventKind::DispatchCompleted { .. } => "agent.completed",
            EventKind::AgentTimeout { .. } => "agent.timeout",
            EventKind::RoutingDecision { .. } => "agent.routing_decision",
            EventKind::RoutingFailed { .. } => "agent.routing_failed",
            EventKind::BuildTimeout { .. } => "build.timeout",
            EventKind::BuildHeartbeat { .. } => "build.heartbeat",
            EventKind::OutcomeClassified { .. } => "outcome.classified",
            EventKind::OutcomeHandled { .. } => "outcome.handled",
            EventKind::AttemptResolved(..) => "attempt.resolved",
            EventKind::AttemptOverridden { .. } => "attempt.overridden",
            EventKind::AttemptSpooled { .. } => "attempt.spooled",
            EventKind::AttemptArchiveFailed { .. } => "attempt.archive_failed",
            EventKind::ProviderModelSubstituted { .. } => "provider.model_substituted",
            EventKind::WorkerHandlingTimeout { .. } => "worker.handling.timeout",
            EventKind::HeartbeatEmitted { .. } => "heartbeat.emitted",
            EventKind::StuckDetected { .. } => "peer.stale",
            EventKind::StuckReleased { .. } => "peer.crashed",
            EventKind::HealthCheck { .. } => "health.check",
            EventKind::FleetCpuSaturated { .. } => "fleet.cpu_saturated",
            EventKind::FleetMemoryLow { .. } => "fleet.memory_low",
            EventKind::MendOrphanedLockRemoved { .. } => "mend.orphaned_lock_removed",
            EventKind::MendDependencyCleaned { .. } => "mend.dependency_cleaned",
            EventKind::MendDbRepaired { .. } => "mend.db_repaired",
            EventKind::MendDbRebuilt => "mend.db_rebuilt",
            EventKind::MendCycleSummary { .. } => "mend.cycle_summary",
            EventKind::MendTraceCleanup { .. } => "mend.trace_cleanup",
            EventKind::MendLearningCleanup { .. } => "mend.learning_cleanup",
            EventKind::MendIdleWorkerFlagged { .. } => "mend.idle_worker_flagged",
            EventKind::MendWorkerDeregistered { .. } => "mend.worker_deregistered",
            EventKind::MendOrphanedHeartbeatRemoved { .. } => "mend.orphaned_heartbeat_removed",
            EventKind::MendDependencyRemoved { .. } => "mend.dependency_removed",
            EventKind::MendBeadReleaseFailed { .. } => "mend.bead_release_failed",
            EventKind::MendClaimOwnershipUnknown { .. } => "mend.claim_ownership_unknown",
            EventKind::MendClaimIdentityVerdict { .. } => "mend.claim_identity_verdict",
            EventKind::MendDependencyCleanupFailed { .. } => "mend.dependency_cleanup_failed",
            EventKind::MendLockRemoveFailed { .. } => "mend.lock_remove_failed",
            EventKind::MendRateLimitCleaned { .. } => "mend.rate_limit_cleaned",
            EventKind::MendRateLimitProviderRemoved { .. } => "mend.rate_limit_provider_removed",
            EventKind::MendRateLimitProviderReset { .. } => "mend.rate_limit_provider_reset",
            EventKind::MendZeroActivityLogCleaned { .. } => "mend.zero_activity_log_cleaned",
            EventKind::MendStaleAssigneeCleared { .. } => "mend.stale_assignee_cleared",
            EventKind::MendAssigneeClearFailed { .. } => "mend.assignee_clear_failed",
            EventKind::MendTriageOrphanClosed { .. } => "mend.triage.orphan_closed",
            EventKind::MendTriageStaleDeferred { .. } => "mend.triage.stale_deferred",
            EventKind::MendTriageStaleReport { .. } => "mend.triage.stale_report",
            EventKind::EffortRecorded { .. } => "effort.recorded",
            EventKind::BudgetWarning { .. } => "budget.warning",
            EventKind::BudgetStop { .. } => "budget.stop",
            EventKind::RateLimitWait { .. } => "rate_limit.wait",
            EventKind::RateLimitAllowed { .. } => "rate_limit.allowed",
            EventKind::MitosisEvaluated { .. } => "bead.mitosis.evaluated",
            EventKind::MitosisSplit { .. } => "bead.mitosis.split",
            EventKind::MitosisSkipped { .. } => "bead.mitosis.skipped",
            EventKind::MitosisChildCountWarning { .. } => "bead.mitosis.child_count_warning",
            EventKind::MitosisOutOfScope { .. } => "bead.mitosis.out_of_scope",
            EventKind::SplitParentReconciled { .. } => "bead.split.parent_reconciled",
            EventKind::SplitSkipped { .. } => "bead.split.skipped",
            EventKind::VerificationFailed { .. } => "verification.failed",
            EventKind::VerificationPassed { .. } => "verification.passed",
            EventKind::GateExecutionError { .. } => "gate.execution_error",
            EventKind::WorkspaceGateDegraded { .. } => "workspace.gate_degraded",
            EventKind::WorkspaceGateRestored { .. } => "workspace.gate_restored",
            EventKind::ProviderDegraded { .. } => "provider.degraded",
            EventKind::ProviderRestored { .. } => "provider.restored",
            EventKind::PromptMemoryRetrieved { .. } => "prompt.memory_retrieved",
            EventKind::EvidenceRoutingDecision { .. } => "agent.evidence_routing",
            EventKind::WorkspaceAdapterEvidencePoor { .. } => "workspace.adapter_evidence_poor",
            EventKind::ExperimentStopped { .. } => "experiment.stopped",
            EventKind::UnravelAnalyzed { .. } => "bead.unravel.analyzed",
            EventKind::UnravelSkipped { .. } => "bead.unravel.skipped",
            EventKind::ReflectStarted { .. } => "reflect.started",
            EventKind::ReflectConsolidated { .. } => "reflect.consolidated",
            EventKind::ReflectSkipped { .. } => "reflect.skipped",
            EventKind::ReflectTranscriptsRead { .. } => "reflect.transcripts_read",
            EventKind::ReflectDriftDetected { .. } => "reflect.drift_detected",
            EventKind::ReflectDriftPromoted { .. } => "reflect.drift_promoted",
            EventKind::ReflectDecisionExtracted { .. } => "reflect.decision_extracted",
            EventKind::ReflectAdrCreated { .. } => "reflect.adr_created",
            EventKind::ReflectLearningPromoted { .. } => "reflect.learning_promoted",
            EventKind::ReflectLearningDeduplicated { .. } => "reflect.learning_deduplicated",
            EventKind::ReflectClaudeMdWritten { .. } => "reflect.claudemd_written",
            EventKind::DriftDetectionStarted { .. } => "drift.started",
            EventKind::DriftDetectionCompleted { .. } => "drift.completed",
            EventKind::DriftDetectionSkipped { .. } => "drift.skipped",
            EventKind::DriftReportWritten { .. } => "drift.report_written",
            EventKind::DecisionDetectionStarted { .. } => "decision.started",
            EventKind::DecisionDetectionCompleted { .. } => "decision.completed",
            EventKind::DecisionDetectionSkipped { .. } => "decision.skipped",
            EventKind::PulseScannerStarted { .. } => "pulse.scanner_started",
            EventKind::PulseScannerCompleted { .. } => "pulse.scanner_completed",
            EventKind::PulseScannerFailed { .. } => "pulse.scanner_failed",
            EventKind::PulseBeadCreated { .. } => "pulse.bead_created",
            EventKind::PulseSkipped { .. } => "pulse.skipped",
            EventKind::UpgradeDetected { .. } => "worker.upgrade.detected",
            EventKind::UpgradeCompleted { .. } => "worker.upgrade.completed",
            EventKind::RollbackCompleted { .. } => "rollback.completed",
            EventKind::BinaryFreshnessExit { .. } => "worker.binary_freshness_exit",
            EventKind::ConfigReloadDetected => "config.reload.detected",
            EventKind::ConfigReloadApplied { .. } => "config.reload.applied",
            EventKind::ConfigReloadRejected { .. } => "config.reload.rejected",
            EventKind::ConfigReloadRestartRequired { .. } => "config.reload.restart_required",
            EventKind::UpgradeCheckStarted { .. } => "upgrade_check.started",
            EventKind::UpgradeCheckCompleted { .. } => "upgrade_check.completed",
            EventKind::UpgradeCheckFailed { .. } => "upgrade_check.failed",
            EventKind::CanaryStarted { .. } => "canary.started",
            EventKind::CanarySuiteCompleted { .. } => "canary.suite_completed",
            EventKind::CanaryPromoted { .. } => "canary.promoted",
            EventKind::CanaryRejected { .. } => "canary.rejected",
            EventKind::GenerationRatio { .. } => "generation_ratio",
            EventKind::SpawnPathModifiedInPlace { .. } => "spawn_path.modified_in_place",
            EventKind::TestExecutionStarted { .. } => "test_execution.started",
            EventKind::CargoTestStarted { .. } => "cargo_test.started",
            EventKind::CargoTestCompleted { .. } => "cargo_test.completed",
            EventKind::OutputTransformSpawned { .. } => "agent.transform.spawned",
            EventKind::OutputTransformExited { .. } => "agent.transform.exited",
            EventKind::OutputTransformSkipped { .. } => "agent.transform.skipped",
            EventKind::TransformStarted { .. } => "transform.started",
            EventKind::TransformCompleted { .. } => "transform.completed",
            EventKind::TransformFailed { .. } => "transform.failed",
            EventKind::TransformSkipped { .. } => "transform.skipped",
            EventKind::SupervisorStarted { .. } => "supervisor.started",
            EventKind::SupervisorSpawnDecision { .. } => "supervisor.spawn_decision",
            EventKind::SupervisorSpawnFailed { .. } => "supervisor.spawn_failed",
            EventKind::SupervisorBackoff { .. } => "supervisor.backoff",
            EventKind::SupervisorSummary { .. } => "supervisor.summary",
            EventKind::SupervisorStopped { .. } => "supervisor.stopped",
            EventKind::SupervisorWorkerSpawned { .. } => "supervisor.worker_spawned",
            EventKind::SupervisorIdleCycle { .. } => "supervisor.idle_cycle",
            EventKind::SupervisorBinaryResolved { .. } => "supervisor.binary_resolved",
            EventKind::SupervisorBinaryRotationDetected { .. } => {
                "supervisor.binary_rotation_detected"
            }
            EventKind::SupervisorWorkerDrainStarted { .. } => "supervisor.worker_drain_started",
            EventKind::SupervisorWorkerDrainCompleted { .. } => "supervisor.worker_drain_completed",
            EventKind::SupervisorWorkerRelaunched { .. } => "supervisor.worker_relaunched",
            EventKind::SupervisorStarvationDetected { .. } => "supervisor.starvation_detected",
            EventKind::ExploreScanSummary { .. } => "explore.scan_summary",
            EventKind::ExploreWorkspaceTiming { .. } => "explore.workspace_timing",
            EventKind::ExploreStarvationAlarm { .. } => "explore.starvation_alarm",
            EventKind::ExploreWorkspaceQuarantined { .. } => "explore.workspace_quarantined",
            EventKind::SinkError { .. } => "telemetry.sink_error",
            EventKind::OtlpDropped { .. } => "telemetry.otlp.dropped",
            EventKind::OtlpShutdownTimeout { .. } => "telemetry.otlp.shutdown_timeout",
            EventKind::Log { .. } => "log.entry",
        }
    }

    /// Extract bead_id context from this event (if any).
    pub fn bead_id(&self) -> Option<BeadId> {
        match self {
            EventKind::ClaimAttempt { bead_id, .. }
            | EventKind::ClaimBlockedCircuitOpen { bead_id, .. }
            | EventKind::ClaimSuccess { bead_id, .. }
            | EventKind::ClaimRaceLost { bead_id }
            | EventKind::ClaimFailed { bead_id, .. }
            | EventKind::ClaimErrorThreshold { bead_id, .. }
            | EventKind::ClaimVerifyStarted { bead_id, .. }
            | EventKind::ClaimVerifySuccess { bead_id, .. }
            | EventKind::ClaimVerifyFailed { bead_id, .. }
            | EventKind::ClaimRecheckSucceeded { bead_id, .. }
            | EventKind::ClaimRecheckFailed { bead_id, .. }
            | EventKind::ClaimVerificationBlocked { bead_id, .. }
            | EventKind::ClaimVerificationPassed { bead_id, .. }
            | EventKind::ClaimVerifyError { bead_id, .. }
            | EventKind::ClaimCleanupSkipped { bead_id, .. }
            | EventKind::BeadReleased { bead_id, .. }
            | EventKind::BeadReleaseFailed { bead_id, .. }
            | EventKind::BeadCompleted { bead_id, .. }
            | EventKind::BeadOrphaned { bead_id }
            | EventKind::BeadQuarantined { bead_id, .. }
            | EventKind::QuarantineMigrated { bead_id, .. }
            | EventKind::BeadEscalated { bead_id, .. }
            | EventKind::HumanRung { bead_id, .. }
            | EventKind::FalseCloseDetected { bead_id, .. }
            | EventKind::DispatchStarted { bead_id, .. }
            | EventKind::DispatchCompleted { bead_id, .. }
            | EventKind::RoutingDecision { bead_id, .. }
            | EventKind::RoutingFailed { bead_id, .. }
            | EventKind::BuildTimeout { bead_id, .. }
            | EventKind::BuildHeartbeat { bead_id, .. }
            | EventKind::OutcomeClassified { bead_id, .. }
            | EventKind::OutcomeHandled { bead_id, .. }
            | EventKind::WorkerHandlingTimeout { bead_id, .. }
            | EventKind::ResolveEvaluated { bead_id, .. }
            | EventKind::ResolutionApplied { bead_id, .. }
            | EventKind::ResolutionFailed { bead_id, .. }
            | EventKind::StuckDetected { bead_id, .. }
            | EventKind::StuckReleased { bead_id, .. }
            | EventKind::MendDependencyCleaned { bead_id, .. }
            | EventKind::MendDependencyRemoved { bead_id, .. }
            | EventKind::MendClaimOwnershipUnknown { bead_id, .. }
            | EventKind::MendClaimIdentityVerdict { bead_id, .. }
            | EventKind::EffortRecorded { bead_id, .. }
            | EventKind::MitosisEvaluated { bead_id, .. }
            | EventKind::VerificationFailed { bead_id, .. }
            | EventKind::VerificationPassed { bead_id, .. }
            | EventKind::GateExecutionError { bead_id, .. }
            | EventKind::WorkspaceGateDegraded { bead_id, .. }
            | EventKind::WorkspaceGateRestored { bead_id, .. }
            | EventKind::ProviderDegraded { bead_id, .. }
            | EventKind::ProviderRestored { bead_id, .. }
            | EventKind::PromptMemoryRetrieved { bead_id, .. }
            | EventKind::EvidenceRoutingDecision { bead_id, .. }
            | EventKind::UnravelAnalyzed { bead_id, .. }
            | EventKind::UnravelSkipped { bead_id, .. }
            | EventKind::OutputTransformSpawned { bead_id, .. }
            | EventKind::OutputTransformExited { bead_id, .. }
            | EventKind::OutputTransformSkipped { bead_id, .. }
            | EventKind::TransformStarted { bead_id, .. }
            | EventKind::TransformCompleted { bead_id, .. }
            | EventKind::TransformFailed { bead_id, .. }
            | EventKind::TransformSkipped { bead_id, .. }
            | EventKind::ReflectDecisionExtracted { bead_id, .. }
            | EventKind::ReflectAdrCreated { bead_id, .. }
            | EventKind::SplitSkipped { bead_id, .. }
            | EventKind::AgentTimeout { bead_id, .. }
            | EventKind::AuditBeadClosedAsVerification { bead_id, .. }
            | EventKind::AuditBeadDeferredOverBudget { bead_id, .. } => Some(bead_id.clone()),
            EventKind::MitosisSplit { parent_id, .. }
            | EventKind::MitosisSkipped { parent_id, .. }
            | EventKind::MitosisChildCountWarning { parent_id, .. }
            | EventKind::SplitParentReconciled { parent_id, .. } => Some(parent_id.clone()),
            EventKind::MitosisOutOfScope { bead_id } => Some(bead_id.clone()),
            EventKind::HeartbeatEmitted { bead_id, .. } => bead_id.clone(),
            EventKind::StrandCircuitOpen { .. } => None,
            EventKind::BeadStoreError { .. }
            | EventKind::WorkerBooting { .. }
            | EventKind::WorkerStarted { .. }
            | EventKind::WorkerStopped { .. }
            | EventKind::WorkerErrored { .. }
            | EventKind::WorkerExhausted { .. }
            | EventKind::WorkerFoundButExcluded { .. }
            | EventKind::WorkerIdle { .. }
            | EventKind::EventDrivenWakeup { .. }
            | EventKind::IdleSleepCompleted { .. }
            | EventKind::IdleSleepEntered { .. }
            | EventKind::StateTransition { .. }
            | EventKind::InitStepStarted { .. }
            | EventKind::InitStepCompleted { .. }
            | EventKind::WorkerBootTimeout { .. }
            | EventKind::WorkerLaunchDeferred { .. }
            | EventKind::WorkerAdmissionBlocked { .. }
            | EventKind::WorkerAdmissionRestored { .. }
            | EventKind::ConfigWarning { .. }
            | EventKind::StrandEvaluated { .. }
            | EventKind::StrandSkipped { .. }
            | EventKind::WorkspaceAtCapacity { .. }
            | EventKind::GenerationGateEvaluated { .. }
            | EventKind::GenerationWorkCreated { .. }
            | EventKind::GenerationCreatorFailed { .. }
            | EventKind::GenerationCandidateDropped { .. }
            | EventKind::CycleOutcome { .. }
            | EventKind::QueueEmpty
            | EventKind::PluckStarvationDetected { .. }
            | EventKind::PluckNoCandidate { .. }
            | EventKind::PluckLaneEmpty { .. }
            | EventKind::PluckBypassActivated { .. }
            | EventKind::KnotStarvationDetected { .. }
            | EventKind::AuditFinding { .. }
            | EventKind::AuditCompleted { .. }
            | EventKind::AlertDeduplicated { .. }
            | EventKind::GatePathMissing { .. }
            | EventKind::GateNoVerifier { .. }
            | EventKind::HealthCheck { .. }
            | EventKind::FleetCpuSaturated { .. }
            | EventKind::FleetMemoryLow { .. }
            | EventKind::MendOrphanedLockRemoved { .. }
            | EventKind::MendDbRepaired { .. }
            | EventKind::MendDbRebuilt
            | EventKind::MendCycleSummary { .. }
            | EventKind::MendIdleWorkerFlagged { .. }
            | EventKind::MendWorkerDeregistered { .. }
            | EventKind::MendOrphanedHeartbeatRemoved { .. }
            | EventKind::MendBeadReleaseFailed { .. }
            | EventKind::MendDependencyCleanupFailed { .. }
            | EventKind::MendLockRemoveFailed { .. }
            | EventKind::MendRateLimitCleaned { .. }
            | EventKind::MendRateLimitProviderRemoved { .. }
            | EventKind::MendRateLimitProviderReset { .. }
            | EventKind::MendZeroActivityLogCleaned { .. }
            | EventKind::MendStaleAssigneeCleared { .. }
            | EventKind::MendAssigneeClearFailed { .. }
            | EventKind::MendTriageOrphanClosed { .. }
            | EventKind::MendTriageStaleDeferred { .. }
            | EventKind::MendTriageStaleReport { .. }
            | EventKind::MendTraceCleanup { .. }
            | EventKind::MendLearningCleanup { .. }
            | EventKind::BudgetWarning { .. }
            | EventKind::BudgetStop { .. }
            | EventKind::RateLimitWait { .. }
            | EventKind::RateLimitAllowed { .. }
            | EventKind::ReflectStarted { .. }
            | EventKind::ReflectConsolidated { .. }
            | EventKind::ReflectSkipped { .. }
            | EventKind::ReflectTranscriptsRead { .. }
            | EventKind::ReflectDriftDetected { .. }
            | EventKind::ReflectDriftPromoted { .. }
            | EventKind::ReflectLearningPromoted { .. }
            | EventKind::ReflectLearningDeduplicated { .. }
            | EventKind::ReflectClaudeMdWritten { .. }
            | EventKind::PulseScannerStarted { .. }
            | EventKind::PulseScannerCompleted { .. }
            | EventKind::PulseScannerFailed { .. }
            | EventKind::PulseSkipped { .. }
            | EventKind::UpgradeDetected { .. }
            | EventKind::UpgradeCompleted { .. }
            | EventKind::RollbackCompleted { .. }
            | EventKind::BinaryFreshnessExit { .. }
            | EventKind::ConfigReloadDetected
            | EventKind::ConfigReloadApplied { .. }
            | EventKind::ConfigReloadRejected { .. }
            | EventKind::ConfigReloadRestartRequired { .. }
            | EventKind::CanaryStarted { .. }
            | EventKind::CanarySuiteCompleted { .. }
            | EventKind::CanaryPromoted { .. }
            | EventKind::CanaryRejected { .. }
            | EventKind::GenerationRatio { .. }
            | EventKind::TestExecutionStarted { .. }
            | EventKind::CargoTestStarted { .. }
            | EventKind::CargoTestCompleted { .. }
            | EventKind::ClaimRaceLostSkipped { .. }
            | EventKind::SinkError { .. }
            | EventKind::OtlpDropped { .. }
            | EventKind::OtlpShutdownTimeout { .. }
            | EventKind::DriftDetectionStarted { .. }
            | EventKind::DriftDetectionCompleted { .. }
            | EventKind::DriftDetectionSkipped { .. }
            | EventKind::DriftReportWritten { .. }
            | EventKind::DecisionDetectionStarted { .. }
            | EventKind::DecisionDetectionCompleted { .. }
            | EventKind::DecisionDetectionSkipped { .. }
            | EventKind::SupervisorStarted { .. }
            | EventKind::SupervisorSpawnDecision { .. }
            | EventKind::SupervisorSpawnFailed { .. }
            | EventKind::SupervisorBackoff { .. }
            | EventKind::SupervisorSummary { .. }
            | EventKind::SupervisorStopped { .. }
            | EventKind::SupervisorWorkerSpawned { .. }
            | EventKind::SupervisorIdleCycle { .. }
            | EventKind::SupervisorBinaryResolved { .. }
            | EventKind::SupervisorBinaryRotationDetected { .. }
            | EventKind::SupervisorWorkerDrainStarted { .. }
            | EventKind::SupervisorWorkerDrainCompleted { .. }
            | EventKind::SupervisorWorkerRelaunched { .. }
            | EventKind::SupervisorStarvationDetected { .. } => None,
            EventKind::ExploreScanSummary { .. } => None,
            EventKind::ExploreWorkspaceTiming { .. } => None,
            EventKind::ExploreStarvationAlarm { .. } => None,
            EventKind::ExploreWorkspaceQuarantined { .. } => None,
            EventKind::SpawnPathModifiedInPlace { .. } => None,
            EventKind::VersionVerifyStarted { .. } => None,
            EventKind::VersionVerifySuccess { .. } => None,
            EventKind::VersionVerifyFailed { .. } => None,
            EventKind::PulseBeadCreated { bead_id, .. } => Some(bead_id.clone()),
            EventKind::Log { bead_id, .. } => bead_id.clone(),
            EventKind::UpgradeCheckStarted { .. } => None,
            EventKind::ExperimentStopped { .. } => None,
            EventKind::WorkspaceAdapterEvidencePoor { .. } => None,
            EventKind::UpgradeCheckCompleted { .. } => None,
            EventKind::UpgradeCheckFailed { .. } => None,
            EventKind::PluckOrderingDegraded { .. } => None,
            EventKind::FileContentionCoverage { bead_id, .. }
            | EventKind::FileContentionReleased { bead_id, .. } => Some(bead_id.clone()),
            EventKind::MendCycleBroken { .. } => None,
            EventKind::QuarantineExpired { bead_id } => Some(bead_id.clone()),
            EventKind::AttemptResolved(f) => Some(f.bead_id.clone()),
            EventKind::AttemptOverridden { .. } => None,
            EventKind::AttemptSpooled { .. } => None,
            EventKind::AttemptArchiveFailed { .. } => None,
            EventKind::ProviderModelSubstituted { .. } => None,
        }
    }

    /// Serialize event-specific payload to a JSON value.
    pub fn to_data(&self) -> serde_json::Value {
        match self {
            EventKind::WorkerBooting {
                worker_name,
                version,
            } => {
                serde_json::json!({ "worker_name": worker_name, "version": version })
            }
            EventKind::WorkerStarted {
                worker_name,
                version,
            } => {
                serde_json::json!({ "worker_name": worker_name, "version": version })
            }
            EventKind::WorkerStopped {
                reason,
                beads_processed,
                uptime_secs,
            } => {
                serde_json::json!({
                    "reason": reason,
                    "beads_processed": beads_processed,
                    "uptime_secs": uptime_secs,
                })
            }
            EventKind::WorkerErrored {
                error_type,
                error_message,
                beads_processed,
            } => {
                serde_json::json!({
                    "error_type": error_type,
                    "error_message": error_message,
                    "beads_processed": beads_processed,
                })
            }
            EventKind::WorkerExhausted {
                cycle_count,
                last_strand,
                waterfall_restarts,
                restart_triggers,
                strand_evaluations,
            } => {
                serde_json::json!({
                    "cycle_count": cycle_count,
                    "last_strand_evaluated": last_strand,
                    "waterfall_restarts": waterfall_restarts,
                    "restart_triggers": restart_triggers,
                    "strand_evaluations": strand_evaluations,
                })
            }
            EventKind::WorkerIdle { backoff_seconds } => {
                serde_json::json!({ "backoff_seconds": backoff_seconds })
            }
            EventKind::StateTransition {
                from,
                to,
                entered_at,
            } => {
                let mut data =
                    serde_json::json!({ "from": format!("{from}"), "to": format!("{to}") });
                if let Some(instant) = entered_at {
                    if let Some(obj) = data.as_object_mut() {
                        // Convert Instant to elapsed duration since it's not directly serializable
                        // Use elapsed time as a proxy for when the state was entered
                        obj.insert(
                            "entered_at_elapsed_ms".to_string(),
                            serde_json::json!(instant.elapsed().as_millis()),
                        );
                    }
                }
                data
            }
            EventKind::InitStepStarted { step } => {
                serde_json::json!({ "step": step })
            }
            EventKind::InitStepCompleted { step, duration_ms } => {
                serde_json::json!({ "step": step, "duration_ms": duration_ms })
            }
            EventKind::WorkerBootTimeout { elapsed_ms } => {
                serde_json::json!({ "elapsed_ms": elapsed_ms })
            }
            EventKind::GatePathMissing { count, paths } => {
                serde_json::json!({
                    "count": count,
                    "paths": paths
                })
            }
            EventKind::GateNoVerifier {
                workspace,
                reason,
                gates_source,
                command_gates_resolved,
            } => {
                serde_json::json!({
                    "workspace": workspace,
                    "reason": reason,
                    "gates_source": gates_source,
                    "command_gates_resolved": command_gates_resolved,
                })
            }
            EventKind::WorkerLaunchDeferred {
                deferred_count,
                total_wait_secs,
                reason,
            } => {
                serde_json::json!({
                    "deferred_count": deferred_count,
                    "total_wait_secs": total_wait_secs,
                    "reason": reason
                })
            }
            EventKind::WorkerAdmissionBlocked {
                resource,
                actual,
                threshold,
                reason,
                attempt,
                disposition,
            } => {
                serde_json::json!({
                    "resource": resource,
                    "actual": actual,
                    "threshold": threshold,
                    "reason": reason,
                    "attempt": attempt,
                    "disposition": disposition
                })
            }
            EventKind::WorkerAdmissionRestored {
                blocked_secs,
                attempts,
            } => {
                serde_json::json!({
                    "blocked_secs": blocked_secs,
                    "attempts": attempts
                })
            }
            EventKind::ConfigWarning {
                warning_type,
                message,
            } => {
                serde_json::json!({
                    "warning_type": warning_type,
                    "message": message
                })
            }
            EventKind::StrandEvaluated {
                strand_name,
                result,
                duration_ms,
            } => {
                serde_json::json!({
                    "strand_name": strand_name,
                    "result": result,
                    "duration_ms": duration_ms,
                })
            }
            EventKind::StrandSkipped {
                strand_name,
                reason,
            } => {
                serde_json::json!({ "strand_name": strand_name, "reason": reason })
            }
            EventKind::WorkspaceAtCapacity {
                workspace,
                max_workers,
                active_workers,
                excluded_elsewhere,
            } => serde_json::json!({
                "workspace": workspace,
                "max_workers": max_workers,
                "active_workers": active_workers,
                "excluded_elsewhere": excluded_elsewhere,
            }),
            EventKind::GenerationGateEvaluated {
                strand_name,
                workspace,
                reason,
                eligible_ready,
                low_water_reserve,
            } => serde_json::json!({
                "strand_name": strand_name,
                "workspace": workspace,
                "reason": reason,
                "eligible_ready": eligible_ready,
                "low_water_reserve": low_water_reserve,
            }),
            EventKind::GenerationWorkCreated {
                strand_name,
                workspace,
                detail,
            } => serde_json::json!({
                "strand_name": strand_name,
                "workspace": workspace,
                "detail": detail,
            }),
            EventKind::GenerationCreatorFailed {
                strand_name,
                workspace,
                error,
            } => serde_json::json!({
                "strand_name": strand_name,
                "workspace": workspace,
                "error": error,
            }),
            EventKind::GenerationCandidateDropped {
                strand_name,
                workspace,
                reason,
                title,
                matched_bead,
                similarity,
                detail,
            } => serde_json::json!({
                "strand_name": strand_name,
                "workspace": workspace,
                "reason": reason,
                "title": title,
                "matched_bead": matched_bead,
                "similarity": similarity,
                "detail": detail,
            }),
            EventKind::CycleOutcome {
                outcome,
                workspace,
                strand_name,
            } => serde_json::json!({
                "outcome": outcome.as_str(),
                "workspace": workspace,
                "strand_name": strand_name,
            }),
            EventKind::ResolveEvaluated {
                bead_id,
                decision,
                evidence,
                duration_ms,
            } => serde_json::json!({
                "bead_id": bead_id,
                "decision": decision,
                "evidence": evidence,
                "duration_ms": duration_ms,
            }),
            EventKind::ResolutionApplied {
                bead_id,
                decision,
                action,
                duration_ms,
            } => serde_json::json!({
                "bead_id": bead_id,
                "decision": decision,
                "action": action,
                "duration_ms": duration_ms,
            }),
            EventKind::ResolutionFailed {
                bead_id,
                reason,
                duration_ms,
            } => serde_json::json!({
                "bead_id": bead_id,
                "reason": reason,
                "duration_ms": duration_ms,
            }),
            EventKind::BeadStoreError {
                strand_name,
                operation,
                error_message,
                stderr,
                exit_code,
                workspace,
            } => {
                let mut data = serde_json::json!({
                    "strand_name": strand_name,
                    "operation": operation,
                    "error_message": error_message,
                    "stderr": stderr,
                    "exit_code": exit_code,
                });
                if let Some(ws) = workspace {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("workspace".to_string(), serde_json::json!(ws));
                    }
                }
                data
            }
            EventKind::QueueEmpty => serde_json::json!({}),
            EventKind::PluckStarvationDetected {
                workspace,
                open_count,
                excluded_count,
                candidate_exclusion_reasons,
            }
            | EventKind::PluckNoCandidate {
                workspace,
                open_count,
                excluded_count,
                candidate_exclusion_reasons,
            }
            | EventKind::KnotStarvationDetected {
                workspace,
                open_count,
                excluded_count,
                candidate_exclusion_reasons,
            } => {
                serde_json::json!({
                    "workspace": workspace,
                    "open_count": open_count,
                    "excluded_count": excluded_count,
                    "candidate_exclusion_reasons": candidate_exclusion_reasons,
                })
            }
            EventKind::PluckLaneEmpty {
                lane,
                workspace,
                fallback,
            } => {
                serde_json::json!({
                    "lane": lane,
                    "workspace": workspace,
                    "fallback": fallback,
                })
            }
            EventKind::AuditFinding {
                rule,
                severity,
                scope,
                subject,
                count,
            } => {
                serde_json::json!({
                    "rule": rule,
                    "severity": severity,
                    "scope": scope,
                    "subject": subject,
                    "count": count,
                })
            }
            EventKind::AuditCompleted {
                predicates_run,
                violation_findings,
                informational_findings,
                beads_filed,
                beads_noted,
                filing_errors,
                filing_blocked,
                exit_code,
            } => {
                serde_json::json!({
                    "predicates_run": predicates_run,
                    "violation_findings": violation_findings,
                    "informational_findings": informational_findings,
                    "beads_filed": beads_filed,
                    "beads_noted": beads_noted,
                    "filing_errors": filing_errors,
                    "filing_blocked": filing_blocked,
                    "exit_code": exit_code,
                })
            }
            EventKind::PluckBypassActivated {
                workspace,
                bead_id,
                bead_title,
                open_count,
                created_at,
                dropped_constraints,
            } => {
                serde_json::json!({
                    "workspace": workspace,
                    "bead_id": bead_id,
                    "bead_title": bead_title,
                    "open_count": open_count,
                    "created_at": created_at,
                    "dropped_constraints": dropped_constraints,
                })
            }
            EventKind::AlertDeduplicated {
                fingerprint,
                bead_id,
                kind,
            } => {
                serde_json::json!({
                    "fingerprint": fingerprint,
                    "bead_id": bead_id.as_ref(),
                    "kind": kind,
                })
            }
            EventKind::ClaimAttempt { bead_id, attempt } => {
                serde_json::json!({ "bead_id": bead_id.as_ref(), "attempt": attempt })
            }
            EventKind::ClaimSuccess {
                bead_id,
                priority,
                strand,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "priority": priority,
                    "strand": strand,
                })
            }
            EventKind::ClaimRaceLost { bead_id } => {
                serde_json::json!({ "bead_id": bead_id.as_ref() })
            }
            EventKind::ClaimRaceLostSkipped {
                consecutive_losses,
                threshold,
            } => {
                serde_json::json!({
                    "consecutive_losses": consecutive_losses,
                    "threshold": threshold,
                })
            }
            EventKind::ClaimFailed { bead_id, reason } => {
                serde_json::json!({ "bead_id": bead_id.as_ref(), "reason": reason })
            }
            EventKind::ClaimBlockedCircuitOpen {
                bead_id,
                workspace,
                template,
                phase,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "workspace": workspace,
                    "template": template,
                    "phase": phase,
                })
            }
            EventKind::StrandCircuitOpen { workspace, sha } => {
                serde_json::json!({
                    "workspace": workspace,
                    "sha": sha,
                })
            }
            EventKind::BeadReleased { bead_id, reason } => {
                serde_json::json!({ "bead_id": bead_id.as_ref(), "reason": reason })
            }
            EventKind::BeadReleaseFailed { bead_id, reason } => {
                serde_json::json!({ "bead_id": bead_id.as_ref(), "reason": reason })
            }
            EventKind::BeadCompleted {
                bead_id,
                duration_ms,
            } => {
                serde_json::json!({ "bead_id": bead_id.as_ref(), "duration_ms": duration_ms })
            }
            EventKind::BeadOrphaned { bead_id } => {
                serde_json::json!({ "bead_id": bead_id.as_ref() })
            }
            EventKind::DispatchStarted {
                bead_id,
                agent,
                prompt_len,
                template_name,
                template_version,
                prompt_hash,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "agent": agent,
                    "prompt_len": prompt_len,
                    "template_name": template_name,
                    "template_version": template_version,
                    "prompt_hash": format!("sha256:{prompt_hash}"),
                })
            }
            EventKind::DispatchCompleted {
                bead_id,
                exit_code,
                duration_ms,
                agent,
                model,
                provider,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "exit_code": exit_code,
                    "duration_ms": duration_ms,
                    "agent": agent,
                    "model": model,
                    "provider": provider,
                })
            }
            EventKind::RoutingDecision {
                bead_id,
                model,
                matched_rule,
                chosen_adapter,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "model": model,
                    "matched_rule": matched_rule,
                    "chosen_adapter": chosen_adapter,
                })
            }
            EventKind::RoutingFailed {
                bead_id,
                model,
                rules_tried,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "model": model,
                    "rules_tried": rules_tried,
                })
            }
            EventKind::AgentTimeout {
                bead_id,
                reason,
                elapsed_ms,
                idle_timeout_secs,
                hard_timeout_secs,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "reason": reason.kind(),
                    "reason_details": reason,
                    "elapsed_ms": elapsed_ms,
                    "idle_timeout_secs": idle_timeout_secs,
                    "hard_timeout_secs": hard_timeout_secs,
                })
            }
            EventKind::BuildTimeout {
                bead_id,
                timeout_secs,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "timeout_secs": timeout_secs,
                })
            }
            EventKind::BuildHeartbeat {
                bead_id,
                elapsed_ms,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "elapsed_ms": elapsed_ms,
                })
            }
            EventKind::OutcomeClassified {
                bead_id,
                outcome,
                exit_code,
                timeout_reason,
            } => {
                let mut data = serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "outcome": outcome,
                    "exit_code": exit_code,
                });
                if let Some(reason) = timeout_reason {
                    data["timeout_reason"] = serde_json::json!(reason.kind());
                }
                data
            }
            EventKind::OutcomeHandled {
                bead_id,
                outcome,
                action,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "outcome": outcome,
                    "action": action,
                })
            }
            EventKind::WorkerHandlingTimeout {
                bead_id,
                outcome,
                operation,
                error,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "outcome": outcome,
                    "operation": operation,
                    "error": error,
                })
            }
            EventKind::HeartbeatEmitted { bead_id, state } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref().map(|b| b.as_ref()),
                    "state": state,
                })
            }
            EventKind::StuckDetected { bead_id, age_secs } => {
                serde_json::json!({ "bead_id": bead_id.as_ref(), "age_secs": age_secs })
            }
            EventKind::StuckReleased {
                bead_id,
                peer_worker,
            } => {
                serde_json::json!({ "bead_id": bead_id.as_ref(), "peer_worker": peer_worker })
            }
            EventKind::HealthCheck {
                db_healthy,
                disk_free_mb,
                peer_count,
            } => {
                serde_json::json!({
                    "db_healthy": db_healthy,
                    "disk_free_mb": disk_free_mb,
                    "peer_count": peer_count,
                })
            }
            EventKind::FleetCpuSaturated {
                load_average,
                threshold,
                core_count,
            } => {
                serde_json::json!({
                    "load_average": load_average,
                    "threshold": threshold,
                    "core_count": core_count,
                })
            }
            EventKind::FleetMemoryLow {
                free_mb,
                threshold_mb,
            } => {
                serde_json::json!({
                    "free_mb": free_mb,
                    "threshold_mb": threshold_mb,
                })
            }
            EventKind::MendOrphanedLockRemoved {
                lock_path,
                age_secs,
            } => {
                serde_json::json!({ "lock_path": lock_path, "age_secs": age_secs })
            }
            EventKind::MendDependencyCleaned {
                bead_id,
                blocker_id,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "blocker_id": blocker_id.as_ref(),
                })
            }
            EventKind::MendDbRepaired { warnings, fixed } => {
                serde_json::json!({ "warnings": warnings, "fixed": fixed })
            }
            EventKind::MendDbRebuilt => serde_json::json!({}),
            EventKind::MendCycleSummary {
                beads_released,
                locks_removed,
                deps_cleaned,
                cycles_broken,
                db_repaired,
                db_rebuilt,
                agent_logs_cleaned,
                zero_activity_logs_cleaned,
                traces_pruned,
                traces_deleted,
                workers_deregistered,
                idle_workers_flagged,
                rate_limits_cleaned,
                assignees_cleared,
                triage_orphans_closed,
                triage_stale_deferred,
                triage_stale_reported,
            } => {
                serde_json::json!({
                    "beads_released": beads_released,
                    "locks_removed": locks_removed,
                    "deps_cleaned": deps_cleaned,
                    "cycles_broken": cycles_broken,
                    "db_repaired": db_repaired,
                    "db_rebuilt": db_rebuilt,
                    "agent_logs_cleaned": agent_logs_cleaned,
                    "zero_activity_logs_cleaned": zero_activity_logs_cleaned,
                    "traces_pruned": traces_pruned,
                    "traces_deleted": traces_deleted,
                    "workers_deregistered": workers_deregistered,
                    "idle_workers_flagged": idle_workers_flagged,
                    "rate_limits_cleaned": rate_limits_cleaned,
                    "assignees_cleared": assignees_cleared,
                    "triage_orphans_closed": triage_orphans_closed,
                    "triage_stale_deferred": triage_stale_deferred,
                    "triage_stale_reported": triage_stale_reported,
                })
            }
            EventKind::EffortRecorded {
                bead_id,
                elapsed_ms,
                agent_name,
                model,
                requested_model,
                effective_model,
                model_resolution_source,
                provider,
                tokens_in,
                tokens_out,
                estimated_cost_usd,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "elapsed_ms": elapsed_ms,
                    "agent_name": agent_name,
                    "model": model,
                    "requested_model": requested_model,
                    "effective_model": effective_model,
                    "model_resolution_source": model_resolution_source,
                    "provider": provider,
                    "tokens_in": tokens_in,
                    "tokens_out": tokens_out,
                    "estimated_cost_usd": estimated_cost_usd,
                })
            }
            EventKind::ProviderModelSubstituted {
                attempt_id,
                requested_model,
                effective_model,
                model_resolution_source,
                provider,
            } => serde_json::json!({
                "attempt_id": attempt_id,
                "requested_model": requested_model,
                "effective_model": effective_model,
                "model_resolution_source": model_resolution_source,
                "provider": provider,
            }),
            EventKind::BudgetWarning {
                daily_cost,
                threshold,
            } => {
                serde_json::json!({
                    "daily_cost": daily_cost,
                    "threshold": threshold,
                })
            }
            EventKind::BudgetStop {
                daily_cost,
                threshold,
            } => {
                serde_json::json!({
                    "daily_cost": daily_cost,
                    "threshold": threshold,
                })
            }
            EventKind::RateLimitWait {
                provider,
                model,
                reason,
            } => {
                serde_json::json!({
                    "provider": provider,
                    "model": model,
                    "reason": reason,
                })
            }
            EventKind::RateLimitAllowed { provider, model } => {
                serde_json::json!({
                    "provider": provider,
                    "model": model,
                })
            }
            EventKind::MitosisEvaluated {
                bead_id,
                splittable,
                proposed_children,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "splittable": splittable,
                    "proposed_children": proposed_children,
                })
            }
            EventKind::MitosisSplit {
                parent_id,
                children_created,
                children_skipped,
                child_ids,
            } => {
                let ids: Vec<&str> = child_ids.iter().map(|id| id.as_ref()).collect();
                serde_json::json!({
                    "parent_id": parent_id.as_ref(),
                    "children_created": children_created,
                    "children_skipped": children_skipped,
                    "child_ids": ids,
                })
            }
            EventKind::MitosisSkipped {
                parent_id,
                existing_children,
            } => {
                serde_json::json!({
                    "parent_id": parent_id.as_ref(),
                    "existing_children": existing_children,
                })
            }
            EventKind::MitosisChildCountWarning {
                parent_id,
                child_count,
                threshold,
            } => {
                serde_json::json!({
                    "parent_id": parent_id.as_ref(),
                    "child_count": child_count,
                    "threshold": threshold,
                })
            }
            EventKind::MitosisOutOfScope { bead_id } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                })
            }
            EventKind::SplitParentReconciled {
                parent_id,
                child_ids,
                provenance,
            } => {
                let ids: Vec<&str> = child_ids.iter().map(|id| id.as_ref()).collect();
                serde_json::json!({
                    "parent_id": parent_id.as_ref(),
                    "child_ids": ids,
                    "provenance": provenance,
                })
            }
            EventKind::SplitSkipped { bead_id, reason } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "reason": reason,
                })
            }
            EventKind::VerificationFailed {
                bead_id,
                command,
                exit_code,
                output,
                gates_source,
                command_gates_resolved,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "command": command,
                    "exit_code": exit_code,
                    "output": output,
                    "gates_source": gates_source,
                    "command_gates_resolved": command_gates_resolved,
                })
            }
            EventKind::VerificationPassed {
                bead_id,
                gates_run,
                gates_source,
                command_gates_resolved,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "gates_run": gates_run,
                    "gates_source": gates_source,
                    "command_gates_resolved": command_gates_resolved,
                })
            }
            EventKind::GateExecutionError {
                bead_id,
                workspace,
                gate,
                command,
                reason,
                gates_source,
                command_gates_resolved,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "workspace": workspace,
                    "gate": gate,
                    "command": command,
                    "reason": reason,
                    "gates_source": gates_source,
                    "command_gates_resolved": command_gates_resolved,
                })
            }
            EventKind::WorkspaceGateDegraded {
                workspace,
                gate,
                command,
                reason,
                consecutive_errors,
                bead_id,
                gates_source,
                command_gates_resolved,
            } => {
                serde_json::json!({
                    "workspace": workspace,
                    "gate": gate,
                    "command": command,
                    "reason": reason,
                    "consecutive_errors": consecutive_errors,
                    "bead_id": bead_id.as_ref(),
                    "gates_source": gates_source,
                    "command_gates_resolved": command_gates_resolved,
                })
            }
            EventKind::WorkspaceGateRestored {
                workspace,
                bead_id,
                degraded_duration_secs,
                gates_source,
                command_gates_resolved,
            } => {
                serde_json::json!({
                    "workspace": workspace,
                    "bead_id": bead_id.as_ref(),
                    "degraded_duration_secs": degraded_duration_secs,
                    "gates_source": gates_source,
                    "command_gates_resolved": command_gates_resolved,
                })
            }
            EventKind::ProviderDegraded {
                adapter,
                provider,
                adapters,
                fingerprint,
                summary,
                failures,
                distinct_beads,
                bead_id,
            } => {
                serde_json::json!({
                    "adapter": adapter,
                    "provider": provider,
                    "adapters": adapters,
                    "fingerprint": fingerprint,
                    "summary": summary,
                    "failures": failures,
                    "distinct_beads": distinct_beads,
                    "bead_id": bead_id.as_ref(),
                })
            }
            EventKind::ProviderRestored {
                adapter,
                provider,
                adapters,
                bead_id,
                degraded_duration_secs,
            } => {
                serde_json::json!({
                    "adapter": adapter,
                    "provider": provider,
                    "adapters": adapters,
                    "bead_id": bead_id.as_ref(),
                    "degraded_duration_secs": degraded_duration_secs,
                })
            }
            EventKind::PromptMemoryRetrieved {
                bead_id,
                attempt,
                ids,
                bytes,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "attempt": attempt,
                    "ids": ids,
                    "bytes": bytes,
                })
            }
            EventKind::EvidenceRoutingDecision {
                bead_id,
                task_class,
                metric,
                static_adapter,
                chosen_adapter,
                reason,
                explored,
                retry_bias,
                considered,
                scope,
                workspace,
                considered_workspace,
                considered_fleet,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "task_class": task_class,
                    "metric": metric,
                    "static_adapter": static_adapter,
                    "chosen_adapter": chosen_adapter,
                    "reason": reason,
                    "explored": explored,
                    "retry_bias": retry_bias,
                    "considered": considered,
                    "scope": scope,
                    "workspace": workspace,
                    "considered_workspace": considered_workspace,
                    "considered_fleet": considered_fleet,
                })
            }
            EventKind::WorkspaceAdapterEvidencePoor {
                workspace,
                threshold,
                window_days,
                candidates,
            } => {
                serde_json::json!({
                    "workspace": workspace,
                    "threshold": threshold,
                    "window_days": window_days,
                    "candidates": candidates,
                })
            }
            EventKind::ExperimentStopped {
                template,
                variant,
                variant_rate,
                baseline_rate,
                variant_attempts,
                baseline_attempts,
            } => {
                serde_json::json!({
                    "template": template,
                    "variant": variant,
                    "variant_rate": variant_rate,
                    "baseline_rate": baseline_rate,
                    "variant_attempts": variant_attempts,
                    "baseline_attempts": baseline_attempts,
                })
            }
            EventKind::UnravelAnalyzed {
                bead_id,
                alternatives_proposed,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "alternatives_proposed": alternatives_proposed,
                })
            }
            EventKind::UnravelSkipped { bead_id, reason } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "reason": reason,
                })
            }
            EventKind::PulseScannerStarted { scanner_name } => {
                serde_json::json!({ "scanner_name": scanner_name })
            }
            EventKind::PulseScannerCompleted {
                scanner_name,
                findings_count,
            } => {
                serde_json::json!({
                    "scanner_name": scanner_name,
                    "findings_count": findings_count,
                })
            }
            EventKind::PulseScannerFailed {
                scanner_name,
                error,
            } => {
                serde_json::json!({
                    "scanner_name": scanner_name,
                    "error": error,
                })
            }
            EventKind::PulseBeadCreated {
                bead_id,
                scanner_name,
                severity,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.as_ref(),
                    "scanner_name": scanner_name,
                    "severity": severity,
                })
            }
            EventKind::PulseSkipped { reason } => {
                serde_json::json!({ "reason": reason })
            }
            EventKind::UpgradeDetected { old_hash, new_hash } => {
                serde_json::json!({ "old_hash": old_hash, "new_hash": new_hash })
            }
            EventKind::UpgradeCompleted { new_hash } => {
                serde_json::json!({ "new_hash": new_hash })
            }
            EventKind::RollbackCompleted {
                rolled_back_hash,
                restored_hash,
            } => {
                serde_json::json!({
                    "rolled_back_hash": rolled_back_hash,
                    "restored_hash": restored_hash,
                })
            }
            EventKind::BinaryFreshnessExit {
                old_hash,
                new_hash,
                was_deleted,
            } => {
                serde_json::json!({
                    "old_hash": old_hash,
                    "new_hash": new_hash,
                    "was_deleted": was_deleted,
                })
            }
            EventKind::ConfigReloadDetected => serde_json::json!({}),
            EventKind::ConfigReloadApplied { changed_keys } => {
                serde_json::json!({ "changed_keys": changed_keys })
            }
            EventKind::ConfigReloadRejected { validation_errors } => {
                serde_json::json!({ "validation_errors": validation_errors })
            }
            EventKind::ConfigReloadRestartRequired { keys } => {
                serde_json::json!({ "keys": keys })
            }
            EventKind::UpgradeCheckStarted { source } => {
                serde_json::json!({ "source": source })
            }
            EventKind::UpgradeCheckCompleted {
                source,
                current_version,
                latest_version,
                update_available,
                has_release_notes,
            } => {
                serde_json::json!({
                    "source": source,
                    "current_version": current_version,
                    "latest_version": latest_version,
                    "update_available": update_available,
                    "has_release_notes": has_release_notes,
                })
            }
            EventKind::UpgradeCheckFailed {
                source,
                error_message,
                error_type,
            } => {
                serde_json::json!({
                    "source": source,
                    "error_message": error_message,
                    "error_type": error_type,
                })
            }
            EventKind::GenerationRatio {
                date,
                workspace,
                created,
                closed,
                ratio,
            } => {
                serde_json::json!({
                    "date": date,
                    "workspace": workspace,
                    "created": created,
                    "closed": closed,
                    "ratio": ratio,
                })
            }
            EventKind::VersionVerifyStarted {
                binary,
                expected_backend,
            } => serde_json::json!({
                "binary": binary,
                "expected_backend": expected_backend,
            }),
            EventKind::VersionVerifySuccess {
                binary,
                expected_backend,
                actual_backend,
            } => serde_json::json!({
                "binary": binary,
                "expected_backend": expected_backend,
                "actual_backend": actual_backend,
            }),
            EventKind::VersionVerifyFailed {
                binary,
                expected_backend,
                actual_backend,
                error_type,
                error_message,
            } => serde_json::json!({
                "binary": binary,
                "expected_backend": expected_backend,
                "actual_backend": actual_backend,
                "error_type": error_type,
                "error_message": error_message,
            }),
            EventKind::OutputTransformSpawned {
                bead_id,
                transform_cmd,
                log_path,
            } => serde_json::json!({
                "bead_id": bead_id,
                "transform_cmd": transform_cmd,
                "log_path": log_path,
            }),
            EventKind::OutputTransformExited { bead_id, exit_code } => {
                serde_json::json!({ "bead_id": bead_id, "exit_code": exit_code })
            }
            EventKind::OutputTransformSkipped { bead_id, reason } => {
                serde_json::json!({ "bead_id": bead_id, "reason": reason })
            }
            EventKind::TransformStarted {
                bead_id,
                transform_binary,
                agent,
            } => serde_json::json!({
                "bead_id": bead_id,
                "transform_binary": transform_binary,
                "agent": agent,
            }),
            EventKind::TransformCompleted {
                bead_id,
                events_written,
                duration_ms,
            } => serde_json::json!({
                "bead_id": bead_id,
                "events_written": events_written,
                "duration_ms": duration_ms,
            }),
            EventKind::TransformFailed {
                bead_id,
                error,
                exit_code,
            } => serde_json::json!({
                "bead_id": bead_id,
                "error": error,
                "exit_code": exit_code,
            }),
            EventKind::TransformSkipped { bead_id, reason } => {
                serde_json::json!({ "bead_id": bead_id, "reason": reason })
            }
            EventKind::MendTraceCleanup {
                traces_pruned,
                traces_deleted,
            } => {
                serde_json::json!({
                    "traces_pruned": traces_pruned,
                    "traces_deleted": traces_deleted,
                })
            }
            EventKind::MendLearningCleanup {
                pruned,
                consolidated,
            } => {
                serde_json::json!({
                    "pruned": pruned,
                    "consolidated": consolidated,
                })
            }
            EventKind::MendIdleWorkerFlagged {
                worker_id,
                pid,
                age_secs,
            } => {
                serde_json::json!({
                    "worker_id": worker_id,
                    "pid": pid,
                    "age_secs": age_secs,
                })
            }
            EventKind::MendWorkerDeregistered { worker_id, pid } => {
                serde_json::json!({
                    "worker_id": worker_id,
                    "pid": pid,
                })
            }
            EventKind::MendOrphanedHeartbeatRemoved {
                worker_id,
                age_secs,
            } => {
                serde_json::json!({
                    "worker_id": worker_id,
                    "age_secs": age_secs,
                })
            }
            EventKind::MendDependencyRemoved {
                bead_id,
                blocker_id,
            } => {
                serde_json::json!({
                    "bead_id": bead_id,
                    "blocker_id": blocker_id,
                })
            }
            EventKind::MendBeadReleaseFailed {
                bead_id,
                assignee,
                error,
            } => {
                serde_json::json!({
                    "bead_id": bead_id,
                    "assignee": assignee,
                    "error": error,
                })
            }
            EventKind::MendDependencyCleanupFailed {
                bead_id,
                blocker_id,
                error,
            } => {
                serde_json::json!({
                    "bead_id": bead_id,
                    "blocker_id": blocker_id,
                    "error": error,
                })
            }
            EventKind::MendLockRemoveFailed { lock_path, error } => {
                serde_json::json!({
                    "lock_path": lock_path,
                    "error": error,
                })
            }
            EventKind::MendRateLimitCleaned { provider, age_secs } => {
                serde_json::json!({
                    "provider": provider,
                    "age_secs": age_secs,
                })
            }
            EventKind::MendRateLimitProviderRemoved { provider } => {
                serde_json::json!({ "provider": provider })
            }
            EventKind::MendRateLimitProviderReset { provider, age_secs } => {
                serde_json::json!({
                    "provider": provider,
                    "age_secs": age_secs,
                })
            }
            EventKind::MendZeroActivityLogCleaned {
                worker_id,
                log_path,
            } => {
                serde_json::json!({
                    "worker_id": worker_id,
                    "log_path": log_path,
                })
            }
            EventKind::CanaryStarted { suite } => {
                serde_json::json!({ "suite": suite })
            }
            EventKind::CanarySuiteCompleted {
                suite,
                passed,
                failed,
            } => {
                serde_json::json!({
                    "suite": suite,
                    "passed": passed,
                    "failed": failed,
                })
            }
            EventKind::CanaryPromoted { hash } => {
                serde_json::json!({ "hash": hash })
            }
            EventKind::CanaryRejected { reason } => {
                serde_json::json!({ "reason": reason })
            }
            EventKind::TestExecutionStarted { start_timestamp } => {
                serde_json::json!({ "start_timestamp": start_timestamp })
            }
            EventKind::CargoTestStarted { test_name } => {
                serde_json::json!({ "test_name": test_name })
            }
            EventKind::CargoTestCompleted {
                test_name,
                exit_code,
                duration_ms,
                timed_out,
                stdout_len,
                stderr_len,
            } => {
                serde_json::json!({
                    "test_name": test_name,
                    "exit_code": exit_code,
                    "duration_ms": duration_ms,
                    "timed_out": timed_out,
                    "stdout_len": stdout_len,
                    "stderr_len": stderr_len,
                })
            }
            EventKind::ReflectStarted { beads_since_last } => {
                serde_json::json!({ "beads_since_last": beads_since_last })
            }
            EventKind::ReflectConsolidated {
                learnings_added,
                learnings_pruned,
                skills_promoted,
                beads_processed,
            } => {
                serde_json::json!({
                    "learnings_added": learnings_added,
                    "learnings_pruned": learnings_pruned,
                    "skills_promoted": skills_promoted,
                    "beads_processed": beads_processed,
                })
            }
            EventKind::ReflectSkipped { reason } => {
                serde_json::json!({ "reason": reason })
            }
            EventKind::ReflectTranscriptsRead {
                sessions_count,
                entries_count,
                parse_errors,
            } => {
                serde_json::json!({
                    "sessions_count": sessions_count,
                    "entries_count": entries_count,
                    "parse_errors": parse_errors,
                })
            }
            EventKind::ReflectDriftDetected {
                cluster_size,
                category,
                sessions,
            } => {
                serde_json::json!({
                    "cluster_size": cluster_size,
                    "category": category,
                    "sessions": sessions,
                })
            }
            EventKind::ReflectDriftPromoted { pattern, category } => {
                serde_json::json!({
                    "pattern": pattern,
                    "category": category,
                })
            }
            EventKind::ReflectDecisionExtracted {
                bead_id,
                has_alternatives,
                rationale_length,
            } => {
                serde_json::json!({
                    "bead_id": bead_id.to_string(),
                    "has_alternatives": has_alternatives,
                    "rationale_length": rationale_length,
                })
            }
            EventKind::ReflectAdrCreated { bead_id, path } => {
                serde_json::json!({
                    "bead_id": bead_id.to_string(),
                    "path": path,
                })
            }
            EventKind::ReflectLearningPromoted {
                learning_id,
                target_path,
                workspace_count,
                is_decision,
            } => {
                serde_json::json!({
                    "learning_id": learning_id,
                    "target_path": target_path,
                    "workspace_count": workspace_count,
                    "is_decision": is_decision,
                })
            }
            EventKind::ReflectLearningDeduplicated {
                learning_id,
                existing_entry,
            } => {
                serde_json::json!({
                    "learning_id": learning_id,
                    "existing_entry": existing_entry,
                })
            }
            EventKind::ReflectClaudeMdWritten {
                path,
                entries_added,
                entries_updated,
            } => {
                serde_json::json!({
                    "path": path,
                    "entries_added": entries_added,
                    "entries_updated": entries_updated,
                })
            }
            EventKind::DriftDetectionStarted { sessions_analyzed } => {
                serde_json::json!({ "sessions_analyzed": sessions_analyzed })
            }
            EventKind::DriftDetectionCompleted {
                sessions_analyzed,
                clusters_found,
                evolved_count,
                inconsistent_count,
            } => {
                serde_json::json!({
                    "sessions_analyzed": sessions_analyzed,
                    "clusters_found": clusters_found,
                    "evolved_count": evolved_count,
                    "inconsistent_count": inconsistent_count,
                })
            }
            EventKind::DriftDetectionSkipped { reason } => {
                serde_json::json!({ "reason": reason })
            }
            EventKind::DriftReportWritten {
                report_path,
                clusters,
            } => {
                serde_json::json!({
                    "report_path": report_path,
                    "clusters": clusters,
                })
            }
            EventKind::DecisionDetectionStarted { sessions_analyzed } => {
                serde_json::json!({ "sessions_analyzed": sessions_analyzed })
            }
            EventKind::DecisionDetectionCompleted {
                sessions_analyzed,
                decisions_found,
            } => {
                serde_json::json!({
                    "sessions_analyzed": sessions_analyzed,
                    "decisions_found": decisions_found,
                })
            }
            EventKind::DecisionDetectionSkipped { reason } => {
                serde_json::json!({ "reason": reason })
            }
            EventKind::SinkError { message } => serde_json::json!({ "message": message }),
            EventKind::OtlpDropped {
                signal,
                dropped_count,
                queue_full,
            } => serde_json::json!({
                "signal": signal,
                "dropped_count": dropped_count,
                "queue_full": queue_full,
            }),
            EventKind::OtlpShutdownTimeout {
                flushed_batches,
                remaining_batches,
            } => serde_json::json!({
                "flushed_batches": flushed_batches,
                "remaining_batches": remaining_batches,
            }),
            EventKind::IdleSleepCompleted {
                backoff_secs,
                elapsed_secs,
                shutdown_checks,
            } => serde_json::json!({
                "backoff_secs": backoff_secs,
                "elapsed_secs": elapsed_secs,
                "shutdown_checks": shutdown_checks,
            }),
            EventKind::IdleSleepEntered {
                backoff_secs,
                beads_processed,
                uptime_secs,
            } => serde_json::json!({
                "backoff_secs": backoff_secs,
                "beads_processed": beads_processed,
                "uptime_secs": uptime_secs,
            }),
            EventKind::SupervisorStarted {
                max_workers,
                workspace,
            } => serde_json::json!({
                "max_workers": max_workers,
                "workspace": workspace,
            }),
            EventKind::SupervisorSpawnDecision {
                to_spawn,
                ready_beads,
                max_workers,
            } => serde_json::json!({
                "to_spawn": to_spawn,
                "ready_beads": ready_beads,
                "max_workers": max_workers,
            }),
            EventKind::SupervisorSpawnFailed { error } => {
                serde_json::json!({ "error": error })
            }
            EventKind::SupervisorBackoff {
                backoff_secs,
                consecutive_failures,
            } => serde_json::json!({
                "backoff_secs": backoff_secs,
                "consecutive_failures": consecutive_failures,
            }),
            EventKind::SupervisorSummary {
                polls,
                spawned,
                total_workers,
                ready_beads,
            } => serde_json::json!({
                "polls": polls,
                "spawned": spawned,
                "total_workers": total_workers,
                "ready_beads": ready_beads,
            }),
            EventKind::SupervisorStopped { reason } => {
                serde_json::json!({ "reason": reason })
            }
            EventKind::SupervisorWorkerSpawned {
                ready_count,
                total_spawned,
            } => serde_json::json!({
                "ready_count": ready_count,
                "total_spawned": total_spawned,
            }),
            EventKind::SupervisorIdleCycle {
                consecutive_empty,
                fleet_idle,
            } => serde_json::json!({
                "consecutive_empty": consecutive_empty,
                "fleet_idle": fleet_idle,
            }),
            EventKind::ExploreScanSummary {
                workspaces_visited,
                workspaces_with_candidates,
                total_candidates,
                exclusion_reasons,
                duration_ms,
                scan_start_at,
            } => serde_json::json!({
                "workspaces_visited": workspaces_visited,
                "workspaces_with_candidates": workspaces_with_candidates,
                "total_candidates": total_candidates,
                "exclusion_reasons": exclusion_reasons,
                "duration_ms": duration_ms,
                "scan_start_at": scan_start_at,
            }),
            EventKind::ExploreWorkspaceTiming {
                workspace,
                phase,
                outcome,
                duration_ms,
            } => serde_json::json!({
                "workspace": workspace,
                "phase": phase,
                "outcome": outcome,
                "duration_ms": duration_ms,
            }),
            EventKind::ExploreStarvationAlarm {
                minutes_without_claim,
                threshold_minutes,
                ready_beads_count,
                workspaces_with_ready,
            } => serde_json::json!({
                "minutes_without_claim": minutes_without_claim,
                "threshold_minutes": threshold_minutes,
                "ready_beads_count": ready_beads_count,
                "workspaces_with_ready": workspaces_with_ready,
            }),
            EventKind::ExploreWorkspaceQuarantined {
                workspace,
                reason,
                explanation,
                canonical_path,
                consecutive_failures,
            } => serde_json::json!({
                "workspace": workspace,
                "reason": reason,
                "explanation": explanation,
                "canonical_path": canonical_path,
                "consecutive_failures": consecutive_failures,
            }),
            EventKind::WorkerFoundButExcluded {
                total_candidates,
                excluded_count,
                backoff_seconds,
            } => serde_json::json!({
                "total_candidates": total_candidates,
                "excluded_count": excluded_count,
                "backoff_seconds": backoff_seconds,
            }),
            EventKind::EventDrivenWakeup {
                workspace,
                mtime_age_secs,
            } => serde_json::json!({
                "workspace": workspace,
                "mtime_age_secs": mtime_age_secs,
            }),
            EventKind::ClaimErrorThreshold {
                bead_id,
                consecutive_errors,
                last_error,
            } => serde_json::json!({
                "bead_id": bead_id,
                "consecutive_errors": consecutive_errors,
                "last_error": last_error,
            }),
            EventKind::ClaimVerifyFailed {
                bead_id,
                expected_actor,
                actual_status,
                actual_assignee,
                target_workspace,
                category,
                failed_fields,
            } => serde_json::json!({
                "bead_id": bead_id,
                "expected_actor": expected_actor,
                "actual_status": actual_status,
                "actual_assignee": actual_assignee,
                "target_workspace": target_workspace,
                "workspace": target_workspace,
                "category": category.as_str(),
                "failed_fields": failed_fields,
            }),
            EventKind::ClaimVerifyStarted {
                bead_id,
                expected_actor,
            } => serde_json::json!({
                "bead_id": bead_id,
                "expected_actor": expected_actor,
            }),
            EventKind::ClaimVerifyError {
                bead_id,
                expected_actor,
                stage,
                target_workspace,
                category,
                detail,
            } => serde_json::json!({
                "bead_id": bead_id,
                "expected_actor": expected_actor,
                "stage": stage,
                "target_workspace": target_workspace,
                "category": category.as_str(),
                "detail": redact_claim_credentials(detail),
            }),
            EventKind::ClaimCleanupSkipped {
                bead_id,
                expected_actor,
                stage,
                target_workspace,
                reason,
            } => serde_json::json!({
                "bead_id": bead_id,
                "expected_actor": expected_actor,
                "stage": stage,
                "target_workspace": target_workspace,
                "reason": redact_claim_credentials(reason),
            }),
            EventKind::ClaimVerifySuccess {
                bead_id,
                expected_actor,
                workspace,
                claim_epoch,
            } => serde_json::json!({
                "bead_id": bead_id,
                "expected_actor": expected_actor,
                "workspace": workspace,
                "target_workspace": workspace,
                "claim_epoch": claim_epoch,
                "verified_epoch": claim_epoch,
            }),
            EventKind::ClaimRecheckSucceeded {
                bead_id,
                expected_actor,
                stage,
            } => serde_json::json!({
                "bead_id": bead_id,
                "expected_actor": expected_actor,
                "stage": stage,
            }),
            EventKind::ClaimRecheckFailed {
                bead_id,
                expected_actor,
                stage,
                target_workspace,
                category,
                actual_status,
                actual_assignee,
            } => serde_json::json!({
                "bead_id": bead_id,
                "expected_actor": expected_actor,
                "stage": stage,
                "target_workspace": target_workspace,
                "category": category.as_str(),
                "actual_status": actual_status,
                "actual_assignee": actual_assignee,
            }),
            EventKind::ClaimVerificationBlocked {
                bead_id,
                workspace,
                expected_actor,
                expected_epoch,
                store_error,
                actual_status,
                actual_assignee,
                actual_revision,
                failure_kind,
                detail,
            } => serde_json::json!({
                "bead_id": bead_id,
                "workspace": workspace,
                "target_workspace": workspace,
                "expected_actor": expected_actor,
                "expected_epoch": expected_epoch,
                "store_error": store_error.as_deref().map(redact_claim_credentials),
                "actual_status": actual_status,
                "actual_assignee": actual_assignee,
                "actual_revision": actual_revision,
                "failure_kind": failure_kind,
                "detail": redact_claim_credentials(detail),
            }),
            EventKind::ClaimVerificationPassed {
                bead_id,
                workspace,
                expected_actor,
                epoch,
                revision,
            } => serde_json::json!({
                "bead_id": bead_id,
                "workspace": workspace,
                "target_workspace": workspace,
                "expected_actor": expected_actor,
                "epoch": epoch,
                "claim_epoch": epoch,
                "revision": revision,
            }),
            EventKind::MendStaleAssigneeCleared { bead_id, assignee } => serde_json::json!({
                "bead_id": bead_id,
                "assignee": assignee,
            }),
            EventKind::MendClaimOwnershipUnknown {
                bead_id,
                assignee,
                evidence,
                registry,
                age_secs,
                stale_by_ttl,
            } => {
                serde_json::json!({
                    "bead_id": bead_id,
                    "assignee": assignee,
                    "evidence": evidence,
                    "registry": registry,
                    "age_secs": age_secs,
                    "stale_by_ttl": stale_by_ttl,
                })
            }
            EventKind::MendClaimIdentityVerdict {
                bead_id,
                assignee,
                verdict,
                evidence,
                age_secs,
                stale_by_ttl,
                claim_epoch,
                revision,
            } => serde_json::json!({
                "bead_id": bead_id,
                "assignee": assignee,
                "verdict": verdict,
                "evidence": evidence,
                "age_secs": age_secs,
                "stale_by_ttl": stale_by_ttl,
                "claim_epoch": claim_epoch,
                "revision": revision,
            }),
            EventKind::MendAssigneeClearFailed {
                bead_id,
                assignee,
                error,
            } => serde_json::json!({
                "bead_id": bead_id,
                "assignee": assignee,
                "error": error,
            }),
            EventKind::MendTriageOrphanClosed { bead_id } => serde_json::json!({
                "bead_id": bead_id,
            }),
            EventKind::MendTriageStaleDeferred { bead_id, age_days } => serde_json::json!({
                "bead_id": bead_id,
                "age_days": age_days,
            }),
            EventKind::MendTriageStaleReport {
                human_authored_count,
                stale_beads,
            } => serde_json::json!({
                "human_authored_count": human_authored_count,
                "stale_beads": stale_beads,
            }),
            EventKind::AuditBeadClosedAsVerification { bead_id, parent_id } => serde_json::json!({
                "bead_id": bead_id,
                "parent_id": parent_id,
            }),
            EventKind::AuditBeadDeferredOverBudget {
                bead_id,
                position,
                budget,
            } => serde_json::json!({
                "bead_id": bead_id,
                "position": position,
                "budget": budget,
            }),
            EventKind::BeadQuarantined {
                bead_id,
                round,
                until,
                failure_count,
            } => serde_json::json!({
                "bead_id": bead_id,
                "round": round,
                "until": until,
                "failure_count": failure_count,
            }),
            EventKind::QuarantineMigrated { bead_id, until } => serde_json::json!({
                "bead_id": bead_id,
                "until": until,
            }),
            EventKind::FalseCloseDetected {
                bead_id,
                workspace,
                adapter,
                model,
                class,
            } => serde_json::json!({
                "bead_id": bead_id,
                "workspace": workspace,
                "adapter": adapter,
                "model": model,
                "class": class.as_str(),
            }),
            EventKind::SpawnPathModifiedInPlace {
                path,
                old_metadata,
                new_metadata,
                modification_type,
                description,
            } => serde_json::json!({
                "path": path,
                "old_metadata": old_metadata,
                "new_metadata": new_metadata,
                "modification_type": modification_type,
                "description": description,
            }),
            EventKind::Log {
                phase,
                context,
                level,
                bead_id,
            } => {
                let mut data = serde_json::json!({
                    "phase": phase,
                    "context": context,
                    "level": level,
                });
                if let Some(bid) = bead_id {
                    data["bead_id"] = serde_json::Value::String(bid.to_string());
                }
                data
            }
            EventKind::SupervisorBinaryResolved {
                worker_binary,
                source,
            } => serde_json::json!({
                "worker_binary": worker_binary,
                "source": source,
            }),
            EventKind::SupervisorBinaryRotationDetected {
                old_binary,
                new_binary,
                old_hash,
                new_hash,
            } => serde_json::json!({
                "old_binary": old_binary,
                "new_binary": new_binary,
                "old_hash": old_hash,
                "new_hash": new_hash,
            }),
            EventKind::SupervisorWorkerDrainStarted {
                active_workers,
                drain_timeout_secs,
            } => serde_json::json!({
                "active_workers": active_workers,
                "drain_timeout_secs": drain_timeout_secs,
            }),
            EventKind::SupervisorWorkerDrainCompleted {
                workers_drained,
                duration_secs,
            } => serde_json::json!({
                "workers_drained": workers_drained,
                "duration_secs": duration_secs,
            }),
            EventKind::SupervisorWorkerRelaunched {
                workers_count,
                new_binary,
            } => serde_json::json!({
                "workers_count": workers_count,
                "new_binary": new_binary,
            }),
            EventKind::SupervisorStarvationDetected {
                open_beads_count,
                ready_beads_count,
                open_beads_snapshot,
                worker_constraints,
                detected_at,
                fleet_state,
            } => serde_json::json!({
                "open_beads_count": open_beads_count,
                "ready_beads_count": ready_beads_count,
                "open_beads_snapshot": open_beads_snapshot,
                "worker_constraints": worker_constraints,
                "detected_at": detected_at,
                "fleet_state": fleet_state,
            }),
            EventKind::PluckOrderingDegraded {
                open_bead_count,
                threshold,
            } => serde_json::json!({
                "open_bead_count": open_bead_count,
                "threshold": threshold,
            }),
            EventKind::FileContentionCoverage {
                bead_id,
                adapter,
                coverage,
                reason,
            } => serde_json::json!({
                "bead_id": bead_id,
                "adapter": adapter,
                "coverage": coverage,
                "reason": reason,
            }),
            EventKind::FileContentionReleased {
                bead_id,
                released,
                committed_markers,
            } => serde_json::json!({
                "bead_id": bead_id,
                "released": released,
                "committed_markers": committed_markers,
            }),
            EventKind::MendCycleBroken {
                blocked_id,
                blocker_id,
                cycle_len,
            } => serde_json::json!({
                "blocked_id": blocked_id,
                "blocker_id": blocker_id,
                "cycle_len": cycle_len,
            }),
            EventKind::QuarantineExpired { bead_id } => serde_json::json!({
                "bead_id": bead_id,
            }),
            EventKind::BeadEscalated { bead_id, rung } => serde_json::json!({
                "bead_id": bead_id,
                "rung": rung,
            }),
            EventKind::HumanRung { bead_id, analysis } => serde_json::json!({
                "bead_id": bead_id,
                "analysis": analysis,
            }),
            EventKind::AttemptResolved(fields) => {
                let AttemptResolvedFields {
                    attempt_id,
                    provisional,
                    gate_degraded,
                    provider_degraded,
                    bead_id,
                    workspace,
                    bead_revision_start,
                    claim_revision,
                    assignee,
                    claim_epoch,
                    claim_handle,
                    backend_capabilities,
                    worker,
                    adapter,
                    harness,
                    model,
                    requested_model,
                    effective_model,
                    model_resolution_source,
                    provider,
                    prompt_template,
                    template_version,
                    context_manifest_hash,
                    profile_version,
                    context_mode,
                    effort,
                    max_turns,
                    timeout_policy,
                    gate_results,
                    outcome,
                    requested_action,
                    confirmed_state,
                    tokens_in,
                    tokens_out,
                    estimated_cost_usd,
                    provider_errors,
                    provider_error_classes,
                    max_response_gap_ms,
                    costed,
                    commits,
                    commits_before_deadline,
                    duration_ms,
                    terminal_reason,
                    exit_code,
                    override_kind,
                    wip_patch,
                } = &**fields;
                let mut data = serde_json::json!({
                    // Ledger rows are read by consumers that outlive this
                    // binary; the version lets them detect field drift
                    // instead of guessing from a missing key. Version 3 adds
                    // N-T25's pre-deadline commit count.
                    "schema_version": 3,
                    "attempt_id": attempt_id,
                    "provisional": provisional,
                    "bead_id": bead_id,
                    "workspace": workspace,
                    "worker": worker,
                    "adapter": adapter,
                    "prompt_template": prompt_template,
                    "template_version": template_version,
                    "gate_results": gate_results,
                    "outcome": outcome,
                    "requested_action": requested_action,
                    "commits": commits,
                    "commits_before_deadline": commits_before_deadline,
                    "duration_ms": duration_ms,
                    "exit_code": exit_code,
                    "provider_errors": provider_errors,
                    "provider_error_classes": provider_error_classes,
                    // Always present (N-T47): a missing cost reads as unknown
                    // only because this says so, never as a silent zero.
                    "costed": costed,
                });

                if let Some(kind) = override_kind {
                    data["override"] = serde_json::json!(kind);
                }

                // Optional by design (N-T21): the degraded-window marker rides
                // only the rows resolved inside that window, so its absence
                // reads as an ordinary row and the contract needs no version
                // bump (same shape as `override`).
                if *gate_degraded {
                    data["gate_degraded"] = serde_json::json!(true);
                }

                // Optional by design (N-T27): outage attempts stay in the
                // ledger, while adapter evidence ignores only the marked
                // provider-degraded window.
                if *provider_degraded {
                    data["provider_degraded"] = serde_json::json!(true);
                }

                // Add optional fields if present
                if let Some(rev) = bead_revision_start {
                    data["bead_revision_start"] = serde_json::json!(rev);
                }
                if let Some(rev) = claim_revision {
                    data["claim_revision"] = serde_json::json!(rev);
                }
                if let Some(actor) = assignee {
                    data["assignee"] = serde_json::json!(actor);
                }
                if let Some(epoch) = claim_epoch {
                    data["claim_epoch"] = serde_json::json!(epoch);
                }
                if let Some(handle) = claim_handle {
                    data["claim_handle"] = serde_json::json!(handle);
                }
                if let Some(capabilities) = backend_capabilities {
                    data["backend_capabilities"] = capabilities.clone();
                }
                if let Some(m) = model {
                    data["model"] = serde_json::json!(m);
                }
                if let Some(model) = requested_model {
                    data["requested_model"] = serde_json::json!(model);
                }
                if let Some(model) = effective_model {
                    data["effective_model"] = serde_json::json!(model);
                }
                if let Some(source) = model_resolution_source {
                    data["model_resolution_source"] = serde_json::json!(source);
                }
                if let Some(p) = provider {
                    data["provider"] = serde_json::json!(p);
                }
                if let Some(harness) = harness {
                    data["harness"] = serde_json::json!(harness);
                }
                if let Some(hash) = context_manifest_hash {
                    data["context_manifest_hash"] = serde_json::json!(hash);
                }
                // Adapter-profile facts (needle-0810eb14): serialized only
                // when the adapter declared them. Unmanaged adapters omit the
                // block entirely — same optional-by-design shape as
                // `override` — so the contract needs no version bump.
                if let Some(version) = profile_version {
                    data["profile_version"] = serde_json::json!(version);
                }
                if let Some(mode) = context_mode {
                    data["context_mode"] = serde_json::json!(mode);
                }
                if let Some(level) = effort {
                    data["effort"] = serde_json::json!(level);
                }
                if let Some(turns) = max_turns {
                    data["max_turns"] = serde_json::json!(turns);
                }
                if let Some(policy) = timeout_policy {
                    data["timeout_policy"] = serde_json::json!(policy);
                }
                if let Some(state) = confirmed_state {
                    data["confirmed_state"] = serde_json::json!(state);
                }
                if let Some(tin) = tokens_in {
                    data["tokens_in"] = serde_json::json!(tin);
                }
                if let Some(tout) = tokens_out {
                    data["tokens_out"] = serde_json::json!(tout);
                }
                if let Some(cost) = estimated_cost_usd {
                    data["estimated_cost_usd"] = serde_json::json!(cost);
                }
                if let Some(gap) = max_response_gap_ms {
                    data["max_response_gap_ms"] = serde_json::json!(gap);
                }
                if let Some(reason) = terminal_reason {
                    data["terminal_reason"] = serde_json::json!(reason);
                }
                if let Some(patch) = wip_patch {
                    data["wip_patch"] = serde_json::json!(patch);
                }

                data
            }
            EventKind::AttemptOverridden {
                attempt_id,
                kind,
                actor,
                reference,
            } => serde_json::json!({
                "attempt_id": attempt_id,
                "kind": kind,
                "actor": actor,
                "reference": reference,
            }),
            EventKind::AttemptSpooled {
                attempt_id,
                bundle_bytes,
                duration_ms,
            } => serde_json::json!({
                "attempt_id": attempt_id,
                "bundle_bytes": bundle_bytes,
                "duration_ms": duration_ms,
            }),
            EventKind::AttemptArchiveFailed { attempt_id, error } => serde_json::json!({
                "attempt_id": attempt_id,
                "error": error,
            }),
        }
    }

    /// Extract duration_ms from events that carry it.
    pub fn duration_ms(&self) -> Option<u64> {
        match self {
            EventKind::DispatchCompleted { duration_ms, .. }
            | EventKind::AgentTimeout {
                elapsed_ms: duration_ms,
                ..
            }
            | EventKind::BeadCompleted { duration_ms, .. }
            | EventKind::StrandEvaluated { duration_ms, .. }
            | EventKind::ResolveEvaluated { duration_ms, .. }
            | EventKind::ResolutionApplied { duration_ms, .. }
            | EventKind::ResolutionFailed { duration_ms, .. }
            | EventKind::InitStepCompleted { duration_ms, .. }
            | EventKind::EffortRecorded {
                elapsed_ms: duration_ms,
                ..
            }
            | EventKind::CargoTestCompleted { duration_ms, .. }
            | EventKind::ExploreScanSummary { duration_ms, .. }
            | EventKind::ExploreWorkspaceTiming { duration_ms, .. }
            | EventKind::TransformCompleted { duration_ms, .. } => Some(*duration_ms),
            EventKind::AttemptResolved(f) => Some(f.duration_ms),
            EventKind::AttemptSpooled { duration_ms, .. } => Some(*duration_ms),
            EventKind::AttemptOverridden { .. } => None,
            EventKind::AttemptArchiveFailed { .. } => None,
            EventKind::ProviderModelSubstituted { .. } => None,
            EventKind::WorkerBooting { .. }
            | EventKind::WorkerStarted { .. }
            | EventKind::WorkerStopped { .. }
            | EventKind::WorkerErrored { .. }
            | EventKind::WorkerExhausted { .. }
            | EventKind::WorkerIdle { .. }
            | EventKind::StateTransition { .. }
            | EventKind::InitStepStarted { .. }
            | EventKind::WorkerBootTimeout { .. }
            | EventKind::StrandSkipped { .. }
            | EventKind::GenerationGateEvaluated { .. }
            | EventKind::GenerationWorkCreated { .. }
            | EventKind::GenerationCreatorFailed { .. }
            | EventKind::GenerationCandidateDropped { .. }
            | EventKind::CycleOutcome { .. }
            | EventKind::QueueEmpty
            | EventKind::PluckStarvationDetected { .. }
            | EventKind::PluckNoCandidate { .. }
            | EventKind::PluckLaneEmpty { .. }
            | EventKind::PluckBypassActivated { .. }
            | EventKind::KnotStarvationDetected { .. }
            | EventKind::AuditFinding { .. }
            | EventKind::AuditCompleted { .. }
            | EventKind::AlertDeduplicated { .. }
            | EventKind::ClaimAttempt { .. }
            | EventKind::ClaimSuccess { .. }
            | EventKind::ClaimRaceLost { .. }
            | EventKind::ClaimRaceLostSkipped { .. }
            | EventKind::ClaimFailed { .. }
            | EventKind::ClaimBlockedCircuitOpen { .. }
            | EventKind::StrandCircuitOpen { .. }
            | EventKind::BeadReleased { .. }
            | EventKind::BeadReleaseFailed { .. }
            | EventKind::BeadOrphaned { .. }
            | EventKind::DispatchStarted { .. }
            | EventKind::BuildTimeout { .. }
            | EventKind::BuildHeartbeat { .. }
            | EventKind::OutcomeClassified { .. }
            | EventKind::OutcomeHandled { .. }
            | EventKind::WorkerHandlingTimeout { .. }
            | EventKind::HeartbeatEmitted { .. }
            | EventKind::StuckDetected { .. }
            | EventKind::StuckReleased { .. }
            | EventKind::HealthCheck { .. }
            | EventKind::FleetCpuSaturated { .. }
            | EventKind::FleetMemoryLow { .. }
            | EventKind::MendOrphanedLockRemoved { .. }
            | EventKind::MendDependencyCleaned { .. }
            | EventKind::MendDbRepaired { .. }
            | EventKind::MendDbRebuilt
            | EventKind::MendCycleSummary { .. }
            | EventKind::MendIdleWorkerFlagged { .. }
            | EventKind::MendWorkerDeregistered { .. }
            | EventKind::MendOrphanedHeartbeatRemoved { .. }
            | EventKind::MendDependencyRemoved { .. }
            | EventKind::MendBeadReleaseFailed { .. }
            | EventKind::MendClaimIdentityVerdict { .. }
            | EventKind::MendDependencyCleanupFailed { .. }
            | EventKind::MendLockRemoveFailed { .. }
            | EventKind::MendRateLimitCleaned { .. }
            | EventKind::MendRateLimitProviderRemoved { .. }
            | EventKind::MendRateLimitProviderReset { .. }
            | EventKind::BudgetWarning { .. }
            | EventKind::BudgetStop { .. }
            | EventKind::RateLimitWait { .. }
            | EventKind::RateLimitAllowed { .. }
            | EventKind::MitosisEvaluated { .. }
            | EventKind::MendClaimOwnershipUnknown { .. }
            | EventKind::MitosisSplit { .. }
            | EventKind::MitosisSkipped { .. }
            | EventKind::MitosisChildCountWarning { .. }
            | EventKind::MitosisOutOfScope { .. }
            | EventKind::SplitParentReconciled { .. }
            | EventKind::SplitSkipped { .. }
            | EventKind::VerificationFailed { .. }
            | EventKind::VerificationPassed { .. }
            | EventKind::GateExecutionError { .. }
            | EventKind::WorkspaceGateDegraded { .. }
            | EventKind::WorkspaceGateRestored { .. }
            | EventKind::ProviderDegraded { .. }
            | EventKind::ProviderRestored { .. }
            | EventKind::PromptMemoryRetrieved { .. }
            | EventKind::EvidenceRoutingDecision { .. }
            | EventKind::WorkspaceAdapterEvidencePoor { .. }
            | EventKind::ExperimentStopped { .. }
            | EventKind::UnravelAnalyzed { .. }
            | EventKind::UnravelSkipped { .. }
            | EventKind::PulseScannerStarted { .. }
            | EventKind::PulseScannerCompleted { .. }
            | EventKind::PulseScannerFailed { .. }
            | EventKind::PulseBeadCreated { .. }
            | EventKind::PulseSkipped { .. }
            | EventKind::UpgradeDetected { .. }
            | EventKind::UpgradeCompleted { .. }
            | EventKind::RollbackCompleted { .. }
            | EventKind::BinaryFreshnessExit { .. }
            | EventKind::ConfigReloadDetected
            | EventKind::ConfigReloadApplied { .. }
            | EventKind::ConfigReloadRejected { .. }
            | EventKind::ConfigReloadRestartRequired { .. }
            | EventKind::UpgradeCheckStarted { .. }
            | EventKind::UpgradeCheckCompleted { .. }
            | EventKind::UpgradeCheckFailed { .. }
            | EventKind::MendTraceCleanup { .. }
            | EventKind::MendLearningCleanup { .. }
            | EventKind::CanaryStarted { .. }
            | EventKind::CanarySuiteCompleted { .. }
            | EventKind::CanaryPromoted { .. }
            | EventKind::CanaryRejected { .. }
            | EventKind::GenerationRatio { .. }
            | EventKind::TestExecutionStarted { .. }
            | EventKind::CargoTestStarted { .. }
            | EventKind::OutputTransformSpawned { .. }
            | EventKind::OutputTransformExited { .. }
            | EventKind::OutputTransformSkipped { .. }
            | EventKind::TransformStarted { .. }
            | EventKind::TransformFailed { .. }
            | EventKind::TransformSkipped { .. }
            | EventKind::ReflectStarted { .. }
            | EventKind::ReflectConsolidated { .. }
            | EventKind::ReflectSkipped { .. }
            | EventKind::ReflectTranscriptsRead { .. }
            | EventKind::ReflectDriftDetected { .. }
            | EventKind::ReflectDriftPromoted { .. }
            | EventKind::ReflectDecisionExtracted { .. }
            | EventKind::ReflectAdrCreated { .. }
            | EventKind::ReflectLearningPromoted { .. }
            | EventKind::ReflectLearningDeduplicated { .. }
            | EventKind::ReflectClaudeMdWritten { .. }
            | EventKind::MendZeroActivityLogCleaned { .. }
            | EventKind::DriftDetectionStarted { .. }
            | EventKind::DriftDetectionCompleted { .. }
            | EventKind::DriftDetectionSkipped { .. }
            | EventKind::DriftReportWritten { .. }
            | EventKind::DecisionDetectionStarted { .. }
            | EventKind::DecisionDetectionCompleted { .. }
            | EventKind::DecisionDetectionSkipped { .. }
            | EventKind::SupervisorStarted { .. }
            | EventKind::SupervisorSpawnDecision { .. }
            | EventKind::SupervisorSpawnFailed { .. }
            | EventKind::SupervisorBackoff { .. }
            | EventKind::SupervisorSummary { .. }
            | EventKind::SupervisorStopped { .. }
            | EventKind::SupervisorWorkerSpawned { .. }
            | EventKind::SupervisorIdleCycle { .. }
            | EventKind::SupervisorBinaryResolved { .. }
            | EventKind::SupervisorBinaryRotationDetected { .. }
            | EventKind::SupervisorWorkerDrainStarted { .. }
            | EventKind::SupervisorWorkerDrainCompleted { .. }
            | EventKind::SupervisorWorkerRelaunched { .. }
            | EventKind::SupervisorStarvationDetected { .. }
            | EventKind::ExploreStarvationAlarm { .. }
            | EventKind::SinkError { .. }
            | EventKind::OtlpDropped { .. }
            | EventKind::OtlpShutdownTimeout { .. }
            | EventKind::IdleSleepCompleted { .. }
            | EventKind::IdleSleepEntered { .. }
            | EventKind::RoutingDecision { .. }
            | EventKind::RoutingFailed { .. }
            | EventKind::BeadStoreError { .. }
            | EventKind::WorkerFoundButExcluded { .. }
            | EventKind::EventDrivenWakeup { .. }
            | EventKind::ClaimErrorThreshold { .. }
            | EventKind::ClaimVerifyStarted { .. }
            | EventKind::ClaimVerifySuccess { .. }
            | EventKind::ClaimVerifyFailed { .. }
            | EventKind::ClaimRecheckSucceeded { .. }
            | EventKind::ClaimRecheckFailed { .. }
            | EventKind::ClaimVerificationBlocked { .. }
            | EventKind::ClaimVerificationPassed { .. }
            | EventKind::ClaimVerifyError { .. }
            | EventKind::ClaimCleanupSkipped { .. }
            | EventKind::VersionVerifyStarted { .. }
            | EventKind::VersionVerifySuccess { .. }
            | EventKind::VersionVerifyFailed { .. }
            | EventKind::MendStaleAssigneeCleared { .. }
            | EventKind::MendAssigneeClearFailed { .. }
            | EventKind::MendTriageOrphanClosed { .. }
            | EventKind::MendTriageStaleDeferred { .. }
            | EventKind::MendTriageStaleReport { .. }
            | EventKind::WorkerLaunchDeferred { .. }
            | EventKind::WorkerAdmissionBlocked { .. }
            | EventKind::WorkerAdmissionRestored { .. }
            | EventKind::ConfigWarning { .. }
            | EventKind::BeadQuarantined { .. }
            | EventKind::QuarantineMigrated { .. }
            | EventKind::FalseCloseDetected { .. }
            | EventKind::SpawnPathModifiedInPlace { .. }
            | EventKind::Log { .. }
            | EventKind::PluckOrderingDegraded { .. }
            | EventKind::FileContentionCoverage { .. }
            | EventKind::FileContentionReleased { .. }
            | EventKind::GatePathMissing { .. }
            | EventKind::GateNoVerifier { .. }
            | EventKind::MendCycleBroken { .. }
            | EventKind::WorkspaceAtCapacity { .. }
            | EventKind::AuditBeadClosedAsVerification { .. }
            | EventKind::AuditBeadDeferredOverBudget { .. }
            | EventKind::QuarantineExpired { .. }
            | EventKind::BeadEscalated { .. }
            | EventKind::HumanRung { .. } => None,
            EventKind::ExploreWorkspaceQuarantined { .. } => None,
        }
    }
}

// ─── Sink trait ──────────────────────────────────────────────────────────────

/// Pluggable output backend for telemetry events.
///
/// Implement this trait to add a new sink — register an instance in the
/// `TelemetryBus` and events fan out automatically, with no special-casing.
pub trait Sink: Send + Sync {
    /// Accept a single event. Must not block indefinitely.
    fn accept(&self, event: &TelemetryEvent) -> Result<()>;

    /// Flush any buffered state before shutdown.
    ///
    /// Implementations should respect `deadline`: if flushing cannot complete
    /// within the duration, return an error rather than blocking indefinitely.
    fn flush(&self, deadline: std::time::Duration) -> Result<()>;
}

const SINK_FLUSH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Blanket impl for Arc-wrapped sinks.
/// This enables Arc<Sink> to be used wherever Sink is required.
impl<T: Sink + ?Sized> Sink for Arc<T> {
    fn accept(&self, event: &TelemetryEvent) -> Result<()> {
        self.as_ref().accept(event)
    }

    fn flush(&self, deadline: std::time::Duration) -> Result<()> {
        self.as_ref().flush(deadline)
    }
}

// ─── StdoutSink ───────────────────────────────────────────────────────────────

/// Human-readable, color-coded telemetry sink for interactive monitoring.
///
/// Format: `HH:MM:SS [worker] EVENT detail`
pub struct StdoutSink {
    format: StdoutFormat,
    use_color: bool,
}

impl StdoutSink {
    /// Create a new stdout sink from config.
    pub fn new(config: &StdoutSinkConfig) -> Self {
        let use_color = match config.color {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => atty_stdout(),
        };
        StdoutSink {
            format: config.format,
            use_color,
        }
    }

    /// Format a single event as a human-readable line.
    pub fn format_event(&self, event: &TelemetryEvent) -> String {
        let time = event.timestamp.format("%H:%M:%S");
        let worker = &event.worker_id;
        let etype = &event.event_type;

        // Build the summary portion based on event type.
        let summary = self.event_summary(event);

        match self.format {
            StdoutFormat::Minimal => {
                let line = format!("{time} [{worker}] {etype}");
                if self.use_color {
                    self.colorize(etype, &line)
                } else {
                    line
                }
            }
            StdoutFormat::Normal => {
                let bead_part = event
                    .bead_id
                    .as_ref()
                    .map(|b| format!(" {}", b.as_ref()))
                    .unwrap_or_default();
                let summary_part = if summary.is_empty() {
                    String::new()
                } else {
                    format!(" ({summary})")
                };
                let line = format!(
                    "{time} [{worker}] {}{bead_part}{summary_part}",
                    Self::short_type(etype)
                );
                if self.use_color {
                    self.colorize(etype, &line)
                } else {
                    line
                }
            }
            StdoutFormat::Verbose => {
                let bead_part = event
                    .bead_id
                    .as_ref()
                    .map(|b| format!(" {}", b.as_ref()))
                    .unwrap_or_default();
                let data_part = if event.data.is_object()
                    && event.data.as_object().is_none_or(|m| m.is_empty())
                {
                    String::new()
                } else {
                    format!(" {}", event.data)
                };
                let dur = event
                    .duration_ms
                    .map(|d| format!(" {}ms", d))
                    .unwrap_or_default();
                let line = format!(
                    "{time} [{worker}] {}{bead_part}{dur}{data_part}",
                    Self::short_type(etype)
                );
                if self.use_color {
                    self.colorize(etype, &line)
                } else {
                    line
                }
            }
        }
    }

    /// Shorten the dotted event type to an uppercase action word.
    fn short_type(event_type: &str) -> &str {
        match event_type {
            "worker.started" => "STARTED",
            "worker.stopped" => "STOPPED",
            "worker.errored" => "ERROR",
            "worker.exhausted" => "EXHAUSTED",
            "worker.idle" => "IDLE",
            "worker.state_transition" => "STATE",
            "worker.queue_empty" => "QUEUE_EMPTY",
            "strand.evaluated" => "STRAND",
            "strand.skipped" => "STRAND_SKIP",
            "bead.claim.attempted" => "CLAIMING",
            "bead.claim.succeeded" => "CLAIMED",
            "bead.claim.race_lost" => "RACE_LOST",
            "bead.claim.race_lost_skipped" => "RACE_LOST_SKIP",
            "bead.claim.failed" => "CLAIM_FAIL",
            "bead.released" => "RELEASED",
            "bead.completed" => "COMPLETED",
            "bead.orphaned" => "ORPHANED",
            "agent.dispatched" => "DISPATCHED",
            "agent.completed" => "AGENT_DONE",
            "outcome.classified" => "OUTCOME",
            "outcome.handled" => "HANDLED",
            "heartbeat.emitted" => "HEARTBEAT",
            "peer.stale" => "PEER_STALE",
            "peer.crashed" => "PEER_CRASHED",
            "health.check" => "HEALTH",
            "effort.recorded" => "EFFORT",
            "budget.warning" => "BUDGET_WARN",
            "budget.stop" => "BUDGET_STOP",
            "rate_limit.wait" => "RATE_WAIT",
            "rate_limit.allowed" => "RATE_OK",
            "bead.mitosis.evaluated" => "MITOSIS_EVAL",
            "bead.mitosis.split" => "MITOSIS",
            "bead.mitosis.skipped" => "MITOSIS_SKIP",
            "bead.mitosis.child_count_warning" => "MITOSIS_WARN",
            "mend.orphaned_lock_removed" => "MEND_LOCK",
            "mend.dependency_cleaned" => "MEND_DEP",
            "mend.db_repaired" => "MEND_REPAIR",
            "mend.db_rebuilt" => "MEND_REBUILD",
            "mend.cycle_summary" => "MEND_DONE",
            "telemetry.sink_error" => "SINK_ERR",
            "generation.gate_evaluated" => "GEN_GATE",
            "generation.work_created" => "GEN_CREATED",
            "generation.creator_failed" => "GEN_FAIL",
            "cycle.outcome" => "CYCLE",
            other => other,
        }
    }

    /// Produce a brief summary from the event data.
    fn event_summary(&self, event: &TelemetryEvent) -> String {
        let d = &event.data;
        match event.event_type.as_str() {
            "bead.claim.succeeded" => String::new(),
            "agent.dispatched" => d["agent"]
                .as_str()
                .map(|a| format!("agent={a}"))
                .unwrap_or_default(),
            "agent.completed" => {
                let exit = d["exit_code"].as_i64().unwrap_or(-1);
                let dur = d["duration_ms"].as_u64().unwrap_or(0);
                format!("exit={exit}, {}", format_duration_ms(dur))
            }
            "outcome.classified" => d["outcome"].as_str().unwrap_or("unknown").to_string(),
            "outcome.handled" => {
                let outcome = d["outcome"].as_str().unwrap_or("?");
                let action = d["action"].as_str().unwrap_or("?");
                format!("{outcome} → {action}")
            }
            "effort.recorded" => {
                let agent = d["agent_name"].as_str().unwrap_or("?");
                let cost = d["estimated_cost_usd"].as_f64();
                let dur = d["elapsed_ms"].as_u64().unwrap_or(0);
                match cost {
                    Some(c) => format!("{agent}, {}, ${c:.4}", format_duration_ms(dur)),
                    None => format!("{agent}, {}", format_duration_ms(dur)),
                }
            }
            "worker.stopped" => {
                let reason = d["reason"].as_str().unwrap_or("?");
                let beads = d["beads_processed"].as_u64().unwrap_or(0);
                format!("{reason}, {beads} beads")
            }
            "worker.errored" => d["error_message"].as_str().unwrap_or("unknown").to_string(),
            "worker.idle" => {
                let secs = d["backoff_seconds"].as_u64().unwrap_or(0);
                format!("backoff {secs}s")
            }
            "bead.mitosis.split" => {
                let created = d["children_created"].as_u64().unwrap_or(0);
                format!("{created} children")
            }
            "bead.mitosis.child_count_warning" => {
                let count = d["child_count"].as_u64().unwrap_or(0);
                let threshold = d["threshold"].as_u64().unwrap_or(0);
                format!("{count} children under one parent (threshold {threshold})")
            }
            "budget.warning" | "budget.stop" => {
                let cost = d["daily_cost"].as_f64().unwrap_or(0.0);
                let thresh = d["threshold"].as_f64().unwrap_or(0.0);
                format!("${cost:.2}/${thresh:.2}")
            }
            _ => String::new(),
        }
    }

    /// Wrap text in ANSI color based on event type category.
    fn colorize(&self, event_type: &str, text: &str) -> String {
        let code = match event_type {
            t if t.starts_with("worker.errored") || t.starts_with("budget.stop") => "\x1b[31m", // red
            t if t.starts_with("bead.claim.succeeded") || t == "bead.completed" => "\x1b[32m", // green
            t if t.starts_with("agent.") || t.starts_with("outcome.") => "\x1b[36m", // cyan
            t if t.starts_with("bead.claim.race_lost")
                || t.starts_with("bead.claim.race_lost_skipped")
                || t.starts_with("bead.claim.failed")
                || t == "bead.released"
                || t == "bead.orphaned" =>
            {
                "\x1b[33m"
            } // yellow
            t if t.starts_with("budget.warning") || t.starts_with("rate_limit") => "\x1b[33m", // yellow
            t if t.starts_with("mend.") || t.starts_with("peer.") => "\x1b[35m", // magenta
            t if t.starts_with("heartbeat") || t.starts_with("health") => "\x1b[90m", // dim
            _ => "\x1b[0m",                                                      // reset / default
        };
        format!("{code}{text}\x1b[0m")
    }
}

impl Sink for StdoutSink {
    fn accept(&self, event: &TelemetryEvent) -> Result<()> {
        let line = self.format_event(event);
        println!("{line}");
        Ok(())
    }

    fn flush(&self, _deadline: std::time::Duration) -> Result<()> {
        use std::io::Write;
        std::io::stdout().flush()?;
        Ok(())
    }
}

/// Check if stdout is a terminal (for auto color detection).
fn atty_stdout() -> bool {
    unsafe { libc_isatty(1) != 0 }
}

extern "C" {
    #[link_name = "isatty"]
    fn libc_isatty(fd: i32) -> i32;
}

/// Public wrapper for formatting milliseconds as human-readable duration.
pub fn format_duration_ms_public(ms: u64) -> String {
    format_duration_ms(ms)
}

/// Format milliseconds as human-readable duration.
fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let mins = ms / 60_000;
        let secs = (ms % 60_000) / 1000;
        format!("{mins}m{secs}s")
    }
}

// ─── Session ID generation ───────────────────────────────────────────────────

/// Generate an 8-hex-char session ID.
///
/// Uses `/dev/urandom` when available, falls back to PID XOR timestamp.
pub fn generate_session_id() -> String {
    // Try /dev/urandom (Linux/macOS)
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let mut buf = [0u8; 4];
        if f.read_exact(&mut buf).is_ok() {
            return format!("{:02x}{:02x}{:02x}{:02x}", buf[0], buf[1], buf[2], buf[3]);
        }
    }
    // Fallback: PID XOR nanosecond timestamp
    let pid = std::process::id();
    let ts = Utc::now().timestamp_millis() as u64;
    let hash = pid as u64 ^ ts;
    format!("{:08x}", hash & 0xffff_ffff)
}

// ─── Trace context helpers ────────────────────────────────────────────────────

/// Returns `(trace_id_hex, span_id_hex)` from the current OTel span context,
/// or `(None, None)` when not inside a valid span.
#[cfg(feature = "otlp")]
fn current_trace_ids() -> (Option<String>, Option<String>) {
    use opentelemetry::trace::TraceContextExt;
    let ctx = opentelemetry::Context::current();
    let binding = ctx.span();
    let span_ctx = binding.span_context();
    if span_ctx.is_valid() {
        (
            Some(hex::encode(span_ctx.trace_id().to_bytes())),
            Some(hex::encode(span_ctx.span_id().to_bytes())),
        )
    } else {
        (None, None)
    }
}

#[cfg(not(feature = "otlp"))]
fn current_trace_ids() -> (Option<String>, Option<String>) {
    (None, None)
}

// ─── HookSink ─────────────────────────────────────────────────────────────────

/// A compiled hook: a pre-compiled regex filter + dispatch target(s).
struct CompiledHook {
    filter: regex::Regex,
    /// Shell command (empty = disabled).
    command: String,
    /// Webhook URL (None = disabled).
    url: Option<String>,
}

/// Dispatches matching telemetry events to external commands and/or URLs.
///
/// Each hook has a glob pattern matched against `event_type`. When an event
/// matches, the event JSON is piped to `command`'s stdin and/or HTTP-POSTed
/// to `url`. Execution is fire-and-forget — failed hooks emit `SinkError`
/// events to the file sink but never block the worker or recurse into hooks.
pub struct HookSink {
    hooks: Vec<CompiledHook>,
}

impl HookSink {
    /// Compile hook configs into a `HookSink`.
    ///
    /// Returns an error if any `event_filter` is an invalid glob pattern.
    pub fn new(configs: &[crate::config::HookConfig]) -> Result<Self> {
        let mut hooks = Vec::with_capacity(configs.len());
        for cfg in configs {
            let filter = glob_to_regex(&cfg.event_filter)
                .with_context(|| format!("invalid hook filter: {}", cfg.event_filter))?;
            hooks.push(CompiledHook {
                filter,
                command: cfg.command.clone(),
                url: cfg.url.clone(),
            });
        }
        Ok(HookSink { hooks })
    }

    /// Check whether any hooks are configured.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// Dispatch an event to all matching hooks (fire-and-forget).
    ///
    /// Returns a list of `SinkError` events for hooks that failed, so the
    /// caller can write them to the file sink without recursion.
    pub fn dispatch(&self, event: &TelemetryEvent) -> Vec<TelemetryEvent> {
        // Never dispatch SinkError events to hooks — prevents recursion.
        if event.event_type == "telemetry.sink_error" {
            return Vec::new();
        }

        let json = match serde_json::to_string(event) {
            Ok(j) => j,
            Err(_) => return Vec::new(),
        };

        let mut failures = Vec::new();
        for hook in &self.hooks {
            if !hook.filter.is_match(&event.event_type) {
                continue;
            }

            // Dispatch to command if configured.
            if !hook.command.is_empty() {
                match Self::run_hook(&hook.command, &json) {
                    Ok(()) => {}
                    Err(e) => {
                        let timestamp = Utc::now();
                        tracing::debug!(
                            event_type = "telemetry.sink_error",
                            timestamp = %timestamp.format("%Y-%m-%dT%H:%M:%S%.3fZ"),
                            hook_command = %hook.command,
                            error = %e,
                            "captured timestamp for sink error event (command hook failure)"
                        );
                        failures.push(TelemetryEvent {
                            timestamp,
                            event_type: "telemetry.sink_error".to_string(),
                            worker_id: event.worker_id.clone(),
                            session_id: event.session_id.clone(),
                            sequence: 0, // sequence is set by the emitter, not here
                            bead_id: None,
                            workspace: None,
                            data: serde_json::json!({
                                "hook_command": hook.command,
                                "event_filter": hook.filter.as_str(),
                                "original_event_type": event.event_type,
                                "error": e.to_string(),
                            }),
                            duration_ms: None,
                            trace_id: None,
                            span_id: None,
                            attempt_id: None,
                        });
                    }
                }
            }

            // Dispatch to URL if configured.
            if let Some(ref url) = hook.url {
                match Self::post_url(url, &json) {
                    Ok(()) => {}
                    Err(e) => {
                        let timestamp = Utc::now();
                        tracing::debug!(
                            event_type = "telemetry.sink_error",
                            timestamp = %timestamp.format("%Y-%m-%dT%H:%M:%S%.3fZ"),
                            hook_url = %url,
                            error = %e,
                            "captured timestamp for sink error event (URL hook failure)"
                        );
                        failures.push(TelemetryEvent {
                            timestamp,
                            event_type: "telemetry.sink_error".to_string(),
                            worker_id: event.worker_id.clone(),
                            session_id: event.session_id.clone(),
                            sequence: 0,
                            bead_id: None,
                            workspace: None,
                            data: serde_json::json!({
                                "hook_url": url,
                                "event_filter": hook.filter.as_str(),
                                "original_event_type": event.event_type,
                                "error": e.to_string(),
                            }),
                            duration_ms: None,
                            trace_id: None,
                            span_id: None,
                            attempt_id: None,
                        });
                    }
                }
            }
        }
        failures
    }

    /// Execute a single hook command, piping JSON to its stdin.
    ///
    /// Spawns `sh -c <command>` with the event JSON on stdin, waits for
    /// completion, and returns an error if the command exits non-zero.
    /// This runs inside the background writer task so blocking is acceptable.
    fn run_hook(command: &str, json: &str) -> Result<()> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut child = Command::new("sh")
            .arg("-c")
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to spawn hook: {command}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            // Best-effort write; ignore broken pipe if child exits early.
            let _ = stdin.write_all(json.as_bytes());
        }

        // Wait for the child and check exit status.
        let status = child
            .wait()
            .with_context(|| format!("failed to wait for hook: {command}"))?;

        if !status.success() {
            anyhow::bail!(
                "hook exited with status {}: {command}",
                status.code().unwrap_or(-1)
            );
        }

        Ok(())
    }

    /// HTTP POST the event JSON to a webhook URL.
    ///
    /// Sets `Content-Type: application/json` and applies a 10-second timeout.
    /// Returns an error if the request fails or the server returns a non-2xx
    /// status. This runs inside the background writer task so blocking is
    /// acceptable.
    fn post_url(url: &str, json: &str) -> Result<()> {
        ureq::post(url)
            .set("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(10))
            .send_string(json)
            .map_err(|e| anyhow::anyhow!("webhook POST to {url} failed: {e}"))?;
        Ok(())
    }
}

impl Sink for HookSink {
    fn accept(&self, event: &TelemetryEvent) -> Result<()> {
        let failures = self.dispatch(event);
        for fail in &failures {
            tracing::warn!(
                hook_error = %fail.data,
                original_event = %event.event_type,
                "telemetry hook dispatch failed"
            );
        }
        Ok(())
    }

    fn flush(&self, _deadline: std::time::Duration) -> Result<()> {
        // hooks run synchronously in accept(); nothing to drain
        Ok(())
    }
}

// ─── Telemetry emitter ───────────────────────────────────────────────────────

/// Restores the writer channel that
/// [`Telemetry::disconnected_transport_for_testing`] swapped out when dropped.
#[cfg(test)]
pub(crate) struct DisconnectedTransport<'a> {
    telemetry: &'a Telemetry,
    original: Option<mpsc::UnboundedSender<WriterMessage>>,
}

#[cfg(test)]
impl Drop for DisconnectedTransport<'_> {
    fn drop(&mut self) {
        *self
            .telemetry
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.original.take();
    }
}

/// Non-blocking telemetry emitter.
///
/// Cloning a `Telemetry` handle is cheap — it shares the same background
/// writer and sequence counter.
///
/// The writer task must be started by calling `start()` from within a tokio
/// runtime context. This is typically done at the beginning of `Worker::run()`.
#[derive(Clone)]
pub struct Telemetry {
    worker_id: WorkerId,
    session_id: String,
    sequence: Arc<AtomicU64>,
    /// Workspace of the most recently claimed bead, shared by all telemetry handles.
    current_workspace: Arc<std::sync::RwLock<Option<PathBuf>>>,
    /// Provisional attempt ID (UUIDv7) of the in-flight dispatch, shared by all
    /// telemetry handles. Set at dispatch start and cleared at the end of the
    /// bead cycle, so every event emitted in between carries the same
    /// `attempt_id` (plan section 4.4 step 1).
    current_attempt_id: Arc<std::sync::RwLock<Option<String>>>,
    /// Basename of the current workspace, shared by all telemetry handles.
    /// This is cached separately for efficient access in OTLP and other contexts
    /// where only the workspace name (not the full path) is needed.
    current_workspace_basename: Arc<std::sync::Mutex<Option<String>>>,
    /// Shared state for the Explore starvation alarm. Explore emits scan
    /// summaries through this handle and claim-success events clear the
    /// episode, so all cloned handles observe one worker-wide liveness view.
    explore_starvation: Arc<std::sync::Mutex<ExploreStarvationState>>,
    /// Wrapped in Arc<Mutex<Option<...>>> so that `shutdown()` can drop the
    /// sender explicitly (closing the channel) even while clones still exist.
    sender: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<WriterMessage>>>>,
    /// Pending writer state that needs to be spawned in an async context.
    /// This is `Some` until `start()` is called.
    pending_writer: Arc<std::sync::Mutex<Option<PendingWriter>>>,
    /// JoinHandle for the background writer thread, set by `start()`.
    /// Uses std::thread::JoinHandle (not tokio::task::JoinHandle) because the
    /// writer runs in its own dedicated thread with its own tokio runtime,
    /// ensuring it can process messages before the main runtime's block_on().
    writer_handle: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
    /// OTLP sink shutdown handle (feature-gated).
    /// Stored separately so we can call its async shutdown method.
    otlp_shutdown: Arc<std::sync::Mutex<Option<OtlpShutdown>>>,
}

#[derive(Debug, Default)]
struct ExploreStarvationState {
    threshold_minutes: u64,
    ready_since: Option<DateTime<Utc>>,
    alarm_emitted: bool,
    ready_beads_count: usize,
    workspaces_with_ready: Vec<String>,
}

/// Worker identity used to populate OTLP resource attributes.
#[derive(Debug, Clone, Default)]
pub struct TelemetryIdentity {
    /// The configured worker agent or harness name.
    pub agent: Option<String>,
    /// The resolved model identifier, when the adapter declares one.
    pub model: Option<String>,
    /// The provider name (e.g., "anthropic", "openai").
    pub provider: Option<String>,
    /// The worker's workspace. OTLP sinks reduce this to its basename before export.
    pub workspace: Option<PathBuf>,
}

/// Internal message type for the writer task.
#[allow(clippy::large_enum_variant)]
enum WriterMessage {
    Event(TelemetryEvent),
    Flush(tokio::sync::oneshot::Sender<()>),
    ReplaceSinks {
        sinks: Vec<Box<dyn Sink>>,
        reply: tokio::sync::oneshot::Sender<()>,
    },
}

/// Holds the receiver and sinks until they can be spawned in an async context.
struct PendingWriter {
    receiver: mpsc::UnboundedReceiver<WriterMessage>,
    sinks: Vec<Box<dyn Sink>>,
}

/// Holds an OTLP sink for async shutdown (feature-gated).
enum OtlpShutdown {
    #[cfg(feature = "otlp")]
    Sink(std::sync::Arc<crate::telemetry::OtlpSink>),
    #[cfg(not(feature = "otlp"))]
    None,
}

impl OtlpShutdown {
    /// Shutdown the OTLP sink gracefully.
    ///
    /// This drains all batched exports before returning.
    #[cfg(feature = "otlp")]
    async fn shutdown(self) -> Result<()> {
        match self {
            OtlpShutdown::Sink(sink) => {
                // We need to extract the OtlpSink from Arc to call shutdown
                // Try to unwrap the Arc - if there are other references, we'll force_flush instead
                match std::sync::Arc::try_unwrap(sink) {
                    Ok(otlp) => otlp.shutdown().await,
                    Err(_) => {
                        tracing::warn!("Cannot shutdown OTLP sink: Arc has multiple references");
                        Ok(())
                    }
                }
            }
        }
    }

    /// No-op shutdown when OTLP feature is disabled.
    #[cfg(not(feature = "otlp"))]
    async fn shutdown(self) -> Result<()> {
        Ok(())
    }
}

impl Telemetry {
    fn new_workspace_cell() -> Arc<std::sync::RwLock<Option<PathBuf>>> {
        Arc::new(std::sync::RwLock::new(None))
    }

    fn new_attempt_cell() -> Arc<std::sync::RwLock<Option<String>>> {
        Arc::new(std::sync::RwLock::new(None))
    }

    fn new_basename_cell() -> Arc<std::sync::Mutex<Option<String>>> {
        Arc::new(std::sync::Mutex::new(None))
    }

    fn new_explore_starvation_cell() -> Arc<std::sync::Mutex<ExploreStarvationState>> {
        Arc::new(std::sync::Mutex::new(ExploreStarvationState::default()))
    }

    /// Configure the Explore starvation threshold for this worker's shared
    /// telemetry stream. A zero threshold disables the alarm.
    pub fn configure_explore_starvation(&self, threshold_minutes: u64) {
        let mut state = self
            .explore_starvation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.threshold_minutes != threshold_minutes {
            *state = ExploreStarvationState {
                threshold_minutes,
                ..ExploreStarvationState::default()
            };
        }
    }

    fn reset_explore_starvation(state: &mut ExploreStarvationState) {
        state.ready_since = None;
        state.alarm_emitted = false;
        state.ready_beads_count = 0;
        state.workspaces_with_ready.clear();
    }

    fn excluded_ready_count(reasons: &[String]) -> usize {
        const PREFIXES: [&str; 3] = [
            "filtered_",
            "retry_filtered_",
            "split_out_of_scope_ineligible_",
        ];

        reasons
            .iter()
            .filter_map(|reason| {
                PREFIXES
                    .iter()
                    .find_map(|prefix| reason.strip_prefix(prefix))
                    .and_then(|count| count.parse::<usize>().ok())
            })
            .sum()
    }

    /// Update the worker-wide Explore liveness state and return an alarm when
    /// a ready-work episode first crosses its configured threshold.
    fn observe_explore_event(
        &self,
        kind: &EventKind,
        timestamp: DateTime<Utc>,
    ) -> Option<EventKind> {
        let mut state = self
            .explore_starvation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match kind {
            EventKind::ClaimSuccess { .. } => {
                // A successful claim anywhere proves that the worker is making
                // progress. The next Explore summary starts a fresh episode.
                Self::reset_explore_starvation(&mut state);
                None
            }
            EventKind::ExploreScanSummary {
                workspaces_visited,
                workspaces_with_candidates,
                total_candidates,
                exclusion_reasons,
                ..
            } => {
                let excluded = Self::excluded_ready_count(exclusion_reasons);
                let ready_beads_count = total_candidates.saturating_add(excluded);
                if ready_beads_count == 0 {
                    Self::reset_explore_starvation(&mut state);
                    return None;
                }

                state.ready_since.get_or_insert(timestamp);
                state.ready_beads_count = ready_beads_count;
                state.workspaces_with_ready = if workspaces_with_candidates.is_empty() {
                    workspaces_visited.clone()
                } else {
                    workspaces_with_candidates.clone()
                };

                if state.threshold_minutes == 0 || state.alarm_emitted {
                    return None;
                }

                let ready_since = state.ready_since?;
                let elapsed_seconds = timestamp
                    .signed_duration_since(ready_since)
                    .num_seconds()
                    .max(0) as u64;
                let threshold_seconds = state.threshold_minutes.saturating_mul(60);
                if elapsed_seconds < threshold_seconds {
                    return None;
                }

                state.alarm_emitted = true;
                Some(EventKind::ExploreStarvationAlarm {
                    minutes_without_claim: elapsed_seconds / 60,
                    threshold_minutes: state.threshold_minutes,
                    ready_beads_count: state.ready_beads_count,
                    workspaces_with_ready: state.workspaces_with_ready.clone(),
                })
            }
            _ => None,
        }
    }

    /// Create a telemetry emitter that writes to a `FileSink`.
    ///
    /// Does not spawn any async tasks. Call [`start()`](Self::start) from
    /// within a tokio runtime context before emitting events.
    ///
    /// Writes `worker.booting` directly to the file before returning, so even
    /// if the writer thread fails to start, we have a trace in the JSONL log.
    pub fn new(worker_id: WorkerId) -> Self {
        let session_id = generate_session_id();
        let (sender, receiver) = mpsc::unbounded_channel();

        let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
        match FileSink::new(&worker_id, &session_id) {
            Ok(s) => {
                // Write boot event directly to file BEFORE spawning writer thread.
                // Uses a 5-second timeout to prevent indefinite blocking on hung filesystems.
                // This ensures we have a trace even if the writer thread fails to start.
                let version = env!("CARGO_PKG_VERSION");
                if let Err(e) = s.write_boot_event_direct(&worker_id, &session_id, version) {
                    // Check if this is a timeout error (filesystem may be hung)
                    let error_msg = e.to_string();
                    if error_msg.contains("timed out")
                        || error_msg.contains("filesystem may be hung")
                    {
                        eprintln!(
                            "NEEDLE WARNING: boot event write timed out after 5s - filesystem may be hung or very slow"
                        );
                        eprintln!("  Continuing without boot event in log file. Worker will still function.");
                        eprintln!(
                            "  Check: disk space, NFS mounts, filesystem latency, I/O errors"
                        );
                    }
                    tracing::warn!(error = %e, "failed to write boot event directly to file");
                }
                sinks.push(Box::new(s));
            }
            Err(e) => tracing::warn!(error = %e, "failed to create telemetry file sink"),
        }

        let sequence = Arc::new(AtomicU64::new(0));
        let pending = PendingWriter { receiver, sinks };

        Telemetry {
            worker_id,
            session_id,
            sequence,
            current_workspace: Self::new_workspace_cell(),
            current_attempt_id: Self::new_attempt_cell(),
            current_workspace_basename: Self::new_basename_cell(),
            explore_starvation: Self::new_explore_starvation_cell(),
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
            pending_writer: Arc::new(std::sync::Mutex::new(Some(pending))),
            writer_handle: Arc::new(std::sync::Mutex::new(None)),
            otlp_shutdown: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Create a telemetry emitter with both file and stdout sinks.
    ///
    /// Does not spawn any async tasks. Call [`start()`](Self::start) from
    /// within a tokio runtime context before emitting events.
    ///
    /// Writes `worker.booting` directly to the file before returning, so even
    /// if the writer thread fails to start, we have a trace in the JSONL log.
    pub fn with_stdout(worker_id: WorkerId, stdout_config: &StdoutSinkConfig) -> Self {
        let session_id = generate_session_id();
        let (sender, receiver) = mpsc::unbounded_channel();

        let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
        match FileSink::new(&worker_id, &session_id) {
            Ok(s) => {
                // Write boot event directly to file BEFORE spawning writer thread.
                // Uses a 5-second timeout to prevent indefinite blocking on hung filesystems.
                let version = env!("CARGO_PKG_VERSION");
                if let Err(e) = s.write_boot_event_direct(&worker_id, &session_id, version) {
                    // Check if this is a timeout error (filesystem may be hung)
                    let error_msg = e.to_string();
                    if error_msg.contains("timed out")
                        || error_msg.contains("filesystem may be hung")
                    {
                        eprintln!(
                            "NEEDLE WARNING: boot event write timed out after 5s - filesystem may be hung or very slow"
                        );
                        eprintln!("  Continuing without boot event in log file. Worker will still function.");
                        eprintln!(
                            "  Check: disk space, NFS mounts, filesystem latency, I/O errors"
                        );
                    }
                    tracing::warn!(error = %e, "failed to write boot event directly to file");
                }
                sinks.push(Box::new(s));
            }
            Err(e) => tracing::warn!(error = %e, "failed to create telemetry file sink"),
        }
        if stdout_config.enabled {
            sinks.push(Box::new(StdoutSink::new(stdout_config)));
        }

        let sequence = Arc::new(AtomicU64::new(0));
        let pending = PendingWriter { receiver, sinks };

        Telemetry {
            worker_id,
            session_id,
            sequence,
            current_workspace: Self::new_workspace_cell(),
            current_attempt_id: Self::new_attempt_cell(),
            current_workspace_basename: Self::new_basename_cell(),
            explore_starvation: Self::new_explore_starvation_cell(),
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
            pending_writer: Arc::new(std::sync::Mutex::new(Some(pending))),
            writer_handle: Arc::new(std::sync::Mutex::new(None)),
            otlp_shutdown: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Create a telemetry emitter with file, stdout, and hook sinks.
    ///
    /// Does not spawn any async tasks. Call [`start()`](Self::start) from
    /// within a tokio runtime context before emitting events.
    ///
    /// Writes `worker.booting` directly to the file before returning, so even
    /// if the writer thread fails to start, we have a trace in the JSONL log.
    pub fn with_hooks(
        worker_id: WorkerId,
        stdout_config: &StdoutSinkConfig,
        hook_configs: &[HookConfig],
    ) -> Result<Self> {
        let session_id = generate_session_id();
        let (sender, receiver) = mpsc::unbounded_channel();

        let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
        match FileSink::new(&worker_id, &session_id) {
            Ok(s) => {
                // Write boot event directly to file BEFORE spawning writer thread.
                // Uses a 5-second timeout to prevent indefinite blocking on hung filesystems.
                let version = env!("CARGO_PKG_VERSION");
                if let Err(e) = s.write_boot_event_direct(&worker_id, &session_id, version) {
                    // Check if this is a timeout error (filesystem may be hung)
                    let error_msg = e.to_string();
                    if error_msg.contains("timed out")
                        || error_msg.contains("filesystem may be hung")
                    {
                        eprintln!(
                            "NEEDLE WARNING: boot event write timed out after 5s - filesystem may be hung or very slow"
                        );
                        eprintln!("  Continuing without boot event in log file. Worker will still function.");
                        eprintln!(
                            "  Check: disk space, NFS mounts, filesystem latency, I/O errors"
                        );
                    }
                    tracing::warn!(error = %e, "failed to write boot event directly to file");
                }
                sinks.push(Box::new(s));
            }
            Err(e) => tracing::warn!(error = %e, "failed to create telemetry file sink"),
        }
        if stdout_config.enabled {
            sinks.push(Box::new(StdoutSink::new(stdout_config)));
        }
        if !hook_configs.is_empty() {
            sinks.push(Box::new(HookSink::new(hook_configs)?));
        }

        let sequence = Arc::new(AtomicU64::new(0));
        let pending = PendingWriter { receiver, sinks };

        Ok(Telemetry {
            worker_id,
            session_id,
            sequence,
            current_workspace: Self::new_workspace_cell(),
            current_attempt_id: Self::new_attempt_cell(),
            current_workspace_basename: Self::new_basename_cell(),
            explore_starvation: Self::new_explore_starvation_cell(),
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
            pending_writer: Arc::new(std::sync::Mutex::new(Some(pending))),
            writer_handle: Arc::new(std::sync::Mutex::new(None)),
            otlp_shutdown: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// Create a telemetry emitter from a `TelemetryConfig`.
    ///
    /// Selects the right constructor based on configured sinks:
    /// - OTLP enabled       → creates OTLP sink with async shutdown
    /// - Hooks configured   → [`with_hooks`](Self::with_hooks)
    /// - Stdout enabled     → [`with_stdout`](Self::with_stdout)
    /// - Otherwise          → [`new`](Self::new) (file sink only)
    pub fn from_config(worker_id: WorkerId, config: &TelemetryConfig) -> Result<Self> {
        Self::from_config_with_identity(worker_id, config, &TelemetryIdentity::default())
    }

    /// Create a telemetry emitter from configuration with worker identity metadata.
    ///
    /// This is the construction path used by a running worker. Keeping the
    /// identity separate from `TelemetryConfig` avoids putting runtime-resolved
    /// adapter details into persisted configuration while ensuring every OTLP
    /// signal receives the same worker metadata.
    pub fn from_config_with_identity(
        worker_id: WorkerId,
        config: &TelemetryConfig,
        identity: &TelemetryIdentity,
    ) -> Result<Self> {
        let session_id = generate_session_id();
        let (sender, receiver) = mpsc::unbounded_channel();

        let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
        let mut otlp_shutdown = None;
        let mut file_sink: Option<Arc<FileSink>> = None;

        // File sink is created only if enabled in config
        // When disabled, telemetry falls back to stdout/hook sinks only
        if config.file_sink.enabled {
            // A central state-root override is an isolation boundary: even a
            // legacy telemetry.log_dir must not send writes back to HOME.
            // Without the override, preserve the explicit legacy directory.
            let log_dir = crate::state_dir::logs_dir_for(
                config.file_sink.log_dir.as_deref(),
                &crate::state_dir::state_root(),
            );
            let file_sink_result = FileSink::with_dir(log_dir, &worker_id, &session_id);

            match file_sink_result {
                Ok(s) => {
                    // Write boot event directly to file BEFORE spawning writer thread.
                    // Uses a 5-second timeout to prevent indefinite blocking on hung filesystems.
                    let version = env!("CARGO_PKG_VERSION");
                    if let Err(e) = s.write_boot_event_direct(&worker_id, &session_id, version) {
                        // Check if this is a timeout error (filesystem may be hung)
                        let error_msg = e.to_string();
                        if error_msg.contains("timed out")
                            || error_msg.contains("filesystem may be hung")
                        {
                            eprintln!(
                                "NEEDLE WARNING: boot event write timed out after 5s - filesystem may be hung or very slow"
                            );
                            eprintln!("  Continuing without boot event in log file. Worker will still function.");
                            eprintln!(
                                "  Check: disk space, NFS mounts, filesystem latency, I/O errors"
                            );
                        }
                        tracing::warn!(error = %e, "failed to write boot event directly to file");
                    }
                    file_sink = Some(Arc::new(s));
                    // Arc<FileSink> implements Sink via the blanket impl
                    if let Some(ref fs) = file_sink {
                        sinks.push(Box::new(Arc::clone(fs)));
                    }
                }
                Err(e) => tracing::warn!(error = %e, "failed to create telemetry file sink"),
            }
        }

        // OTLP sink (feature-gated)
        #[cfg(feature = "otlp")]
        {
            if config.otlp_sink.enabled {
                // Convert Arc<FileSink> to Option<Box<dyn Sink>> for OtlpSink
                let file_sink_for_otlp = file_sink
                    .as_ref()
                    .map(|fs| Box::new(Arc::clone(fs)) as Box<dyn Sink>);

                match OtlpSink::new(
                    worker_id.clone(),
                    session_id.clone(),
                    &config.otlp_sink,
                    file_sink_for_otlp,
                    identity.agent.as_deref(),
                    identity.model.as_deref(),
                    identity.provider.as_deref(),
                    identity.workspace.as_deref().and_then(Path::to_str),
                ) {
                    Ok(otlp) => {
                        let otlp_arc = Arc::new(otlp);
                        sinks.push(Box::new(Arc::clone(&otlp_arc)));
                        otlp_shutdown = Some(OtlpShutdown::Sink(otlp_arc));
                        tracing::info!("OTLP sink initialized: {}", config.otlp_sink.endpoint);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "failed to create OTLP sink, continuing without it");
                    }
                }
            }
        }

        // Stdout sink
        if config.stdout_sink.enabled {
            sinks.push(Box::new(StdoutSink::new(&config.stdout_sink)));
        }

        // Hook sinks
        if !config.hooks.is_empty() {
            sinks.push(Box::new(HookSink::new(&config.hooks)?));
        }

        let sequence = Arc::new(AtomicU64::new(0));
        let pending = PendingWriter { receiver, sinks };

        Ok(Telemetry {
            worker_id,
            session_id,
            sequence,
            current_workspace: Self::new_workspace_cell(),
            current_attempt_id: Self::new_attempt_cell(),
            current_workspace_basename: Self::new_basename_cell(),
            explore_starvation: Self::new_explore_starvation_cell(),
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
            pending_writer: Arc::new(std::sync::Mutex::new(Some(pending))),
            writer_handle: Arc::new(std::sync::Mutex::new(None)),
            otlp_shutdown: Arc::new(std::sync::Mutex::new(otlp_shutdown)),
        })
    }

    /// Create a telemetry emitter backed by a real `FileSink` in a custom
    /// directory (for testing the `start()`/`shutdown()` lifecycle).
    ///
    /// Returns `(Telemetry, log_file_path)`. Call `start()` from inside a
    /// tokio runtime, emit events, then `shutdown().await` — the BufWriter
    /// will be flushed before `shutdown()` returns.
    #[cfg(test)]
    pub fn with_log_dir_and_path(
        worker_id: WorkerId,
        log_dir: &std::path::Path,
    ) -> Result<(Self, std::path::PathBuf)> {
        // Fixed session ID so the caller knows the exact file path.
        let session_id = "testbeef".to_string();
        let (sender, receiver) = mpsc::unbounded_channel();
        let file_sink = FileSink::with_dir(log_dir.to_path_buf(), &worker_id, &session_id)?;
        let path = file_sink.path().to_path_buf();
        // Write boot event directly to file (for consistency with production code).
        let version = env!("CARGO_PKG_VERSION");
        let _ = file_sink.write_boot_event_direct(&worker_id, &session_id, version);
        let sequence = Arc::new(AtomicU64::new(0));
        let sinks: Vec<Box<dyn Sink>> = vec![Box::new(file_sink)];
        let pending = PendingWriter { receiver, sinks };
        Ok((
            Telemetry {
                worker_id,
                session_id,
                sequence,
                current_workspace: Self::new_workspace_cell(),
                current_attempt_id: Self::new_attempt_cell(),
                current_workspace_basename: Self::new_basename_cell(),
                explore_starvation: Self::new_explore_starvation_cell(),
                sender: Arc::new(std::sync::Mutex::new(Some(sender))),
                pending_writer: Arc::new(std::sync::Mutex::new(Some(pending))),
                writer_handle: Arc::new(std::sync::Mutex::new(None)),
                otlp_shutdown: Arc::new(std::sync::Mutex::new(None)),
            },
            path,
        ))
    }

    /// Create a telemetry emitter backed by a pre-built list of sinks (for testing).
    #[cfg(any(test, feature = "integration"))]
    pub fn with_boxed_sinks(worker_id: WorkerId, sinks: Vec<Box<dyn Sink>>) -> Self {
        let session_id = "test0000".to_string();
        let (sender, receiver) = mpsc::unbounded_channel();
        let sequence = Arc::new(AtomicU64::new(0));
        let pending = PendingWriter { receiver, sinks };
        Telemetry {
            worker_id,
            session_id,
            sequence,
            current_workspace: Self::new_workspace_cell(),
            current_attempt_id: Self::new_attempt_cell(),
            current_workspace_basename: Self::new_basename_cell(),
            explore_starvation: Self::new_explore_starvation_cell(),
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
            pending_writer: Arc::new(std::sync::Mutex::new(Some(pending))),
            writer_handle: Arc::new(std::sync::Mutex::new(None)),
            otlp_shutdown: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Create a telemetry emitter with a custom sink (for testing).
    #[cfg(any(test, feature = "integration"))]
    pub fn with_sink(worker_id: WorkerId, sink: impl Sink + 'static) -> Self {
        let session_id = "test0000".to_string();
        let (sender, receiver) = mpsc::unbounded_channel::<WriterMessage>();
        let sequence = Arc::new(AtomicU64::new(0));

        tokio::spawn(async move {
            let mut rx = receiver;
            let mut sinks: Vec<Box<dyn Sink>> = vec![Box::new(sink)];
            while let Some(msg) = rx.recv().await {
                match msg {
                    WriterMessage::Event(event) => {
                        for sink in &sinks {
                            if let Err(e) = sink.accept(&event) {
                                tracing::warn!(error = %e, "test sink accept failed");
                            }
                        }
                    }
                    WriterMessage::Flush(reply) => {
                        for sink in &sinks {
                            if let Err(e) = sink.flush(std::time::Duration::from_secs(5)) {
                                tracing::warn!(error = %e, "test sink flush failed");
                            }
                        }
                        reply.send(()).ok();
                    }
                    WriterMessage::ReplaceSinks {
                        sinks: replacement,
                        reply,
                    } => {
                        sinks = replacement;
                        reply.send(()).ok();
                    }
                }
            }
        });

        Telemetry {
            worker_id,
            session_id,
            sequence,
            current_workspace: Self::new_workspace_cell(),
            current_attempt_id: Self::new_attempt_cell(),
            current_workspace_basename: Self::new_basename_cell(),
            explore_starvation: Self::new_explore_starvation_cell(),
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
            pending_writer: Arc::new(std::sync::Mutex::new(None)),
            writer_handle: Arc::new(std::sync::Mutex::new(None)),
            otlp_shutdown: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Test support: replace the writer channel with one whose receiver is
    /// already dropped, so every `send` fails and `emit_try_lock` reports the
    /// transport as disconnected — the shape of a writer that died while the
    /// emitter (and its clones) stayed alive. The original channel — whose
    /// writer task is untouched — is restored when the returned guard is
    /// dropped.
    #[cfg(test)]
    pub(crate) fn disconnected_transport_for_testing(&self) -> DisconnectedTransport<'_> {
        let (sender, receiver) = mpsc::unbounded_channel::<WriterMessage>();
        drop(receiver);
        let original = (*self.sender.lock().unwrap_or_else(|e| e.into_inner())).replace(sender);
        DisconnectedTransport {
            telemetry: self,
            original,
        }
    }

    /// Replace the sinks owned by the background writer.
    ///
    /// The replacement is sent through the same FIFO channel as events. This
    /// means every event already queued is delivered to the current sinks
    /// before the writer installs the replacement, and events emitted after
    /// this method returns use only the new sinks. The writer remains alive
    /// throughout the swap.
    ///
    /// The writer must have been started before calling this method. Use
    /// [`start`](Self::start) or [`start_and_wait`](Self::start_and_wait)
    /// during initialization first.
    pub async fn replace_sinks(&self, sinks: Vec<Box<dyn Sink>>) -> Result<()> {
        let (reply, replaced) = tokio::sync::oneshot::channel();
        {
            let sender = self
                .sender
                .lock()
                .map_err(|_| anyhow::anyhow!("telemetry sender lock poisoned"))?;
            let sender = sender
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("telemetry writer is shut down"))?;
            sender
                .send(WriterMessage::ReplaceSinks { sinks, reply })
                .map_err(|_| anyhow::anyhow!("telemetry writer channel is disconnected"))?;
        }

        replaced
            .await
            .map_err(|_| anyhow::anyhow!("telemetry writer stopped before replacing sinks"))
    }

    /// Update the workspace attached to subsequently emitted events.
    ///
    /// The path is kept internally so local sinks and query filters can retain
    /// their existing behavior. The OTLP sink reduces it to a basename before
    /// adding the browser-visible log attribute.
    pub fn set_workspace(&self, workspace: impl Into<PathBuf>) {
        let workspace = workspace.into();
        match self.current_workspace.write() {
            Ok(mut current) => *current = Some(workspace),
            Err(poisoned) => {
                tracing::warn!("telemetry workspace lock poisoned; recovering current workspace");
                *poisoned.into_inner() = Some(workspace);
            }
        }
    }

    fn workspace_snapshot(&self) -> Option<PathBuf> {
        match self.current_workspace.read() {
            Ok(current) => current.clone(),
            Err(poisoned) => {
                tracing::warn!("telemetry workspace lock poisoned; recovering workspace snapshot");
                poisoned.into_inner().clone()
            }
        }
    }

    /// Enter a dispatch cycle: record the provisional attempt ID that every
    /// event emitted until [`clear_attempt_id`](Self::clear_attempt_id) will
    /// carry.
    ///
    /// The ID is a UUIDv7 generated at dispatch start by the caller. It stays
    /// provisional until N-T03 (bead-scoped attempt resolution) lands — plan
    /// section 4.4 step 1.
    pub fn set_attempt_id(&self, attempt_id: impl Into<String>) {
        let attempt_id = attempt_id.into();
        match self.current_attempt_id.write() {
            Ok(mut current) => *current = Some(attempt_id),
            Err(poisoned) => {
                tracing::warn!("telemetry attempt lock poisoned; recovering current attempt ID");
                *poisoned.into_inner() = Some(attempt_id);
            }
        }
    }

    /// Leave the dispatch cycle: stop stamping `attempt_id` onto events.
    ///
    /// Called when the bead cycle ends so post-cycle events (idle, next
    /// selection) are not attributed to the previous attempt.
    pub fn clear_attempt_id(&self) {
        match self.current_attempt_id.write() {
            Ok(mut current) => *current = None,
            Err(poisoned) => {
                tracing::warn!("telemetry attempt lock poisoned; clearing current attempt ID");
                *poisoned.into_inner() = None;
            }
        }
    }

    /// The provisional attempt ID of the in-flight dispatch, if any.
    ///
    /// This is how the outcome handler — which holds its own clone of the
    /// telemetry handle sharing the same cell — reads back the ID generated at
    /// dispatch start, ready for the eventual `attempt.resolved` emission.
    pub fn attempt_id(&self) -> Option<String> {
        self.attempt_snapshot()
    }

    fn attempt_snapshot(&self) -> Option<String> {
        match self.current_attempt_id.read() {
            Ok(current) => current.clone(),
            Err(poisoned) => {
                tracing::warn!("telemetry attempt lock poisoned; recovering attempt snapshot");
                poisoned.into_inner().clone()
            }
        }
    }

    /// Update the cached workspace basename.
    ///
    /// Keeps the basename in sync with the full workspace path. Call this
    /// after updating the workspace to ensure OTLP sinks have access to the
    /// basename without recomputing it on every event.
    pub fn set_workspace_basename(&self, basename: Option<String>) {
        match self.current_workspace_basename.lock() {
            Ok(mut current) => *current = basename,
            Err(poisoned) => {
                tracing::warn!("telemetry workspace basename lock poisoned; recovering basename");
                *poisoned.into_inner() = basename;
            }
        }
    }

    fn make_event(&self, kind: &EventKind, timestamp: DateTime<Utc>) -> TelemetryEvent {
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed);
        let (trace_id, span_id) = current_trace_ids();
        tracing::debug!(
            event_type = %kind.event_type(),
            seq,
            timestamp = %timestamp.format("%Y-%m-%dT%H:%M:%S%.3fZ"),
            "using provided timestamp for telemetry event"
        );
        TelemetryEvent {
            timestamp,
            event_type: kind.event_type().to_string(),
            worker_id: self.worker_id.clone(),
            session_id: self.session_id.clone(),
            sequence: seq,
            bead_id: kind.bead_id(),
            workspace: self.workspace_snapshot(),
            duration_ms: kind.duration_ms(),
            data: kind.to_data(),
            trace_id,
            span_id,
            attempt_id: self.attempt_snapshot(),
        }
    }

    /// Emit an event. Non-blocking — returns immediately.
    ///
    /// Returns `Err` only if the channel is disconnected (background task died).
    pub fn emit(&self, kind: EventKind, timestamp: DateTime<Utc>) -> Result<()> {
        let starvation_alarm = self.observe_explore_event(&kind, timestamp);
        let event = self.make_event(&kind, timestamp);
        let seq = event.sequence;
        tracing::debug!(event_type = %event.event_type, seq, "telemetry event");
        // Use try_lock() to avoid blocking indefinitely if the telemetry writer
        // is stuck holding the lock. If the lock is contended, we log and return
        // Ok(()) to allow the worker to continue.
        match self.sender.try_lock() {
            Ok(guard) => {
                if let Some(ref s) = *guard {
                    s.send(WriterMessage::Event(event)).ok(); // ok() — never block, never panic
                    if let Some(alarm) = starvation_alarm {
                        let alarm_event = self.make_event(&alarm, timestamp);
                        s.send(WriterMessage::Event(alarm_event)).ok();
                    }
                }
                Ok(())
            }
            Err(_) => {
                tracing::warn!(
                    event_type = %event.event_type,
                    seq,
                    "telemetry sender lock contended, skipping emit"
                );
                Ok(())
            }
        }
    }

    /// Emit an event without blocking — uses try_lock() instead of lock().
    ///
    /// Returns `Ok(())` if emitted successfully or if the lock is contended
    /// (gracefully degrades). Returns `Err` only if the channel is disconnected
    /// — the writer is gone, so the event is *lost*, not skipped, and the
    /// caller (the attempt.resolved ledger emission) can surface that loss.
    /// A deliberate `shutdown()` — sender dropped, `None` in the cell — still
    /// degrades to `Ok(())`: that is an ordered stop, not a failure.
    ///
    /// Use this in timeout recovery paths where blocking on emit() would
    /// prevent the worker from recovering.
    pub fn emit_try_lock(&self, kind: EventKind, timestamp: DateTime<Utc>) -> Result<()> {
        let starvation_alarm = self.observe_explore_event(&kind, timestamp);
        let event = self.make_event(&kind, timestamp);
        let seq = event.sequence;
        // Use try_lock() to avoid blocking indefinitely if the telemetry writer
        // is stuck holding the lock. If the lock is contended, we log and return
        // Ok(()) to allow the worker to continue.
        match self.sender.try_lock() {
            Ok(guard) => {
                let Some(ref s) = *guard else {
                    return Ok(()); // shutdown closed the channel deliberately
                };
                s.send(WriterMessage::Event(event))
                    .map_err(|_| anyhow::anyhow!("telemetry writer channel is disconnected"))
                    .and_then(|_| {
                        if let Some(alarm) = starvation_alarm {
                            s.send(WriterMessage::Event(self.make_event(&alarm, timestamp)))
                                .map_err(|_| {
                                    anyhow::anyhow!("telemetry writer channel is disconnected")
                                })?;
                        }
                        Ok(())
                    })
            }
            Err(_) => {
                tracing::warn!(
                    event_type = %event.event_type,
                    seq,
                    "telemetry sender lock contended, skipping emit in timeout recovery path"
                );
                Ok(())
            }
        }
    }

    /// Force-flush all buffered events to disk (synchronous).
    ///
    /// Sends a flush request through the writer channel and waits (up to
    /// `timeout`) for the writer task to flush its BufWriter. Used after
    /// `worker.booting` so the event is visible on disk even if subsequent
    /// init steps block.
    ///
    /// NOTE: This uses `blocking_recv()` and must be called from outside a
    /// tokio runtime (e.g., in `run_worker` before `rt.block_on`). Use
    /// `force_flush_async()` from within async contexts.
    pub fn force_flush(&self, timeout: std::time::Duration) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Use try_lock() to avoid blocking indefinitely if the telemetry writer
        // is stuck holding the lock.
        match self.sender.try_lock() {
            Ok(guard) => {
                if let Some(ref s) = *guard {
                    s.send(WriterMessage::Flush(tx)).ok();
                }
            }
            Err(_) => {
                tracing::warn!("telemetry sender lock contended in force_flush, skipping flush");
                return Ok(()); // Don't fail — the writer will eventually flush
            }
        }
        // Block until the writer task flushes or timeout.
        // Spawn a thread to handle the blocking recv with a timeout.
        let handle = std::thread::spawn(move || rx.blocking_recv());
        let start = std::time::Instant::now();
        loop {
            if handle.is_finished() {
                return Ok(());
            }
            if start.elapsed() >= timeout {
                tracing::warn!("force_flush timed out after {:?}", timeout);
                return Ok(()); // Don't fail — the writer will eventually flush
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Force-flush all buffered events to disk (async).
    ///
    /// Async version of `force_flush()` that can be called from within a
    /// tokio runtime. Use this in `Worker::run()` and other async contexts.
    pub async fn force_flush_async(&self, timeout: std::time::Duration) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Use try_lock() to avoid blocking indefinitely if the telemetry writer
        // is stuck holding the lock.
        match self.sender.try_lock() {
            Ok(guard) => {
                if let Some(ref s) = *guard {
                    s.send(WriterMessage::Flush(tx)).ok();
                }
            }
            Err(_) => {
                tracing::warn!(
                    "telemetry sender lock contended in force_flush_async, skipping flush"
                );
                return Ok(()); // Don't fail — the writer will eventually flush
            }
        }
        // Wait for the writer task to flush, with timeout.
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Ok(()), // Channel closed, writer already flushed
            Err(_) => {
                tracing::warn!("force_flush_async timed out after {:?}", timeout);
                Ok(())
            }
        }
    }

    /// Emit an event synchronously, writing directly to the file sink.
    ///
    /// This bypasses the async channel and writes immediately to the file.
    /// Use this for critical early-boot events (like `worker.booting`) that
    /// must be visible even if the async writer hasn't started yet.
    ///
    /// Returns `Err` if the pending writer is not available (already started)
    /// or if writing to the file fails.
    pub fn emit_sync(&self, kind: EventKind, timestamp: DateTime<Utc>) -> Result<()> {
        let starvation_alarm = self.observe_explore_event(&kind, timestamp);
        let event = self.make_event(&kind, timestamp);

        // Take the pending writer temporarily to write directly to sinks.
        let pending_guard = self.pending_writer.lock().unwrap();
        if let Some(ref pending) = *pending_guard {
            let alarm_event = starvation_alarm
                .as_ref()
                .map(|alarm| self.make_event(alarm, timestamp));
            // Write directly to each sink (typically just FileSink).
            for sink in &pending.sinks {
                if let Err(e) = sink.accept(&event) {
                    tracing::warn!(error = %e, "sync emit to sink failed");
                }
                if let Some(ref alarm_event) = alarm_event {
                    if let Err(e) = sink.accept(alarm_event) {
                        tracing::warn!(error = %e, "sync emit Explore starvation alarm failed");
                    }
                }
            }
            Ok(())
        } else {
            // Pending writer already consumed by start().
            Err(anyhow::anyhow!("cannot emit_sync after start()"))
        }
    }

    /// Return a reference to the session ID for log path discovery.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Return a reference to the worker ID.
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    /// Create a telemetry emitter writing to a specific log directory.
    ///
    /// Use this when the config specifies a custom log path. Does not spawn
    /// any async tasks. Call [`start()`](Self::start) from within a tokio
    /// runtime context before emitting events.
    pub fn with_log_dir(worker_id: WorkerId, log_dir: &Path) -> Self {
        let session_id = generate_session_id();
        let (sender, receiver) = mpsc::unbounded_channel();

        let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
        match FileSink::with_dir(log_dir.to_path_buf(), &worker_id, &session_id) {
            Ok(s) => sinks.push(Box::new(s)),
            Err(e) => tracing::warn!(error = %e, "failed to create telemetry file sink"),
        }

        let sequence = Arc::new(AtomicU64::new(0));
        let pending = PendingWriter { receiver, sinks };

        Telemetry {
            worker_id,
            session_id,
            sequence,
            current_workspace: Self::new_workspace_cell(),
            current_attempt_id: Self::new_attempt_cell(),
            current_workspace_basename: Self::new_basename_cell(),
            explore_starvation: Self::new_explore_starvation_cell(),
            sender: Arc::new(std::sync::Mutex::new(Some(sender))),
            pending_writer: Arc::new(std::sync::Mutex::new(Some(pending))),
            writer_handle: Arc::new(std::sync::Mutex::new(None)),
            otlp_shutdown: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Start the background writer task.
    ///
    /// Must be called from within a tokio runtime context (e.g. inside
    /// `block_on` or an async function). Calling this more than once on
    /// the same handle is a no-op.
    pub fn start(&self) {
        let pending = self.pending_writer.lock().unwrap().take();
        if let Some(pw) = pending {
            let handle = Self::spawn_writer(pw.receiver, pw.sinks, None);
            *self.writer_handle.lock().unwrap() = Some(handle);
        }
    }

    /// Start the background writer task and wait for it to be ready.
    ///
    /// Returns a Future that completes when the writer thread has started
    /// and is ready to process events. Use this instead of `start()` when
    /// you need to guarantee that events emitted immediately after will
    /// be processed (e.g., for `worker.booting` as the first JSONL event).
    ///
    /// Must be called from within a tokio runtime context.
    pub async fn start_and_wait(&self) -> Result<()> {
        eprintln!("NEEDLE telemetry: starting writer thread and waiting for ready signal...");
        let pending = self.pending_writer.lock().unwrap().take();
        if let Some(pw) = pending {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let handle = Self::spawn_writer(pw.receiver, pw.sinks, Some(ready_tx));
            *self.writer_handle.lock().unwrap() = Some(handle);

            // Wait for the writer thread to signal it's ready.
            // Use a timeout to avoid hanging if the thread fails to start.
            eprintln!("NEEDLE telemetry: waiting for writer thread ready signal (timeout 5s)...");
            tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
                .await
                .map_err(|_| anyhow::anyhow!("writer thread failed to start within 5s"))?
                .map_err(|_| anyhow::anyhow!("writer thread closed before signaling ready"))?;
            eprintln!("NEEDLE telemetry: writer thread ready signal received");
        } else {
            eprintln!("NEEDLE telemetry: writer thread already started, skipping");
        }
        eprintln!("NEEDLE telemetry: start_and_wait complete");
        Ok(())
    }

    /// Flush and shut down the background writer.
    ///
    /// Drops the shared sender (closing the channel) so the writer thread
    /// processes all buffered events and flushes its `BufWriter` before
    /// exiting. Joins the thread to guarantee completion.
    ///
    /// Call this at every terminal path in the worker before the tokio
    /// Runtime is dropped, or the BufWriter flush will be cancelled.
    pub async fn shutdown(&self) {
        self.shutdown_writer();
    }

    /// Synchronous core of [`Self::shutdown`].
    ///
    /// Keeping the join in one native boundary lets tests coordinate a
    /// deliberately blocking sink without sleeping or blocking their Tokio
    /// executor thread.
    fn shutdown_writer(&self) {
        // Drop the sender to signal EOF to the writer thread.
        *self.sender.lock().unwrap() = None;
        // Join the writer thread so the flush completes before we return.
        let handle = self.writer_handle.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    /// Shut down the OTLP sink gracefully (if enabled).
    ///
    /// This drains all batched OTLP exports before returning. Should be called
    /// once at process exit, before the Tokio runtime is dropped.
    ///
    /// This is a no-op if the OTLP sink is not configured or if the `otlp`
    /// feature is disabled.
    pub async fn shutdown_otlp(&self) {
        let shutdown = self.otlp_shutdown.lock().unwrap().take();
        if let Some(s) = shutdown {
            if let Err(e) = s.shutdown().await {
                tracing::warn!(error = %e, "OTLP shutdown failed");
            }
        }
    }

    /// Record the current queue depth for the `needle.queue.depth` observable gauge.
    ///
    /// This updates the per-priority counts that the observable gauge callback reads.
    /// The queue depth should be sampled during strand evaluation (typically after
    /// the Pluck strand returns candidates).
    ///
    /// The `depths` parameter maps priority level -> bead count at that priority.
    ///
    /// This is a no-op if the OTLP sink is not configured or if the `otlp`
    /// feature is disabled.
    pub fn record_queue_depth(&self, depths: std::collections::HashMap<u8, u64>) {
        #[cfg(feature = "otlp")]
        {
            let shutdown = self.otlp_shutdown.lock().unwrap();
            if let Some(OtlpShutdown::Sink(sink)) = &*shutdown {
                sink.record_queue_depth(depths);
            }
        }
    }

    /// Spawn background writer task draining the channel to all registered sinks.
    ///
    /// Spawns a dedicated thread with its own tokio runtime so the writer task
    /// can immediately start processing messages, even before the main runtime's
    /// `block_on()` is called. This fixes a deadlock where `force_flush()` would
    /// wait indefinitely for a response from a task that hasn't started yet.
    ///
    /// If `ready_signal` is provided, sends () through it when the writer is
    /// ready to process events.
    fn spawn_writer(
        receiver: mpsc::UnboundedReceiver<WriterMessage>,
        sinks: Vec<Box<dyn Sink>>,
        ready_signal: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(e) => {
                    // Fallback to stderr when tracing may not be initialized yet
                    eprintln!(
                        "NEEDLE telemetry writer thread: FAILED to create tokio runtime: {}",
                        e
                    );
                    tracing::error!(error = %e, "failed to create writer runtime");
                    // Signal that we failed (by dropping the sender without sending)
                    drop(ready_signal);
                    return;
                }
            };
            eprintln!("NEEDLE telemetry writer thread: started successfully");
            let mut receiver = receiver;
            rt.block_on(async move {
                // Signal that the writer is ready to process events.
                // Do this before entering the recv() loop so the caller
                // can proceed as soon as we're ready.
                eprintln!("NEEDLE telemetry writer thread: signaling ready to main thread...");
                if let Some(tx) = ready_signal {
                    tx.send(()).ok();
                }
                eprintln!("NEEDLE telemetry writer thread: ready, waiting for events...");

                let deadline = SINK_FLUSH_DEADLINE;
                let mut event_count = 0u64;
                let mut sinks = sinks;
                if sinks.is_empty() {
                    eprintln!("NEEDLE telemetry writer thread: WARNING - no sinks configured, events will be discarded!");
                }
                while let Some(msg) = receiver.recv().await {
                    match msg {
                        WriterMessage::Event(event) => {
                            event_count += 1;
                            for sink in &sinks {
                                if let Err(e) = sink.accept(&event) {
                                    eprintln!("NEEDLE telemetry: sink accept failed for event {}: {}", event.event_type, e);
                                    tracing::warn!(error = %e, "telemetry sink accept failed");
                                }
                            }
                            if event_count == 1 {
                                eprintln!("NEEDLE telemetry writer thread: first event written: {}", event.event_type);
                            }
                        }
                        WriterMessage::Flush(reply) => {
                            for sink in &sinks {
                                if let Err(e) = sink.flush(deadline) {
                                    eprintln!("NEEDLE telemetry: sink flush failed: {:#}", e);
                                    tracing::warn!(error = ?e, "telemetry sink flush on demand failed");
                                }
                            }
                            reply.send(()).ok();
                        }
                        WriterMessage::ReplaceSinks {
                            sinks: replacement,
                            reply,
                        } => {
                            sinks = replacement;
                            if sinks.is_empty() {
                                eprintln!("NEEDLE telemetry writer thread: WARNING - no sinks configured, events will be discarded!");
                            }
                            reply.send(()).ok();
                        }
                    }
                }
                for sink in &sinks {
                    if let Err(e) = sink.flush(deadline) {
                        tracing::warn!(error = ?e, "telemetry sink flush failed");
                    }
                }
            })
        })
    }

    // ─── Structured logging helpers ───────────────────────────────────────────────

    /// Emit a structured log event.
    ///
    /// This is a convenience method for logging with explicit phase, level, and context.
    /// The event is emitted through the telemetry system as a `log.entry` event.
    ///
    /// # Arguments
    ///
    /// * `phase` - The phase identifier (e.g., "dispatch", "claim", "outcome")
    /// * `level` - Log level (e.g., "info", "warn", "error", "debug")
    /// * `context` - Structured context data as a JSON value
    /// * `bead_id` - Optional bead context when relevant
    ///
    /// # Example
    ///
    /// ```no_run
    /// use needle::telemetry::Telemetry;
    /// use serde_json::json;
    ///
    /// # let telemetry: Telemetry = unimplemented!();
    /// telemetry.log(
    ///     "dispatch",
    ///     "info",
    ///     json!({ "agent": "claude", "prompt_length": 1234 }),
    ///     Some("needle-123".into()),
    /// ).ok();
    /// ```
    pub fn log(
        &self,
        phase: impl Into<String>,
        level: impl Into<String>,
        context: serde_json::Value,
        bead_id: Option<BeadId>,
    ) -> Result<()> {
        self.emit(
            EventKind::Log {
                phase: phase.into(),
                level: level.into(),
                context,
                bead_id,
            },
            chrono::Utc::now(),
        )
    }

    /// Emit an info-level log event.
    ///
    /// Convenience method for logging at "info" level.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use needle::telemetry::Telemetry;
    /// # use serde_json::json;
    /// # let telemetry: Telemetry = unimplemented!();
    /// telemetry.log_info("dispatch", json!({ "status": "started" })).ok();
    /// ```
    pub fn log_info(&self, phase: impl Into<String>, context: serde_json::Value) -> Result<()> {
        self.log(phase, "info", context, None)
    }

    /// Emit an info-level log event with bead context.
    ///
    /// Convenience method for logging at "info" level with bead association.
    pub fn log_info_with_bead(
        &self,
        phase: impl Into<String>,
        context: serde_json::Value,
        bead_id: &BeadId,
    ) -> Result<()> {
        self.log(phase, "info", context, Some(bead_id.clone()))
    }

    /// Emit a warn-level log event.
    ///
    /// Convenience method for logging at "warn" level.
    pub fn log_warn(&self, phase: impl Into<String>, context: serde_json::Value) -> Result<()> {
        self.log(phase, "warn", context, None)
    }

    /// Emit a warn-level log event with bead context.
    ///
    /// Convenience method for logging at "warn" level with bead association.
    pub fn log_warn_with_bead(
        &self,
        phase: impl Into<String>,
        context: serde_json::Value,
        bead_id: &BeadId,
    ) -> Result<()> {
        self.log(phase, "warn", context, Some(bead_id.clone()))
    }

    /// Emit an error-level log event.
    ///
    /// Convenience method for logging at "error" level.
    pub fn log_error(&self, phase: impl Into<String>, context: serde_json::Value) -> Result<()> {
        self.log(phase, "error", context, None)
    }

    /// Emit an error-level log event with bead context.
    ///
    /// Convenience method for logging at "error" level with bead association.
    pub fn log_error_with_bead(
        &self,
        phase: impl Into<String>,
        context: serde_json::Value,
        bead_id: &BeadId,
    ) -> Result<()> {
        self.log(phase, "error", context, Some(bead_id.clone()))
    }

    /// Emit a debug-level log event.
    ///
    /// Convenience method for logging at "debug" level.
    pub fn log_debug(&self, phase: impl Into<String>, context: serde_json::Value) -> Result<()> {
        self.log(phase, "debug", context, None)
    }

    /// Emit a debug-level log event with bead context.
    ///
    /// Convenience method for logging at "debug" level with bead association.
    pub fn log_debug_with_bead(
        &self,
        phase: impl Into<String>,
        context: serde_json::Value,
        bead_id: &BeadId,
    ) -> Result<()> {
        self.log(phase, "debug", context, Some(bead_id.clone()))
    }
}

// ─── Log querying ────────────────────────────────────────────────────────────

/// Parse a `--since` value into a `DateTime<Utc>`.
///
/// Accepts relative durations like `1h`, `30m`, `24h`, `7d` or absolute
/// ISO 8601 / date strings like `2026-03-20` or `2026-03-20T15:00:00Z`.
pub fn parse_since(input: &str) -> Result<DateTime<Utc>> {
    let trimmed = input.trim();

    // Try relative duration: Nh, Nm, Nd, Ns
    if let Some(rest) = trimmed.strip_suffix('h') {
        let hours: i64 = rest.parse().context("invalid hours in --since")?;
        return Ok(Utc::now() - chrono::Duration::hours(hours));
    }
    if let Some(rest) = trimmed.strip_suffix('m') {
        let mins: i64 = rest.parse().context("invalid minutes in --since")?;
        return Ok(Utc::now() - chrono::Duration::minutes(mins));
    }
    if let Some(rest) = trimmed.strip_suffix('d') {
        let days: i64 = rest.parse().context("invalid days in --since")?;
        return Ok(Utc::now() - chrono::Duration::days(days));
    }
    if let Some(rest) = trimmed.strip_suffix('s') {
        if rest.chars().all(|c| c.is_ascii_digit()) {
            let secs: i64 = rest.parse().context("invalid seconds in --since")?;
            return Ok(Utc::now() - chrono::Duration::seconds(secs));
        }
    }

    // Try ISO 8601 with time
    if let Ok(dt) = trimmed.parse::<DateTime<Utc>>() {
        return Ok(dt);
    }

    // Try date-only (YYYY-MM-DD) → midnight UTC
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let dt = date.and_hms_opt(0, 0, 0).context("invalid date")?;
        return Ok(DateTime::from_naive_utc_and_offset(dt, Utc));
    }

    anyhow::bail!(
        "unrecognized --since format: '{}'. Use relative (1h, 30m, 7d) or ISO date (2026-03-20)",
        input
    )
}

/// Convert a glob-style filter pattern to a regex.
///
/// Supports `*` as wildcard. E.g., `bead.claim.*` → `^bead\.claim\..*$`
pub fn glob_to_regex(pattern: &str) -> Result<regex::Regex> {
    let mut re = String::from("^");
    for ch in pattern.chars() {
        match ch {
            '*' => re.push_str(".*"),
            '.' => re.push_str("\\."),
            '?' => re.push('.'),
            c => re.push(c),
        }
    }
    re.push('$');
    regex::Regex::new(&re).context("invalid filter pattern")
}

// ─── Rich filter expressions ──────────────────────────────────────────────────

/// A single filter predicate applied to a telemetry event.
enum FilterPredicate {
    /// Glob pattern matched against `event_type` (backward-compatible).
    EventTypeGlob(regex::Regex),
    /// Exact case-sensitive match on a named field.
    FieldEquals { field: String, value: String },
    /// Regex match on a named field.
    FieldRegex {
        field: String,
        pattern: regex::Regex,
    },
    /// Numeric greater-than on a named field.
    FieldGt { field: String, threshold: f64 },
}

/// A conjunction (AND) of filter predicates for querying telemetry events.
///
/// Build from one or more expression strings with [`LogsFilter::parse`].
pub struct LogsFilter {
    predicates: Vec<FilterPredicate>,
}

impl LogsFilter {
    /// Parse a list of filter expression strings into a `LogsFilter`.
    ///
    /// Each expression may be one of:
    /// - `field=value`   — exact string match
    /// - `field~pattern` — regex match
    /// - `field>number`  — numeric greater-than
    /// - `glob`          — glob pattern on `event_type` (no operator, backward compat)
    ///
    /// All predicates are ANDed together.
    pub fn parse(exprs: &[&str]) -> Result<Self> {
        let mut predicates = Vec::with_capacity(exprs.len());
        for expr in exprs {
            let expr = expr.trim();
            if let Some(pos) = expr.find('=') {
                let field = expr[..pos].to_string();
                let value = expr[pos + 1..].to_string();
                predicates.push(FilterPredicate::FieldEquals { field, value });
            } else if let Some(pos) = expr.find('~') {
                let field = expr[..pos].to_string();
                let raw = &expr[pos + 1..];
                let pattern = regex::Regex::new(raw)
                    .with_context(|| format!("invalid regex in filter '{expr}': {raw}"))?;
                predicates.push(FilterPredicate::FieldRegex { field, pattern });
            } else if let Some(pos) = expr.find('>') {
                let field = expr[..pos].to_string();
                let raw = &expr[pos + 1..];
                let threshold: f64 = raw
                    .parse()
                    .with_context(|| format!("invalid number in filter '{expr}': {raw}"))?;
                predicates.push(FilterPredicate::FieldGt { field, threshold });
            } else {
                // Treat as glob pattern on event_type.
                let re = glob_to_regex(expr)?;
                predicates.push(FilterPredicate::EventTypeGlob(re));
            }
        }
        Ok(LogsFilter { predicates })
    }

    /// Return `true` if the event satisfies all predicates.
    pub fn matches(&self, event: &TelemetryEvent) -> bool {
        self.predicates.iter().all(|p| predicate_matches(p, event))
    }

    /// Return `true` if the filter has no predicates (matches everything).
    pub fn is_empty(&self) -> bool {
        self.predicates.is_empty()
    }
}

/// Evaluate a single predicate against an event.
fn predicate_matches(pred: &FilterPredicate, event: &TelemetryEvent) -> bool {
    match pred {
        FilterPredicate::EventTypeGlob(re) => re.is_match(&event.event_type),
        FilterPredicate::FieldEquals { field, value } => {
            get_event_field_str(event, field).as_deref() == Some(value.as_str())
        }
        FilterPredicate::FieldRegex { field, pattern } => get_event_field_str(event, field)
            .map(|v| pattern.is_match(&v))
            .unwrap_or(false),
        FilterPredicate::FieldGt { field, threshold } => get_event_field_f64(event, field)
            .map(|v| v > *threshold)
            .unwrap_or(false),
    }
}

/// Extract a named field from a `TelemetryEvent` as a string.
///
/// Supported top-level fields: `event_type`, `worker_id`, `session_id`,
/// `bead_id`, `workspace`. Data sub-fields can be accessed directly by
/// name (matched against `event.data[field]`).
fn get_event_field_str(event: &TelemetryEvent, field: &str) -> Option<String> {
    match field {
        "event_type" => Some(event.event_type.clone()),
        "worker_id" => Some(event.worker_id.clone()),
        "session_id" => Some(event.session_id.clone()),
        "bead_id" => event.bead_id.as_ref().map(|b| b.as_ref().to_string()),
        "workspace" => event.workspace.as_ref().map(|p| p.display().to_string()),
        _ => {
            // Check data sub-fields.
            event.data.get(field).map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
        }
    }
}

/// Extract a named field from a `TelemetryEvent` as a float.
///
/// Supported numeric fields: `duration_ms`, `sequence`, and any numeric key
/// in `event.data`.
fn get_event_field_f64(event: &TelemetryEvent, field: &str) -> Option<f64> {
    match field {
        "duration_ms" => event.duration_ms.map(|d| d as f64),
        "sequence" => Some(event.sequence as f64),
        _ => event.data.get(field).and_then(|v| v.as_f64()),
    }
}

/// Parse a time-bound string (relative or absolute) into a UTC timestamp.
///
/// This is an alias for [`parse_since`] and accepts the same formats.
pub fn parse_until(input: &str) -> Result<DateTime<Utc>> {
    parse_since(input)
}

/// Extract the UTC date embedded in a telemetry log filename.
///
/// Log files are named `{worker_id}-{session_id}-{date}.jsonl` with `{date}`
/// as `%Y-%m-%d`, and multi-part files append a `-NNN` suffix before the
/// extension. Returns the embedded date, or `None` when the filename does
/// not carry a parseable one — such files are never pruned by date.
fn log_file_date(path: &Path) -> Option<chrono::NaiveDate> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    // Drop a trailing `-NNN` part-file suffix before the date. A calendar
    // date never ends in a three-digit segment, so only part files match.
    let stem = match stem.rsplit_once('-') {
        Some((rest, part)) if part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => stem,
    };
    // The date is the trailing `-YYYY-MM-DD`.
    let date_start = stem.len().checked_sub(10)?;
    let window = stem.get(date_start..)?;
    if !window.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return None;
    }
    if stem.as_bytes().get(date_start.checked_sub(1)?) != Some(&b'-') {
        return None;
    }
    chrono::NaiveDate::parse_from_str(window, "%Y-%m-%d").ok()
}

/// List the `*.jsonl` files under `log_dir` whose filename date can overlap
/// the `since`/`until` window, sorted by path.
///
/// Log filenames embed their UTC date (see [`log_file_date`]), so a file
/// whose whole day lies outside the window is pruned before it is opened.
/// On a log root with months of history this is what keeps a time-bounded
/// read proportional to the window instead of the whole directory. Files
/// without a parseable filename date are always kept.
pub fn log_files_in_window(
    log_dir: &Path,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    if !log_dir.is_dir() {
        return Ok(paths);
    }
    let entries = std::fs::read_dir(log_dir)
        .with_context(|| format!("cannot read log directory: {}", log_dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(date) = log_file_date(&path) {
            // Every event in the file falls on `date` (UTC), so skip it only
            // when the whole day is provably outside the window.
            if let Some(cutoff) = since {
                if cutoff.date_naive() > date {
                    continue;
                }
            }
            if let Some(ceiling) = until {
                if ceiling.date_naive() < date {
                    continue;
                }
            }
        }
        paths.push(path);
    }
    paths.sort();
    Ok(paths)
}

/// Stream the time-filtered events of one JSONL log file through `sink`.
///
/// Lines are read incrementally (never the whole file at once) and each
/// parsed event is handed to `sink` before the next line is read, so a
/// caller can aggregate without retaining the window's events. Malformed
/// lines are skipped, and events outside `since`/`until` are filtered —
/// the same per-line semantics as [`read_logs`].
pub fn stream_log_file(
    path: &Path,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    mut sink: impl FnMut(TelemetryEvent),
) -> Result<()> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("cannot read log file: {}", path.display()))?;
    for line in std::io::BufReader::new(file).lines() {
        let line = line.with_context(|| format!("cannot read log file: {}", path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        let event: TelemetryEvent = match serde_json::from_str(&line) {
            Ok(e) => e,
            Err(_) => continue, // Skip malformed lines
        };
        if let Some(ref cutoff) = since {
            if event.timestamp < *cutoff {
                continue;
            }
        }
        if let Some(ref ceiling) = until {
            if event.timestamp > *ceiling {
                continue;
            }
        }
        sink(event);
    }
    Ok(())
}

/// Read and parse JSONL log files from a directory.
///
/// Only files whose filename date can overlap the window are opened, and
/// each file is streamed line by line. Returns events sorted by timestamp.
/// Optionally filters by `since`, `until`, and a [`LogsFilter`] predicate
/// set.
pub fn read_logs(
    log_dir: &Path,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    filter: Option<&LogsFilter>,
) -> Result<Vec<TelemetryEvent>> {
    let mut events = Vec::new();

    for path in log_files_in_window(log_dir, since, until)? {
        stream_log_file(&path, since, until, |event| {
            if let Some(f) = filter {
                if !f.matches(&event) {
                    return;
                }
            }
            events.push(event);
        })?;
    }

    events.sort_by_key(|a| a.timestamp);
    Ok(events)
}

/// Compute cost summary from effort events.
pub fn compute_cost_summary(events: &[TelemetryEvent]) -> CostSummary {
    let mut summary = CostSummary::default();
    for event in events {
        if event.event_type == "effort.recorded" {
            summary.total_events += 1;
            if let Some(cost) = event.data["estimated_cost_usd"].as_f64() {
                summary.total_cost_usd += cost;
            }
            if let Some(tokens_in) = event.data["tokens_in"].as_u64() {
                summary.total_tokens_in += tokens_in;
            }
            if let Some(tokens_out) = event.data["tokens_out"].as_u64() {
                summary.total_tokens_out += tokens_out;
            }
            if let Some(elapsed) = event.data["elapsed_ms"].as_u64() {
                summary.total_elapsed_ms += elapsed;
            }
        }
    }
    summary
}

/// Aggregated cost data from effort events.
#[derive(Debug, Default)]
pub struct CostSummary {
    pub total_events: u64,
    pub total_cost_usd: f64,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    pub total_elapsed_ms: u64,
}

/// False-close totals grouped by the adapter/model identity that produced
/// them. The status command uses this as the operator-facing quarantine
/// signal for adapters that repeatedly close work before it is verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FalseCloseCount {
    pub adapter: String,
    pub model: Option<String>,
    pub count: u64,
}

/// Count false-close events by adapter and model.
pub fn compute_false_close_counts(events: &[TelemetryEvent]) -> Vec<FalseCloseCount> {
    let mut counts: std::collections::BTreeMap<(String, Option<String>), u64> =
        std::collections::BTreeMap::new();
    for event in events {
        if event.event_type != "bead.false_close_detected" {
            continue;
        }
        let adapter = event.data["adapter"]
            .as_str()
            .filter(|adapter| !adapter.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let model = event.data["model"].as_str().map(str::to_string);
        *counts.entry((adapter, model)).or_default() += 1;
    }

    let mut result: Vec<_> = counts
        .into_iter()
        .map(|((adapter, model), count)| FalseCloseCount {
            adapter,
            model,
            count,
        })
        .collect();
    result.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.adapter.cmp(&b.adapter))
            .then_with(|| a.model.cmp(&b.model))
    });
    result
}

/// Per-worker cost breakdown from effort events.
#[derive(Debug, Default)]
pub struct WorkerCostSummary {
    pub worker_id: String,
    pub total_events: u64,
    pub total_cost_usd: f64,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    pub total_elapsed_ms: u64,
}

/// Compute per-worker cost breakdown from effort events.
///
/// Returns one entry per worker that has at least one effort event, sorted
/// by descending total cost.
pub fn compute_cost_by_worker(events: &[TelemetryEvent]) -> Vec<WorkerCostSummary> {
    let mut map: std::collections::HashMap<String, WorkerCostSummary> =
        std::collections::HashMap::new();
    for event in events {
        if event.event_type != "effort.recorded" {
            continue;
        }
        let entry = map
            .entry(event.worker_id.clone())
            .or_insert_with(|| WorkerCostSummary {
                worker_id: event.worker_id.clone(),
                ..Default::default()
            });
        entry.total_events += 1;
        if let Some(cost) = event.data["estimated_cost_usd"].as_f64() {
            entry.total_cost_usd += cost;
        }
        if let Some(tokens_in) = event.data["tokens_in"].as_u64() {
            entry.total_tokens_in += tokens_in;
        }
        if let Some(tokens_out) = event.data["tokens_out"].as_u64() {
            entry.total_tokens_out += tokens_out;
        }
        if let Some(elapsed) = event.data["elapsed_ms"].as_u64() {
            entry.total_elapsed_ms += elapsed;
        }
    }
    let mut result: Vec<WorkerCostSummary> = map.into_values().collect();
    result.sort_by(|a, b| {
        b.total_cost_usd
            .partial_cmp(&a.total_cost_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    result
}

/// Per-workspace cost breakdown from effort events.
#[derive(Debug, Default)]
pub struct WorkspaceCostSummary {
    pub workspace: String,
    pub total_events: u64,
    pub total_cost_usd: f64,
    pub total_tokens_in: u64,
    pub total_tokens_out: u64,
    pub total_elapsed_ms: u64,
}

/// Compute per-workspace cost breakdown from effort events.
///
/// Returns one entry per workspace that has at least one effort event, sorted
/// by descending total cost.
pub fn compute_cost_by_workspace(events: &[TelemetryEvent]) -> Vec<WorkspaceCostSummary> {
    let mut map: std::collections::HashMap<String, WorkspaceCostSummary> =
        std::collections::HashMap::new();
    for event in events {
        if event.event_type != "effort.recorded" {
            continue;
        }
        let ws_key = event
            .workspace
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let entry = map
            .entry(ws_key.clone())
            .or_insert_with(|| WorkspaceCostSummary {
                workspace: ws_key,
                ..Default::default()
            });
        entry.total_events += 1;
        if let Some(cost) = event.data["estimated_cost_usd"].as_f64() {
            entry.total_cost_usd += cost;
        }
        if let Some(tokens_in) = event.data["tokens_in"].as_u64() {
            entry.total_tokens_in += tokens_in;
        }
        if let Some(tokens_out) = event.data["tokens_out"].as_u64() {
            entry.total_tokens_out += tokens_out;
        }
        if let Some(elapsed) = event.data["elapsed_ms"].as_u64() {
            entry.total_elapsed_ms += elapsed;
        }
    }
    let mut result: Vec<WorkspaceCostSummary> = map.into_values().collect();
    result.sort_by(|a, b| {
        b.total_cost_usd
            .partial_cmp(&a.total_cost_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    result
}

/// Per-worker statistics for query operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerStats {
    /// Worker identifier
    pub worker_id: String,
    /// Total number of events from this worker
    pub event_count: u64,
    /// Last activity timestamp
    pub last_activity: DateTime<Utc>,
    /// Count of events by type
    pub event_types: std::collections::HashMap<String, u64>,
    /// Beads processed by this worker
    pub beads_processed: u64,
    /// Session ID for this worker
    pub session_id: String,
}

/// Compute per-worker statistics from telemetry events.
///
/// Aggregates events by worker_id, computing:
/// - Total event count
/// - Last activity timestamp
/// - Event counts by type
/// - Beads processed
///
/// Returns one entry per worker, sorted by last activity (most recent first).
pub fn compute_worker_stats(events: &[TelemetryEvent]) -> Vec<WorkerStats> {
    let mut map: std::collections::HashMap<String, WorkerStats> = std::collections::HashMap::new();

    for event in events {
        let entry = map
            .entry(event.worker_id.clone())
            .or_insert_with(|| WorkerStats {
                worker_id: event.worker_id.clone(),
                event_count: 0,
                last_activity: event.timestamp,
                event_types: std::collections::HashMap::new(),
                beads_processed: 0,
                session_id: event.session_id.clone(),
            });

        // Update last activity
        if event.timestamp > entry.last_activity {
            entry.last_activity = event.timestamp;
        }

        // Increment total event count
        entry.event_count += 1;

        // Increment event type count
        *entry
            .event_types
            .entry(event.event_type.clone())
            .or_insert(0) += 1;

        // Track beads processed from worker.stopped or worker.completed events
        if event.event_type == "worker.stopped" {
            if let Some(beads) = event.data["beads_processed"].as_u64() {
                entry.beads_processed = beads;
            }
        }
    }

    let mut result: Vec<WorkerStats> = map.into_values().collect();
    result.sort_by_key(|b| std::cmp::Reverse(b.last_activity));
    result
}

// ─── Structured logging macros ─────────────────────────────────────────────────

/// Emit a structured log event with the specified level.
///
/// This macro provides a convenient way to log structured events with the
/// telemetry system. It automatically serializes the context to JSON and
/// emits it through the provided telemetry instance.
///
/// # Arguments
///
/// * `$telemetry` - The telemetry instance to emit through
/// * `$level` - Log level: "info", "warn", "error", or "debug"
/// * `$phase` - Phase identifier (e.g., "dispatch", "claim")
/// * `$context` - JSON object with context data
/// * `$bead_id` - Optional bead ID
///
/// # Example
///
/// ```no_run
/// # use needle::telemetry::Telemetry;
/// # use needle::log;
/// # use needle::types::BeadId;
/// # let telemetry: Telemetry = unimplemented!();
/// // Basic info log
/// log!(telemetry, "info", "dispatch", {"status": "started"});
///
/// // Log with bead context
/// let bead_id = BeadId::from("needle-123");
/// log!(telemetry, "info", "claim", {"attempt": 1}, Some(bead_id));
///
/// // Error log with context
/// log!(telemetry, "error", "outcome", {
///     "exit_code": 1,
///     "reason": "timeout"
/// }, None::<BeadId>);
/// ```
#[macro_export]
macro_rules! log {
    ($telemetry:expr, $level:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}) => {
        $telemetry.log(
            $phase,
            $level,
            $crate::serde_json::json!({ $($key: $value),* }),
            None,
        )
    };
    ($telemetry:expr, $level:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}, $bead_id:expr) => {
        $telemetry.log(
            $phase,
            $level,
            $crate::serde_json::json!({ $($key: $value),* }),
            $bead_id,
        )
    };
}

/// Emit an info-level structured log event.
///
/// Convenience macro for logging at "info" level.
///
/// # Example
///
/// ```no_run
/// # use needle::telemetry::Telemetry;
/// # use needle::log_info;
/// # let telemetry: Telemetry = unimplemented!();
/// log_info!(telemetry, "dispatch", {"status": "started", "agent": "claude"});
/// ```
#[macro_export]
macro_rules! log_info {
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}) => {
        $telemetry.log_info($phase, $crate::serde_json::json!({ $($key: $value),* }))
    };
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}, $bead_id:expr) => {
        $telemetry.log_info_with_bead($phase, $crate::serde_json::json!({ $($key: $value),* }), &$bead_id)
    };
}

/// Emit a warn-level structured log event.
///
/// Convenience macro for logging at "warn" level.
///
/// # Example
///
/// ```no_run
/// # use needle::telemetry::Telemetry;
/// # use needle::log_warn;
/// # let telemetry: Telemetry = unimplemented!();
/// log_warn!(telemetry, "claim", {"reason": "race_lost", "attempts": 3});
/// ```
#[macro_export]
macro_rules! log_warn {
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}) => {
        $telemetry.log_warn($phase, $crate::serde_json::json!({ $($key: $value),* }))
    };
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}, $bead_id:expr) => {
        $telemetry.log_warn_with_bead($phase, $crate::serde_json::json!({ $($key: $value),* }), &$bead_id)
    };
}

/// Emit an error-level structured log event.
///
/// Convenience macro for logging at "error" level.
///
/// # Example
///
/// ```no_run
/// # use needle::telemetry::Telemetry;
/// # use needle::log_error;
/// # let telemetry: Telemetry = unimplemented!();
/// log_error!(telemetry, "outcome", {"exit_code": 1, "error": "timeout"});
/// ```
#[macro_export]
macro_rules! log_error {
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}) => {
        $telemetry.log_error($phase, $crate::serde_json::json!({ $($key: $value),* }))
    };
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}, $bead_id:expr) => {
        $telemetry.log_error_with_bead($phase, $crate::serde_json::json!({ $($key: $value),* }), &$bead_id)
    };
}

/// Emit a debug-level structured log event.
///
/// Convenience macro for logging at "debug" level.
///
/// # Example
///
/// ```no_run
/// # use needle::telemetry::Telemetry;
/// # use needle::log_debug;
/// # let telemetry: Telemetry = unimplemented!();
/// log_debug!(telemetry, "routing", {"model": "sonnet-4", "confidence": 0.95});
/// ```
#[macro_export]
macro_rules! log_debug {
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}) => {
        $telemetry.log_debug($phase, $crate::serde_json::json!({ $($key: $value),* }))
    };
    ($telemetry:expr, $phase:expr, {$($key:ident: $value:expr),* $(,)?}, $bead_id:expr) => {
        $telemetry.log_debug_with_bead($phase, $crate::serde_json::json!({ $($key: $value),* }), &$bead_id)
    };
}

// ─── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    // The attempt.resolved schema-fixture checks live in `test_utils` so the
    // outcome handler's tests can validate captured rows against the same
    // versioned contract.
    use crate::telemetry::test_utils::{
        attempt_resolved_fixture, check_object_matches, documented_attempt_resolved_examples,
        fixture_spec,
    };

    /// In-memory sink for testing — collects events via a shared Vec.
    struct MemorySink {
        events: Arc<std::sync::Mutex<Vec<TelemetryEvent>>>,
    }

    impl MemorySink {
        fn new() -> (Self, Arc<std::sync::Mutex<Vec<TelemetryEvent>>>) {
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                MemorySink {
                    events: events.clone(),
                },
                events,
            )
        }
    }

    impl Sink for MemorySink {
        fn accept(&self, event: &TelemetryEvent) -> Result<()> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
        fn flush(&self, _deadline: std::time::Duration) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn event_kind_types_are_dotted_strings() {
        assert_eq!(EventKind::QueueEmpty.event_type(), "worker.queue_empty");
        assert_eq!(
            EventKind::StateTransition {
                from: WorkerState::Booting,
                to: WorkerState::Selecting,
                entered_at: None,
            }
            .event_type(),
            "worker.state_transition"
        );
        assert_eq!(
            EventKind::ClaimAttempt {
                bead_id: BeadId::from("needle-abc"),
                attempt: 1,
            }
            .event_type(),
            "bead.claim.attempted"
        );
        assert_eq!(
            EventKind::DispatchStarted {
                bead_id: BeadId::from("nd-x"),
                agent: "claude".to_string(),
                prompt_len: 100,
                template_name: "pluck".to_string(),
                template_version: "pluck-default".to_string(),
                prompt_hash: "abc123".to_string(),
            }
            .event_type(),
            "agent.dispatched"
        );
        assert_eq!(
            EventKind::OutcomeHandled {
                bead_id: BeadId::from("nd-x"),
                outcome: "success".to_string(),
                action: "none".to_string(),
            }
            .event_type(),
            "outcome.handled"
        );
    }

    #[tokio::test]
    async fn emits_worker_transition_and_terminal_outcome_events() {
        use crate::telemetry::test_utils::TestHelper;

        let helper = TestHelper::new("contract-worker");
        let bead_id = BeadId::from("needle-contract");

        for kind in [
            EventKind::StateTransition {
                from: WorkerState::Executing,
                to: WorkerState::Handling,
                entered_at: None,
            },
            EventKind::OutcomeClassified {
                bead_id: bead_id.clone(),
                outcome: "success".to_string(),
                exit_code: 0,
                timeout_reason: None,
            },
            EventKind::OutcomeHandled {
                bead_id: bead_id.clone(),
                outcome: "success".to_string(),
                action: "complete".to_string(),
            },
            EventKind::BeadCompleted {
                bead_id: bead_id.clone(),
                duration_ms: 1_500,
            },
            EventKind::OutcomeClassified {
                bead_id: bead_id.clone(),
                outcome: "failure".to_string(),
                exit_code: 1,
                timeout_reason: None,
            },
            EventKind::OutcomeHandled {
                bead_id: bead_id.clone(),
                outcome: "failure".to_string(),
                action: "release".to_string(),
            },
            EventKind::BeadReleased {
                bead_id,
                reason: "agent_failure".to_string(),
            },
        ] {
            helper
                .telemetry()
                .emit(kind, Utc::now())
                .expect("enqueue telemetry event");
        }
        helper.sync().await;

        let transition = helper
            .find_event("worker.state_transition")
            .expect("state transition was emitted");
        assert_eq!(transition.data["from"], "EXECUTING");
        assert_eq!(transition.data["to"], "HANDLING");

        let outcomes = helper.events_by_type("outcome.handled");
        assert_eq!(outcomes.len(), 2, "both terminal outcomes are emitted");
        assert_eq!(outcomes[0].data["outcome"], "success");
        assert_eq!(outcomes[0].data["action"], "complete");
        assert_eq!(outcomes[1].data["outcome"], "failure");
        assert_eq!(outcomes[1].data["action"], "release");

        assert_eq!(helper.events_by_type("outcome.classified").len(), 2);
        let completed = helper
            .find_event("bead.completed")
            .expect("successful terminal outcome was emitted");
        assert_eq!(completed.data["duration_ms"], 1_500);
        let released = helper
            .find_event("bead.released")
            .expect("failed terminal outcome was emitted");
        assert_eq!(released.data["reason"], "agent_failure");
    }

    #[test]
    fn attempt_archive_events_keep_their_otlp_event_types_and_payloads() {
        let spooled = EventKind::AttemptSpooled {
            attempt_id: "attempt-1".to_string(),
            bundle_bytes: 4096,
            duration_ms: 12,
        };
        assert_eq!(spooled.event_type(), "attempt.spooled");
        assert_eq!(
            spooled.to_data(),
            serde_json::json!({
                "attempt_id": "attempt-1",
                "bundle_bytes": 4096,
                "duration_ms": 12,
            })
        );

        let failed = EventKind::AttemptArchiveFailed {
            attempt_id: "attempt-2".to_string(),
            error: "spool unavailable".to_string(),
        };
        assert_eq!(failed.event_type(), "attempt.archive_failed");
        let event = Telemetry::new("needle-test".to_string()).make_event(&failed, Utc::now());
        assert_eq!(event.event_type, "attempt.archive_failed");
        assert_eq!(event.data["attempt_id"], "attempt-2");
    }

    #[test]
    fn test_execution_started_serializes_start_timestamp() {
        let start_timestamp = "2026-09-14T10:30:00.123Z";
        let kind = EventKind::TestExecutionStarted {
            start_timestamp: start_timestamp.to_string(),
        };

        assert_eq!(kind.event_type(), "test_execution.started");
        assert_eq!(
            kind.to_data(),
            serde_json::json!({ "start_timestamp": start_timestamp })
        );

        let telemetry = Telemetry::new("needle-test".to_string());
        let event = telemetry.make_event(&kind, Utc::now());
        let serialized = serde_json::to_value(event).expect("serialize telemetry event");

        assert_eq!(serialized["event_type"], "test_execution.started");
        assert_eq!(serialized["data"]["start_timestamp"], start_timestamp);
        assert!(serialized.get("duration_ms").is_none());
    }

    #[test]
    fn claim_recheck_event_types_are_distinct_from_canonical_verify() {
        // needle-e0054281 (GitHub #20): the dispatch pipeline's two stage
        // re-checks used to reuse the canonical `bead.claim.verify_*` names,
        // so the one `verify_started` per dispatch counted three
        // `verify_success`. The re-check names must stay distinct from the
        // canonical ones or the stream overstates the ratio again.
        let canonical_verify = [
            (
                EventKind::ClaimVerifyStarted {
                    bead_id: BeadId::from("nd-x"),
                    expected_actor: "worker-1".to_string(),
                },
                "bead.claim.verify_started",
            ),
            (
                EventKind::ClaimVerifySuccess {
                    bead_id: BeadId::from("nd-x"),
                    expected_actor: "worker-1".to_string(),
                    workspace: "/tmp/ws".to_string(),
                    claim_epoch: Some(3),
                },
                "bead.claim.verify_success",
            ),
            (
                EventKind::ClaimVerifyFailed {
                    bead_id: BeadId::from("nd-x"),
                    expected_actor: "worker-1".to_string(),
                    actual_status: "in_progress".to_string(),
                    actual_assignee: "worker-1".to_string(),
                    target_workspace: "/tmp/ws".to_string(),
                    category: ClaimVerifyErrorCategory::ClaimMismatch,
                    failed_fields: vec!["claim_epoch".to_string()],
                },
                "bead.claim.verify_failed",
            ),
        ];
        let stage_rechecks = [
            (
                EventKind::ClaimRecheckSucceeded {
                    bead_id: BeadId::from("nd-x"),
                    expected_actor: "worker-1".to_string(),
                    stage: "pre_spawn".to_string(),
                },
                "bead.claim.recheck_succeeded",
            ),
            (
                EventKind::ClaimRecheckFailed {
                    bead_id: BeadId::from("nd-x"),
                    expected_actor: "worker-1".to_string(),
                    stage: "dispatching".to_string(),
                    target_workspace: Some("/tmp/ws".to_string()),
                    category: ClaimVerifyErrorCategory::ClaimMismatch,
                    actual_status: "open".to_string(),
                    actual_assignee: "other-worker".to_string(),
                },
                "bead.claim.recheck_failed",
            ),
        ];

        for (kind, name) in canonical_verify.iter().chain(stage_rechecks.iter()) {
            assert_eq!(kind.event_type(), *name);
        }
        for (recheck, recheck_name) in stage_rechecks.iter() {
            for (_, canonical_name) in canonical_verify.iter() {
                assert_ne!(
                    recheck.event_type(),
                    *canonical_name,
                    "re-check event {recheck_name} must not be countable as {canonical_name}"
                );
            }
        }
    }

    #[test]
    fn config_reload_event_types_and_payloads_are_stable_and_value_free() {
        let detected = EventKind::ConfigReloadDetected;
        assert_eq!(detected.event_type(), "config.reload.detected");
        assert_eq!(detected.to_data(), serde_json::json!({}));

        let applied = EventKind::ConfigReloadApplied {
            changed_keys: vec![
                "agent.timeout".to_string(),
                "telemetry.otlp_sink.headers".to_string(),
            ],
        };
        assert_eq!(applied.event_type(), "config.reload.applied");
        assert_eq!(
            applied.to_data(),
            serde_json::json!({
                "changed_keys": ["agent.timeout", "telemetry.otlp_sink.headers"]
            })
        );

        let rejected = EventKind::ConfigReloadRejected {
            validation_errors: vec![
                "worker.max_workers: must be at least 1".to_string(),
                "telemetry.otlp_sink.headers: referenced environment variable is unavailable"
                    .to_string(),
            ],
        };
        assert_eq!(rejected.event_type(), "config.reload.rejected");
        assert_eq!(
            rejected.to_data(),
            serde_json::json!({
                "validation_errors": [
                    "worker.max_workers: must be at least 1",
                    "telemetry.otlp_sink.headers: referenced environment variable is unavailable"
                ]
            })
        );

        let restart_required = EventKind::ConfigReloadRestartRequired {
            keys: vec!["workspace.home".to_string(), "bead_cli.backend".to_string()],
        };
        assert_eq!(
            restart_required.event_type(),
            "config.reload.restart_required"
        );
        assert_eq!(
            restart_required.to_data(),
            serde_json::json!({ "keys": ["workspace.home", "bead_cli.backend"] })
        );
    }

    #[test]
    fn event_kind_bead_id_extracted_correctly() {
        let id = BeadId::from("needle-xyz");
        let kind = EventKind::ClaimSuccess {
            bead_id: id.clone(),
            priority: 1,
            strand: "pluck".to_string(),
        };
        assert_eq!(kind.bead_id(), Some(id));

        let kind = EventKind::QueueEmpty;
        assert_eq!(kind.bead_id(), None);

        let kind = EventKind::BeadReleased {
            bead_id: BeadId::from("nd-r"),
            reason: "failure".to_string(),
        };
        assert!(kind.bead_id().is_some());

        let kind = EventKind::HeartbeatEmitted {
            bead_id: None,
            state: "SELECTING".to_string(),
        };
        assert!(kind.bead_id().is_none());
    }

    #[test]
    fn event_kind_to_data_is_valid_json() {
        let kind = EventKind::WorkerStarted {
            worker_name: "needle-alpha".to_string(),
            version: "0.1.0".to_string(),
        };
        let data = kind.to_data();
        assert_eq!(data["worker_name"], "needle-alpha");
        assert_eq!(data["version"], "0.1.0");
    }

    #[test]
    fn event_kind_duration_ms_extracted() {
        let kind = EventKind::DispatchCompleted {
            bead_id: BeadId::from("nd-x"),
            exit_code: 0,
            duration_ms: 1234,
            agent: "claude".to_string(),
            model: Some("claude-sonnet-4-6".to_string()),
            provider: Some("anthropic".to_string()),
        };
        assert_eq!(kind.duration_ms(), Some(1234));

        let kind = EventKind::BeadCompleted {
            bead_id: BeadId::from("nd-x"),
            duration_ms: 5000,
        };
        assert_eq!(kind.duration_ms(), Some(5000));

        let kind = EventKind::QueueEmpty;
        assert_eq!(kind.duration_ms(), None);
    }

    #[test]
    fn timeout_event_preserves_reason_limits_and_elapsed_time() {
        let kind = EventKind::AgentTimeout {
            bead_id: BeadId::from("nd-timeout"),
            reason: crate::dispatch::TimeoutReason::Idle {
                timeout_secs: 5,
                last_output_age_secs: 6,
            },
            elapsed_ms: 6_125,
            idle_timeout_secs: 5,
            hard_timeout_secs: 30,
        };

        assert_eq!(kind.event_type(), "agent.timeout");
        assert_eq!(kind.duration_ms(), Some(6_125));
        assert_eq!(
            kind.to_data(),
            serde_json::json!({
                "bead_id": "nd-timeout",
                "reason": "idle",
                "reason_details": {
                    "idle": {
                        "timeout_secs": 5,
                        "last_output_age_secs": 6
                    }
                },
                "elapsed_ms": 6125,
                "idle_timeout_secs": 5,
                "hard_timeout_secs": 30
            })
        );
    }

    #[test]
    fn outcome_classification_carries_timeout_reason() {
        let kind = EventKind::OutcomeClassified {
            bead_id: BeadId::from("nd-timeout"),
            outcome: "timeout".to_string(),
            exit_code: 124,
            timeout_reason: Some(crate::dispatch::TimeoutReason::Hard { timeout_secs: 30 }),
        };

        assert_eq!(kind.to_data()["timeout_reason"], "hard");
    }

    #[test]
    fn telemetry_event_serializes_to_valid_json() {
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "test_event".to_string(),
            worker_id: "needle-test".to_string(),
            session_id: "abcd1234".to_string(),
            sequence: 0,
            bead_id: Some(BeadId::from("needle-abc")),
            workspace: None,
            data: serde_json::json!({ "key": "value" }),
            duration_ms: Some(42),
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let json = serde_json::to_string(&event).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse back");
        assert_eq!(parsed["event_type"], "test_event");
        assert_eq!(parsed["sequence"], 0);
        assert_eq!(parsed["duration_ms"], 42);
    }

    #[test]
    fn telemetry_event_json_roundtrip() {
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "bead.claim.attempted".to_string(),
            worker_id: "needle-01".to_string(),
            session_id: "deadbeef".to_string(),
            sequence: 42,
            bead_id: Some(BeadId::from("nd-abc")),
            workspace: Some(PathBuf::from("/home/coder/project")),
            data: serde_json::json!({ "retry_number": 2 }),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let json = serde_json::to_string(&event).expect("serialize");
        let parsed: TelemetryEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.event_type, event.event_type);
        assert_eq!(parsed.worker_id, event.worker_id);
        assert_eq!(parsed.session_id, event.session_id);
        assert_eq!(parsed.sequence, event.sequence);
        assert_eq!(parsed.bead_id, event.bead_id);
        assert_eq!(parsed.data["retry_number"], 2);
    }

    #[test]
    fn attempt_id_stamps_events_between_set_and_clear() {
        let telemetry = Telemetry::new("needle-test".to_string());
        assert_eq!(telemetry.attempt_id(), None, "no attempt before dispatch");

        let attempt_id = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f";
        telemetry.set_attempt_id(attempt_id);

        let in_cycle = telemetry.make_event(&EventKind::QueueEmpty, Utc::now());
        assert_eq!(
            in_cycle.attempt_id.as_deref(),
            Some(attempt_id),
            "events emitted during the dispatch cycle carry the provisional attempt ID"
        );

        telemetry.clear_attempt_id();
        assert_eq!(telemetry.attempt_id(), None);
        let after_cycle = telemetry.make_event(&EventKind::QueueEmpty, Utc::now());
        assert_eq!(
            after_cycle.attempt_id, None,
            "post-cycle events must not be attributed to the previous attempt"
        );
    }

    #[test]
    fn each_dispatch_cycle_mints_a_distinct_attempt_id_and_owns_its_events() {
        // Two dispatches back to back, each shaped like the worker's cycle:
        // mint at dispatch start, emit, clear at cycle end. Every event must
        // carry its own cycle's ID — never the previous attempt's — and the
        // two IDs must differ (plan section 4.4 step 1: one provisional ID per
        // dispatch, so ledger rows never join two dispatches together).
        let telemetry = Telemetry::new("needle-test".to_string());
        let mut minted: Vec<String> = Vec::new();

        for _ in 0..2 {
            let attempt_id = uuid::Uuid::now_v7().to_string();
            telemetry.set_attempt_id(&attempt_id);

            let event = telemetry.make_event(&EventKind::QueueEmpty, Utc::now());
            assert_eq!(
                event.attempt_id.as_deref(),
                Some(attempt_id.as_str()),
                "every event of a dispatch cycle carries that cycle's attempt ID"
            );
            let stored = event.attempt_id.as_deref().expect("just asserted present");
            let parsed =
                uuid::Uuid::parse_str(stored).expect("the attempt ID must be a valid UUID");
            assert_eq!(
                parsed.get_version_num(),
                7,
                "attempt IDs are UUIDv7 so ledger rows sort by dispatch start"
            );
            minted.push(attempt_id);

            telemetry.clear_attempt_id();
            assert_eq!(
                telemetry.attempt_id(),
                None,
                "the cycle is over: no attempt ID may leak into the next dispatch"
            );
        }

        assert_ne!(
            minted[0], minted[1],
            "two dispatches must never share a provisional attempt ID"
        );
    }

    #[test]
    fn attempt_id_is_visible_through_a_cloned_handle() {
        // The outcome handler holds its own clone of the worker's telemetry
        // handle (`OutcomeHandler::new(config, telemetry.clone())`), so the ID
        // assigned at dispatch start must resolve through that clone too.
        let telemetry = Telemetry::new("needle-test".to_string());
        let handler_handle = telemetry.clone();
        assert_eq!(handler_handle.attempt_id(), None);

        telemetry.set_attempt_id("017f22e2-79b0-7cc3-98c4-dc0c0c07398f");
        assert_eq!(
            handler_handle.attempt_id().as_deref(),
            Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f"),
            "the dispatch-assigned attempt ID must be readable from the outcome handler's handle"
        );
    }

    // ── attempt.resolved schema fixture (N-T16) ──────────────────────────────
    //
    // The fixture itself, the JSON Schema subset that validates a row against
    // it, and the extractor for the docs' published examples all live in
    // `test_utils` (shared with the outcome handler's tests).

    /// A fully-populated ledger row, mirroring what the outcome handler emits
    /// at the end of a real dispatch cycle.
    fn attempt_resolved_fields() -> AttemptResolvedFields {
        AttemptResolvedFields {
            attempt_id: uuid::Uuid::now_v7().to_string(),
            provisional: true,
            gate_degraded: false,
            provider_degraded: false,
            bead_id: BeadId::from("needle-96dec90b"),
            workspace: "/home/coding/NEEDLE".to_string(),
            bead_revision_start: Some("f902c854".to_string()),
            claim_revision: Some(17),
            assignee: Some("needle-test".to_string()),
            claim_epoch: Some(3),
            claim_handle: None,
            backend_capabilities: Some(serde_json::json!({"atomic_claim": true})),
            worker: "needle-test".to_string(),
            adapter: "claude-code-glm-5.3-flash".to_string(),
            harness: Some("claude-code".to_string()),
            model: Some("glm-5.3-flash".to_string()),
            requested_model: Some("glm-5.3-flash".to_string()),
            effective_model: Some("glm-5.3-flash".to_string()),
            model_resolution_source: Some("claude_message.model".to_string()),
            provider: Some("anthropic".to_string()),
            prompt_template: "pluck".to_string(),
            template_version: "pluck-default".to_string(),
            context_manifest_hash: None, // absent until N-T10
            profile_version: Some("1".to_string()),
            context_mode: Some("standard".to_string()),
            effort: Some("max".to_string()),
            max_turns: Some(100),
            timeout_policy: Some("idle 900s / hard 3600s".to_string()),
            gate_results: vec![
                GateResultEntry {
                    name: "fmt".to_string(),
                    status: "pass".to_string(),
                    duration_ms: 0,
                },
                GateResultEntry {
                    name: "clippy".to_string(),
                    status: "fail".to_string(),
                    duration_ms: 0,
                },
            ],
            outcome: "work_failure".to_string(),
            requested_action: "Released".to_string(),
            confirmed_state: None,
            tokens_in: Some(120_000),
            tokens_out: Some(4_500),
            estimated_cost_usd: Some(0.0921),
            provider_errors: 15,
            provider_error_classes: std::collections::BTreeMap::from([(
                "api_error".to_string(),
                15,
            )]),
            max_response_gap_ms: Some(613_000),
            costed: true,
            commits: vec!["deadbee".to_string()],
            commits_before_deadline: Some(1),
            duration_ms: 614_000,
            terminal_reason: Some("gate:clippy".to_string()),
            exit_code: 0,
            override_kind: None,
            wip_patch: None,
        }
    }

    #[test]
    fn nt47_costed_is_always_serialized_and_an_uncosted_row_conforms() {
        let data = EventKind::AttemptResolved(Box::new(attempt_resolved_fields())).to_data();
        assert_eq!(data["costed"], true);
        let mut degraded_fields = attempt_resolved_fields();
        degraded_fields.gate_degraded = true;
        let degraded_data = EventKind::AttemptResolved(Box::new(degraded_fields)).to_data();
        assert_eq!(degraded_data["gate_degraded"], true);
        assert_eq!(data["model"], "glm-5.3-flash");
        assert_eq!(data["requested_model"], "glm-5.3-flash");
        assert_eq!(data["effective_model"], "glm-5.3-flash");
        assert_eq!(data["model_resolution_source"], "claude_message.model");

        let mut fields = attempt_resolved_fields();
        fields.tokens_in = None;
        fields.tokens_out = None;
        fields.estimated_cost_usd = None;
        fields.costed = false;
        let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
        check_object_matches("attempt.resolved", &data, &fixture_spec())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(data["costed"], false, "an unknown cost is stated");
        assert!(
            data.get("estimated_cost_usd").is_none(),
            "an unknown cost is never a silent zero"
        );
    }

    #[test]
    fn nt46_decomposed_row_conforms_to_the_v3_fixture() {
        let mut fields = attempt_resolved_fields();
        fields.outcome = AttemptOutcome::Decomposed.as_str().to_string();
        fields.prompt_template = "split".to_string();
        fields.terminal_reason = Some("decomposed:split_template".to_string());
        let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
        check_object_matches("attempt.resolved", &data, &fixture_spec())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(data["schema_version"], 3);
        assert_eq!(data["outcome"], "decomposed");
    }

    #[test]
    fn nt25_pre_deadline_count_rides_every_outcome_kind() {
        // The count describes the attempt's commit cadence, not its verdict,
        // so every terminal path must carry it: successful, failed, timed
        // out (indeterminate), and each otherwise-terminal resolution.
        for outcome in AttemptOutcome::ALL {
            let mut fields = attempt_resolved_fields();
            fields.outcome = outcome.as_str().to_string();
            let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
            assert_eq!(data["outcome"], outcome.as_str());
            assert_eq!(
                data["commits_before_deadline"], 1,
                "a {outcome} row must carry the pre-deadline commit count"
            );
            check_object_matches("attempt.resolved", &data, &fixture_spec())
                .unwrap_or_else(|e| panic!("{e}"));
        }
    }

    #[test]
    fn nt25_zero_pre_deadline_count_is_emitted_not_omitted() {
        // A counted zero says no commit beat the checkpoint mark — a fact,
        // distinct from the unknown (null) the v3 fixture also allows.
        let mut fields = attempt_resolved_fields();
        fields.commits_before_deadline = Some(0);
        let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
        assert_eq!(data["commits_before_deadline"], 0);
        check_object_matches("attempt.resolved", &data, &fixture_spec())
            .unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn nt25_pre_deadline_count_is_v3_only_across_versioned_fixtures() {
        // v3 is the contract that adds the count (N-T25). The v1/v2
        // snapshots describe rows written before it existed, so the field
        // staying out of them is what keeps old rows valid against their
        // own schema_version.
        let v3 = attempt_resolved_fixture();
        assert!(
            v3["required"]
                .as_array()
                .expect("v3 fixture must declare required fields")
                .iter()
                .any(|value| value.as_str() == Some("commits_before_deadline")),
            "the v3 contract must require the pre-deadline commit count"
        );
        for (version, raw) in [
            (
                "v1",
                include_str!("../../tests/fixtures/attempt-resolved-v1.schema.json"),
            ),
            (
                "v2",
                include_str!("../../tests/fixtures/attempt-resolved-v2.schema.json"),
            ),
        ] {
            let fixture: serde_json::Value = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("{version} fixture must parse: {e}"));
            assert!(
                fixture["properties"]
                    .get("commits_before_deadline")
                    .is_none(),
                "the {version} snapshot must not describe the v3-only count"
            );
            let required = fixture["required"]
                .as_array()
                .expect("versioned fixture must declare required fields");
            assert!(
                !required
                    .iter()
                    .any(|value| value.as_str() == Some("commits_before_deadline")),
                "the {version} snapshot must not require the v3-only count"
            );
        }
    }

    #[test]
    fn attempt_resolved_fixture_describes_this_event() {
        let fixture = attempt_resolved_fixture();
        assert_eq!(fixture["title"], "attempt.resolved");
        assert_eq!(
            fixture["$id"],
            "https://ardenone.com/schemas/needle/attempt-resolved-v3.schema.json"
        );
        // Every field AttemptResolvedFields can emit is covered by the fixture.
        for field in [
            "schema_version",
            "attempt_id",
            "provisional",
            "bead_id",
            "workspace",
            "bead_revision_start",
            "claim_revision",
            "assignee",
            "claim_epoch",
            "backend_capabilities",
            "worker",
            "adapter",
            "harness",
            "model",
            "provider",
            "prompt_template",
            "template_version",
            "context_manifest_hash",
            "gate_results",
            "outcome",
            "requested_action",
            "confirmed_state",
            "tokens_in",
            "tokens_out",
            "estimated_cost_usd",
            "provider_errors",
            "provider_error_classes",
            "max_response_gap_ms",
            "costed",
            "commits",
            "commits_before_deadline",
            "duration_ms",
            "terminal_reason",
            "exit_code",
            "wip_patch",
        ] {
            assert!(
                fixture["properties"].get(field).is_some(),
                "fixture does not describe field {field}"
            );
        }
    }

    #[test]
    fn attempt_resolved_row_conforms_to_the_schema_fixture() {
        let data = EventKind::AttemptResolved(Box::new(attempt_resolved_fields())).to_data();
        assert_eq!(data["commits_before_deadline"], 1);
        check_object_matches("attempt.resolved", &data, &fixture_spec())
            .unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn attempt_resolved_row_with_only_required_fields_conforms() {
        let mut fields = attempt_resolved_fields();
        fields.bead_revision_start = None;
        fields.model = None;
        fields.provider = None;
        fields.context_manifest_hash = None;
        fields.confirmed_state = None;
        fields.tokens_in = None;
        fields.tokens_out = None;
        fields.estimated_cost_usd = None;
        fields.terminal_reason = None;
        fields.gate_results = Vec::new();
        fields.commits = Vec::new();
        fields.commits_before_deadline = None;

        let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
        check_object_matches("attempt.resolved", &data, &fixture_spec())
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(data["commits_before_deadline"].is_null());
        assert!(
            data.get("model").is_none(),
            "absent optional fields must be omitted, not null"
        );
    }

    #[test]
    fn attempt_resolved_validator_rejects_an_unknown_field() {
        // Proves the conformance check is not vacuous: a field outside the
        // fixture contract must fail, since v1 rows are what consumers join on.
        let mut data = EventKind::AttemptResolved(Box::new(attempt_resolved_fields())).to_data();
        data["attempts"] = serde_json::json!(1);
        let result = check_object_matches("attempt.resolved", &data, &fixture_spec());
        assert!(result.is_err(), "an unknown field must fail validation");
    }

    #[test]
    fn attempt_resolved_validator_rejects_an_off_enum_outcome() {
        let mut fields = attempt_resolved_fields();
        fields.outcome = "success-ish".to_string();
        let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
        let result = check_object_matches("attempt.resolved", &data, &fixture_spec());
        assert!(
            result.is_err(),
            "an outcome outside the enum must fail validation"
        );
    }

    #[test]
    fn attempt_resolved_row_carries_wip_patch_reference() {
        let mut fields = attempt_resolved_fields();
        fields.wip_patch = Some(crate::wip::WipPatch {
            path: ".beads/traces/needle-96dec90b/wip-att.patch".to_string(),
            bytes: 123,
        });
        let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
        assert_eq!(
            data["wip_patch"]["path"],
            ".beads/traces/needle-96dec90b/wip-att.patch"
        );
        assert_eq!(data["wip_patch"]["bytes"], 123);
    }

    #[test]
    fn attempt_resolved_event_type_is_attempt_resolved() {
        let kind = EventKind::AttemptResolved(Box::new(attempt_resolved_fields()));
        assert_eq!(kind.event_type(), "attempt.resolved");
    }

    #[test]
    fn attempt_outcome_round_trips_every_variant() {
        for outcome in AttemptOutcome::ALL {
            let wire = outcome.as_str();
            let json = serde_json::to_string(&outcome).expect("serialize");
            assert_eq!(
                json,
                format!("\"{wire}\""),
                "serde wire form must equal as_str for {wire}"
            );
            let parsed: AttemptOutcome = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(parsed, outcome, "serde round-trip must preserve {wire}");
            assert_eq!(
                AttemptOutcome::try_from(wire).expect("parse"),
                outcome,
                "try_from must round-trip {wire}"
            );
            assert_eq!(
                outcome.to_string(),
                wire,
                "Display must equal as_str for {wire}"
            );
        }
    }

    #[test]
    fn attempt_outcome_wire_vocabulary_matches_the_schema_fixture() {
        let mut fixture_enum: Vec<String> = attempt_resolved_fixture()["properties"]["outcome"]
            ["enum"]
            .as_array()
            .expect("fixture outcome must declare an enum")
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .expect("enum entries are strings")
                    .to_string()
            })
            .collect();
        fixture_enum.sort();
        let mut wire: Vec<String> = AttemptOutcome::ALL
            .iter()
            .map(|outcome| outcome.as_str().to_string())
            .collect();
        wire.sort();
        assert_eq!(
            wire, fixture_enum,
            "AttemptOutcome and the versioned fixture's outcome enum must not drift apart"
        );
    }

    #[test]
    fn attempt_outcome_rejects_strings_outside_the_vocabulary() {
        assert!(AttemptOutcome::try_from("success-ish").is_err());
        // The vocabulary is case-exact: ledger consumers join on these strings.
        assert!(AttemptOutcome::try_from("Verified_Success").is_err());
        assert!(AttemptOutcome::try_from("").is_err());
    }

    #[test]
    fn attempt_resolved_row_round_trips_through_the_jsonl_record() {
        let mut fields = attempt_resolved_fields();
        fields.context_manifest_hash = Some("9f2b1c4d5e6a7b8c".to_string());
        let kind = EventKind::AttemptResolved(Box::new(fields.clone()));
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: kind.event_type().to_string(),
            worker_id: fields.worker.clone(),
            session_id: "abcd1234".to_string(),
            sequence: 7,
            bead_id: Some(fields.bead_id.clone()),
            workspace: Some(PathBuf::from(&fields.workspace)),
            data: kind.to_data(),
            duration_ms: Some(fields.duration_ms),
            trace_id: None,
            span_id: None,
            attempt_id: Some(fields.attempt_id.clone()),
        };

        let json = serde_json::to_string(&event).expect("serialize");
        let parsed: TelemetryEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.event_type, "attempt.resolved");
        assert_eq!(
            parsed.attempt_id.as_deref(),
            Some(fields.attempt_id.as_str()),
            "the provisional attempt ID must survive the JSONL round-trip"
        );
        assert_eq!(
            parsed.data, event.data,
            "the ledger payload must survive the JSONL round-trip byte-identically"
        );
        assert_eq!(parsed.data["schema_version"], 3);
        assert_eq!(parsed.data["outcome"], "work_failure");
        assert_eq!(
            parsed.data["context_manifest_hash"], "9f2b1c4d5e6a7b8c",
            "a present hash must survive the round-trip"
        );
        assert_eq!(parsed.duration_ms, Some(fields.duration_ms));
    }

    /// The fixture must validate a payload *captured* through the real emit
    /// path — envelope built by `make_event`, payload serialized by `to_data`
    /// — not only values a test constructed by hand.
    #[tokio::test]
    async fn captured_attempt_resolved_payload_conforms_to_the_schema_fixture() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("needle-test".to_string(), sink);
        telemetry.set_workspace("/home/coding/NEEDLE");
        let attempt_id = uuid::Uuid::now_v7().to_string();
        telemetry.set_attempt_id(&attempt_id);

        // Production copies the row's id out of the telemetry cell itself
        // (OutcomeHandler reads `telemetry.attempt_id()` into the fields), so
        // mirror that here — a row carrying some other id than the envelope
        // would be a producer bug this test must not simulate.
        let mut fields = attempt_resolved_fields();
        fields.attempt_id = attempt_id.clone();
        telemetry
            .emit(
                EventKind::AttemptResolved(Box::new(fields.clone())),
                Utc::now(),
            )
            .expect("emit should not fail");
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let captured = events.lock().unwrap();
        assert_eq!(captured.len(), 1, "one dispatch, one captured row");
        let row = &captured[0];
        assert_eq!(row.event_type, "attempt.resolved");
        // The envelope agrees with the row it carries: same attempt, same
        // bead, same workspace — ledger consumers can join on either.
        assert_eq!(row.attempt_id.as_deref(), Some(attempt_id.as_str()));
        assert_eq!(
            row.attempt_id.as_deref(),
            row.data["attempt_id"].as_str(),
            "envelope attempt_id must match the row's own field"
        );
        assert_eq!(
            row.bead_id.as_ref().map(|bead| bead.to_string()),
            Some(fields.bead_id.to_string()),
            "envelope bead_id must match the row's own field"
        );
        assert_eq!(
            row.workspace
                .as_ref()
                .map(|path| path.display().to_string()),
            Some(fields.workspace.clone()),
            "envelope workspace must match the row's own field"
        );
        check_object_matches("captured attempt.resolved", &row.data, &fixture_spec())
            .unwrap_or_else(|e| panic!("{e}"));
    }

    /// The examples published in docs/telemetry-event-schema.md are the shape
    /// consumers copy; each one's ledger row must satisfy the same versioned
    /// fixture the code does, and its envelope must agree with the row.
    #[test]
    fn documented_examples_conform_to_the_schema_fixture() {
        let examples = documented_attempt_resolved_examples();
        assert!(
            examples.len() >= 2,
            "docs must document at least a verified_success and a work_failure row, found {}",
            examples.len()
        );
        for (line, example) in &examples {
            let data = example.get("data").unwrap_or_else(|| {
                panic!("attempt.resolved example at docs line {line} must nest its ledger row under `data`")
            });
            check_object_matches("docs attempt.resolved", data, &fixture_spec())
                .unwrap_or_else(|e| panic!("docs example at line {line}: {e}"));
            assert_eq!(
                example["attempt_id"].as_str(),
                data["attempt_id"].as_str(),
                "docs line {line}: envelope attempt_id must match the row"
            );
            assert_eq!(
                example["bead_id"].as_str(),
                data["bead_id"].as_str(),
                "docs line {line}: envelope bead_id must match the row"
            );
            assert_eq!(
                example["worker_id"].as_str(),
                data["worker"].as_str(),
                "docs line {line}: envelope worker_id must match the row's worker"
            );
            assert_eq!(
                example["workspace"].as_str(),
                data["workspace"].as_str(),
                "docs line {line}: envelope workspace must match the row"
            );
        }
    }

    /// The two rows the contract requires docs to publish: a verified success,
    /// and the load-bearing case — a gate rejection behind a zero exit code.
    #[test]
    fn docs_document_a_verified_success_and_a_work_failure_row() {
        let examples = documented_attempt_resolved_examples();
        let outcomes: Vec<&str> = examples
            .iter()
            .filter_map(|(_, example)| example["data"]["outcome"].as_str())
            .collect();
        assert!(
            outcomes.contains(&"verified_success"),
            "docs need a documented verified_success row, found {outcomes:?}"
        );
        assert!(
            outcomes.contains(&"work_failure"),
            "docs need a documented work_failure row, found {outcomes:?}"
        );

        for (line, example) in &examples {
            let data = &example["data"];
            if data["outcome"] == "verified_success" {
                assert!(
                    data.get("terminal_reason").is_none(),
                    "docs line {line}: a verified success carries no terminal_reason"
                );
            } else if data["outcome"] == "work_failure" {
                assert_eq!(
                    data["exit_code"], 0,
                    "docs line {line}: the documented work_failure must be the case the semantics hang on — a rejected gate behind a zero exit code"
                );
                let reason = data["terminal_reason"].as_str().unwrap_or_else(|| {
                    panic!("docs line {line}: the row must say which gate rejected the work")
                });
                let gate = reason.strip_prefix("gate:").unwrap_or_else(|| {
                    panic!(
                        "docs line {line}: terminal_reason {reason:?} must name the rejecting gate"
                    )
                });
                assert!(
                    data["gate_results"]
                        .as_array()
                        .expect("gate_results is an array")
                        .iter()
                        .any(|g| g["name"].as_str() == Some(gate)
                            && g["status"].as_str() == Some("fail")),
                    "docs line {line}: terminal_reason {reason} must name a gate the row shows failing"
                );
            }
        }
    }

    #[test]
    fn attempt_resolved_row_omits_context_manifest_hash_when_none() {
        // v1 contract: the hash is absent until N-T10 ships manifest hashing,
        // never null — the versioned fixture types the field as a plain
        // string, so a null would fail every downstream validator.
        let mut fields = attempt_resolved_fields();
        fields.context_manifest_hash = None;
        let data = EventKind::AttemptResolved(Box::new(fields)).to_data();
        assert!(
            data.get("context_manifest_hash").is_none(),
            "an absent hash must be omitted, not serialized as null: {data}"
        );
    }

    #[test]
    fn telemetry_event_serializes_attempt_id_only_when_present() {
        let attempt_id = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f";
        let with_attempt = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "state.transition".to_string(),
            worker_id: "needle-test".to_string(),
            session_id: "abcd1234".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: Some(attempt_id.to_string()),
        };
        let json = serde_json::to_string(&with_attempt).expect("serialize");
        assert!(
            json.contains(&format!("\"attempt_id\":\"{attempt_id}\"")),
            "JSONL records must carry attempt_id during a dispatch: {json}"
        );

        let without_attempt = TelemetryEvent {
            attempt_id: None,
            ..with_attempt
        };
        let json = serde_json::to_string(&without_attempt).expect("serialize");
        assert!(
            !json.contains("attempt_id"),
            "attempt_id should be omitted outside a dispatch cycle: {json}"
        );
    }

    #[test]
    fn telemetry_event_optional_fields_omitted_when_none() {
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "worker.started".to_string(),
            worker_id: "needle-01".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let json = serde_json::to_string(&event).expect("serialize");
        assert!(
            !json.contains("bead_id"),
            "bead_id should be omitted: {}",
            json
        );
        assert!(
            !json.contains("duration_ms"),
            "duration_ms should be omitted: {}",
            json
        );
        assert!(
            !json.contains("trace_id"),
            "trace_id should be omitted: {}",
            json
        );
        assert!(
            !json.contains("span_id"),
            "span_id should be omitted: {}",
            json
        );
    }

    #[test]
    fn session_id_is_8_hex_chars() {
        let id = generate_session_id();
        assert_eq!(id.len(), 8, "session ID should be 8 chars: {}", id);
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit()),
            "session ID should be hex: {}",
            id
        );
    }

    #[test]
    fn session_ids_are_unique() {
        let ids: Vec<String> = (0..10).map(|_| generate_session_id()).collect();
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert!(unique.len() > 1, "session IDs should vary: {:?}", ids);
    }

    #[test]
    fn sequence_numbers_are_monotonic() {
        let seq = Arc::new(AtomicU64::new(0));
        let a = seq.fetch_add(1, Ordering::Relaxed);
        let b = seq.fetch_add(1, Ordering::Relaxed);
        let c = seq.fetch_add(1, Ordering::Relaxed);
        assert!(a < b);
        assert!(b < c);
    }

    #[tokio::test]
    async fn emit_does_not_block() {
        let telemetry = Telemetry::new("needle-test".to_string());
        for i in 0..100u32 {
            telemetry
                .emit(
                    EventKind::ClaimAttempt {
                        bead_id: BeadId::from("needle-abc"),
                        attempt: i,
                    },
                    chrono::Utc::now(),
                )
                .expect("emit should not fail");
        }
    }

    #[tokio::test]
    async fn emitter_delivers_events_to_sink() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);

        telemetry
            .emit(
                EventKind::WorkerStarted {
                    worker_name: "test-worker".to_string(),
                    version: "0.1.0".to_string(),
                },
                chrono::Utc::now(),
            )
            .unwrap();
        telemetry
            .emit(
                EventKind::ClaimAttempt {
                    bead_id: BeadId::from("nd-test"),
                    attempt: 1,
                },
                chrono::Utc::now(),
            )
            .unwrap();

        telemetry.configure_explore_starvation(15);
        let start = Utc::now();
        let scan = |timestamp: DateTime<Utc>| {
            telemetry
                .emit(
                    EventKind::ExploreScanSummary {
                        workspaces_visited: vec!["/remote/workspace".to_string()],
                        workspaces_with_candidates: Vec::new(),
                        total_candidates: 0,
                        exclusion_reasons: vec!["filtered_2".to_string()],
                        duration_ms: 1,
                        scan_start_at: timestamp.to_rfc3339(),
                    },
                    timestamp,
                )
                .unwrap();
        };
        scan(start);
        scan(start + chrono::Duration::minutes(14));
        scan(start + chrono::Duration::minutes(15));
        scan(start + chrono::Duration::minutes(16));

        // Drop to close channel and drain
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        assert_eq!(
            collected.len(),
            7,
            "expected 7 events, got {}",
            collected.len()
        );
        assert_eq!(collected[0].event_type, "worker.started");
        assert_eq!(collected[0].sequence, 0);
        assert_eq!(collected[1].event_type, "bead.claim.attempted");
        assert_eq!(collected[1].sequence, 1);
        assert_eq!(collected[1].bead_id, Some(BeadId::from("nd-test")));
        let alarms: Vec<_> = collected
            .iter()
            .filter(|event| event.event_type == "explore.starvation_alarm")
            .collect();
        assert_eq!(alarms.len(), 1);
        assert_eq!(alarms[0].data["minutes_without_claim"], 15);
        assert_eq!(alarms[0].data["threshold_minutes"], 15);
        assert_eq!(alarms[0].data["ready_beads_count"], 2);
        assert_eq!(
            alarms[0].data["workspaces_with_ready"],
            serde_json::json!(["/remote/workspace"])
        );
    }

    #[tokio::test]
    async fn emitted_events_follow_workspace_changes_within_one_session() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);

        telemetry.set_workspace("/home/coding/commitgraph");
        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        telemetry.set_workspace("/home/coding/SEAM");
        telemetry
            .emit_try_lock(EventKind::QueueEmpty, Utc::now())
            .unwrap();

        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        assert_eq!(collected.len(), 2);
        assert_eq!(
            collected[0].workspace.as_deref(),
            Some(std::path::Path::new("/home/coding/commitgraph"))
        );
        assert_eq!(
            collected[1].workspace.as_deref(),
            Some(std::path::Path::new("/home/coding/SEAM"))
        );
    }

    #[test]
    fn emit_sync_uses_current_workspace() {
        let (sink, events) = MemorySink::new();
        let telemetry =
            Telemetry::with_boxed_sinks("test-worker".to_string(), vec![Box::new(sink)]);

        telemetry.set_workspace("/tmp/private/repo");
        telemetry
            .emit_sync(EventKind::QueueEmpty, Utc::now())
            .unwrap();

        let collected = events.lock().unwrap();
        assert_eq!(
            collected[0].workspace.as_deref(),
            Some(std::path::Path::new("/tmp/private/repo"))
        );
    }

    #[tokio::test]
    async fn sequence_numbers_monotonic_in_emitter() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-seq".to_string(), sink);

        for _ in 0..10 {
            telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        }

        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        assert_eq!(collected.len(), 10);
        for (i, event) in collected.iter().enumerate() {
            assert_eq!(event.sequence, i as u64, "sequence mismatch at index {}", i);
        }
    }

    #[tokio::test]
    async fn broken_sink_does_not_crash_emitter() {
        struct BrokenSink;
        impl Sink for BrokenSink {
            fn accept(&self, _: &TelemetryEvent) -> Result<()> {
                anyhow::bail!("sink is broken")
            }
            fn flush(&self, _deadline: std::time::Duration) -> Result<()> {
                Ok(())
            }
        }

        let telemetry = Telemetry::with_sink("test-broken".to_string(), BrokenSink);
        telemetry
            .emit(
                EventKind::WorkerStarted {
                    worker_name: "test".to_string(),
                    version: "0.1.0".to_string(),
                },
                chrono::Utc::now(),
            )
            .unwrap();
        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        // No panic, no block
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn emit_try_lock_delivers_events_when_lock_available() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-try-lock".to_string(), sink);

        // emit_try_lock() should succeed when the lock is available.
        telemetry
            .emit_try_lock(
                EventKind::WorkerStarted {
                    worker_name: "test-worker".to_string(),
                    version: "0.1.0".to_string(),
                },
                Utc::now(),
            )
            .unwrap();
        telemetry
            .emit_try_lock(
                EventKind::ClaimAttempt {
                    bead_id: BeadId::from("nd-test"),
                    attempt: 1,
                },
                Utc::now(),
            )
            .unwrap();

        // Drop to close channel and drain.
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        assert_eq!(
            collected.len(),
            2,
            "expected 2 events, got {}",
            collected.len()
        );
        assert_eq!(collected[0].event_type, "worker.started");
        assert_eq!(collected[1].event_type, "bead.claim.attempted");
    }

    #[tokio::test]
    async fn emit_try_lock_gracefully_degrades_when_lock_contended() {
        let (sink, _events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-try-lock-contend".to_string(), sink);

        // Hold the sender lock to simulate contention.
        let sender_lock = telemetry.sender.clone();
        let _guard = sender_lock.lock().unwrap();

        // emit_try_lock() should return Ok(()) without blocking when lock is contended.
        let result = telemetry.emit_try_lock(EventKind::QueueEmpty, Utc::now());
        assert!(
            result.is_ok(),
            "emit_try_lock should not error on contention"
        );

        // Drop the guard and cleanup.
        drop(_guard);
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    /// A dead transport is a *loss*, not a skip: `emit_try_lock` must report
    /// `Err` so the attempt.resolved ledger emission can surface that its row
    /// died, while a deliberate `shutdown()` still degrades to `Ok(())` — an
    /// ordered stop is not a failure. And a transport restored by dropping
    /// [`Telemetry::disconnected_transport_for_testing`]'s guard carries
    /// events again: swapping the channel must not wedge the emitter.
    #[tokio::test]
    async fn emit_try_lock_distinguishes_a_dead_transport_from_shutdown() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-try-lock-dead".to_string(), sink);

        // Disconnected transport: the receiver is gone, so the send fails and
        // the loss is reported.
        {
            let _dead = telemetry.disconnected_transport_for_testing();
            let result = telemetry.emit_try_lock(EventKind::QueueEmpty, Utc::now());
            assert!(
                result.is_err(),
                "a dead transport must report the event as lost, got {result:?}"
            );
        }

        // The guard dropped: the original channel is back and delivering.
        telemetry
            .emit_try_lock(EventKind::QueueEmpty, Utc::now())
            .unwrap();

        // A deliberate shutdown puts `None` in the sender cell — that is an
        // ordered stop and must degrade to Ok(()) exactly as before.
        *telemetry.sender.lock().unwrap() = None;
        let result = telemetry.emit_try_lock(EventKind::QueueEmpty, Utc::now());
        assert!(
            result.is_ok(),
            "shutdown is an ordered stop, not an emission failure, got {result:?}"
        );

        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        assert_eq!(
            collected.len(),
            1,
            "only the post-restore emission reaches the sink, got {}",
            collected.len()
        );
    }

    #[tokio::test]
    async fn emit_gracefully_degrades_when_lock_contended() {
        let (sink, _events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-emit-contend".to_string(), sink);

        // Hold the sender lock to simulate contention.
        let sender_lock = telemetry.sender.clone();
        let _guard = sender_lock.lock().unwrap();

        // emit() should return Ok(()) without blocking when lock is contended.
        let result = telemetry.emit(EventKind::QueueEmpty, Utc::now());
        assert!(result.is_ok(), "emit should not error on contention");

        // Drop the guard and cleanup.
        drop(_guard);
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn file_sink_writes_jsonl() {
        let dir = std::env::temp_dir().join("needle-test-telem-file");
        let _ = std::fs::remove_dir_all(&dir);

        let sink = FileSink::with_dir(dir.to_path_buf(), "test-worker", "deadbeef")
            .expect("should create file sink");

        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "test.file".to_string(),
            worker_id: "test-worker".to_string(),
            session_id: "deadbeef".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({"hello": "world"}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };

        sink.accept(&event).expect("accept should succeed");
        sink.flush(std::time::Duration::from_secs(5))
            .expect("flush should succeed");

        let path = dir.join(format!(
            "test-worker-deadbeef-{}.jsonl",
            Utc::now().format("%Y-%m-%d")
        ));
        let contents = std::fs::read_to_string(&path).expect("should read file");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 1, "expected 1 line");

        let parsed: TelemetryEvent =
            serde_json::from_str(lines[0]).expect("line should be valid JSON");
        assert_eq!(parsed.event_type, "test.file");
        assert_eq!(parsed.data["hello"], "world");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn file_sink_creates_nested_directory() {
        let dir = std::env::temp_dir()
            .join("needle-test-mkdir")
            .join("nested");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());

        let sink = FileSink::with_dir(dir.to_path_buf(), "worker", "abcd1234");
        assert!(sink.is_ok(), "should create nested directory");

        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn file_sink_accept_is_visible_without_explicit_flush() {
        let tmp = tempfile::tempdir().unwrap();
        let sink =
            FileSink::with_dir(tmp.path().to_path_buf(), "test-worker", "test-session").unwrap();

        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "test.flush".to_string(),
            worker_id: "test-worker".to_string(),
            session_id: "test-session".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({"flushed": true}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        sink.accept(&event).unwrap();

        // Read the file via an independent handle — no flush() or drop of sink.
        let contents = std::fs::read_to_string(sink.path()).unwrap();
        assert!(contents.contains("test-worker"));
        assert!(contents.contains("\n"));
    }

    #[tokio::test]
    async fn timestamps_are_utc_iso8601() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-utc".to_string(), sink);

        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        let json = serde_json::to_string(&collected[0]).unwrap();
        // ISO 8601 UTC timestamps contain Z or +00:00
        assert!(
            json.contains('Z') || json.contains("+00:00"),
            "timestamp should be UTC: {}",
            json
        );
    }

    #[tokio::test]
    async fn all_event_kinds_produce_valid_events() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-all".to_string(), sink);
        let id = BeadId::from("nd-test");

        let kinds = vec![
            EventKind::WorkerStarted {
                worker_name: "w".to_string(),
                version: "0.1".to_string(),
            },
            EventKind::WorkerStopped {
                reason: "done".to_string(),
                beads_processed: 5,
                uptime_secs: 60,
            },
            EventKind::WorkerErrored {
                error_type: "config".to_string(),
                error_message: "bad".to_string(),
                beads_processed: 0,
            },
            EventKind::WorkerExhausted {
                cycle_count: 3,
                last_strand: "pluck".to_string(),
                waterfall_restarts: 0,
                restart_triggers: vec![],
                strand_evaluations: vec![],
            },
            EventKind::WorkerIdle {
                backoff_seconds: 30,
            },
            EventKind::StateTransition {
                from: WorkerState::Booting,
                to: WorkerState::Selecting,
                entered_at: None,
            },
            EventKind::StrandEvaluated {
                strand_name: "pluck".to_string(),
                result: "bead_found".to_string(),
                duration_ms: 50,
            },
            EventKind::StrandSkipped {
                strand_name: "mend".to_string(),
                reason: "disabled".to_string(),
            },
            EventKind::GenerationGateEvaluated {
                strand_name: "weave".to_string(),
                workspace: "/ws".to_string(),
                reason: "low_water".to_string(),
                eligible_ready: 0,
                low_water_reserve: 2,
            },
            EventKind::GenerationWorkCreated {
                strand_name: "weave".to_string(),
                workspace: "/ws".to_string(),
                detail: "2 beads".to_string(),
            },
            EventKind::GenerationCreatorFailed {
                strand_name: "weave".to_string(),
                workspace: "/ws".to_string(),
                error: "agent exited 1".to_string(),
            },
            EventKind::GenerationCandidateDropped {
                strand_name: "weave".to_string(),
                workspace: "/ws".to_string(),
                reason: "duplicate".to_string(),
                title: "Gap".to_string(),
                matched_bead: Some("ws-1".to_string()),
                similarity: Some(0.5),
                detail: "similarity 0.50".to_string(),
            },
            EventKind::CycleOutcome {
                outcome: crate::telemetry::CycleOutcome::Generated,
                workspace: Some("/ws".to_string()),
                strand_name: Some("weave".to_string()),
            },
            EventKind::QueueEmpty,
            EventKind::ClaimAttempt {
                bead_id: id.clone(),
                attempt: 1,
            },
            EventKind::ClaimSuccess {
                bead_id: id.clone(),
                priority: 1,
                strand: "pluck".to_string(),
            },
            EventKind::ClaimRaceLost {
                bead_id: id.clone(),
            },
            EventKind::ClaimRaceLostSkipped {
                consecutive_losses: 5,
                threshold: 5,
            },
            EventKind::ClaimFailed {
                bead_id: id.clone(),
                reason: "not open".to_string(),
            },
            EventKind::BeadReleased {
                bead_id: id.clone(),
                reason: "failure".to_string(),
            },
            EventKind::BeadCompleted {
                bead_id: id.clone(),
                duration_ms: 5000,
            },
            EventKind::BeadOrphaned {
                bead_id: id.clone(),
            },
            EventKind::DispatchStarted {
                bead_id: id.clone(),
                agent: "claude".to_string(),
                prompt_len: 100,
                template_name: "pluck".to_string(),
                template_version: "pluck-default".to_string(),
                prompt_hash: "abc123".to_string(),
            },
            EventKind::DispatchCompleted {
                bead_id: id.clone(),
                exit_code: 0,
                duration_ms: 3000,
                agent: "claude".to_string(),
                model: Some("claude-sonnet-4-6".to_string()),
                provider: Some("anthropic".to_string()),
            },
            EventKind::OutcomeClassified {
                bead_id: id.clone(),
                outcome: "success".to_string(),
                exit_code: 0,
                timeout_reason: None,
            },
            EventKind::OutcomeHandled {
                bead_id: id.clone(),
                outcome: "success".to_string(),
                action: "none".to_string(),
            },
            EventKind::HeartbeatEmitted {
                bead_id: Some(id.clone()),
                state: "EXECUTING".to_string(),
            },
            EventKind::StuckDetected {
                bead_id: id.clone(),
                age_secs: 600,
            },
            EventKind::StuckReleased {
                bead_id: id.clone(),
                peer_worker: "other".to_string(),
            },
            EventKind::HealthCheck {
                db_healthy: true,
                disk_free_mb: 10240,
                peer_count: 2,
            },
            EventKind::EffortRecorded {
                bead_id: id.clone(),
                elapsed_ms: 45000,
                agent_name: "claude-sonnet".to_string(),
                model: Some("glm-4.7".to_string()),
                requested_model: Some("glm-4.7".to_string()),
                effective_model: Some("glm-5.3-flash".to_string()),
                model_resolution_source: Some("claude_message.model".to_string()),
                provider: Some("anthropic".to_string()),
                tokens_in: Some(10000),
                tokens_out: Some(2000),
                estimated_cost_usd: Some(0.06),
            },
            EventKind::ProviderModelSubstituted {
                attempt_id: "attempt-1".to_string(),
                requested_model: "glm-4.7".to_string(),
                effective_model: "glm-5.3-flash".to_string(),
                model_resolution_source: "claude_message.model".to_string(),
                provider: Some("anthropic".to_string()),
            },
            EventKind::BudgetWarning {
                daily_cost: 8.50,
                threshold: 5.0,
            },
            EventKind::BudgetStop {
                daily_cost: 55.0,
                threshold: 50.0,
            },
            EventKind::PulseScannerStarted {
                scanner_name: "clippy".to_string(),
            },
            EventKind::PulseScannerCompleted {
                scanner_name: "clippy".to_string(),
                findings_count: 5,
            },
            EventKind::PulseScannerFailed {
                scanner_name: "clippy".to_string(),
                error: "timeout".to_string(),
            },
            EventKind::PulseBeadCreated {
                bead_id: id.clone(),
                scanner_name: "clippy".to_string(),
                severity: 2,
            },
            EventKind::PulseSkipped {
                reason: "cooldown".to_string(),
            },
            EventKind::SinkError {
                message: "test".to_string(),
            },
        ];

        for kind in &kinds {
            telemetry.emit(kind.clone(), chrono::Utc::now()).unwrap();
        }

        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let collected = events.lock().unwrap();
        assert_eq!(
            collected.len(),
            kinds.len(),
            "expected {} events, got {}",
            kinds.len(),
            collected.len()
        );

        // Every event should roundtrip through JSON
        for event in collected.iter() {
            let json = serde_json::to_string(event).expect("serialize");
            let parsed: TelemetryEvent = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(parsed.event_type, event.event_type);
            assert_eq!(parsed.sequence, event.sequence);
        }
        let effort = collected
            .iter()
            .find(|event| event.event_type == "effort.recorded")
            .expect("effort event should be present");
        assert_eq!(effort.data["model"], "glm-4.7");
        assert_eq!(effort.data["requested_model"], "glm-4.7");
        assert_eq!(effort.data["effective_model"], "glm-5.3-flash");

        let substitution = collected
            .iter()
            .find(|event| event.event_type == "provider.model_substituted")
            .expect("substitution event should be present");
        assert_eq!(substitution.data["attempt_id"], "attempt-1");
        assert_eq!(substitution.data["requested_model"], "glm-4.7");
        assert_eq!(substitution.data["effective_model"], "glm-5.3-flash");
        assert_eq!(
            substitution.data["model_resolution_source"],
            "claude_message.model"
        );
    }

    // ── StdoutSink tests ──

    #[test]
    fn stdout_sink_format_minimal() {
        let sink = StdoutSink {
            format: StdoutFormat::Minimal,
            use_color: false,
        };
        let event = TelemetryEvent {
            timestamp: chrono::NaiveDate::from_ymd_opt(2026, 3, 20)
                .unwrap()
                .and_hms_opt(15, 30, 0)
                .unwrap()
                .and_utc(),
            event_type: "bead.claim.succeeded".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: Some(BeadId::from("nd-a3f8")),
            workspace: None,
            data: serde_json::json!({"bead_id": "nd-a3f8"}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let line = sink.format_event(&event);
        assert!(line.contains("15:30:00"));
        assert!(line.contains("[alpha]"));
        assert!(line.contains("bead.claim.succeeded"));
    }

    #[test]
    fn stdout_sink_format_normal_includes_bead_id() {
        let sink = StdoutSink {
            format: StdoutFormat::Normal,
            use_color: false,
        };
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "bead.claim.succeeded".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: Some(BeadId::from("nd-a3f8")),
            workspace: None,
            data: serde_json::json!({"bead_id": "nd-a3f8"}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let line = sink.format_event(&event);
        assert!(line.contains("CLAIMED"), "should use short type: {}", line);
        assert!(line.contains("nd-a3f8"), "should include bead id: {}", line);
    }

    #[test]
    fn stdout_sink_format_verbose_includes_data() {
        let sink = StdoutSink {
            format: StdoutFormat::Verbose,
            use_color: false,
        };
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "agent.dispatched".to_string(),
            worker_id: "bravo".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 5,
            bead_id: Some(BeadId::from("nd-xyz")),
            workspace: None,
            data: serde_json::json!({"bead_id": "nd-xyz", "agent": "claude", "prompt_len": 500}),
            duration_ms: Some(3000),
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let line = sink.format_event(&event);
        assert!(
            line.contains("DISPATCHED"),
            "should use short type: {}",
            line
        );
        assert!(line.contains("3000ms"), "should include duration: {}", line);
        assert!(line.contains("claude"), "should include data: {}", line);
    }

    #[test]
    fn stdout_sink_colorize_returns_ansi_codes() {
        let sink = StdoutSink {
            format: StdoutFormat::Normal,
            use_color: true,
        };
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "worker.errored".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({"error_type": "config", "error_message": "bad", "beads_processed": 0}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let line = sink.format_event(&event);
        assert!(line.contains("\x1b[31m"), "errors should be red: {}", line);
        assert!(line.contains("\x1b[0m"), "should have reset: {}", line);
    }

    // ── parse_since tests ──

    #[test]
    fn parse_since_relative_hours() {
        let now = Utc::now();
        let dt = parse_since("1h").unwrap();
        let diff = now.signed_duration_since(dt).num_minutes();
        assert!((58..=62).contains(&diff), "should be ~60 min ago: {diff}");
    }

    #[test]
    fn parse_since_relative_minutes() {
        let now = Utc::now();
        let dt = parse_since("30m").unwrap();
        let diff = now.signed_duration_since(dt).num_minutes();
        assert!((28..=32).contains(&diff), "should be ~30 min ago: {diff}");
    }

    #[test]
    fn parse_since_relative_days() {
        let now = Utc::now();
        let dt = parse_since("7d").unwrap();
        let diff = now.signed_duration_since(dt).num_days();
        assert!((6..=8).contains(&diff), "should be ~7 days ago: {diff}");
    }

    #[test]
    fn parse_since_absolute_date() {
        let dt = parse_since("2026-03-20").unwrap();
        assert_eq!(dt.format("%Y-%m-%d").to_string(), "2026-03-20");
    }

    #[test]
    fn parse_since_invalid_fails() {
        assert!(parse_since("not-a-date").is_err());
    }

    // ── glob_to_regex tests ──

    #[test]
    fn glob_to_regex_wildcard() {
        let re = glob_to_regex("bead.claim.*").unwrap();
        assert!(re.is_match("bead.claim.succeeded"));
        assert!(re.is_match("bead.claim.failed"));
        assert!(!re.is_match("worker.started"));
    }

    #[test]
    fn glob_to_regex_exact() {
        let re = glob_to_regex("worker.started").unwrap();
        assert!(re.is_match("worker.started"));
        assert!(!re.is_match("worker.stopped"));
    }

    #[test]
    fn glob_to_regex_double_wildcard() {
        let re = glob_to_regex("*.*").unwrap();
        assert!(re.is_match("bead.claim.succeeded"));
        assert!(re.is_match("worker.started"));
    }

    // ── read_logs and cost summary tests ──

    #[test]
    fn read_logs_empty_dir() {
        let dir = std::env::temp_dir().join("needle-test-logs-empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let events = read_logs(&dir, None, None, None).unwrap();
        assert!(events.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_logs_with_glob_filter() {
        let dir = std::env::temp_dir().join("needle-test-logs-filter");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let event1 = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "bead.claim.succeeded".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: Some(BeadId::from("nd-abc")),
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let event2 = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "worker.started".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 1,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };

        let log_file = dir.join("test-aabb0011.jsonl");
        let content = format!(
            "{}\n{}\n",
            serde_json::to_string(&event1).unwrap(),
            serde_json::to_string(&event2).unwrap()
        );
        std::fs::write(&log_file, content).unwrap();

        let filter = LogsFilter::parse(&["bead.claim.*"]).unwrap();
        let events = read_logs(&dir, None, None, Some(&filter)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "bead.claim.succeeded");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_logs_with_field_equals_filter() {
        let dir = std::env::temp_dir().join("needle-test-logs-field-eq");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let event1 = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "bead.claim.succeeded".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: Some(BeadId::from("nd-abc")),
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let event2 = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "worker.started".to_string(),
            worker_id: "bravo".to_string(),
            session_id: "ccdd0022".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };

        let log_file = dir.join("test.jsonl");
        let content = format!(
            "{}\n{}\n",
            serde_json::to_string(&event1).unwrap(),
            serde_json::to_string(&event2).unwrap()
        );
        std::fs::write(&log_file, content).unwrap();

        let filter = LogsFilter::parse(&["worker_id=alpha"]).unwrap();
        let events = read_logs(&dir, None, None, Some(&filter)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].worker_id, "alpha");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_logs_with_field_gt_filter() {
        let dir = std::env::temp_dir().join("needle-test-logs-field-gt");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let event1 = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "agent.completed".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: Some(2000),
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let event2 = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "agent.completed".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 1,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: Some(500),
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };

        let log_file = dir.join("test.jsonl");
        let content = format!(
            "{}\n{}\n",
            serde_json::to_string(&event1).unwrap(),
            serde_json::to_string(&event2).unwrap()
        );
        std::fs::write(&log_file, content).unwrap();

        let filter = LogsFilter::parse(&["duration_ms>1000"]).unwrap();
        let events = read_logs(&dir, None, None, Some(&filter)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].duration_ms, Some(2000));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_logs_with_until_bound() {
        let dir = std::env::temp_dir().join("needle-test-logs-until");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let past = Utc::now() - chrono::Duration::hours(2);
        let recent = Utc::now() - chrono::Duration::minutes(5);

        let event1 = TelemetryEvent {
            timestamp: past,
            event_type: "worker.started".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let event2 = TelemetryEvent {
            timestamp: recent,
            event_type: "worker.started".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 1,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };

        let log_file = dir.join("test.jsonl");
        let content = format!(
            "{}\n{}\n",
            serde_json::to_string(&event1).unwrap(),
            serde_json::to_string(&event2).unwrap()
        );
        std::fs::write(&log_file, content).unwrap();

        // until 1 hour ago — only the 2h-old event should be included
        let until = Utc::now() - chrono::Duration::hours(1);
        let events = read_logs(&dir, None, Some(until), None).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sequence, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build one JSONL line carrying a single event at `ts`.
    fn window_test_line(ts: &str, sequence: u64) -> String {
        let event = TelemetryEvent {
            timestamp: ts.parse().unwrap(),
            event_type: "bead.claim.succeeded".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        serde_json::to_string(&event).unwrap()
    }

    #[test]
    fn log_file_date_parses_sink_layouts() {
        let parse = |name: &str| log_file_date(Path::new(name));
        assert_eq!(
            parse("alpha-aabb0011-2026-10-20.jsonl"),
            chrono::NaiveDate::from_ymd_opt(2026, 10, 20)
        );
        // Part files carry the date before the -NNN suffix.
        assert_eq!(
            parse("alpha-aabb0011-2026-10-20-007.jsonl"),
            chrono::NaiveDate::from_ymd_opt(2026, 10, 20)
        );
        // Session IDs are hex and may contain digits; the trailing
        // YYYY-MM-DD segment still wins.
        assert_eq!(
            parse("test-worker-00d82388-2026-09-30.jsonl"),
            chrono::NaiveDate::from_ymd_opt(2026, 9, 30)
        );
        // Undated names and invalid dates are never pruned.
        assert_eq!(parse("undated.jsonl"), None);
        assert_eq!(parse("alpha-aabb0011.jsonl"), None);
        assert_eq!(parse("alpha-aabb0011-2026-13-40.jsonl"), None);
        assert_eq!(parse("alpha-aabb0011-2026-10-2.jsonl"), None);
    }

    #[test]
    fn log_files_in_window_prunes_by_filename_date() {
        let dir = std::env::temp_dir().join("needle-test-logs-window-prune");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        for (name, ts, seq) in [
            ("alpha-aabb0011-2026-10-20.jsonl", "2026-10-20T12:00:00Z", 0),
            (
                "alpha-aabb0011-2026-10-20-001.jsonl",
                "2026-10-20T13:00:00Z",
                1,
            ),
            ("alpha-aabb0011-2026-10-01.jsonl", "2026-10-01T12:00:00Z", 2),
            ("alpha-aabb0011-2026-11-15.jsonl", "2026-11-15T12:00:00Z", 3),
            ("undated.jsonl", "2026-10-22T12:00:00Z", 4),
        ] {
            std::fs::write(dir.join(name), format!("{}\n", window_test_line(ts, seq))).unwrap();
        }

        let since: DateTime<Utc> = "2026-10-15T00:00:00Z".parse().unwrap();
        let until: DateTime<Utc> = "2026-10-25T00:00:00Z".parse().unwrap();
        let files = log_files_in_window(&dir, Some(since), Some(until)).unwrap();
        let names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        // Days entirely outside the window are pruned; the undated file and
        // both in-window files stay. Sorted by path: `-001` sorts before `.`.
        assert_eq!(
            names,
            [
                "alpha-aabb0011-2026-10-20-001.jsonl",
                "alpha-aabb0011-2026-10-20.jsonl",
                "undated.jsonl"
            ]
        );

        // read_logs over the same window returns only the in-window events,
        // including events the per-line since/until filter drops from kept
        // files (the undated file's event is inside the window here).
        let events = read_logs(&dir, Some(since), Some(until), None).unwrap();
        assert_eq!(events.len(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_logs_never_opens_files_outside_window() {
        let dir = std::env::temp_dir().join("needle-test-logs-never-open");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("alpha-aabb0011-2026-10-20.jsonl"),
            format!("{}\n", window_test_line("2026-10-20T12:00:00Z", 0)),
        )
        .unwrap();
        let outside = dir.join("alpha-aabb0011-2026-09-01.jsonl");
        std::fs::write(
            &outside,
            format!("{}\n", window_test_line("2026-09-01T12:00:00Z", 1)),
        )
        .unwrap();
        // Make the outside-window file unreadable: if the pruner still opened
        // it, read_logs would fail with a permission error instead of
        // returning the in-window event.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o000)).unwrap();

        let since: DateTime<Utc> = "2026-10-15T00:00:00Z".parse().unwrap();
        let result = read_logs(&dir, Some(since), None, None);

        // Restore before cleanup regardless of outcome.
        let _ = std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644));
        let events = result.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sequence, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logs_filter_parse_field_regex() {
        let filter = LogsFilter::parse(&["event_type~bead\\..*"]).unwrap();
        let event = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "bead.claim.succeeded".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "aabb0011".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        assert!(filter.matches(&event));

        let event2 = TelemetryEvent {
            event_type: "worker.started".to_string(),
            ..event.clone()
        };
        assert!(!filter.matches(&event2));
    }

    #[test]
    fn logs_filter_parse_multiple_predicates_anded() {
        // Both conditions must hold: worker_id=alpha AND event_type=worker.started
        let filter = LogsFilter::parse(&["worker_id=alpha", "event_type=worker.started"]).unwrap();

        let matching = TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "worker.started".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "s1".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        assert!(filter.matches(&matching));

        let wrong_worker = TelemetryEvent {
            worker_id: "bravo".to_string(),
            ..matching.clone()
        };
        assert!(!filter.matches(&wrong_worker));

        let wrong_type = TelemetryEvent {
            event_type: "worker.stopped".to_string(),
            ..matching.clone()
        };
        assert!(!filter.matches(&wrong_type));
    }

    fn assert_false_close_telemetry_contract() {
        let event = EventKind::FalseCloseDetected {
            bead_id: BeadId::from("nd-false-close"),
            workspace: "/tmp/workspace".to_string(),
            adapter: "claude-code".to_string(),
            model: Some("claude-sonnet".to_string()),
            class: FalseCloseClass::NamedTestRed,
        };

        assert_eq!(event.event_type(), "bead.false_close_detected");
        assert_eq!(event.to_data()["workspace"], "/tmp/workspace");
        assert_eq!(event.to_data()["adapter"], "claude-code");
        assert_eq!(event.to_data()["model"], "claude-sonnet");
        assert_eq!(event.to_data()["class"], "named_test_red");

        let event = |adapter: &str, model: Option<&str>| TelemetryEvent {
            timestamp: Utc::now(),
            event_type: "bead.false_close_detected".to_string(),
            worker_id: "alpha".to_string(),
            session_id: "session".to_string(),
            sequence: 0,
            bead_id: Some(BeadId::from("nd-false-close")),
            workspace: None,
            data: serde_json::json!({
                "adapter": adapter,
                "model": model,
                "class": "no_evidence",
            }),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        };
        let counts = compute_false_close_counts(&[
            event("claude-code", Some("sonnet")),
            event("claude-code", Some("sonnet")),
            event("claude-code", Some("opus")),
            event("codex", None),
        ]);

        assert_eq!(
            counts,
            vec![
                FalseCloseCount {
                    adapter: "claude-code".to_string(),
                    model: Some("sonnet".to_string()),
                    count: 2,
                },
                FalseCloseCount {
                    adapter: "claude-code".to_string(),
                    model: Some("opus".to_string()),
                    count: 1,
                },
                FalseCloseCount {
                    adapter: "codex".to_string(),
                    model: None,
                    count: 1,
                },
            ]
        );
    }

    #[test]
    fn compute_cost_summary_aggregates() {
        assert_false_close_telemetry_contract();
        let events = vec![
            TelemetryEvent {
                timestamp: Utc::now(),
                event_type: "effort.recorded".to_string(),
                worker_id: "alpha".to_string(),
                session_id: "aabb0011".to_string(),
                sequence: 0,
                bead_id: Some(BeadId::from("nd-1")),
                workspace: None,
                data: serde_json::json!({
                    "bead_id": "nd-1",
                    "elapsed_ms": 10000,
                    "agent_name": "claude",
                    "tokens_in": 5000,
                    "tokens_out": 1000,
                    "estimated_cost_usd": 0.05,
                }),
                duration_ms: Some(10000),
                trace_id: None,
                span_id: None,
                attempt_id: None,
            },
            TelemetryEvent {
                timestamp: Utc::now(),
                event_type: "effort.recorded".to_string(),
                worker_id: "alpha".to_string(),
                session_id: "aabb0011".to_string(),
                sequence: 1,
                bead_id: Some(BeadId::from("nd-2")),
                workspace: None,
                data: serde_json::json!({
                    "bead_id": "nd-2",
                    "elapsed_ms": 20000,
                    "agent_name": "claude",
                    "tokens_in": 8000,
                    "tokens_out": 2000,
                    "estimated_cost_usd": 0.08,
                }),
                duration_ms: Some(20000),
                trace_id: None,
                span_id: None,
                attempt_id: None,
            },
            TelemetryEvent {
                timestamp: Utc::now(),
                event_type: "bead.claim.succeeded".to_string(),
                worker_id: "alpha".to_string(),
                session_id: "aabb0011".to_string(),
                sequence: 2,
                bead_id: Some(BeadId::from("nd-1")),
                workspace: None,
                data: serde_json::json!({}),
                duration_ms: None,
                trace_id: None,
                span_id: None,
                attempt_id: None,
            },
        ];

        let summary = compute_cost_summary(&events);
        assert_eq!(summary.total_events, 2);
        assert!((summary.total_cost_usd - 0.13).abs() < 0.001);
        assert_eq!(summary.total_tokens_in, 13000);
        assert_eq!(summary.total_tokens_out, 3000);
        assert_eq!(summary.total_elapsed_ms, 30000);
    }

    // ── format_duration_ms tests ──

    #[test]
    fn format_duration_ms_milliseconds() {
        assert_eq!(format_duration_ms(500), "500ms");
    }

    #[test]
    fn format_duration_ms_seconds() {
        assert_eq!(format_duration_ms(3500), "3.5s");
    }

    #[test]
    fn format_duration_ms_minutes() {
        assert_eq!(format_duration_ms(125_000), "2m5s");
    }

    #[test]
    fn short_type_mappings() {
        assert_eq!(StdoutSink::short_type("bead.claim.succeeded"), "CLAIMED");
        assert_eq!(StdoutSink::short_type("worker.started"), "STARTED");
        assert_eq!(StdoutSink::short_type("agent.dispatched"), "DISPATCHED");
        assert_eq!(StdoutSink::short_type("outcome.handled"), "HANDLED");
        assert_eq!(StdoutSink::short_type("effort.recorded"), "EFFORT");
        assert_eq!(StdoutSink::short_type("bead.mitosis.split"), "MITOSIS");
        assert_eq!(StdoutSink::short_type("unknown.event"), "unknown.event");
    }

    // ── HookSink tests ──

    fn make_test_event(event_type: &str) -> TelemetryEvent {
        TelemetryEvent {
            timestamp: Utc::now(),
            event_type: event_type.to_string(),
            worker_id: "alpha".to_string(),
            session_id: "test0000".to_string(),
            sequence: 0,
            bead_id: None,
            workspace: None,
            data: serde_json::json!({"test": true}),
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        }
    }

    #[test]
    fn hook_sink_new_compiles_valid_filters() {
        let configs = vec![
            HookConfig {
                event_filter: "outcome.*".to_string(),
                command: "cat".to_string(),
                url: None,
            },
            HookConfig {
                event_filter: "worker.errored".to_string(),
                command: "cat".to_string(),
                url: None,
            },
        ];
        let sink = HookSink::new(&configs);
        assert!(sink.is_ok());
        assert!(!sink.unwrap().is_empty());
    }

    #[test]
    fn hook_sink_empty_when_no_configs() {
        let sink = HookSink::new(&[]).unwrap();
        assert!(sink.is_empty());
    }

    #[test]
    fn hook_sink_invalid_filter_returns_error() {
        let configs = vec![HookConfig {
            event_filter: "[invalid".to_string(),
            command: "cat".to_string(),
            url: None,
        }];
        assert!(HookSink::new(&configs).is_err());
    }

    #[test]
    fn hook_sink_dispatch_skips_non_matching() {
        let configs = vec![HookConfig {
            event_filter: "outcome.*".to_string(),
            command: "false".to_string(), // would fail if dispatched
            url: None,
        }];
        let sink = HookSink::new(&configs).unwrap();

        // Non-matching event — should NOT dispatch
        let event = make_test_event("worker.started");
        let failures = sink.dispatch(&event);
        // No failures because the hook was never called
        assert!(failures.is_empty());
    }

    #[test]
    fn hook_sink_dispatch_prevents_recursion_on_sink_error() {
        let configs = vec![HookConfig {
            event_filter: "telemetry.*".to_string(),
            command: "true".to_string(),
            url: None,
        }];
        let sink = HookSink::new(&configs).unwrap();

        // SinkError events must never be dispatched to hooks
        let event = make_test_event("telemetry.sink_error");
        let failures = sink.dispatch(&event);
        assert!(failures.is_empty());
    }

    // Regression test for needle-xeh: Telemetry construction must not require
    // an active tokio runtime. The writer is deferred until start() is called.
    #[test]
    fn telemetry_new_does_not_require_runtime() {
        // This runs outside any tokio context. Before the fix, this panicked
        // with "there is no reactor running, must be called from the context
        // of a Tokio 1.x runtime".
        let telemetry = Telemetry::new("needle-test".to_string());
        // emit() should be safe even without a started writer (channel is unbounded)
        assert!(telemetry.emit(EventKind::QueueEmpty, Utc::now()).is_ok());
    }

    #[tokio::test]
    async fn telemetry_start_spawns_writer_and_delivers_events() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-start".to_string(), sink);

        // start() must be called from inside the runtime
        telemetry.start();

        telemetry
            .emit(
                EventKind::WorkerStarted {
                    worker_name: "test-start".to_string(),
                    version: "0.0.0".to_string(),
                },
                chrono::Utc::now(),
            )
            .unwrap();

        // Give the background task a moment to drain the channel.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let received = events.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].event_type, "worker.started");
    }

    /// Regression test: BufWriter never flushed on short-lived sessions.
    ///
    /// When a worker hits EXHAUSTED quickly the total telemetry is only a few
    /// hundred bytes — well below BufWriter's 8 KB auto-flush threshold.
    /// `shutdown()` must drop the sender (closing the channel) and *await* the
    /// writer task's JoinHandle so the flush runs before the tokio Runtime drops.
    #[tokio::test]
    async fn shutdown_flushes_bufwriter_on_short_lived_session() {
        let dir = std::env::temp_dir().join("needle-test-shutdown-flush");
        let _ = std::fs::remove_dir_all(&dir);

        let (telemetry, path) = Telemetry::with_log_dir_and_path("test-worker".to_string(), &dir)
            .expect("should create");

        // start() must be called from inside the runtime.
        telemetry.start();

        // Emit a handful of small events — total << 8 KB BufWriter threshold.
        telemetry
            .emit(
                EventKind::WorkerStarted {
                    worker_name: "test-worker".to_string(),
                    version: "0.1.0".to_string(),
                },
                chrono::Utc::now(),
            )
            .unwrap();
        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        telemetry
            .emit(
                EventKind::WorkerStopped {
                    reason: "exhausted".to_string(),
                    beads_processed: 0,
                    uptime_secs: 0,
                },
                chrono::Utc::now(),
            )
            .unwrap();

        // shutdown() closes the channel, awaits the writer task, and guarantees
        // the BufWriter is flushed before returning — no sleep required.
        telemetry.shutdown().await;

        // The file must contain the 4 events (worker.booting is written during init,
        // plus the 3 events emitted by the test). If the BufWriter was never
        // flushed the file would be 0 bytes and this assertion would fail.
        let content = std::fs::read_to_string(&path).expect("log file must exist");
        let lines: Vec<&str> = content.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines.len(),
            4,
            "expected 4 JSONL lines after shutdown (worker.booting + 3 emitted events)"
        );
        for line in &lines {
            let v: serde_json::Value =
                serde_json::from_str(line).expect("each line must be valid JSON");
            assert!(
                v.get("event_type").is_some(),
                "event_type field must be present"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verify that events emitted inside an OTel span carry the correct
    /// trace_id and span_id in 32/16 lowercase-hex W3C format.
    #[cfg(feature = "otlp")]
    #[tokio::test]
    async fn emit_inside_span_captures_trace_and_span_ids() {
        use opentelemetry::{
            trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState},
            Context, KeyValue,
        };
        use std::borrow::Cow;
        use std::time::SystemTime;

        let trace_bytes: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let span_bytes: [u8; 8] = [17, 18, 19, 20, 21, 22, 23, 24];
        let expected_trace = hex::encode(trace_bytes);
        let expected_span = hex::encode(span_bytes);

        let span_ctx = SpanContext::new(
            TraceId::from_bytes(trace_bytes),
            SpanId::from_bytes(span_bytes),
            TraceFlags::SAMPLED,
            false,
            TraceState::NONE,
        );

        struct FakeSpan(SpanContext);
        impl opentelemetry::trace::Span for FakeSpan {
            fn add_event_with_timestamp<T: Into<Cow<'static, str>>>(
                &mut self,
                _: T,
                _: SystemTime,
                _: Vec<KeyValue>,
            ) {
            }
            fn span_context(&self) -> &SpanContext {
                &self.0
            }
            fn is_recording(&self) -> bool {
                true
            }
            fn set_attribute(&mut self, _: KeyValue) {}
            fn set_status(&mut self, _: opentelemetry::trace::Status) {}
            fn update_name<T: Into<Cow<'static, str>>>(&mut self, _: T) {}
            fn add_link(&mut self, _: SpanContext, _: Vec<KeyValue>) {}
            fn end_with_timestamp(&mut self, _: SystemTime) {}
        }

        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        telemetry.start();

        let ctx = Context::current().with_span(FakeSpan(span_ctx));
        let _guard = ctx.attach();
        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        drop(_guard);

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let received = events.lock().unwrap();
        assert_eq!(received.len(), 1, "expected exactly one event");
        assert_eq!(
            received[0].trace_id.as_deref(),
            Some(expected_trace.as_str()),
            "trace_id must be 32 hex chars matching W3C traceparent"
        );
        assert_eq!(
            received[0].span_id.as_deref(),
            Some(expected_span.as_str()),
            "span_id must be 16 hex chars matching W3C traceparent"
        );
    }

    /// Events emitted outside any active span must have None trace_id / span_id.
    #[tokio::test]
    async fn emit_outside_span_has_no_trace_ids() {
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        telemetry.start();

        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let received = events.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert!(
            received[0].trace_id.is_none(),
            "trace_id must be absent outside a span"
        );
        assert!(
            received[0].span_id.is_none(),
            "span_id must be absent outside a span"
        );
    }

    // ── Sink trait / TelemetryBus tests ──

    /// Adding a new sink requires only implementing `Sink` and registering it;
    /// the bus fans events out to all registered sinks automatically.
    #[tokio::test]
    async fn bus_fans_out_to_all_sinks() {
        let (sink1, events1) = MemorySink::new();
        let (sink2, events2) = MemorySink::new();
        let telemetry = Telemetry::with_boxed_sinks(
            "test-fanout".to_string(),
            vec![Box::new(sink1), Box::new(sink2)],
        );
        telemetry.start();
        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        telemetry.shutdown().await;

        let e1 = events1.lock().unwrap();
        let e2 = events2.lock().unwrap();
        assert_eq!(e1.len(), 1, "sink1 must receive the event");
        assert_eq!(e2.len(), 1, "sink2 must receive the event");
    }

    /// Replacing sinks is ordered with events already queued on the writer
    /// channel and does not require restarting the writer thread.
    #[tokio::test]
    async fn replace_sinks_preserves_queued_events_and_keeps_writer_alive() {
        let (old_sink, old_events) = MemorySink::new();
        let telemetry =
            Telemetry::with_boxed_sinks("test-replace-sinks".to_string(), vec![Box::new(old_sink)]);
        telemetry.start_and_wait().await.unwrap();

        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        telemetry
            .emit(
                EventKind::WorkerStarted {
                    worker_name: "test-replace-sinks".to_string(),
                    version: "0.0.0".to_string(),
                },
                chrono::Utc::now(),
            )
            .unwrap();

        let (new_sink, new_events) = MemorySink::new();
        telemetry
            .replace_sinks(vec![Box::new(new_sink)])
            .await
            .unwrap();

        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        telemetry.shutdown().await;

        let old_events = old_events.lock().unwrap();
        assert_eq!(old_events.len(), 2, "queued events must reach old sinks");
        assert_eq!(old_events[0].event_type, "worker.queue_empty");
        assert_eq!(old_events[1].event_type, "worker.started");

        let new_events = new_events.lock().unwrap();
        assert_eq!(
            new_events.len(),
            1,
            "events after replacement use new sinks"
        );
        assert_eq!(new_events[0].event_type, "worker.queue_empty");
    }

    /// `flush(deadline)` is called on every registered sink during graceful
    /// shutdown, and the deadline value is forwarded to the sink.
    #[tokio::test]
    async fn shutdown_flush_calls_flush_with_deadline() {
        let deadline_received = Arc::new(std::sync::Mutex::new(None::<std::time::Duration>));

        struct DeadlineSink {
            received: Arc<std::sync::Mutex<Option<std::time::Duration>>>,
        }
        impl Sink for DeadlineSink {
            fn accept(&self, _: &TelemetryEvent) -> Result<()> {
                Ok(())
            }
            fn flush(&self, deadline: std::time::Duration) -> Result<()> {
                *self.received.lock().unwrap() = Some(deadline);
                Ok(())
            }
        }

        let telemetry = Telemetry::with_boxed_sinks(
            "test-deadline".to_string(),
            vec![Box::new(DeadlineSink {
                received: deadline_received.clone(),
            })],
        );
        telemetry.start();
        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();
        telemetry.shutdown().await;

        let dl = deadline_received.lock().unwrap();
        assert!(
            dl.is_some(),
            "flush must be called with a non-None deadline on shutdown"
        );
        assert!(
            dl.unwrap() > std::time::Duration::ZERO,
            "deadline passed to flush must be positive"
        );
    }

    /// A blocking sink is responsible for respecting the advisory deadline.
    /// Once it returns an error, shutdown must finish without deadlocking.
    #[test]
    fn shutdown_does_not_hang_when_flush_exceeds_deadline() {
        struct ControlledFlusher {
            entered: std::sync::mpsc::Sender<std::time::Duration>,
            release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }
        impl Sink for ControlledFlusher {
            fn accept(&self, _: &TelemetryEvent) -> Result<()> {
                Ok(())
            }
            fn flush(&self, deadline: std::time::Duration) -> Result<()> {
                self.entered.send(deadline).unwrap();
                let (released, wake) = &*self.release;
                let released = wake
                    .wait_while(released.lock().unwrap(), |released| !*released)
                    .unwrap();
                assert!(*released);
                anyhow::bail!("flush timed out (deliberate in test)")
            }
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let telemetry = Telemetry::with_boxed_sinks(
            "test-controlled-flush".to_string(),
            vec![Box::new(ControlledFlusher {
                entered: entered_tx,
                release: release.clone(),
            })],
        );
        telemetry.start();
        telemetry.emit(EventKind::QueueEmpty, Utc::now()).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let shutdown = std::thread::spawn(move || {
            telemetry.shutdown_writer();
            done_tx.send(()).unwrap();
        });

        let deadline = entered_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("writer did not enter sink flush");
        assert_eq!(deadline, SINK_FLUSH_DEADLINE);
        assert_eq!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty),
            "shutdown returned before the sink finished flushing"
        );

        let (released, wake) = &*release;
        *released.lock().unwrap() = true;
        wake.notify_one();

        done_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("shutdown did not finish after the sink returned its error");
        shutdown.join().unwrap();
    }

    /// Verify that `trace_id` and `span_id` are captured from the current OTel span.
    #[cfg(feature = "otlp")]
    #[tokio::test]
    async fn emit_captures_trace_and_span_ids_from_otel_context() {
        use opentelemetry::trace::{Tracer, TracerProvider as _};
        use opentelemetry_sdk::trace::SdkTracerProvider;

        // Create a simple tracer provider for testing (no exporter).
        let provider = SdkTracerProvider::builder().build();
        let tracer = provider.tracer("test");

        // Create a test sink to capture emitted events.
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-tracer".to_string(), sink);

        // Emit an event inside a span using the tracer's in_span method.
        tracer.in_span("test-span", |_cx| {
            telemetry
                .emit(EventKind::QueueEmpty, Utc::now())
                .expect("emit should succeed");
        });

        // Drop telemetry to close channel and drain events.
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        assert_eq!(collected.len(), 1, "expected 1 event");
        let event = &collected[0];

        // Verify trace_id and span_id were captured.
        assert!(
            event.trace_id.is_some(),
            "trace_id should be captured inside a span"
        );
        assert!(
            event.span_id.is_some(),
            "span_id should be captured inside a span"
        );

        // Verify W3C format: 32 hex chars for trace_id, 16 hex chars for span_id.
        let trace_id = event.trace_id.as_ref().unwrap();
        let span_id = event.span_id.as_ref().unwrap();
        assert_eq!(trace_id.len(), 32, "trace_id should be 32 hex chars");
        assert_eq!(span_id.len(), 16, "span_id should be 16 hex chars");
        assert!(
            trace_id
                .chars()
                .all(|c| c.is_ascii_hexdigit() && (c.is_ascii_digit() || c.is_lowercase())),
            "trace_id should be lowercase hex"
        );
        assert!(
            span_id
                .chars()
                .all(|c| c.is_ascii_hexdigit() && (c.is_ascii_digit() || c.is_lowercase())),
            "span_id should be lowercase hex"
        );
    }

    /// Verify that events emitted outside any span omit trace_id/span_id.
    #[tokio::test]
    async fn emit_omits_trace_and_span_ids_outside_span() {
        // Create a test sink to capture emitted events.
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-no-span".to_string(), sink);

        // Emit an event outside any span context.
        telemetry
            .emit(EventKind::QueueEmpty, Utc::now())
            .expect("emit should succeed");

        // Drop telemetry to close channel and drain events.
        drop(telemetry);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let collected = events.lock().unwrap();
        assert_eq!(collected.len(), 1, "expected 1 event");
        let event = &collected[0];

        // Verify trace_id and span_id are None when emitted outside a span.
        assert!(
            event.trace_id.is_none(),
            "trace_id should be None outside a span"
        );
        assert!(
            event.span_id.is_none(),
            "span_id should be None outside a span"
        );

        // Verify the JSON omits the fields entirely (via skip_serializing_if).
        let json = serde_json::to_string(event).expect("serialize");
        assert!(
            !json.contains("trace_id"),
            "trace_id should be omitted from JSON when None"
        );
        assert!(
            !json.contains("span_id"),
            "span_id should be omitted from JSON when None"
        );
    }

    /// Regression test for needle-la6l: verify that worker.booting is written to file.
    ///
    /// The boot event is written synchronously via write_boot_event_direct_impl
    /// before the async writer starts. This test verifies the file is not empty
    /// after Telemetry::new() returns.
    #[test]
    fn boot_event_written_to_file_on_telemetry_creation() {
        let dir = std::env::temp_dir().join("needle-test-boot-event");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("should create temp dir");

        let worker_id = "test-boot-worker";
        let session_id = "cafe1234";
        let file_path = dir.join(format!(
            "{worker_id}-{session_id}-{}.jsonl",
            Utc::now().format("%Y-%m-%d")
        ));

        // Create a FileSink (this creates the file and writes the boot event)
        let file_sink = FileSink::with_dir(dir.to_path_buf(), worker_id, session_id)
            .expect("FileSink::with_dir should succeed");
        assert!(file_path.exists(), "log file should be created");

        // write_boot_event_direct should succeed
        let version = env!("CARGO_PKG_VERSION");
        let result = file_sink.write_boot_event_direct(worker_id, session_id, version);
        assert!(
            result.is_ok(),
            "write_boot_event_direct should succeed: {:?}",
            result
        );

        // Verify the file has content (not 0 bytes)
        let metadata = std::fs::metadata(&file_path).expect("should get file metadata");
        assert!(
            metadata.len() > 0,
            "log file should not be empty after boot event write"
        );

        // Verify the content is valid JSON with worker.booting event
        let content = std::fs::read_to_string(&file_path).expect("should read file");
        let first_line = content
            .lines()
            .next()
            .expect("file should have at least one line");
        let event: serde_json::Value =
            serde_json::from_str(first_line).expect("first line should be valid JSON");

        assert_eq!(
            event["event_type"], "worker.booting",
            "first event should be worker.booting"
        );
        assert_eq!(event["worker_id"], worker_id, "worker_id should match");
        assert_eq!(event["session_id"], session_id, "session_id should match");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
