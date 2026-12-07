//! Explore strand: multi-workspace bead discovery.
//!
//! When the home workspace has no work (Pluck returned NoWork) and
//! maintenance is clean (Mend returned NoWork), Explore searches
//! configured workspaces for claimable beads.
//!
//! ## Workspace Discovery (Intended Default)
//!
//! **DEFAULT MODE (RECOMMENDED):** Empty `workspaces` config.
//!
//! When `config.workspaces` is empty (the default), Explore runs recursive
//! workspace discovery under `config.workspace_root`. All directories containing
//! a `.beads/` subdirectory are automatically scanned for beads — except that
//! discovery never descends into hidden (`.`-prefixed) directories or build
//! outputs (`target`, `node_modules`). Under a home scan root those are
//! tooling territory — session scratchpads, dependency checkouts, caches,
//! NEEDLE's own state — and the 2026-09 starvation burn-in measured every
//! `.beads/` found there as transient garbage that only produced quarantine
//! noise. A workspace under such a path stays reachable through an explicit
//! `workspaces` entry.
//!
//! This is the **intended default for the fleet as a whole** — new workspaces
//! are picked up automatically without configuration changes. Operators should
//! leave `workspaces` empty unless there's a specific reason to pin a worker to
//! a fixed repo set.
//!
//! **PINNED MODE (EXCEPTION):** Explicit `workspaces` list.
//!
//! When `config.workspaces` is non-empty, auto-discovery is disabled and only
//! the specified paths are scanned. Use this to restrict a specific worker to
//! a fixed repo set (e.g., a dedicated worker for a high-priority workspace).
//!
//! This is an **exception mechanism**. The fleet should normally run with
//! `workspaces` empty. A WARN log is emitted at startup when `workspaces` is
//! non-empty, naming the pinned repos, so operators can immediately see when
//! a worker is running in restricted mode.
//!
//! ## Design Constraints (from v1 lessons)
//! - **No upward traversal.** Only configured paths are checked.
//! - **Bounded workspace discovery.** Auto-discovery is refreshed during Explore
//!   scans, but it never traverses above the configured root.
//! - **No permanent relocation.** Workers process one bead then return home.
//!
//! ## Implementation
//!
//! ExploreStrand::new() implements the discovery contract:
//! - If `config.workspaces` is empty → calls `discover_workspaces(&config.workspace_root)`
//! - If `config.workspaces` is non-empty → validates and de-duplicates the explicit list

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::workspace_health;
use crate::bead_store::{discover_default, BeadStore, Filters};
use crate::build_status::{BuildStatusChecker, CircuitDecision, CircuitPolicy};
use crate::config::ExploreConfig;
use crate::registry::Registry;
use crate::telemetry::Telemetry;
use crate::types::{BeadId, StrandResult};
use crate::util::capture_timestamp;
use chrono::Utc;
use futures::stream::{self, StreamExt};

/// Factory for creating bead stores for workspaces.
///
/// In production, this creates real bead store instances via `discover_default`.
/// In tests, this can be mocked to return controlled test stores.
#[async_trait::async_trait]
trait StoreFactory: Send + Sync {
    async fn create_store(&self, workspace: &Path) -> Result<Arc<dyn BeadStore>, anyhow::Error>;
}

/// Default factory that creates explicitly configured bead store instances.
struct DefaultStoreFactory;

#[async_trait::async_trait]
impl StoreFactory for DefaultStoreFactory {
    async fn create_store(&self, workspace: &Path) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
        discover_default(
            workspace.to_path_buf(),
            None,
            Some("needle".to_string()),
            Some(env!("CARGO_PKG_VERSION").to_string()),
        )
    }
}

/// De-herding jitter added to the ramped empty-scan interval, as a percent of
/// that interval (ADR-001's cadence contract: concurrent workers with identical
/// ramps must not fire their scans on the same selection cycle).
const SCAN_INTERVAL_JITTER_MAX_PERCENT: u32 = 25;

/// Basis of a jitter draw: a jitter source yields a percentage in `0..=100`,
/// which is scaled down into `0..=SCAN_INTERVAL_JITTER_MAX_PERCENT`.
const JITTER_DRAW_BASIS_PERCENT: u32 = 100;

/// Maximum time one Explore evaluation may hold the serial strand waterfall.
/// ADR-025 will ultimately make the controllers independent; this bound keeps
/// Weave and later strands reachable while that migration is completed.
const EXPLORE_EVALUATION_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum number of independent workspace probes in flight per worker.
/// Keep this low because many roamers scan the same fleet concurrently; a
/// fan-out of eight multiplied across 27 workers can create 216 simultaneous
/// backend probes and intensify the lock and process contention Explore must
/// avoid.
const EXPLORE_WORKSPACE_CONCURRENCY: usize = 2;

/// Maximum number of workspaces one Explore evaluation probes. A roaming
/// worker must be able to return a ready bead without waiting for every store
/// in a large fleet. The cursor below advances by this amount on each scan, so
/// three floor-interval scans cover the 70-workspace fleet from the incident.
const EXPLORE_WORKSPACES_PER_EVALUATION: usize = 24;

/// A jitter source: returns a draw in `0..=100` (a percentage). Production
/// uses entropy; cadence tests inject fixed draws to stay deterministic.
type ExploreJitterSource = Box<dyn Fn() -> u32 + Send>;

/// Production jitter draw: wall-clock entropy combined with a process-wide
/// call counter, hashed. The goal is spread between workers and calls, not
/// reproducibility, and no RNG dependency is pulled in for it.
fn system_jitter_draw() -> u32 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALL_COUNTER: AtomicU64 = AtomicU64::new(0);

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let entropy = nanos ^ CALL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = DefaultHasher::new();
    entropy.hash(&mut hasher);
    (hasher.finish() % u64::from(JITTER_DRAW_BASIS_PERCENT + 1)) as u32
}

/// What one real Explore scan observed, from the cadence's point of view.
///
/// The distinction carries ADR-001's "found-but-excluded triggers short
/// retry, never idle backoff": a scan that saw ready beads but could not
/// return any of them is evidence of work, not of emptiness, and must not
/// let the empty-scan ramp grow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExploreScanOutcome {
    /// At least one claimable candidate was returned to the waterfall.
    Candidate,
    /// Ready beads were seen but every one was excluded before ranking
    /// (lane mismatch, circuit cooldown, split-out-of-scope rejection).
    /// The exclusions are expected to be transient, so the cadence retries
    /// at the floor interval without growing the ramp.
    ExcludedCandidates,
    /// No ready beads in any scanned workspace — the ramp may grow.
    Empty,
    /// Only part of the known workspace surface was scanned. This is not
    /// evidence of an empty fleet: keep the cadence at its floor so the next
    /// cycle advances the cursor promptly.
    Partial,
}

struct WorkspaceFrontier {
    store: Arc<dyn BeadStore>,
    candidates: Vec<crate::types::Bead>,
    filtered_candidates: usize,
    internal_artifact_ids: Vec<BeadId>,
    split_out_of_scope_candidates: usize,
}

struct CandidateAdmission {
    candidates: Vec<crate::types::Bead>,
    internal_artifact_ids: Vec<BeadId>,
}

/// Emits one timing event when the measured workspace phase finishes. Guards
/// are created before bounded probes start, so their duration includes time in
/// the queue. Dropping a pending guard records `cancelled`, including queued
/// workspaces when the outer Explore budget expires.
struct ExploreWorkspaceTiming {
    telemetry: Telemetry,
    workspace: String,
    phase: String,
    outcome: String,
    started: std::time::Instant,
}

impl ExploreWorkspaceTiming {
    fn new(telemetry: &Telemetry, workspace: &Path, phase: &str) -> Self {
        Self {
            telemetry: telemetry.clone(),
            workspace: workspace.display().to_string(),
            phase: phase.to_string(),
            outcome: "cancelled".to_string(),
            started: std::time::Instant::now(),
        }
    }

    fn set_outcome(&mut self, outcome: &str) {
        self.outcome = outcome.to_string();
    }
}

impl Drop for ExploreWorkspaceTiming {
    fn drop(&mut self) {
        let _ = self.telemetry.emit(
            crate::telemetry::EventKind::ExploreWorkspaceTiming {
                workspace: self.workspace.clone(),
                phase: self.phase.clone(),
                outcome: self.outcome.clone(),
                duration_ms: self.started.elapsed().as_millis() as u64,
            },
            Utc::now(),
        );
    }
}

/// In-memory cadence state for Explore's roaming scan.
///
/// The worker's normal selection loop may call Explore frequently while all
/// discovered workspaces are empty. This state lets those empty scans spread
/// out without sleeping the worker or changing the waterfall's ordering.
///
/// ADR-001's cadence contract shapes the three outcomes a cycle can have:
/// a bead-store change wakes the scan immediately, candidates (claimable or
/// excluded) hold the ramp at the floor, and only genuine emptiness ramps
/// toward the ceiling.
struct ExploreScanBackoff {
    base_interval_cycles: u32,
    max_interval_cycles: u32,
    consecutive_empty_scans: u32,
    cycles_until_scan: u32,
    jitter: ExploreJitterSource,
}

impl std::fmt::Debug for ExploreScanBackoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The jitter source is an opaque closure; its identity is not state.
        f.debug_struct("ExploreScanBackoff")
            .field("base_interval_cycles", &self.base_interval_cycles)
            .field("max_interval_cycles", &self.max_interval_cycles)
            .field("consecutive_empty_scans", &self.consecutive_empty_scans)
            .field("cycles_until_scan", &self.cycles_until_scan)
            .finish()
    }
}

/// Snapshot of the bounded discovery surface used to wake Explore promptly.
///
/// The snapshot is deliberately limited to the configured root and its
/// immediate children. This keeps change detection bounded while still
/// noticing a repository directory or its `.beads/` marker being created
/// after worker startup.
#[derive(Debug, PartialEq, Eq)]
struct WorkspaceDiscoverySnapshot {
    root_mtime: Option<SystemTime>,
    entries: Vec<WorkspaceDiscoveryEntry>,
}

#[derive(Debug, PartialEq, Eq)]
struct WorkspaceDiscoveryEntry {
    path: PathBuf,
    mtime: Option<SystemTime>,
    has_beads_dir: bool,
}

impl ExploreScanBackoff {
    fn new(base_interval_cycles: u32, max_interval_cycles: u32) -> Self {
        let base_interval_cycles = base_interval_cycles.max(1);
        let max_interval_cycles = max_interval_cycles.max(base_interval_cycles);

        Self {
            base_interval_cycles,
            max_interval_cycles,
            consecutive_empty_scans: 0,
            cycles_until_scan: 0,
            jitter: Box::new(system_jitter_draw),
        }
    }

    /// Pin the jitter source (cadence tests inject fixed draws to stay
    /// deterministic; production keeps the entropy draw from `new`).
    #[cfg(test)]
    fn with_jitter_source(mut self, jitter: ExploreJitterSource) -> Self {
        self.jitter = jitter;
        self
    }

    /// Return the effective interval after the recorded empty scans, before
    /// jitter. The ramp itself stays deterministic; jitter is applied only
    /// when the interval is scheduled (see `jittered_interval_cycles`).
    fn effective_interval_cycles(&self) -> u32 {
        let multiplier = 1u32
            .checked_shl(self.consecutive_empty_scans.min(31))
            .unwrap_or(u32::MAX);
        self.base_interval_cycles
            .saturating_mul(multiplier)
            .min(self.max_interval_cycles)
    }

    /// The effective interval with de-herding jitter applied, still capped at
    /// the configured ceiling.
    fn jittered_interval_cycles(&self) -> u32 {
        let interval = self.effective_interval_cycles();
        let draw = (self.jitter)().min(JITTER_DRAW_BASIS_PERCENT);
        let jitter_percent = draw * SCAN_INTERVAL_JITTER_MAX_PERCENT / JITTER_DRAW_BASIS_PERCENT;
        interval
            .saturating_add(interval.saturating_mul(jitter_percent) / JITTER_DRAW_BASIS_PERCENT)
            .min(self.max_interval_cycles)
    }

    /// Decide whether this selection cycle should perform an Explore scan.
    ///
    /// A bead-store change opens the gate immediately regardless of the ramp:
    /// the wake exists so a store that just changed is not left waiting out
    /// empty-scan backoff it did not earn (ADR-001 event-driven cadence).
    fn should_scan(&mut self, store_changed: bool) -> bool {
        if store_changed {
            self.cycles_until_scan = 0;
            return true;
        }

        if self.cycles_until_scan == 0 {
            true
        } else {
            self.cycles_until_scan -= 1;
            false
        }
    }

    /// Record the outcome of a real scan and schedule the next one.
    fn record_scan(&mut self, outcome: ExploreScanOutcome) {
        match outcome {
            ExploreScanOutcome::Candidate => {
                self.consecutive_empty_scans = 0;
                self.cycles_until_scan = self.base_interval_cycles.saturating_sub(1);
            }
            ExploreScanOutcome::ExcludedCandidates => {
                // Ready beads existed but none were claimable this cycle. Hold
                // the ramp where it is — the exclusion may clear on its own
                // (race TTLs, circuit cooldowns) — and retry at the floor
                // interval instead of letting found-but-excluded scans decay
                // into the long ramp. `consecutive_empty_scans` is frozen, not
                // reset: exclusions lasting a while must not grant a fresh
                // ramp once they end, and must not deepen either.
                self.cycles_until_scan = self.base_interval_cycles.saturating_sub(1);
            }
            ExploreScanOutcome::Partial => {
                // A bounded chunk is only a partial observation of the fleet.
                // Keep the cursor moving at the configured floor; treating it
                // as empty would back off before the remaining workspaces are
                // ever inspected.
                self.cycles_until_scan = self.base_interval_cycles.saturating_sub(1);
            }
            ExploreScanOutcome::Empty => {
                self.consecutive_empty_scans = self.consecutive_empty_scans.saturating_add(1);
                self.cycles_until_scan = self.jittered_interval_cycles().saturating_sub(1);
            }
        }
    }

    /// Make the next selection cycle perform a scan immediately.
    fn wake(&mut self) {
        self.cycles_until_scan = 0;
    }
}

/// Detects bead-store changes for Explore's event-driven cadence (ADR-001).
///
/// Each check snapshots every live store file in every known workspace and
/// reports whether that set changed since the previous check. Keeping one
/// fingerprint per file matters: a change in a less-recently-modified store
/// must not be hidden by another workspace's newer mtime. The first
/// observation only baselines — a worker starting up has not seen a change.
///
/// The watched files are `beads.db` and its write-ahead log for the bead-rs
/// layout, plus `issues.jsonl` for the legacy bead-forge layout. SQLite's
/// `-shm` sibling is deliberately excluded because read connections churn it;
/// watching it would report perpetual change and defeat the ramp this wake
/// complements.
#[derive(Debug)]
struct ExploreStoreWatcher {
    last_seen: Option<Vec<ExploreStoreFingerprint>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExploreStoreFingerprint {
    path: PathBuf,
    modified: std::time::SystemTime,
    len: u64,
}

impl ExploreStoreWatcher {
    fn new() -> Self {
        Self { last_seen: None }
    }

    /// Report whether any watched store changed since the previous call,
    /// consuming the observation: the next call compares against it.
    fn changed_since_last_check(&mut self, workspaces: &[PathBuf]) -> bool {
        let current = Self::store_fingerprints(workspaces);
        let changed = match &self.last_seen {
            Some(previous) => previous != &current,
            None => false,
        };
        self.last_seen = Some(current);
        changed
    }

    /// Fingerprint every watched store file, sorted so workspace discovery
    /// order does not affect change detection.
    fn store_fingerprints(workspaces: &[PathBuf]) -> Vec<ExploreStoreFingerprint> {
        const STORE_FILES: [&str; 3] = ["beads.db", "beads.db-wal", "issues.jsonl"];

        let mut fingerprints = Vec::new();
        for workspace in workspaces {
            for file in STORE_FILES {
                let path = workspace.join(".beads").join(file);
                if let Ok(metadata) = std::fs::metadata(&path) {
                    if let Ok(mtime) = metadata.modified() {
                        fingerprints.push(ExploreStoreFingerprint {
                            path,
                            modified: mtime,
                            len: metadata.len(),
                        });
                    }
                }
            }
        }
        fingerprints.sort_by(|left, right| left.path.cmp(&right.path));
        fingerprints
    }
}

/// The Explore strand — discovers beads in other workspaces.
pub struct ExploreStrand {
    /// Whether this strand is enabled.
    enabled: bool,
    /// Ordered roaming tiers; empty preserves the legacy candidate order.
    tier_config: ExploreConfig,
    tier_claim_root: PathBuf,
    /// Current list of workspace paths to search (in order).
    /// Wrapped in Mutex for interior mutability during re-discovery.
    workspaces: std::sync::Mutex<Vec<PathBuf>>,
    /// Home workspace path — excluded from exploration.
    home_workspace: PathBuf,
    /// Worker registry for orphan detection.
    registry: Registry,
    /// Telemetry emitter for orphan release events.
    telemetry: Telemetry,
    /// Fully-qualified worker identity (`{adapter}-{worker_id}`).
    qualified_id: String,
    /// Store factory for creating workspace stores.
    store_factory: Arc<dyn StoreFactory>,
    /// Cycles since last workspace re-discovery (for periodic refresh).
    cycles_since_rediscovery: std::sync::atomic::AtomicU32,
    /// Auto-split threshold (`strands.pluck.split_after_failures`), used to
    /// reject candidates that would be claimed and immediately released as
    /// `split_out_of_scope`. Zero disables splitting and therefore disables
    /// this rejection too.
    split_after_failures: u32,
    /// Reserved lane bound to this worker (`strands.pluck.lanes`), if any.
    ///
    /// A lane worker roaming other workspaces stays inside its lane: only
    /// beads carrying the lane's label are admitted as candidates. `None` —
    /// the default — admits candidates exactly as before lanes existed.
    lane: Option<crate::config::PluckLaneConfig>,
    /// Number of eligible Explore scans between auto-discovery refreshes.
    /// Zero disables refreshes after the construction-time discovery; pinned
    /// workspaces never re-discover regardless of this setting.
    rediscovery_cycles: u32,
    /// Workspace root for re-discovery (from config.workspace_root).
    workspace_root: PathBuf,
    /// Whether the original config had an empty workspaces list (auto-discovery mode).
    ///
    /// When false (pinned mode), re-discovery is skipped even if cycles elapse.
    auto_discovery_mode: bool,
    /// Starvation threshold in minutes (0 = disabled).
    #[allow(dead_code)]
    starvation_threshold_minutes: u64,
    /// Timestamp of the last successful claim (Unix timestamp, seconds).
    /// Used for starvation detection.
    #[allow(dead_code)]
    last_successful_claim_seconds: AtomicU64,
    /// Flag indicating whether ready beads were detected in the last scan.
    #[allow(dead_code)]
    ready_beads_detected: AtomicU64, // 0 = no, 1 = yes
    /// Last scan timestamp per workspace (workspace path -> Unix timestamp).
    /// Tracks when each workspace was last scanned for status reporting.
    #[allow(dead_code)]
    last_scan_per_workspace: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Adaptive cadence for roaming scans. This is intentionally in-memory and
    /// scoped to one worker instance.
    scan_backoff: std::sync::Mutex<ExploreScanBackoff>,
    /// Offset into the worker's rotated workspace order. Large fleets are
    /// scanned in bounded chunks; advancing this cursor prevents a worker from
    /// retrying the same slow prefix forever after a partial or timed-out scan.
    workspace_scan_cursor: AtomicU64,
    /// Last observed bounded discovery surface. A changed snapshot bypasses
    /// empty-scan backoff once so a newly created workspace is selectable
    /// without waiting for the next periodic interval.
    workspace_discovery_snapshot: std::sync::Mutex<Option<WorkspaceDiscoverySnapshot>>,
    /// Bead-store change detector feeding the event-driven cadence (ADR-001).
    /// In-memory for the same reason as `scan_backoff`.
    store_watcher: std::sync::Mutex<ExploreStoreWatcher>,
    /// Cross-workspace cleanup claim TTL (seconds), from
    /// `strands.explore.stale_claim_ttl`. An in_progress claim older than this
    /// is a release candidate during remote workspace scans — subject to the
    /// same heartbeat guard Mend applies, so an in-flight dispatch is never
    /// reaped for age alone.
    stale_claim_ttl: u64,
    /// Freshness bound for heartbeat evidence used by cross-workspace Mend.
    heartbeat_ttl: Duration,
    /// Health state for workspaces that failed validation this process.
    /// In-memory on purpose — see `workspace_health` for why it is not
    /// persisted into the stores it is judging.
    quarantine_registry: std::sync::Mutex<workspace_health::QuarantineRegistry>,
    /// Build circuit policy applied before remote candidates are returned.
    circuit: Option<CircuitPolicy>,
    /// Wall-clock budget for one evaluation before Explore yields NoWork.
    evaluation_timeout: Duration,
}

impl ExploreStrand {
    /// Create a new ExploreStrand from config.
    ///
    /// The workspace list is captured at construction time and refreshed during
    /// eligible Explore scans when `config.workspaces` is empty.
    /// If `workspaces` is empty, auto-discovers all dirs with `.beads/` under
    /// the configured `workspace_root`.
    pub fn new(
        config: ExploreConfig,
        home_workspace: PathBuf,
        registry: Registry,
        telemetry: Telemetry,
        qualified_id: String,
    ) -> Self {
        // Determine if we're in auto-discovery mode (empty workspaces = discover)
        let auto_discovery_mode = config.workspaces.is_empty();

        // If workspaces is empty, auto-discover under workspace_root.
        let workspaces = if auto_discovery_mode {
            Self::discover_workspaces(&config.workspace_root)
        } else {
            config.workspaces.clone()
        };

        // Emit WARN if running in pinned mode (non-empty workspaces).
        if !workspaces.is_empty() && !auto_discovery_mode {
            let repo_names: Vec<String> = workspaces
                .iter()
                .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
                .map(|s| s.to_string())
                .collect();
            tracing::warn!(
                worker = %qualified_id,
                mode = "pinned",
                workspaces_count = workspaces.len(),
                pinned_repos = ?repo_names,
                "Explore running in PINNED mode (non-empty workspaces list). \
                 Auto-discovery is disabled; only the listed workspaces will be scanned. \
                 This is an exception mechanism — the fleet default is empty workspaces \
                 (recursive discovery under workspace_root). Verify this is intentional."
            );
        }

        // Log the periodic refresh setting in auto-discovery mode. The initial
        // discovery above always runs, while later refreshes honor the configured
        // cadence in `evaluate`.
        if auto_discovery_mode {
            tracing::info!(
                worker = %qualified_id,
                rediscovery_cycles = config.rediscovery_cycles,
                "Explore auto-discovery configured for periodic workspace re-discovery"
            );
        }

        let workspace_root = config.workspace_root.clone();
        let strand = ExploreStrand {
            enabled: config.enabled,
            tier_config: config.clone(),
            tier_claim_root: crate::state_dir::state_root(),
            workspaces: std::sync::Mutex::new(workspaces),
            home_workspace,
            registry,
            telemetry,
            qualified_id,
            store_factory: Arc::new(DefaultStoreFactory),
            cycles_since_rediscovery: std::sync::atomic::AtomicU32::new(0),
            split_after_failures: 0,
            lane: None,
            rediscovery_cycles: config.rediscovery_cycles,
            workspace_root,
            auto_discovery_mode,
            starvation_threshold_minutes: config.starvation_threshold_minutes,
            last_successful_claim_seconds: AtomicU64::new(0),
            ready_beads_detected: AtomicU64::new(0),
            last_scan_per_workspace: std::sync::Mutex::new(std::collections::HashMap::new()),
            scan_backoff: std::sync::Mutex::new(ExploreScanBackoff::new(
                config.scan_interval_cycles,
                config.max_scan_interval_cycles,
            )),
            workspace_scan_cursor: AtomicU64::new(0),
            workspace_discovery_snapshot: std::sync::Mutex::new(
                Self::capture_workspace_discovery_snapshot(&config.workspace_root),
            ),
            store_watcher: std::sync::Mutex::new(ExploreStoreWatcher::new()),
            stale_claim_ttl: config.stale_claim_ttl,
            heartbeat_ttl: Duration::from_secs(300),
            quarantine_registry: std::sync::Mutex::new(
                workspace_health::QuarantineRegistry::default(),
            ),
            circuit: None,
            evaluation_timeout: EXPLORE_EVALUATION_TIMEOUT,
        };

        // The construction-time list is held to the same bar as every later
        // re-discovery: a workspace only enters fleet counts having passed
        // validation, so the first cycle does not scan whatever discovery
        // happened to sweep up.
        let discovered_count = {
            let workspaces = strand.workspaces.lock().unwrap();
            workspaces.len()
        };
        let scannable = strand.apply_workspace_health();
        if scannable < discovered_count {
            tracing::debug!(
                worker = %strand.qualified_id,
                discovered = discovered_count,
                scannable,
                "construction-time discovery: workspaces excluded by health validation"
            );
        }

        strand
    }

    /// Create a new ExploreStrand for testing with explicit workspace list.
    ///
    /// This constructor skips workspace discovery and uses the provided list directly.
    /// Useful for tests that need precise control over which workspaces are scanned.
    #[cfg(test)]
    #[allow(dead_code)]
    fn new_for_test(
        workspaces: Vec<PathBuf>,
        home_workspace: PathBuf,
        registry: Registry,
        telemetry: Telemetry,
        qualified_id: String,
    ) -> Self {
        ExploreStrand {
            enabled: true,
            tier_config: ExploreConfig::default(),
            tier_claim_root: crate::test_fixtures::fixture_root("explore-tier-claims"),
            workspaces: std::sync::Mutex::new(workspaces),
            home_workspace,
            registry,
            telemetry,
            qualified_id,
            store_factory: Arc::new(DefaultStoreFactory),
            cycles_since_rediscovery: std::sync::atomic::AtomicU32::new(0),
            split_after_failures: 0,
            lane: None,
            rediscovery_cycles: 0,
            workspace_root: crate::test_fixtures::fixture_root("needle-test-root"),
            auto_discovery_mode: false,
            starvation_threshold_minutes: 0,
            last_successful_claim_seconds: AtomicU64::new(0),
            ready_beads_detected: AtomicU64::new(0),
            last_scan_per_workspace: std::sync::Mutex::new(std::collections::HashMap::new()),
            scan_backoff: std::sync::Mutex::new(ExploreScanBackoff::new(1, 8)),
            workspace_scan_cursor: AtomicU64::new(0),
            workspace_discovery_snapshot: std::sync::Mutex::new(None),
            store_watcher: std::sync::Mutex::new(ExploreStoreWatcher::new()),
            stale_claim_ttl: 300,
            heartbeat_ttl: Duration::from_secs(300),
            quarantine_registry: std::sync::Mutex::new(
                workspace_health::QuarantineRegistry::default(),
            ),
            circuit: None,
            evaluation_timeout: EXPLORE_EVALUATION_TIMEOUT,
        }
    }

    /// Create a new ExploreStrand for testing with injected store factory.
    ///
    /// This constructor allows tests to inject custom BeadStore creation logic,
    /// enabling tests of complex scenarios like the deadlock case where different
    /// workspaces return different candidate sets.
    #[cfg(test)]
    fn new_with_store_factory(
        workspaces: Vec<PathBuf>,
        home_workspace: PathBuf,
        registry: Registry,
        telemetry: Telemetry,
        qualified_id: String,
        store_factory: Arc<dyn StoreFactory>,
        stale_claim_ttl: u64,
    ) -> Self {
        ExploreStrand {
            enabled: true,
            tier_config: ExploreConfig::default(),
            tier_claim_root: crate::test_fixtures::fixture_root("explore-tier-claims"),
            workspaces: std::sync::Mutex::new(workspaces),
            home_workspace,
            registry,
            telemetry,
            qualified_id,
            store_factory,
            cycles_since_rediscovery: std::sync::atomic::AtomicU32::new(0),
            split_after_failures: 0,
            lane: None,
            rediscovery_cycles: 0,
            workspace_root: crate::test_fixtures::fixture_root("needle-test-root"),
            auto_discovery_mode: false,
            starvation_threshold_minutes: 0,
            last_successful_claim_seconds: AtomicU64::new(0),
            ready_beads_detected: AtomicU64::new(0),
            last_scan_per_workspace: std::sync::Mutex::new(std::collections::HashMap::new()),
            scan_backoff: std::sync::Mutex::new(ExploreScanBackoff::new(1, 8)),
            workspace_scan_cursor: AtomicU64::new(0),
            workspace_discovery_snapshot: std::sync::Mutex::new(None),
            store_watcher: std::sync::Mutex::new(ExploreStoreWatcher::new()),
            stale_claim_ttl,
            heartbeat_ttl: Duration::from_secs(300),
            quarantine_registry: std::sync::Mutex::new(
                workspace_health::QuarantineRegistry::default(),
            ),
            circuit: None,
            evaluation_timeout: EXPLORE_EVALUATION_TIMEOUT,
        }
    }

    /// Override the wall-clock evaluation budget in focused tests.
    #[cfg(test)]
    fn with_evaluation_timeout(mut self, evaluation_timeout: Duration) -> Self {
        self.evaluation_timeout = evaluation_timeout;
        self
    }

    /// Use the configured worker heartbeat TTL for cross-workspace claim
    /// recovery. Kept as a builder so the public constructor remains stable.
    /// Set the auto-split threshold used to reject ineligible candidates
    /// before ranking and claim (`strands.pluck.split_after_failures`).
    ///
    /// Left at 0 by the constructors, which disables the rejection — callers
    /// that dispatch real work must set it, or Explore will claim beads the
    /// worker immediately releases as `split_out_of_scope` (needle-ee024ae4).
    pub fn with_split_after_failures(mut self, split_after_failures: u32) -> Self {
        self.split_after_failures = split_after_failures;
        self
    }

    /// Bind this strand to a reserved lane (`strands.pluck.lanes`).
    ///
    /// Roaming is where a lane would otherwise leak: Pluck can hold a worker
    /// to its label at home and Explore hand it anything abroad. `None` — the
    /// default — is the pre-lane admission.
    pub fn with_lane(mut self, lane: Option<crate::config::PluckLaneConfig>) -> Self {
        self.lane = lane;
        self
    }

    /// Apply the workspace CI circuit before Explore returns remote work.
    pub fn with_circuit_breaker(
        mut self,
        checker: BuildStatusChecker,
        labels: Vec<String>,
    ) -> Self {
        self.circuit = Some(CircuitPolicy::new(checker, labels));
        self
    }

    async fn filter_circuit_candidates(
        &self,
        workspace: &Path,
        candidates: &mut Vec<crate::types::Bead>,
    ) {
        let Some(policy) = &self.circuit else {
            return;
        };
        let decision = match policy.decide(workspace, &[]).await {
            Ok(decision) => decision,
            Err(error) => {
                tracing::debug!(
                    workspace = %workspace.display(),
                    error = %error,
                    "Explore circuit status unavailable; retaining normal selection"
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

    /// Whether a bead is claimable by this strand's lane worker.
    ///
    /// Unbound workers admit everything. A lane worker admits only beads
    /// carrying its lane label — in every workspace it roams, and regardless
    /// of `when_empty`, which governs Pluck's home-workspace fallback only.
    fn lane_admits(&self, bead: &crate::types::Bead) -> bool {
        match &self.lane {
            Some(lane) => bead.labels.iter().any(|label| label == &lane.label),
            None => true,
        }
    }

    /// Split-parent reconciliation is a maintenance operation that requires a
    /// full inventory and may claim/mutate the parent. Do not pay that cost for
    /// ordinary remote queues; only a ready candidate carrying the provenance
    /// shape can need reconciliation.
    fn may_be_completed_split_parent(bead: &crate::types::Bead) -> bool {
        bead.labels.iter().any(|label| label == "umbrella")
            && bead.labels.iter().any(|label| {
                label == crate::mitosis::AUTO_SPLIT_PARENT_LABEL
                    || label.starts_with("failure-count:")
            })
    }

    pub fn with_heartbeat_ttl(mut self, heartbeat_ttl: Duration) -> Self {
        self.heartbeat_ttl = heartbeat_ttl;
        self
    }

    /// Check the workspace-owned worker cap using the heartbeat directory
    /// alongside this strand's registry.
    async fn workspace_capacity(
        &self,
        workspace: &Path,
        store: &dyn BeadStore,
    ) -> anyhow::Result<Option<super::workspace_capacity::CapacitySnapshot>> {
        let heartbeat_dir = self
            .registry
            .path()
            .parent()
            .map(|state_dir| state_dir.join("heartbeats"))
            .unwrap_or_else(|| PathBuf::from("state/heartbeats"));
        super::workspace_capacity::check(workspace, store, &heartbeat_dir, self.heartbeat_ttl).await
    }

    /// Whether any known workspace's bead store changed since the previous
    /// cycle. Consumes the observation: the next call baselines against what
    /// was just seen, so a change wakes exactly one scan.
    fn bead_store_changed(&self) -> bool {
        let workspaces = self.workspaces.lock().unwrap();
        self.store_watcher
            .lock()
            .unwrap()
            .changed_since_last_check(&workspaces)
    }

    /// Return whether this cycle should perform the remote workspace scan.
    fn should_scan_this_cycle(&self, store_changed: bool) -> bool {
        self.scan_backoff.lock().unwrap().should_scan(store_changed)
    }

    /// Record a completed Explore scan and update its future cadence.
    fn record_scan_result(&self, outcome: ExploreScanOutcome) {
        let mut backoff = self.scan_backoff.lock().unwrap();
        backoff.record_scan(outcome);
        tracing::debug!(
            worker = %self.qualified_id,
            outcome = ?outcome,
            consecutive_empty_scans = backoff.consecutive_empty_scans,
            next_scan_interval_cycles = backoff.effective_interval_cycles(),
            "updated Explore adaptive scan cadence"
        );
    }

    /// Discover all workspaces under a root path recursively.
    ///
    /// A workspace is any directory containing a `.beads/` subdirectory.
    /// Returns an empty vector if the root doesn't exist or cannot be read.
    /// Symlinked directories are skipped so a workspace tree cannot escape the
    /// configured root or loop back into itself. Known repository/store
    /// internals are skipped because they cannot contain independent
    /// workspaces and can be very large (`.git`, `.beads`, `target`, and
    /// `node_modules`). Hidden directories are skipped everywhere below the
    /// root (scan-root hygiene): a `.beads/` under `.tmp/`-style scratchpads,
    /// `.cargo/git/checkouts`, caches, or `~/.needle` artifacts is transient
    /// tooling output, not a fleet workspace, and validating it only emits
    /// quarantine noise. The root itself may be hidden — only the names of
    /// descendants are considered.
    pub(super) fn discover_workspaces(root: &Path) -> Vec<PathBuf> {
        let mut discovered = Vec::new();

        // If root doesn't exist, return empty (not an error).
        if !root.exists() {
            tracing::debug!(root = %root.display(), "workspace root does not exist, no workspaces discovered");
            return discovered;
        }

        // Read the root directory; non-existent or unreadable roots return
        // empty. Start with its children so the configured root itself is a
        // scan boundary rather than an implicit workspace.
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::debug!(root = %root.display(), error = %e, "failed to read workspace root");
                return discovered;
            }
        };

        let mut pending: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| Self::directory_entry_path(&entry))
            .collect();

        while let Some(path) = pending.pop() {
            if Self::has_beads_dir(&path) {
                tracing::debug!(workspace = %path.display(), "discovered workspace");
                discovered.push(path.clone());
            }

            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::debug!(
                        path = %path.display(),
                        error = %error,
                        "failed to read workspace discovery directory"
                    );
                    continue;
                }
            };

            for entry in entries.flatten() {
                if let Some(child) = Self::directory_entry_path(&entry) {
                    pending.push(child);
                }
            }
        }

        discovered.sort();

        tracing::debug!(
            root = %root.display(),
            count = discovered.len(),
            "workspace discovery complete"
        );

        discovered
    }

    /// Return a real directory entry that is worth descending into.
    ///
    /// Every hidden directory is skipped, not just `.git`/`.beads`: under a
    /// home scan root the other dot-directories (`.tmp`, `.cargo`, `.cache`,
    /// `.needle`, ...) hold session scratchpads, dependency checkouts, and
    /// agent artifacts. A `.beads/` created inside one of those is transient
    /// tooling output, and the 2026-09 starvation burn-in measured the fleet
    /// quarantining ~1,800 such "workspaces" per hour — ~100% scanner garbage
    /// with zero operator-actionable entries. A real workspace under a hidden
    /// path remains usable through an explicit `workspaces` entry, which keeps
    /// full diagnostics because an operator chose it.
    fn directory_entry_path(entry: &fs::DirEntry) -> Option<PathBuf> {
        let file_type = entry.file_type().ok()?;
        if !file_type.is_dir() {
            return None;
        }

        let name = entry.file_name();
        if let Some(name) = name.to_str() {
            if name.starts_with('.') || matches!(name, "target" | "node_modules") {
                return None;
            }
        }

        Some(entry.path())
    }

    /// Check if a workspace path has a `.beads/` directory.
    fn has_beads_dir(workspace: &Path) -> bool {
        workspace.join(".beads").is_dir()
    }

    /// Capture the bounded filesystem surface used by auto-discovery.
    ///
    /// The entry set mirrors the discovery frontier exactly (see
    /// [`directory_entry_path`]): a directory discovery would never descend
    /// into must not appear here either, because churn inside it — session
    /// scratchpads under a `.tmp` root alone touch the tree many times per
    /// hour — would otherwise wake Explore for re-discoveries that can never
    /// find anything.
    fn capture_workspace_discovery_snapshot(root: &Path) -> Option<WorkspaceDiscoverySnapshot> {
        let root_mtime = fs::metadata(root).ok()?.modified().ok();
        let entries = fs::read_dir(root)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = Self::directory_entry_path(&entry)?;
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok());
                Some(WorkspaceDiscoveryEntry {
                    has_beads_dir: Self::has_beads_dir(&path),
                    path,
                    mtime,
                })
            })
            .collect::<Vec<_>>();

        let mut entries = entries;
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Some(WorkspaceDiscoverySnapshot {
            root_mtime,
            entries,
        })
    }

    /// Return whether auto-discovery's bounded filesystem surface changed.
    ///
    /// A change wakes Explore even when adaptive empty-scan backoff would have
    /// skipped this cycle. The snapshot is updated before the caller scans so
    /// one filesystem change produces one prompt wakeup, not a burst of scans.
    fn workspace_discovery_changed(&self) -> bool {
        if !self.auto_discovery_mode || self.rediscovery_cycles == 0 {
            return false;
        }

        let current = Self::capture_workspace_discovery_snapshot(&self.workspace_root);
        let mut previous = self.workspace_discovery_snapshot.lock().unwrap();
        if *previous == current {
            return false;
        }

        *previous = current;
        true
    }

    /// Reduce a discovered workspace list to the workspaces worth scanning.
    ///
    /// Structural validation runs first — cheap, and no subprocess — so hidden
    /// fixtures, absent stores, and directories that are not repositories are
    /// settled before any backend is touched. Duplicate repository identities
    /// then collapse to one canonical path, so a stale alternate checkout
    /// cannot count a repository twice in fleet discovery.
    ///
    /// Two kinds of exclusion are deliberately silent: a hidden test fixture
    /// and a directory with no bead store are not *unhealthy workspaces*, they
    /// are not workspaces. Reporting them would turn every fleet into a
    /// permanent alarm about its own test suite. Everything else — a
    /// diagnostic dump under a `.beads/` folder, a store the backend cannot
    /// read — is recorded as a quarantine and reported when it crosses its
    /// threshold.
    ///
    /// Already-quarantined workspaces are re-validated rather than skipped, so
    /// a store that was merely busy last cycle rejoins rotation instead of
    /// being exiled for the life of the process.
    fn filter_healthy_workspaces(&self, candidates: &[PathBuf]) -> Vec<PathBuf> {
        let mut validated = Vec::with_capacity(candidates.len());

        for workspace in candidates {
            // The home workspace is never an Explore target; Pluck owns it.
            if workspace == &self.home_workspace {
                continue;
            }

            let validation = workspace_health::validate_workspace(workspace);
            if validation.is_healthy {
                // Structural validity does not prove that the configured
                // backend can read this workspace's inventory. Keep any
                // backend or duplicate quarantine until the later `ready`
                // query succeeds; clearing it here turns every rediscovery
                // of a broken store into a new first-failure diagnostic.
                validated.push(workspace.clone());
                continue;
            }

            let Some(reason) = validation.quarantine_reason() else {
                // Keep this defensive branch explicit: a future health status
                // must not accidentally admit an unvalidated workspace.
                tracing::warn!(
                    worker = %self.qualified_id,
                    workspace = %workspace.display(),
                    explanation = %validation.explanation,
                    "workspace validation returned an unhealthy result without a quarantine reason"
                );
                continue;
            };

            if reason.is_excluded_shape() {
                tracing::debug!(
                    worker = %self.qualified_id,
                    workspace = %workspace.display(),
                    reason = reason.slug(),
                    explanation = %validation.explanation,
                    "excluding non-workspace from discovery (not counted as a workspace)"
                );
                // Not a health problem, so clear any earlier one.
                self.record_workspace_success(workspace);
                continue;
            }

            self.record_workspace_failure(workspace, reason.clone());
        }

        let (scannable, duplicates) = workspace_health::resolve_duplicates(&validated);
        for (path, reason) in duplicates {
            self.record_workspace_failure(&path, reason);
        }

        scannable
    }

    /// Validate the current workspace list in place, keeping only what is worth
    /// scanning.
    ///
    /// This is the single point where the discovered list meets workspace
    /// health: construction and every re-discovery both come through here, so a
    /// workspace can only enter fleet counts by passing validation.
    ///
    /// Returns the number of workspaces that remain scannable.
    ///
    /// Pinned paths are validated and reported. Invalid paths remain eligible
    /// for a later recovery, while duplicate repository identities collapse to
    /// one canonical path so they cannot inflate ready-work counts.
    fn apply_workspace_health(&self) -> usize {
        let candidates: Vec<PathBuf> = {
            let workspaces = self.workspaces.lock().unwrap();
            workspaces.clone()
        };

        if !self.auto_discovery_mode {
            for workspace in &candidates {
                let validation = workspace_health::validate_workspace(workspace);
                let Some(reason) = validation.quarantine_reason() else {
                    // A structural pass only establishes `.git` and `.beads`
                    // shape. A successful backend `ready` query below is
                    // what clears an earlier store quarantine.
                    continue;
                };

                if reason.is_excluded_shape() {
                    self.record_workspace_success(workspace);
                } else {
                    self.record_workspace_failure(workspace, reason.clone());
                }
            }

            let (scannable, duplicates) = workspace_health::resolve_duplicates(&candidates);
            for (path, reason) in duplicates {
                self.record_workspace_failure(&path, reason);
            }
            let count = scannable.len();
            *self.workspaces.lock().unwrap() = scannable;
            return count;
        }

        let scannable = self.filter_healthy_workspaces(&candidates);
        let count = scannable.len();

        {
            let mut workspaces = self.workspaces.lock().unwrap();
            *workspaces = scannable;
        }

        count
    }

    /// Classify a failed store open or inventory read and record it as a
    /// workspace health failure.
    ///
    /// The structural checks in `filter_healthy_workspaces` are cheap and
    /// subprocess-free, so they run ahead of any backend — but they cannot see a
    /// store the backend itself cannot read. That half of validation surfaces
    /// here, at the point the store is opened or queried, and is classified by
    /// signature so the resulting event names the repair rather than just the
    /// symptom. The error is never acted on: no repair, reinitialization, or
    /// write of any kind is attempted against a store we could not read.
    fn record_store_failure(&self, workspace: &Path, error: &anyhow::Error) {
        self.record_workspace_failure(workspace, workspace_health::classify_store_error(error));
    }

    /// Apply the candidate guards every remote-scan query path shares: lift
    /// the expired quarantine marking (needle-28efee3b) via `store`, then
    /// drop assigned and label-excluded beads.
    ///
    /// Defensive belt-and-suspenders on top of `store.ready(&filters)`: a
    /// backend that filters imperfectly must not hand an excluded bead to the
    /// dispatcher. The label half of the guard is the store's own
    /// [`crate::bead_store::excluded_by_labels`] decision rather than a local
    /// reimplementation, so a bead the store admitted cannot be re-excluded
    /// here by a drifted copy of the same rule.
    async fn admit_candidates(
        &self,
        store: &dyn crate::bead_store::BeadStore,
        candidates: Vec<crate::types::Bead>,
        filters: &Filters,
    ) -> CandidateAdmission {
        let candidates = self
            .lift_expired_quarantine_markings(store, candidates)
            .await;
        let now = Utc::now();
        let mut admission = CandidateAdmission {
            candidates: Vec::new(),
            internal_artifact_ids: Vec::new(),
        };
        for bead in candidates {
            if filters.exclude_ids.contains(&bead.id)
                || bead.assignee.is_some()
                || crate::bead_store::excluded_by_labels(&bead, filters, now)
            {
                continue;
            }
            if crate::internal::is_internal_artifact(&bead) {
                admission.internal_artifact_ids.push(bead.id);
                continue;
            }
            if self.lane_admits(&bead) {
                admission.candidates.push(bead);
            }
        }
        admission
    }

    /// Strip the expired quarantine marking from ready candidates of a
    /// remote store.
    ///
    /// A bead the old quarantine path parked carries a bare `deferred` label
    /// beside its `quarantine-until` window. The window lapses and the store
    /// admits the bead, but the label outlives it — and unlike the home
    /// workspace, no Pluck pass ever re-evaluates a remote frontier, so the
    /// marking is lifted here: the bare `deferred` and every lapsed window
    /// go, the `failure-count` history stays. Best-effort by design — a
    /// failed lift logs and keeps the bead, because an expired quarantine is
    /// not a hold and one failed write must not starve the bead for another
    /// cycle. The locally returned snapshots are updated to the lifted label
    /// set so the filters below see post-lift state.
    async fn lift_expired_quarantine_markings(
        &self,
        store: &dyn crate::bead_store::BeadStore,
        mut candidates: Vec<crate::types::Bead>,
    ) -> Vec<crate::types::Bead> {
        for bead in &mut candidates {
            if !crate::bead_store::expired_quarantine_marking(&bead.labels, Utc::now()) {
                continue;
            }
            match crate::quarantine_expiry::lift_expired_marking(store, bead).await {
                Ok(removed) if removed.is_empty() => {}
                Ok(removed) => {
                    tracing::info!(
                        worker = %self.qualified_id,
                        bead_id = %bead.id,
                        removed = ?removed,
                        "lifted an expired quarantine marking from a remote-workspace bead"
                    );
                    bead.labels.retain(|label| !removed.contains(label));
                    let _ = self.telemetry.emit(
                        crate::telemetry::EventKind::QuarantineExpired {
                            bead_id: bead.id.clone(),
                        },
                        Utc::now(),
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        worker = %self.qualified_id,
                        bead_id = %bead.id,
                        error = %error,
                        "failed to lift an expired quarantine marking; the bead stays a candidate"
                    );
                }
            }
        }
        candidates
    }

    /// Record a workspace health failure and report it once it is a pattern.
    ///
    /// A permanent failure is reported the first time it is seen; a transient
    /// one only after three consecutive cycles, so a single lock contention
    /// does not page an operator. A quarantine that never clears re-reports
    /// every tenth cycle rather than vanishing after its first mention.
    fn record_workspace_failure(
        &self,
        workspace: &Path,
        reason: workspace_health::QuarantineReason,
    ) {
        let (transition, failures) = {
            let mut registry = self.quarantine_registry.lock().unwrap();
            let transition = registry.record_failure(workspace, reason.clone());
            let failures = registry.consecutive_failures(workspace);
            (transition, failures)
        };

        if !transition.should_emit_diagnostic() {
            return;
        }

        tracing::warn!(
            worker = %self.qualified_id,
            workspace = %workspace.display(),
            reason = reason.slug(),
            consecutive_failures = failures,
            transient = reason.is_transient(),
            "workspace failed Explore health validation"
        );

        let explanation = match &reason {
            workspace_health::QuarantineReason::BackendConfigInvalid { details }
            | workspace_health::QuarantineReason::CapabilitiesFailed { details }
            | workspace_health::QuarantineReason::StoreReadError { details }
            | workspace_health::QuarantineReason::SchemaIncompatible { details } => details.clone(),
            workspace_health::QuarantineReason::DuplicateRepository { canonical_path } => {
                format!(
                    "duplicate checkout of a repository already discovered at {}",
                    canonical_path.display()
                )
            }
            workspace_health::QuarantineReason::NotAGitRepository => {
                "directory holds a .beads/ folder but is not a git repository".to_string()
            }
            workspace_health::QuarantineReason::NoBeadStore => "no .beads/ directory".to_string(),
            workspace_health::QuarantineReason::HiddenTestFixture => {
                "hidden test fixture".to_string()
            }
        };

        let _ = self.telemetry.emit(
            crate::telemetry::EventKind::ExploreWorkspaceQuarantined {
                workspace: workspace.display().to_string(),
                reason: reason.slug().to_string(),
                explanation,
                canonical_path: reason.canonical_path().map(|p| p.display().to_string()),
                consecutive_failures: failures,
            },
            chrono::Utc::now(),
        );
    }

    /// Clear a workspace's health state after a successful validation.
    ///
    /// Returns `true` when the workspace had been failing, so the caller can
    /// surface the recovery.
    fn record_workspace_success(&self, workspace: &Path) -> bool {
        let recovered = {
            let mut registry = self.quarantine_registry.lock().unwrap();
            registry.record_success(workspace)
        };
        if recovered {
            tracing::info!(
                worker = %self.qualified_id,
                workspace = %workspace.display(),
                "workspace recovered — released from Explore quarantine"
            );
        }
        recovered
    }

    /// Re-discover workspaces (refresh the workspace list).
    ///
    /// This is called periodically for eligible Explore scans in auto-discovery
    /// mode (empty workspaces config). It re-runs discovery under
    /// `workspace_root` and updates the workspace list, preserving:
    /// - **No upward traversal:** Only scans descendants of workspace_root
    /// - **Explicit workspaces override:** Only runs when auto_discovery_mode is true
    ///
    /// Returns the number of new workspaces discovered (if any).
    fn rediscover_workspaces(&self) -> usize {
        // Skip re-discovery if we're in pinned mode (explicit workspaces list).
        if !self.auto_discovery_mode {
            tracing::debug!(
                worker = %self.qualified_id,
                "skipping workspace re-discovery: running in pinned mode (explicit workspaces list)"
            );
            return 0;
        }

        if self.rediscovery_cycles == 0 {
            tracing::debug!(
                worker = %self.qualified_id,
                "skipping workspace re-discovery: disabled (rediscovery_cycles = 0)"
            );
            return 0;
        }

        // Re-discovery is intentionally best-effort. If the configured root is
        // temporarily unavailable (for example, a briefly unmounted volume),
        // retain the last known list so a healthy workspace can still be
        // scanned. An empty but readable root is different: it means the
        // operator removed all discovered workspaces and should clear the list.
        let root_is_readable = match fs::read_dir(&self.workspace_root) {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(
                    worker = %self.qualified_id,
                    root = %self.workspace_root.display(),
                    error = %error,
                    "workspace discovery root is unavailable; retaining the last discovered workspaces"
                );
                false
            }
        };

        if !root_is_readable {
            return 0;
        }

        let previous_count = {
            let workspaces = self.workspaces.lock().unwrap();
            workspaces.len()
        };

        let new_workspaces = Self::discover_workspaces(&self.workspace_root);
        let discovered_count = new_workspaces.len();

        // Update the workspace list with the raw discovery result, then validate
        // it in place. Health is always recomputed from the raw list rather than
        // applied cumulatively, so a workspace that was quarantined last cycle is
        // re-validated this one and can rejoin rotation without a restart.
        {
            let mut workspaces = self.workspaces.lock().unwrap();
            *workspaces = new_workspaces;
        }
        let new_count = self.apply_workspace_health();
        *self.workspace_discovery_snapshot.lock().unwrap() =
            Self::capture_workspace_discovery_snapshot(&self.workspace_root);

        tracing::debug!(
            worker = %self.qualified_id,
            discovered_count,
            healthy_count = new_count,
            "workspace re-discovery: validated discovered workspaces"
        );

        let added_count = new_count.saturating_sub(previous_count);

        if added_count > 0 {
            tracing::info!(
                worker = %self.qualified_id,
                previous_count,
                new_count,
                added_count,
                "workspace re-discovery found new workspaces"
            );
        } else {
            tracing::debug!(
                worker = %self.qualified_id,
                previous_count,
                "workspace re-discovery: no change (still {} workspaces)",
                previous_count
            );
        }

        added_count
    }

    /// Compute the starting workspace index for this worker.
    ///
    /// Uses a hash of the qualified_id modulo the workspace count to determine
    /// where this worker should start scanning. This de-herds workers by ensuring
    /// they start at different positions in the workspace list.
    ///
    /// Returns 0 if there are no workspaces (defensive, should be handled earlier).
    ///
    /// Superseded in production by `evaluate()`'s claimability-ranked,
    /// per-worker rotation (`worker_scan_order`); retained (and exercised by
    /// unit tests) as documentation of the prior static-rotation de-herd model.
    #[allow(dead_code)]
    fn compute_start_index(&self) -> usize {
        let workspaces = self.workspaces.lock().unwrap();
        if workspaces.is_empty() {
            return 0;
        }

        let n = workspaces.len();

        // Hash the qualified_id using a stable hash algorithm
        let mut hasher = DefaultHasher::new();
        self.qualified_id.hash(&mut hasher);
        let hash = hasher.finish();

        // Start at hash % n, wrapping around
        (hash as usize) % n
    }

    /// Get an iterator over workspaces in this worker's rotation order.
    ///
    /// The iterator starts at this worker's computed start index and wraps around,
    /// covering all workspaces exactly once. Each worker with a different qualified_id
    /// will visit workspaces in a different rotation.
    ///
    /// Superseded in production by `evaluate()`'s claimability-ranked,
    /// per-worker rotation (`worker_scan_order`); retained (and exercised by
    /// unit tests) as documentation of the prior model.
    #[allow(dead_code)]
    fn rotated_workspace_order(&self) -> Vec<PathBuf> {
        // Compute the start index *before* taking the lock below:
        // `compute_start_index()` acquires `self.workspaces` itself, and
        // `std::sync::Mutex` is not reentrant — calling it while already
        // holding the lock here previously self-deadlocked every time this
        // function ran (see bf-2unnq).
        let start = self.compute_start_index();

        let workspaces = self.workspaces.lock().unwrap();
        if workspaces.is_empty() {
            return vec![];
        }

        let n = workspaces.len();
        // Defensive: `compute_start_index()` released its lock before we
        // re-acquired ours above, so guard against the (currently
        // never-concurrent, but cheap to guard) case where the count
        // changed in between.
        let start = start % n;
        let mut rotated = Vec::with_capacity(n);

        // Add workspaces from start to end
        for i in start..n {
            rotated.push(workspaces[i].clone());
        }

        // Add workspaces from beginning to start (wrap-around)
        for i in 0..start {
            rotated.push(workspaces[i].clone());
        }

        rotated
    }

    /// Rotate an already-ranked workspace list to this worker's starting point.
    ///
    /// The rank is computed before rotation so claimable work remains ahead of
    /// poisoned or busy workspaces. Rotating the whole eligible list (rather
    /// than only a fixed prefix) gives workers with different identities
    /// different first targets even when there are only two workspaces.
    fn worker_scan_order(&self, mut workspaces: Vec<PathBuf>) -> Vec<PathBuf> {
        if workspaces.len() < 2 {
            return workspaces;
        }

        let mut hasher = DefaultHasher::new();
        self.qualified_id.hash(&mut hasher);
        let offset = (hasher.finish() as usize) % workspaces.len();
        workspaces.rotate_left(offset);
        workspaces
    }

    /// Keep tiers contiguous while retaining the existing worker rotation
    /// within each tier. The empty configuration takes the original path.
    fn tiered_scan_order(&self, workspaces: Vec<PathBuf>) -> Vec<PathBuf> {
        if self.tier_config.tiers.is_empty() {
            return self.worker_scan_order(workspaces);
        }
        let mut groups: Vec<Vec<PathBuf>> = vec![Vec::new(); self.tier_config.tiers.len() + 1];
        for workspace in workspaces {
            let index = self
                .tier_config
                .tier_index(&workspace)
                .unwrap_or(self.tier_config.tiers.len());
            groups[index].push(workspace);
        }
        groups
            .into_iter()
            .flat_map(|group| self.worker_scan_order(group))
            .collect()
    }

    fn capped_tiers(&self) -> HashSet<usize> {
        if !self
            .tier_config
            .tiers
            .iter()
            .any(|tier| tier.max_share.is_some())
        {
            return HashSet::new();
        }
        let claims = match crate::claim::recent_claim_workspaces(&self.tier_claim_root) {
            Ok(claims) => claims,
            Err(error) => {
                tracing::warn!(%error, "tier claim share unavailable; applying ordinary tier order");
                return HashSet::new();
            }
        };
        if claims.is_empty() {
            return HashSet::new();
        }
        let mut counts = vec![0usize; self.tier_config.tiers.len()];
        for workspace in &claims {
            if let Some(index) = self.tier_config.tier_index(workspace) {
                counts[index] += 1;
            }
        }
        self.tier_config
            .tiers
            .iter()
            .enumerate()
            .filter_map(|(index, tier)| {
                tier.max_share
                    .filter(|cap| (counts[index] as f64 / claims.len() as f64) > *cap)
                    .map(|_| index)
            })
            .collect()
    }

    /// Create a bead store for a workspace's explicit backend binding.
    #[allow(dead_code)]
    async fn store_for_workspace(workspace: &Path) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
        discover_default(
            workspace.to_path_buf(),
            None,
            Some("needle".to_string()),
            Some(env!("CARGO_PKG_VERSION").to_string()),
        )
    }

    /// Create the descriptor-bound store for a workspace path.
    ///
    /// This internal version is marked pub(crate) to allow testing with store injection.
    #[cfg(test)]
    #[allow(dead_code)]
    async fn create_store_for(
        &self,
        workspace: &Path,
    ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
        self.store_factory.create_store(workspace).await
    }

    /// Probe one workspace for frontier ranking and retain the store for the
    /// candidate pass. Explore deliberately uses the ready query as its
    /// read-health check: a full inventory read and backend identity probe for
    /// every workspace are both redundant with this query and with the
    /// claim-time dispatch validation. Under fleet load those extra subprocess
    /// calls serialized on the same stores and consumed the whole evaluation
    /// budget before the ready frontier could be reached.
    async fn probe_workspace_frontier(
        &self,
        workspace: &Path,
        filters: &Filters,
    ) -> anyhow::Result<Option<WorkspaceFrontier>> {
        let remote_store = self.store_factory.create_store(workspace).await?;

        match self
            .workspace_capacity(workspace, remote_store.as_ref())
            .await
        {
            Ok(Some(snapshot)) if snapshot.at_capacity() => {
                tracing::debug!(
                    workspace = %workspace.display(),
                    active_workers = snapshot.active_workers,
                    max_workers = snapshot.max_workers,
                    excluded_elsewhere = snapshot.excluded_elsewhere,
                    "excluding busy workspace from Explore frontier ranking"
                );
                return Ok(None);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    workspace = %workspace.display(),
                    error = %error,
                    "workspace capacity could not be evaluated during Explore ranking"
                );
                return Ok(None);
            }
        }

        // Degradation restricts this frontier to ready repair work. The
        // shared query admits the auto-created internal Gate broken bead but
        // keeps human holds and the backend's dependency safety intact.
        if matches!(crate::gate_health::is_degraded(workspace), Ok(true)) {
            let mut candidates = crate::gate_health::ready_repair_beads(
                remote_store.as_ref(),
                &filters.exclude_ids,
                &filters.exclude_labels,
            )
            .await?;
            self.filter_circuit_candidates(workspace, &mut candidates)
                .await;
            candidates.retain(|bead| self.lane_admits(bead));
            self.record_workspace_success(workspace);
            return Ok(Some(WorkspaceFrontier {
                store: remote_store,
                candidates,
                filtered_candidates: 0,
                internal_artifact_ids: Vec::new(),
                split_out_of_scope_candidates: 0,
            }));
        }

        let mut candidates = remote_store.ready(filters).await?;
        if candidates.iter().any(Self::may_be_completed_split_parent) {
            match crate::mitosis::reconcile_completed_split_parents(
                remote_store.as_ref(),
                &self.telemetry,
            )
            .await
            {
                Ok(parents) if !parents.is_empty() => {
                    tracing::info!(
                        workspace = %workspace.display(),
                        reconciled = parents.len(),
                        "closed completed auto-split parents before Explore ranking"
                    );
                    candidates = remote_store.ready(filters).await?;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        workspace = %workspace.display(),
                        error = %error,
                        "completed split-parent reconciliation failed; preserving ordinary Explore selection"
                    );
                }
            }
        }
        self.filter_circuit_candidates(workspace, &mut candidates)
            .await;
        let before_admission = candidates.len();
        let admission = self
            .admit_candidates(remote_store.as_ref(), candidates, filters)
            .await;
        let filtered_candidates =
            before_admission - admission.candidates.len() - admission.internal_artifact_ids.len();
        let mut candidates = admission.candidates;
        let before_scope_filter = candidates.len();
        candidates.retain(|bead| {
            !crate::mitosis::would_release_as_split_out_of_scope(bead, self.split_after_failures)
        });
        let split_out_of_scope_candidates = before_scope_filter - candidates.len();

        // The store passed both backend/inventory admission and the frontier
        // query. Clear any prior quarantine only now; an inventory probe that
        // succeeds followed by a failed ready query is still unhealthy.
        self.record_workspace_success(workspace);

        Ok(Some(WorkspaceFrontier {
            store: remote_store,
            candidates,
            filtered_candidates,
            internal_artifact_ids: admission.internal_artifact_ids,
            split_out_of_scope_candidates,
        }))
    }

    async fn evaluate_within_budget(&self, exclusions: &HashSet<BeadId>) -> StrandResult {
        use std::time::Instant;

        // If disabled, nothing to explore.
        if !self.enabled {
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::StrandSkipped {
                    strand_name: "explore".to_string(),
                    reason: "disabled".to_string(),
                },
                chrono::Utc::now(),
            );
            return StrandResult::NoWork;
        }

        // Filesystem changes on the auto-discovery surface are a prompt wakeup:
        // bypass the empty-scan backoff once so a newly created workspace can be
        // rediscovered before the next periodic interval.
        let discovery_changed = self.workspace_discovery_changed();
        // ADR-001 event-driven cadence: stat the known workspaces' store files
        // once per cycle. A change opens the scan gate immediately inside
        // `should_scan` — a store that just changed never waits out empty-scan
        // backoff — and the observation is consumed either way.
        let store_changed = self.bead_store_changed();

        // A backoff skip is still reported as NoWork so the waterfall continues
        // evaluating Weave and all later escalation strands in their normal
        // order; only Explore's remote scan is deferred.
        if !discovery_changed && !self.should_scan_this_cycle(store_changed) {
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::StrandSkipped {
                    strand_name: "explore".to_string(),
                    reason: "adaptive_scan_backoff".to_string(),
                },
                chrono::Utc::now(),
            );
            tracing::debug!(
                worker = %self.qualified_id,
                "Explore scan deferred by adaptive empty-scan backoff"
            );
            return StrandResult::NoWork;
        }

        if discovery_changed {
            self.scan_backoff.lock().unwrap().wake();
            self.cycles_since_rediscovery
                .store(0, std::sync::atomic::Ordering::Relaxed);
            let added = self.rediscover_workspaces();
            if added > 0 {
                tracing::info!(
                    worker = %self.qualified_id,
                    added,
                    "filesystem change woke Explore and found new workspaces"
                );
            }
        }

        // Re-discover periodically (bf-3peh4 / bf-6anj4). The workspace list is
        // captured at boot, then refreshed after the configured number of eligible
        // Explore scans so a newly created store becomes selectable without a
        // worker restart while avoiding a directory scan on every cycle.
        let cycles = self
            .cycles_since_rediscovery
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if !discovery_changed && self.rediscovery_cycles > 0 && cycles >= self.rediscovery_cycles {
            self.cycles_since_rediscovery
                .store(0, std::sync::atomic::Ordering::Relaxed);

            let added = self.rediscover_workspaces();
            if added > 0 {
                tracing::info!(
                    worker = %self.qualified_id,
                    added,
                    "periodic workspace re-discovery found new workspaces"
                );
            }
        }

        // Empty workspaces (after discovery attempt) means no workspaces found.
        {
            let workspaces = self.workspaces.lock().unwrap();
            if workspaces.is_empty() {
                let _ = self.telemetry.emit(
                    crate::telemetry::EventKind::StrandSkipped {
                        strand_name: "explore".to_string(),
                        reason: "no_workspaces_discovered".to_string(),
                    },
                    chrono::Utc::now(),
                );
                self.record_scan_result(ExploreScanOutcome::Empty);
                return StrandResult::NoWork;
            }
        }

        let filters = Filters {
            assignee: None,
            exclude_labels: vec![
                "deferred".to_string(),
                "human".to_string(),
                "blocked".to_string(),
            ],
            exclude_ids: exclusions.clone(),
        };

        // Collect frontier health metrics for deterministic workspace ranking.
        // Workspaces are ranked by: (P0 claimable count desc, claimable count
        // desc, oldest claimable bead age desc, path asc), then the claimable
        // frontier is rotated by worker identity to spread concurrent workers
        // across it while keeping every workspace reachable.
        #[derive(Clone)]
        struct WorkspaceHealth {
            path: PathBuf,
            p0_count: usize,
            ready_count: usize,
            oldest_bead_age_secs: i64,
        }

        let workspaces_list = {
            let workspaces = self.workspaces.lock().unwrap();
            workspaces.clone()
        };

        let probe_workspaces: Vec<PathBuf> = workspaces_list
            .into_iter()
            .filter(|workspace| workspace != &self.home_workspace && Self::has_beads_dir(workspace))
            .collect();
        let eligible_workspace_count = probe_workspaces.len();
        // Rotate before the expensive probes begin so simultaneous roamers
        // spread their first backend opens and ready queries across the fleet.
        let mut probe_workspaces = self.tiered_scan_order(probe_workspaces);
        // Tier order is a promise about the whole discovered frontier. Probe
        // every tiered workspace within the deadline; the legacy bounded
        // cursor remains byte-for-byte unchanged when tiers are absent.
        let partial_scan = self.tier_config.tiers.is_empty()
            && probe_workspaces.len() > EXPLORE_WORKSPACES_PER_EVALUATION;
        if partial_scan {
            let cursor = self.workspace_scan_cursor.fetch_add(
                EXPLORE_WORKSPACES_PER_EVALUATION as u64,
                std::sync::atomic::Ordering::Relaxed,
            ) as usize
                % probe_workspaces.len();
            probe_workspaces.rotate_left(cursor);
            probe_workspaces.truncate(EXPLORE_WORKSPACES_PER_EVALUATION);
            tracing::debug!(
                worker = %self.qualified_id,
                eligible_workspace_count,
                scanned_workspace_count = probe_workspaces.len(),
                cursor,
                "bounded Explore evaluation advanced its workspace cursor"
            );
        }
        let planned_workspaces = probe_workspaces.clone();

        // Store opening, backend validation, inventory probing, and ready
        // queries are independent across workspaces. Bound the fan-out so a
        // fleet of explorers does not replace serial latency with an
        // unbounded subprocess storm.
        let probe_jobs: Vec<_> = probe_workspaces
            .into_iter()
            .map(|workspace| {
                let workspace_filters = filters.clone();
                let timing = ExploreWorkspaceTiming::new(&self.telemetry, &workspace, "frontier");
                (workspace, workspace_filters, timing)
            })
            .collect();

        // Reserve half the evaluation for ranking and returning the completed
        // frontier. Waiting for every backend let a slow probe discard ready
        // work when the outer evaluation deadline expired.
        let frontier_deadline = tokio::time::Instant::now() + self.evaluation_timeout / 2;
        let probes = stream::iter(probe_jobs)
            .map(|(workspace, workspace_filters, mut timing)| async move {
                let result = self
                    .probe_workspace_frontier(&workspace, &workspace_filters)
                    .await;
                timing.set_outcome(match &result {
                    Ok(Some(_)) => "ready",
                    Ok(None) => "excluded",
                    Err(_) => "error",
                });
                (workspace, result)
            })
            .buffer_unordered(EXPLORE_WORKSPACE_CONCURRENCY);
        let (probe_results, frontier_timed_out) = {
            futures::pin_mut!(probes);
            let mut completed = Vec::new();
            let timed_out = loop {
                match tokio::time::timeout_at(frontier_deadline, probes.next()).await {
                    Ok(Some(result)) => completed.push(result),
                    Ok(None) => break false,
                    Err(_) => break true,
                }
            };
            (completed, timed_out)
        };
        let unfinished_tier = if self.tier_config.tiers.is_empty() || !frontier_timed_out {
            None
        } else {
            let completed: HashSet<_> = probe_results
                .iter()
                .map(|(workspace, _)| workspace)
                .collect();
            planned_workspaces
                .iter()
                .filter(|workspace| !completed.contains(workspace))
                .map(|workspace| {
                    self.tier_config
                        .tier_index(workspace)
                        .unwrap_or(self.tier_config.tiers.len())
                })
                .min()
        };
        if frontier_timed_out && partial_scan {
            // A timeout may consume only the first few probes in this slice.
            // Advancing by the whole slice can repeatedly skip the same stores
            // when its size shares a factor with the fleet size. Advance past
            // completed probes (or at least the in-flight pair) instead.
            let advanced = probe_results.len().clamp(
                EXPLORE_WORKSPACE_CONCURRENCY,
                EXPLORE_WORKSPACES_PER_EVALUATION,
            );
            self.workspace_scan_cursor.fetch_sub(
                (EXPLORE_WORKSPACES_PER_EVALUATION - advanced) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        let partial_scan = partial_scan || frontier_timed_out;

        let mut workspace_health: Vec<WorkspaceHealth> = Vec::new();
        let mut validated_frontiers: HashMap<PathBuf, WorkspaceFrontier> = HashMap::new();
        for (workspace, result) in probe_results {
            let Some(frontier) = (match result {
                Ok(frontier) => frontier,
                Err(error) => {
                    self.record_store_failure(&workspace, &error);
                    continue;
                }
            }) else {
                continue;
            };

            let p0_count = frontier
                .candidates
                .iter()
                .filter(|b| b.priority == 0)
                .count();
            let ready_count = frontier.candidates.len();
            let oldest_bead_age_secs = frontier
                .candidates
                .iter()
                .map(|b| (Utc::now() - b.created_at.with_timezone(&chrono::Utc)).num_seconds())
                .max()
                .unwrap_or(0);

            validated_frontiers.insert(workspace.clone(), frontier);
            workspace_health.push(WorkspaceHealth {
                path: workspace,
                p0_count,
                ready_count,
                oldest_bead_age_secs,
            });
        }

        // Sort by frontier health: P0 count desc, ready count desc,
        // oldest bead age desc, path asc
        workspace_health.sort_by(|a, b| {
            self.tier_config
                .tier_index(&a.path)
                .unwrap_or(self.tier_config.tiers.len())
                .cmp(
                    &self
                        .tier_config
                        .tier_index(&b.path)
                        .unwrap_or(self.tier_config.tiers.len()),
                )
                .then_with(|| {
                    b.p0_count
                        .cmp(&a.p0_count)
                        .then_with(|| b.ready_count.cmp(&a.ready_count))
                        .then_with(|| b.oldest_bead_age_secs.cmp(&a.oldest_bead_age_secs))
                        .then_with(|| {
                            a.path
                                .display()
                                .to_string()
                                .cmp(&b.path.display().to_string())
                        })
                })
        });

        // Keep workspaces with at least one claimable candidate ahead of
        // poisoned/empty ones, then rotate the claimable frontier per worker.
        // This makes the first target both useful and de-herded; the trailing
        // workspaces are still scanned for recovery and telemetry.
        let mut claimable_workspaces = Vec::new();
        let mut deferred_workspaces = Vec::new();
        for health in workspace_health {
            if health.ready_count > 0 {
                claimable_workspaces.push(health.path);
            } else {
                deferred_workspaces.push(health.path);
            }
        }
        let mut workspaces = self.tiered_scan_order(claimable_workspaces);
        workspaces.extend(deferred_workspaces);
        let total_workspaces = workspaces.len();

        tracing::debug!(
            qualified_id = %self.qualified_id,
            total_workspaces,
            "worker scan: frontier-ranked order over {} workspaces this cycle",
            total_workspaces
        );

        // Track scan summary information for telemetry
        let scan_start = Instant::now();
        let scan_start_at = capture_timestamp();
        tracing::debug!(
            worker = %self.qualified_id,
            scan_start_ns = scan_start.elapsed().as_nanos(),
            scan_start_at = %scan_start_at,
            "captured scan start timestamp"
        );
        let mut workspaces_visited: Vec<String> = Vec::new();
        let mut workspaces_with_candidates: Vec<String> = Vec::new();
        let mut total_candidates = 0usize;
        let mut exclusion_reasons: HashSet<String> = HashSet::new();

        // Aggregate candidates across ALL workspaces rather than returning on the
        // first non-empty one (bf-4df1e / bf-47bfm). Previously a single stale or
        // excluded bead in an early workspace caused an early return; the outer
        // waterfall then filtered it out and fell through to the next strand,
        // never scanning the remaining workspaces — silently starving the fleet.
        // We now scan every workspace, collect all candidates, and rank them
        // globally before returning.
        let mut all_candidates: Vec<crate::types::Bead> = Vec::new();
        // Ready beads seen this cycle that in-scan admission dropped (lane
        // mismatch, circuit cooldown, split-out-of-scope rejection). A nonzero
        // count with an empty aggregate is a found-but-excluded scan: cadence
        // retries it at the floor interval instead of ramping (ADR-001).
        let mut excluded_ready_candidates = 0usize;

        for workspace in &workspaces {
            // Track this workspace as visited
            let workspace_str = workspace.display().to_string();
            workspaces_visited.push(workspace_str.clone());

            // Skip the home workspace — Pluck already checked it.
            if workspace == &self.home_workspace {
                tracing::debug!(workspace = %workspace.display(), "skipping home workspace");
                exclusion_reasons.insert("home_workspace".to_string());
                continue;
            }

            // Check that .beads/ exists before attempting to query.
            if !Self::has_beads_dir(workspace) {
                tracing::debug!(workspace = %workspace.display(), "no .beads/ directory, skipping");
                exclusion_reasons.insert("no_beads_dir".to_string());
                continue;
            }

            // Reuse both the store and its already admitted ready frontier.
            // Re-reading every workspace's queue here doubled the backend
            // queries after the ranking pass and amplified contention when
            // many explorers scanned the same fleet together.
            let Some(frontier) = validated_frontiers.get(workspace) else {
                exclusion_reasons.insert("frontier_store_missing".to_string());
                continue;
            };
            let remote_store = frontier.store.clone();

            if frontier.filtered_candidates > 0 {
                exclusion_reasons.insert(format!("filtered_{}", frontier.filtered_candidates));
                excluded_ready_candidates += frontier.filtered_candidates;
            }
            if !frontier.internal_artifact_ids.is_empty() {
                exclusion_reasons.insert(format!(
                    "internal_artifact_{}",
                    frontier.internal_artifact_ids.len()
                ));
                for id in &frontier.internal_artifact_ids {
                    exclusion_reasons.insert(format!("internal_artifact:{id}"));
                }
                excluded_ready_candidates += frontier.internal_artifact_ids.len();
            }

            if frontier.split_out_of_scope_candidates > 0 {
                exclusion_reasons.insert(format!(
                    "split_out_of_scope_ineligible_{}",
                    frontier.split_out_of_scope_candidates
                ));
                excluded_ready_candidates += frontier.split_out_of_scope_candidates;
                tracing::info!(
                    workspace = %workspace.display(),
                    ineligible_count = frontier.split_out_of_scope_candidates,
                    "rejected candidates that would release as split_out_of_scope"
                );
            }

            let mut candidates = frontier.candidates.clone();
            if candidates.is_empty() {
                // A degraded workspace has no ordinary work to recover here;
                // only its ready repair frontier is dispatchable.
                if matches!(crate::gate_health::is_degraded(workspace), Ok(true)) {
                    exclusion_reasons.insert("workspace_gate_degraded".to_string());
                    continue;
                }
                // Recovery must not consume the remaining deadline and throw
                // away work already found. Mend can recover these queues on a
                // later cycle; a partial frontier should retry at the floor.
                if frontier_timed_out || !all_candidates.is_empty() {
                    exclusion_reasons.insert("orphan_recovery_deferred".to_string());
                    continue;
                }
                // No ready candidates. Run cross-workspace mend to release
                // orphaned in-progress beads, then re-query.
                tracing::debug!(
                    workspace = %workspace.display(),
                    "no ready candidates, running cross-workspace mend"
                );
                exclusion_reasons.insert("no_ready_candidates".to_string());

                // Only run cleanup if there are actually in-progress beads.
                // This avoids unnecessary spawn_blocking calls that can deadlock
                // in test environments with limited blocking thread pools.
                let in_progress = match remote_store.list_in_progress().await {
                    Ok(beads) => beads,
                    Err(e) => {
                        tracing::warn!(
                            workspace = %workspace.display(),
                            error = %e,
                            "failed to list beads for orphan check, skipping"
                        );
                        exclusion_reasons.insert(format!("list_error: {}", e));
                        continue;
                    }
                };

                if in_progress.is_empty() {
                    tracing::debug!(
                        workspace = %workspace.display(),
                        "no in-progress beads, skipping orphan cleanup"
                    );
                    exclusion_reasons.insert("no_in_progress".to_string());
                    continue;
                }

                match super::cleanup_orphaned_in_progress(
                    remote_store.as_ref(),
                    &self.registry,
                    &self.telemetry,
                    Some(Duration::from_secs(self.stale_claim_ttl)),
                    self.heartbeat_ttl,
                )
                .await
                {
                    Ok(released) if released > 0 => {
                        tracing::info!(
                            workspace = %workspace.display(),
                            released,
                            "cross-workspace mend released claims on confirmed ownership evidence, re-querying"
                        );

                        // Re-query ready after cleanup.
                        match remote_store.ready(&filters).await {
                            Ok(mut retry_candidates) => {
                                // Apply the same candidate guards as the
                                // first query of this workspace.
                                self.filter_circuit_candidates(workspace, &mut retry_candidates)
                                    .await;
                                let retry_before = retry_candidates.len();
                                let admission = self
                                    .admit_candidates(
                                        remote_store.as_ref(),
                                        retry_candidates,
                                        &filters,
                                    )
                                    .await;
                                let retry_filtered = retry_before
                                    - admission.candidates.len()
                                    - admission.internal_artifact_ids.len();
                                let mut retry_candidates = admission.candidates;
                                if !admission.internal_artifact_ids.is_empty() {
                                    exclusion_reasons.insert(format!(
                                        "internal_artifact_{}",
                                        admission.internal_artifact_ids.len()
                                    ));
                                    for id in &admission.internal_artifact_ids {
                                        exclusion_reasons.insert(format!("internal_artifact:{id}"));
                                    }
                                    excluded_ready_candidates +=
                                        admission.internal_artifact_ids.len();
                                }

                                if retry_filtered > 0 {
                                    exclusion_reasons
                                        .insert(format!("retry_filtered_{}", retry_filtered));
                                    excluded_ready_candidates += retry_filtered;
                                }

                                if !retry_candidates.is_empty() {
                                    // Found candidates after releasing orphans.
                                    // Tag them with their workspace; the global
                                    // rank happens once, after the full scan.
                                    for bead in &mut retry_candidates {
                                        bead.workspace = workspace.clone();
                                    }

                                    workspaces_with_candidates.push(workspace_str.clone());
                                    total_candidates += retry_candidates.len();

                                    tracing::info!(
                                        workspace = %workspace.display(),
                                        candidates = retry_candidates.len(),
                                        "explore found candidates in remote workspace after cross-workspace mend"
                                    );

                                    // Accumulate instead of returning early (bf-4df1e):
                                    // keep scanning the remaining workspaces this cycle.
                                    all_candidates.append(&mut retry_candidates);
                                } else {
                                    // Orphans were released but re-query found no candidates.
                                    // Do NOT return WorkCreated — the beads will become available
                                    // in the next natural selection cycle when Pluck re-scans the
                                    // ready queue. Returning WorkCreated here causes restart loops
                                    // when released beads don't pass filters (e.g., still blocked).
                                    tracing::info!(
                                        workspace = %workspace.display(),
                                        released,
                                        "cross-workspace mend released orphans but re-query found no candidates (beads may not pass filters), continuing to next workspace"
                                    );
                                    exclusion_reasons
                                        .insert("orphans_released_no_candidates".to_string());
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    workspace = %workspace.display(),
                                    error = %e,
                                    "failed to re-query workspace after cross-workspace mend, skipping"
                                );
                                exclusion_reasons.insert(format!("requery_error: {}", e));
                            }
                        }
                    }
                    Ok(_) => {
                        // No orphans released, workspace is truly empty.
                        tracing::debug!(
                            workspace = %workspace.display(),
                            "cross-workspace mend found no orphans"
                        );
                        exclusion_reasons.insert("no_orphans".to_string());
                    }
                    Err(e) => {
                        tracing::warn!(
                            workspace = %workspace.display(),
                            error = %e,
                            "cross-workspace mend failed, skipping workspace"
                        );
                        exclusion_reasons.insert(format!("mend_error: {}", e));
                    }
                }

                // Advance to next workspace (candidates empty after mend).
                continue;
            }

            // Tag each candidate with the workspace it came from so the
            // worker can create the correct bead store; the global rank
            // happens once, after every workspace has been scanned.
            for bead in &mut candidates {
                bead.workspace = workspace.clone();
            }

            // Track successful workspace scan.
            workspaces_with_candidates.push(workspace_str.clone());
            total_candidates += candidates.len();

            tracing::info!(
                workspace = %workspace.display(),
                candidates = candidates.len(),
                "explore found candidates in remote workspace"
            );

            // Accumulate instead of returning early (bf-4df1e / bf-47bfm):
            // continue scanning all remaining workspaces this cycle.
            all_candidates.append(&mut candidates);
        }

        if let Some(first_unfinished) = unfinished_tier {
            let before = all_candidates.len();
            all_candidates.retain(|bead| {
                self.tier_config
                    .tier_index(&bead.workspace)
                    .unwrap_or(self.tier_config.tiers.len())
                    <= first_unfinished
            });
            if all_candidates.len() != before {
                exclusion_reasons
                    .insert("lower_tiers_skipped:higher_tier_probe_incomplete".to_string());
            }
        }
        let capped_tiers = self.capped_tiers();
        let has_uncapped_candidate = all_candidates.iter().any(|bead| {
            !self
                .tier_config
                .tier_index(&bead.workspace)
                .is_some_and(|index| capped_tiers.contains(&index))
        });
        if !self.tier_config.tiers.is_empty() {
            let effective_tier = |bead: &crate::types::Bead| {
                let index = self
                    .tier_config
                    .tier_index(&bead.workspace)
                    .unwrap_or(self.tier_config.tiers.len());
                (
                    has_uncapped_candidate && capped_tiers.contains(&index),
                    index,
                )
            };
            if let Some(selected) = all_candidates
                .iter()
                .min_by_key(|bead| effective_tier(bead))
            {
                let selected_tier = self
                    .tier_config
                    .tier_name(&selected.workspace)
                    .unwrap_or("untiered");
                exclusion_reasons.insert(format!("selected_tier:{selected_tier}"));
                let selected_index = self
                    .tier_config
                    .tier_index(&selected.workspace)
                    .unwrap_or(self.tier_config.tiers.len());
                if all_candidates.iter().any(|bead| {
                    self.tier_config
                        .tier_index(&bead.workspace)
                        .unwrap_or(self.tier_config.tiers.len())
                        > selected_index
                }) {
                    exclusion_reasons
                        .insert("lower_tiers_skipped:higher_tier_claimable".to_string());
                }
                if has_uncapped_candidate
                    && all_candidates.iter().any(|bead| {
                        self.tier_config
                            .tier_index(&bead.workspace)
                            .is_some_and(|index| capped_tiers.contains(&index))
                    })
                {
                    exclusion_reasons.insert("capped_tiers_deferred:share_exceeded".to_string());
                }
            }
        }

        // Emit the scan summary once, covering every workspace visited this cycle.
        let duration_ms = scan_start.elapsed().as_millis() as u64;
        let _ = self.telemetry.emit(
            crate::telemetry::EventKind::ExploreScanSummary {
                workspaces_visited,
                workspaces_with_candidates,
                total_candidates,
                exclusion_reasons: exclusion_reasons.into_iter().collect(),
                duration_ms,
                scan_start_at,
            },
            chrono::Utc::now(),
        );

        // ADR-001 retry contract: an excluded-only scan is evidence of work,
        // so it must not feed the empty-scan ramp — the next scan comes at the
        // floor interval and the exclusions get a prompt re-check.
        let outcome = if !all_candidates.is_empty() {
            ExploreScanOutcome::Candidate
        } else if partial_scan {
            ExploreScanOutcome::Partial
        } else if excluded_ready_candidates > 0 {
            ExploreScanOutcome::ExcludedCandidates
        } else {
            ExploreScanOutcome::Empty
        };
        self.record_scan_result(outcome);

        if all_candidates.is_empty() {
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::StrandSkipped {
                    strand_name: "explore".to_string(),
                    reason: "no_candidates_in_any_workspace".to_string(),
                },
                Utc::now(),
            );
            return StrandResult::NoWork;
        }

        // Rank the aggregated candidates globally: priority ASC, created_at ASC,
        // id ASC. Returning the full cross-workspace list lets the outer waterfall
        // skip any race-lost/excluded bead and still pick another, so a single bad
        // bead in one workspace can no longer block the whole fleet (bf-4df1e).
        if self.tier_config.tiers.is_empty() {
            all_candidates.sort_by(|a, b| {
                a.priority
                    .cmp(&b.priority)
                    .then_with(|| a.created_at.cmp(&b.created_at))
                    .then_with(|| a.id.as_ref().cmp(b.id.as_ref()))
            });
        } else {
            let workspace_rank: HashMap<_, _> = workspaces
                .iter()
                .enumerate()
                .map(|(index, path)| (path, index))
                .collect();
            all_candidates.sort_by(|a, b| {
                (has_uncapped_candidate
                    && self
                        .tier_config
                        .tier_index(&a.workspace)
                        .is_some_and(|index| capped_tiers.contains(&index)))
                .cmp(
                    &(has_uncapped_candidate
                        && self
                            .tier_config
                            .tier_index(&b.workspace)
                            .is_some_and(|index| capped_tiers.contains(&index))),
                )
                .then_with(|| {
                    self.tier_config
                        .tier_index(&a.workspace)
                        .unwrap_or(self.tier_config.tiers.len())
                        .cmp(
                            &self
                                .tier_config
                                .tier_index(&b.workspace)
                                .unwrap_or(self.tier_config.tiers.len()),
                        )
                })
                .then_with(|| {
                    workspace_rank
                        .get(&a.workspace)
                        .cmp(&workspace_rank.get(&b.workspace))
                })
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.as_ref().cmp(b.id.as_ref()))
            });
        }

        tracing::info!(
            worker = %self.qualified_id,
            candidates = all_candidates.len(),
            workspaces = total_workspaces,
            "explore aggregated candidates across all workspaces this cycle"
        );

        StrandResult::BeadFound(all_candidates)
    }
}

#[async_trait::async_trait]
impl super::Strand for ExploreStrand {
    fn name(&self) -> &str {
        "explore"
    }

    async fn evaluate(&self, _store: &dyn BeadStore, exclusions: &HashSet<BeadId>) -> StrandResult {
        match tokio::time::timeout(
            self.evaluation_timeout,
            self.evaluate_within_budget(exclusions),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                // A partial scan observed a non-empty fleet surface even if it
                // did not reach a candidate. Retry at the cadence floor rather
                // than treating the timeout as an empty scan and backing off.
                self.record_scan_result(ExploreScanOutcome::ExcludedCandidates);
                let timeout_secs = self.evaluation_timeout.as_secs_f64();
                let _ = self.telemetry.emit(
                    crate::telemetry::EventKind::StrandSkipped {
                        strand_name: "explore".to_string(),
                        reason: format!("evaluation_timeout_{timeout_secs:.3}s"),
                    },
                    Utc::now(),
                );
                tracing::warn!(
                    worker = %self.qualified_id,
                    timeout_seconds = timeout_secs,
                    "Explore evaluation exceeded its wall-clock budget; yielding to later strands"
                );
                StrandResult::NoWork
            }
        }
    }
}

// ─── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bead_store::RepairReport;
    use crate::claim::Claimer;
    use crate::telemetry::test_utils::TestHelper;
    use crate::test_fixtures::fixture_root;
    use crate::types::{Bead, BeadId, BeadStatus, ClaimResult};
    use chrono::Utc;

    use anyhow::Result;
    use std::collections::VecDeque;

    // ── Helpers ──────────────────────────────────────────────────────────────

    /// Helper to create a runtime with explicit blocking thread pool configuration.
    ///
    /// This is necessary for tests that call cleanup_orphaned_in_progress, which uses
    /// spawn_blocking to run registry.list() (blocking file I/O and PID checks).
    /// The default blocking thread pool may not be sufficient for these operations.
    #[allow(dead_code)]
    fn create_test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .max_blocking_threads(512)
            .build()
            .unwrap()
    }

    fn make_explore_config(enabled: bool, workspaces: Vec<PathBuf>) -> ExploreConfig {
        ExploreConfig {
            enabled,
            workspaces,
            workspace_root: fixture_root("needle-test-root"),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        }
    }

    fn make_explore_config_with_root(
        enabled: bool,
        workspaces: Vec<PathBuf>,
        root: PathBuf,
    ) -> ExploreConfig {
        ExploreConfig {
            enabled,
            workspaces,
            workspace_root: root,
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        }
    }

    /// Helper to create ExploreStrand with test defaults for registry, telemetry, worker_id.
    fn make_test_explore_strand(
        enabled: bool,
        workspaces: Vec<PathBuf>,
        home: PathBuf,
    ) -> ExploreStrand {
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());
        ExploreStrand::new(
            make_explore_config(enabled, workspaces),
            home,
            registry,
            telemetry,
            "test-worker".to_string(),
        )
    }

    /// Stub BeadStore for the _store parameter (Explore ignores it).
    struct DummyStore;

    #[async_trait::async_trait]
    impl BeadStore for DummyStore {
        fn has_valid_store(&self) -> bool {
            true
        }
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    /// Factory whose store handshake never completes inside the test budget.
    struct SlowStoreFactory;

    #[async_trait::async_trait]
    impl StoreFactory for SlowStoreFactory {
        async fn create_store(
            &self,
            _workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            std::future::pending().await
        }
    }

    struct MixedSpeedStoreFactory {
        ready_workspace: Option<PathBuf>,
    }

    #[async_trait::async_trait]
    impl StoreFactory for MixedSpeedStoreFactory {
        async fn create_store(&self, workspace: &Path) -> Result<Arc<dyn BeadStore>> {
            if workspace.ends_with("slow")
                || self
                    .ready_workspace
                    .as_ref()
                    .is_some_and(|ready| ready != workspace)
            {
                return std::future::pending().await;
            }
            Ok(Arc::new(AdaptiveScanStore {
                ready_calls: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                candidate_on_ready_call: 1,
                workspace: workspace.to_path_buf(),
            }))
        }
    }

    /// Store factory used to verify Explore's scan cadence without sleeping.
    struct AdaptiveScanFactory {
        ready_calls: Arc<std::sync::atomic::AtomicU32>,
        candidate_on_ready_call: u32,
    }

    struct AdaptiveScanStore {
        ready_calls: Arc<std::sync::atomic::AtomicU32>,
        candidate_on_ready_call: u32,
        workspace: PathBuf,
    }

    #[async_trait::async_trait]
    impl StoreFactory for AdaptiveScanFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            Ok(Arc::new(AdaptiveScanStore {
                ready_calls: self.ready_calls.clone(),
                candidate_on_ready_call: self.candidate_on_ready_call,
                workspace: workspace.to_path_buf(),
            }))
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for AdaptiveScanStore {
        fn has_valid_store(&self) -> bool {
            true
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![])
        }

        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            let call = self
                .ready_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if call == self.candidate_on_ready_call {
                Ok(vec![Bead {
                    id: BeadId::from("adaptive-candidate".to_string()),
                    title: "Adaptive candidate".to_string(),
                    body: None,
                    priority: 1,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: vec![],
                    workspace: self.workspace.clone(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                }])
            } else {
                Ok(vec![])
            }
        }

        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }

        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    use super::super::Strand;

    // ── Tests ────────────────────────────────────────────────────────────────

    #[test]
    fn strand_name_is_explore() {
        let strand = make_test_explore_strand(true, vec![], PathBuf::from("/home/test"));
        assert_eq!(strand.name(), "explore");
    }

    /// Disabled and over-budget evaluations both yield to later strands.
    #[tokio::test]
    async fn disabled_and_timed_out_evaluations_return_no_work() {
        let strand = make_test_explore_strand(
            false,
            vec![PathBuf::from("/some/path")],
            PathBuf::from("/home/test"),
        );
        let store = DummyStore;
        let result = strand.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));

        let workspace_root = tempfile::tempdir().unwrap();
        let workspaces: Vec<PathBuf> = (0..3)
            .map(|index| {
                workspace_root
                    .path()
                    .join(format!("slow-workspace-{index}"))
            })
            .collect();
        for workspace in &workspaces {
            std::fs::create_dir_all(workspace.join(".beads")).unwrap();
        }

        let state_dir = tempfile::tempdir().unwrap();
        let helper = TestHelper::new("timeout-test-worker");
        let strand = ExploreStrand::new_with_store_factory(
            workspaces,
            workspace_root.path().join("home"),
            Registry::new(state_dir.path()),
            helper.telemetry_handle(),
            "timeout-test-worker".to_string(),
            Arc::new(SlowStoreFactory),
            300,
        )
        .with_evaluation_timeout(Duration::from_millis(20));

        let started = std::time::Instant::now();
        let result = strand.evaluate(&DummyStore, &HashSet::new()).await;

        assert!(matches!(result, StrandResult::NoWork));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "Explore did not yield near its configured timeout"
        );
        helper.sync().await;
        let timing_events = helper.events_by_type("explore.workspace_timing");
        assert_eq!(timing_events.len(), 3);
        assert!(timing_events.iter().all(|event| {
            event.data["phase"] == "frontier"
                && event.data["outcome"] == "cancelled"
                && event.data["duration_ms"].is_u64()
        }));
    }

    #[tokio::test]
    async fn slow_frontier_probe_does_not_discard_ready_work() {
        let root = tempfile::tempdir().unwrap();
        let fast = root.path().join("fast");
        let slow = root.path().join("slow");
        for workspace in [&fast, &slow] {
            fs::create_dir_all(workspace.join(".beads")).unwrap();
        }
        let state = tempfile::tempdir().unwrap();
        let helper = TestHelper::new("partial-frontier-test");
        let strand = ExploreStrand::new_with_store_factory(
            vec![fast.clone(), slow.clone()],
            root.path().join("home"),
            Registry::new(state.path()),
            helper.telemetry_handle(),
            "partial-frontier-test".to_string(),
            Arc::new(MixedSpeedStoreFactory {
                ready_workspace: None,
            }),
            300,
        )
        .with_evaluation_timeout(Duration::from_millis(200));

        let result = strand.evaluate(&DummyStore, &HashSet::new()).await;
        let StrandResult::BeadFound(candidates) = result else {
            panic!("completed ready work was discarded: {result:?}");
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].workspace, fast);
        helper.sync().await;
        let timings = helper.events_by_type("explore.workspace_timing");
        assert!(timings.iter().any(|event| {
            event.data["workspace"] == slow.display().to_string()
                && event.data["outcome"] == "cancelled"
        }));
        assert_eq!(helper.events_by_type("explore.scan_summary").len(), 1);

        // With a large fleet, cancelled probes must not make the next scan
        // jump a whole 24-store slice and permanently skip ready work.
        let workspaces: Vec<_> = (0..80)
            .map(|index| root.path().join(format!("remote-{index}")))
            .collect();
        for workspace in &workspaces {
            fs::create_dir_all(workspace.join(".beads")).unwrap();
        }
        let mut strand = ExploreStrand::new_with_store_factory(
            workspaces.clone(),
            root.path().join("home"),
            Registry::new(state.path()),
            helper.telemetry_handle(),
            "partial-frontier-progress".to_string(),
            Arc::new(SlowStoreFactory),
            300,
        )
        .with_evaluation_timeout(Duration::from_millis(200));
        let target = strand.worker_scan_order(workspaces)[2].clone();
        strand.store_factory = Arc::new(MixedSpeedStoreFactory {
            ready_workspace: Some(target.clone()),
        });
        assert!(matches!(
            strand.evaluate(&DummyStore, &HashSet::new()).await,
            StrandResult::NoWork
        ));
        let result = strand.evaluate(&DummyStore, &HashSet::new()).await;
        let StrandResult::BeadFound(candidates) = result else {
            panic!("partial scan skipped the next ready workspace: {result:?}");
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].workspace, target);
        assert_infra_work_is_admitted_and_internal_artifacts_are_named().await;
    }

    async fn assert_explore_emits_per_workspace_timing_event() {
        let temp_root = tempfile::tempdir().unwrap();
        let workspace = temp_root.path().join("remote");
        fs::create_dir_all(workspace.join(".beads")).unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let ready_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let helper = TestHelper::new("explore-timing-test");
        let strand = ExploreStrand::new_with_store_factory(
            vec![workspace.clone()],
            temp_root.path().join("home"),
            crate::registry::Registry::new(state_dir.path()),
            helper.telemetry_handle(),
            "explore-timing-test".to_string(),
            Arc::new(AdaptiveScanFactory {
                ready_calls: ready_calls.clone(),
                candidate_on_ready_call: 1,
            }),
            300,
        );

        let result = strand.evaluate(&DummyStore, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::BeadFound(_)));
        assert_eq!(
            ready_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Explore should use the ranked ready frontier instead of querying it again"
        );
        helper.sync().await;

        let events = helper.events_by_type("explore.workspace_timing");
        let frontier = events
            .iter()
            .find(|event| event.data["phase"] == "frontier")
            .expect("frontier probe timing event should be emitted");
        assert_eq!(frontier.data["workspace"], workspace.display().to_string());
        assert_eq!(frontier.data["outcome"], "ready");
        assert!(frontier.data["duration_ms"].is_u64());
        assert_eq!(frontier.duration_ms, frontier.data["duration_ms"].as_u64());
    }

    async fn assert_empty_home_roamer_claims_from_a_large_frontier_within_three_cycles() {
        let temp_root = tempfile::tempdir().unwrap();
        let home = temp_root.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let candidate_workspace = temp_root.path().join("remote-37");
        let candidate = Bead {
            id: BeadId::from("remote-ready-bead"),
            title: "Remote ready bead".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: candidate_workspace.clone(),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![],
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let mut workspaces = Vec::new();
        let mut workspace_data = Vec::new();
        for index in 0..70 {
            let workspace = temp_root.path().join(format!("remote-{index}"));
            fs::create_dir_all(workspace.join(".beads")).unwrap();
            let beads = if workspace == candidate_workspace {
                vec![candidate.clone()]
            } else {
                vec![]
            };
            workspaces.push(workspace.clone());
            workspace_data.push((workspace, beads));
        }

        let state_dir = tempfile::tempdir().unwrap();
        let helper = TestHelper::new("empty-home-roamer-test");
        let ready_workspaces = Arc::new(std::sync::Mutex::new(Vec::new()));
        let strand = ExploreStrand::new_with_store_factory(
            workspaces,
            home,
            Registry::new(state_dir.path()),
            helper.telemetry_handle(),
            "empty-home-roamer-test".to_string(),
            Arc::new(
                FrontierRankingFactory::new(workspace_data)
                    .with_ready_calls(ready_workspaces.clone()),
            ),
            300,
        );

        let mut found = None;
        for cycle in 1..=3 {
            match strand.evaluate(&DummyStore, &HashSet::new()).await {
                StrandResult::BeadFound(candidates) => {
                    found = Some((cycle, candidates));
                    break;
                }
                StrandResult::NoWork => {}
                other => panic!("unexpected Explore result for roam-only worker: {other:?}"),
            }
        }

        let (cycle, candidates) =
            found.expect("Explore should find the remote bead within 3 cycles");
        assert!(cycle <= 3);
        assert!(candidates
            .iter()
            .any(|bead| { bead.id == candidate.id && bead.workspace == candidate_workspace }));
        let ready_workspace_count = ready_workspaces.lock().unwrap().len();
        assert!(
            (24..=70).contains(&ready_workspace_count),
            "bounded Explore should scan at least one chunk and no more than the fleet surface"
        );

        let claim_store = Arc::new(FrontierRankingStore::new(
            candidate_workspace,
            vec![candidate.clone()],
        ));
        let claimer = Claimer::new(
            claim_store,
            temp_root.path().join("claim-locks"),
            5,
            0,
            helper.telemetry_handle(),
        );
        let claimed = claimer
            .claim_next(
                &candidates,
                "empty-home-roamer-test",
                &HashSet::new(),
                "explore",
            )
            .await
            .unwrap();
        assert!(matches!(
            claimed,
            crate::types::ClaimOutcome::Claimed(ref bead) if bead.id == candidate.id
        ));

        helper.sync().await;
        let timing_events = helper.events_by_type("explore.workspace_timing");
        assert_eq!(
            timing_events
                .iter()
                .filter(|event| event.data["phase"] == "frontier")
                .count(),
            ready_workspace_count,
            "each probed workspace should emit one frontier timing event"
        );
    }

    /// With empty workspaces, discovery runs under /tmp/needle-test-root,
    /// which doesn't exist or has no .beads/ dirs, so NoWork is returned.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn empty_workspace_list_returns_no_work() {
        let strand = make_test_explore_strand(true, vec![], PathBuf::from("/home/test"));
        let store = DummyStore;
        let result = strand.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
    }

    #[test]
    fn adaptive_scan_backoff_doubles_to_ceiling_and_resets() {
        let mut backoff = ExploreScanBackoff::new(1, 8).with_jitter_source(Box::new(|| 0));
        let mut observed_intervals = Vec::new();

        for _ in 0..5 {
            assert!(backoff.should_scan(false));
            observed_intervals.push(backoff.effective_interval_cycles());
            backoff.record_scan(ExploreScanOutcome::Empty);

            let next_interval = backoff.effective_interval_cycles();
            for _ in 1..next_interval {
                assert!(!backoff.should_scan(false));
            }
        }

        assert_eq!(observed_intervals, vec![1, 2, 4, 8, 8]);

        backoff.record_scan(ExploreScanOutcome::Candidate);
        assert_eq!(backoff.effective_interval_cycles(), 1);
        assert!(backoff.should_scan(false));
    }

    #[test]
    fn adaptive_scan_backoff_honors_configured_base_interval() {
        let mut backoff = ExploreScanBackoff::new(3, 10).with_jitter_source(Box::new(|| 0));

        assert!(backoff.should_scan(false));
        backoff.record_scan(ExploreScanOutcome::Empty);
        assert_eq!(backoff.effective_interval_cycles(), 6);
        for _ in 1..6 {
            assert!(!backoff.should_scan(false));
        }
        assert!(backoff.should_scan(false));

        backoff.record_scan(ExploreScanOutcome::Candidate);
        assert_eq!(backoff.effective_interval_cycles(), 3);
        assert!(!backoff.should_scan(false));
        assert!(!backoff.should_scan(false));
        assert!(backoff.should_scan(false));

        let mut jittered = ExploreScanBackoff::new(4, 32).with_jitter_source(Box::new(|| 100));
        assert_eq!(jittered.jittered_interval_cycles(), 5);
        jittered.record_scan(ExploreScanOutcome::Empty);
        assert_eq!(jittered.effective_interval_cycles(), 8);
        assert_eq!(jittered.jittered_interval_cycles(), 10);
        assert_eq!(jittered.cycles_until_scan, 9);

        let mut excluded = ExploreScanBackoff::new(2, 16).with_jitter_source(Box::new(|| 0));
        assert!(excluded.should_scan(false));
        excluded.record_scan(ExploreScanOutcome::Empty);
        for _ in 0..3 {
            assert!(!excluded.should_scan(false));
        }
        assert!(excluded.should_scan(false));
        excluded.record_scan(ExploreScanOutcome::Empty);
        assert_eq!(excluded.consecutive_empty_scans, 2);
        assert_eq!(excluded.effective_interval_cycles(), 8);
        excluded.record_scan(ExploreScanOutcome::ExcludedCandidates);
        assert_eq!(excluded.consecutive_empty_scans, 2);
        assert_eq!(excluded.cycles_until_scan, 1);
        assert!(!excluded.should_scan(false));
        assert!(excluded.should_scan(false));
    }

    #[test]
    fn filesystem_wakeup_bypasses_empty_scan_backoff() {
        let mut backoff = ExploreScanBackoff::new(4, 16).with_jitter_source(Box::new(|| 0));

        assert!(backoff.should_scan(false));
        backoff.record_scan(ExploreScanOutcome::Empty);
        assert!(!backoff.should_scan(false));

        assert!(backoff.should_scan(true));

        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first").join(".beads");
        let second = root.path().join("second").join(".beads");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let workspaces = vec![
            first.parent().unwrap().to_path_buf(),
            second.parent().unwrap().to_path_buf(),
        ];
        let first_db = first.join("beads.db");
        let second_db = second.join("beads.db");
        fs::write(&first_db, "first").unwrap();
        fs::write(&second_db, "second store has a newer initial payload").unwrap();

        let mut watcher = ExploreStoreWatcher::new();
        assert!(!watcher.changed_since_last_check(&workspaces));
        assert!(!watcher.changed_since_last_check(&workspaces));
        fs::write(&first_db, "first store changed").unwrap();
        assert!(watcher.changed_since_last_check(&workspaces));
        assert!(!watcher.changed_since_last_check(&workspaces));
        fs::write(first.join("beads.db-wal"), "pending write").unwrap();
        assert!(watcher.changed_since_last_check(&workspaces));
        assert!(!watcher.changed_since_last_check(&workspaces));
        fs::write(first.join("beads.db-shm"), "read sidecar").unwrap();
        assert!(!watcher.changed_since_last_check(&workspaces));
    }

    /// Pin CPU-relevant behavior by counting actual remote-store queries. The
    /// test never waits on wall-clock time: skipped selection cycles must not
    /// create stores or call `ready()`.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn adaptive_scan_backoff_reduces_scan_calls_and_resets_on_candidate() {
        let temp_root = tempfile::tempdir().unwrap();
        let workspace = temp_root.path().join("remote");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(workspace.join(".beads")).unwrap();

        let ready_calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let factory = Arc::new(AdaptiveScanFactory {
            ready_calls: ready_calls.clone(),
            candidate_on_ready_call: 5,
        });

        let registry_dir = tempfile::tempdir().unwrap();
        let config = make_explore_config(true, vec![workspace.clone()]);
        let mut strand = ExploreStrand::new(
            config,
            PathBuf::from("/home/test"),
            crate::registry::Registry::new(registry_dir.path()),
            Telemetry::new("adaptive-backoff-test".to_string()),
            "adaptive-backoff-test".to_string(),
        );
        strand.store_factory = factory;
        // Pin the de-herding jitter to zero: the exact cycle counts below
        // hold only for the unjittered ramp.
        strand.scan_backoff =
            std::sync::Mutex::new(ExploreScanBackoff::new(1, 8).with_jitter_source(Box::new(|| 0)));

        let store = DummyStore;
        let mut evaluate_calls = 0;
        while ready_calls.load(std::sync::atomic::Ordering::SeqCst) < 4 {
            assert!(matches!(
                strand.evaluate(&store, &HashSet::new()).await,
                StrandResult::NoWork
            ));
            evaluate_calls += 1;
        }

        // Empty scans happen on selection cycles 1, 3, 7, and 15: intervals
        // 1, 2, 4, and 8. The capped interval prevents further scan growth.
        assert_eq!(ready_calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(evaluate_calls, 15);

        let mut candidate_found = false;
        while ready_calls.load(std::sync::atomic::Ordering::SeqCst) < 5 {
            candidate_found = matches!(
                strand.evaluate(&store, &HashSet::new()).await,
                StrandResult::BeadFound(_)
            );
            evaluate_calls += 1;
        }
        assert!(candidate_found);
        assert_eq!(evaluate_calls, 23);
        assert_eq!(ready_calls.load(std::sync::atomic::Ordering::SeqCst), 5);

        // A candidate resets the cadence immediately: the next Explore call
        // scans rather than honoring the previous eight-cycle interval.
        assert!(matches!(
            strand.evaluate(&store, &HashSet::new()).await,
            StrandResult::NoWork
        ));
        assert_eq!(
            ready_calls.load(std::sync::atomic::Ordering::SeqCst),
            6,
            "the first post-candidate call must perform a scan"
        );

        // The empty scan after the reset starts a fresh two-cycle interval.
        assert!(matches!(
            strand.evaluate(&store, &HashSet::new()).await,
            StrandResult::NoWork
        ));
        assert_eq!(
            ready_calls.load(std::sync::atomic::Ordering::SeqCst),
            6,
            "the fresh backoff should skip the immediately following cycle"
        );
    }

    /// Test that Explore skips the home workspace.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn skips_home_workspace() {
        let home = PathBuf::from("/home/test/project");
        let strand = make_test_explore_strand(true, vec![home.clone()], home);
        let store = DummyStore;
        let result = strand.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
    }

    /// Test that Explore skips workspaces without .beads/ directory.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn skips_workspace_without_beads_dir() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().to_path_buf();
        // No .beads/ directory created.
        let strand =
            make_test_explore_strand(true, vec![workspace], PathBuf::from("/some/other/home"));
        let store = DummyStore;
        let result = strand.evaluate(&store, &HashSet::new()).await;
        assert!(matches!(result, StrandResult::NoWork));
    }

    #[test]
    fn has_beads_dir_detects_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!ExploreStrand::has_beads_dir(dir.path()));

        std::fs::create_dir(dir.path().join(".beads")).unwrap();
        assert!(ExploreStrand::has_beads_dir(dir.path()));
    }

    #[test]
    fn workspace_list_is_static() {
        let workspaces = vec![
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            PathBuf::from("/c"),
        ];
        let strand = make_test_explore_strand(true, workspaces.clone(), PathBuf::from("/home"));
        assert_eq!(*strand.workspaces.lock().unwrap(), workspaces);
    }

    #[test]
    fn home_workspace_is_captured() {
        let home = PathBuf::from("/my/home/workspace");
        let strand = make_test_explore_strand(true, vec![], home.clone());
        assert_eq!(strand.home_workspace, home);
    }

    /// Tests nonexistent workspace path handling.
    ///
    /// This test was previously quarantined due to spawn_blocking deadlock when using
    /// #[tokio::test] with the default current-thread runtime. The test creates a real
    /// Registry instance that performs blocking file I/O via spawn_blocking, which can
    /// exhaust the limited blocking thread pool. This test now uses an explicit multi-threaded
    /// runtime with 512 blocking threads to prevent deadlock.
    #[test]
    fn nonexistent_workspace_path_returns_no_work() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let strand = make_test_explore_strand(
                true,
                vec![PathBuf::from("/nonexistent/path/that/does/not/exist")],
                PathBuf::from("/home/test"),
            );
            let store = DummyStore;
            let result = strand.evaluate(&store, &HashSet::new()).await;
            assert!(matches!(result, StrandResult::NoWork));

            // An unreadable inventory is quarantined without preventing a
            // healthy workspace from contributing candidates, then rejoins
            // after the store becomes readable again.
            let inventory_root = tempfile::tempdir().unwrap();
            let bad_workspace = inventory_root.path().join("bad-inventory");
            let healthy_workspace = inventory_root.path().join("healthy-workspace");
            for workspace in [&bad_workspace, &healthy_workspace] {
                fs::create_dir_all(workspace.join(".beads")).unwrap();
                fs::create_dir(workspace.join(".git")).unwrap();
            }

            let repaired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let factory = Arc::new(InventoryHealthFactory {
                bad_workspace: bad_workspace.clone(),
                healthy_workspace: healthy_workspace.clone(),
                repaired: repaired.clone(),
            });
            let registry_dir = tempfile::tempdir().unwrap();
            let inventory_strand = ExploreStrand::new_with_store_factory(
                vec![bad_workspace.clone(), healthy_workspace.clone()],
                inventory_root.path().join("home"),
                Registry::new(registry_dir.path()),
                Telemetry::new("workspace-health-test".to_string()),
                "workspace-health-test".to_string(),
                factory,
                300,
            );

            let first = inventory_strand
                .evaluate(&DummyStore, &HashSet::new())
                .await;
            let StrandResult::BeadFound(candidates) = first else {
                panic!("healthy workspace should remain scannable: {first:?}");
            };
            assert!(candidates
                .iter()
                .all(|candidate| candidate.workspace == healthy_workspace));
            {
                let quarantine = inventory_strand.quarantine_registry.lock().unwrap();
                assert!(quarantine.is_quarantined(&bad_workspace));
                assert_eq!(
                    quarantine
                        .reason(&bad_workspace)
                        .map(|reason| reason.slug()),
                    Some("schema_incompatible")
                );
            }

            // Re-discovery and pinned validation are only structural. They
            // must not clear a quarantine raised by a failed backend
            // inventory query; otherwise each scan repeats the same issue as
            // a first failure instead of following the reminder interval.
            let schema_reason = inventory_strand
                .quarantine_registry
                .lock()
                .unwrap()
                .reason(&bad_workspace)
                .cloned()
                .expect("failed inventory retains its quarantine reason");
            inventory_strand.apply_workspace_health();
            assert_eq!(
                inventory_strand
                    .quarantine_registry
                    .lock()
                    .unwrap()
                    .consecutive_failures(&bad_workspace),
                1,
                "pinned structural validation must preserve the backend failure"
            );
            inventory_strand
                .filter_healthy_workspaces(&[bad_workspace.clone(), healthy_workspace.clone()]);
            assert_eq!(
                inventory_strand
                    .quarantine_registry
                    .lock()
                    .unwrap()
                    .consecutive_failures(&bad_workspace),
                1,
                "auto-discovery structural validation must preserve the backend failure"
            );
            inventory_strand.record_workspace_failure(&bad_workspace, schema_reason);
            assert_eq!(
                inventory_strand
                    .quarantine_registry
                    .lock()
                    .unwrap()
                    .consecutive_failures(&bad_workspace),
                2,
                "a repeated failed inventory advances the existing quarantine"
            );

            repaired.store(true, std::sync::atomic::Ordering::SeqCst);
            let second = inventory_strand
                .evaluate(&DummyStore, &HashSet::new())
                .await;
            let StrandResult::BeadFound(candidates) = second else {
                panic!("repaired workspace should rejoin Explore: {second:?}");
            };
            assert!(candidates
                .iter()
                .any(|candidate| candidate.workspace == bad_workspace));
            assert!(!inventory_strand
                .quarantine_registry
                .lock()
                .unwrap()
                .is_quarantined(&bad_workspace));
        });
    }

    #[test]
    fn default_config_is_enabled_with_empty_workspaces() {
        let config = ExploreConfig::default();
        assert!(config.enabled);
        assert!(config.workspaces.is_empty());
    }

    #[test]
    fn discover_workspaces_finds_dirs_with_beads_subdir() {
        let root = tempfile::tempdir().unwrap();

        // Create some directories, only some with .beads/
        let ws1 = root.path().join("workspace1");
        let ws2 = root.path().join("workspace2");
        let ws3 = root.path().join("workspace3");
        let not_a_ws = root.path().join("not-a-workspace");

        fs::create_dir(&ws1).unwrap();
        fs::create_dir(&ws2).unwrap();
        fs::create_dir(&ws3).unwrap();
        fs::create_dir(&not_a_ws).unwrap();

        // Only ws1 and ws3 have .beads/
        fs::create_dir(ws1.join(".beads")).unwrap();
        fs::create_dir(ws3.join(".beads")).unwrap();

        let discovered = ExploreStrand::discover_workspaces(root.path());

        // Should find ws1 and ws3, but not ws2 or not_a_ws
        assert_eq!(discovered.len(), 2);
        assert!(discovered.contains(&ws1));
        assert!(discovered.contains(&ws3));
        assert!(!discovered.contains(&ws2));
        assert!(!discovered.contains(&not_a_ws));
    }

    #[test]
    fn discover_workspaces_returns_empty_for_nonexistent_root() {
        let discovered = ExploreStrand::discover_workspaces(Path::new("/nonexistent/path/xyz"));
        assert!(discovered.is_empty());
    }

    /// Scan-root hygiene: auto-discovery must not descend into hidden
    /// directories, where `.beads/` markers are transient tooling output
    /// (session scratchpads, dependency checkouts, caches) rather than fleet
    /// workspaces. Regression guard for the 2026-09 starvation burn-in, where
    /// ~1,800 such directories per hour were quarantined fleet-wide with zero
    /// operator-actionable entries among them.
    #[test]
    fn discover_workspaces_skips_hidden_directories() {
        let root = tempfile::tempdir().unwrap();

        // Real workspaces: top-level and nested inside a visible tree.
        let visible_ws = root.path().join("NEEDLE-like-repo");
        let nested_ws = root.path().join("team").join("nested-repo");
        fs::create_dir_all(visible_ws.join(".beads")).unwrap();
        fs::create_dir_all(nested_ws.join(".beads")).unwrap();

        // Garbage shapes observed in the burn-in telemetry, each with a
        // `.beads/` marker that used to be discovered and then quarantined.
        let session_scratchpad = root
            .path()
            .join(".tmp")
            .join("claude-1000")
            .join("abc123")
            .join("scratchpad")
            .join("session-work");
        let cargo_checkout = root
            .path()
            .join(".cargo")
            .join("git")
            .join("checkouts")
            .join("some-crate-1234")
            .join("dep-repo");
        let cache_extraction = root.path().join(".cache").join("needle-extraction");
        let needle_artifact = root.path().join(".needle").join("state-artifact");
        for garbage in [
            &session_scratchpad,
            &cargo_checkout,
            &cache_extraction,
            &needle_artifact,
        ] {
            fs::create_dir_all(garbage.join(".beads")).unwrap();
        }

        let discovered = ExploreStrand::discover_workspaces(root.path());

        assert!(discovered.contains(&visible_ws), "visible workspace found");
        assert!(
            discovered.contains(&nested_ws),
            "workspace nested in a visible tree found"
        );
        assert_eq!(
            discovered.len(),
            2,
            "no hidden-directory path may be discovered: {discovered:?}"
        );
    }

    /// The discovery snapshot must ignore hidden roots: churn inside them
    /// (new session scratchpads alone touch `.tmp` many times per hour) must
    /// not wake Explore for a re-discovery that can never find anything,
    /// while a new visible top-level directory still does.
    #[test]
    fn discovery_snapshot_ignores_hidden_roots() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("visible-ws").join(".beads")).unwrap();
        fs::create_dir_all(root.path().join(".tmp").join("claude-1000")).unwrap();

        let before = ExploreStrand::capture_workspace_discovery_snapshot(root.path())
            .expect("snapshot over a readable root");

        // Scratchpad churn under the hidden root: new nested directories
        // (with their own `.beads/` markers) plus a new direct child of
        // `.tmp`, which bumps the hidden root's own mtime.
        fs::create_dir_all(
            root.path()
                .join(".tmp")
                .join("claude-1000")
                .join("scratchpad-42")
                .join(".beads"),
        )
        .unwrap();
        fs::create_dir(root.path().join(".tmp").join("agent-77")).unwrap();

        let after_churn = ExploreStrand::capture_workspace_discovery_snapshot(root.path())
            .expect("snapshot over a readable root");
        assert_eq!(
            before, after_churn,
            "hidden-root churn must not change the discovery surface"
        );

        // A new visible top-level workspace still wakes re-discovery.
        fs::create_dir_all(root.path().join("new-visible-ws").join(".beads")).unwrap();
        let after_new_ws = ExploreStrand::capture_workspace_discovery_snapshot(root.path())
            .expect("snapshot over a readable root");
        assert_ne!(
            after_churn, after_new_ws,
            "a new visible workspace must change the discovery surface"
        );
    }

    #[test]
    fn empty_workspaces_config_triggers_discovery() {
        let root = tempfile::tempdir().unwrap();

        // Create a workspace with .beads/
        let ws1 = root.path().join("workspace1");
        fs::create_dir(&ws1).unwrap();
        fs::create_dir(ws1.join(".beads")).unwrap();
        fs::create_dir(ws1.join(".git")).unwrap();
        let missing_store = root.path().join("missing-store");
        fs::create_dir(&missing_store).unwrap();

        // Empty workspaces list with a valid root should trigger discovery
        let config = make_explore_config_with_root(true, vec![], root.path().to_path_buf());
        let home = PathBuf::from("/some/other/home");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());
        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // The discovered workspace should be in the list
        assert_eq!(strand.workspaces.lock().unwrap().len(), 1);
        assert!(strand.workspaces.lock().unwrap().contains(&ws1));
        assert!(!strand.workspaces.lock().unwrap().contains(&missing_store));
    }

    #[test]
    fn explicit_workspaces_list_skips_discovery() {
        let root = tempfile::tempdir().unwrap();
        let explicit_workspaces = ["workspace1", "workspace2"]
            .into_iter()
            .map(|name| {
                let workspace = root.path().join(name);
                fs::create_dir_all(workspace.join(".beads")).unwrap();
                fs::create_dir(workspace.join(".git")).unwrap();
                workspace
            })
            .collect::<Vec<_>>();

        let config = make_explore_config(true, explicit_workspaces.clone());
        let home = PathBuf::from("/some/other/home");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());
        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // Should use the explicit list, not discovery
        assert_eq!(*strand.workspaces.lock().unwrap(), explicit_workspaces);
    }

    // ── Rotation Tests ─────────────────────────────────────────────────────────────

    #[test]
    fn rotation_start_index_is_deterministic_for_same_qualified_id() {
        let workspaces = vec![
            PathBuf::from("/ws1"),
            PathBuf::from("/ws2"),
            PathBuf::from("/ws3"),
            PathBuf::from("/ws4"),
        ];

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand1 = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry.clone(),
            telemetry.clone(),
            "worker-alpha".to_string(),
        );

        let strand2 = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry,
            telemetry,
            "worker-alpha".to_string(),
        );

        // Same qualified_id should produce same start index
        assert_eq!(strand1.compute_start_index(), strand2.compute_start_index());
    }

    #[test]
    fn rotation_start_index_differs_for_different_qualified_ids() {
        let workspaces = vec![
            PathBuf::from("/ws1"),
            PathBuf::from("/ws2"),
            PathBuf::from("/ws3"),
            PathBuf::from("/ws4"),
        ];

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry1 = Telemetry::new("test-worker-1".to_string());
        let telemetry2 = Telemetry::new("test-worker-2".to_string());

        let strand1 = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry.clone(),
            telemetry1,
            "worker-alpha".to_string(),
        );

        let strand2 = ExploreStrand::new_for_test(
            workspaces,
            PathBuf::from("/home"),
            registry,
            telemetry2,
            "worker-bravo".to_string(),
        );

        // Different qualified_ids should (very likely) produce different start indices
        // Note: This is probabilistic - collisions are possible but unlikely
        let start1 = strand1.compute_start_index();
        let start2 = strand2.compute_start_index();

        // With 4 workspaces and good hash distribution, collisions are rare
        // If this test fails due to hash collision, it's a valid (but unlikely) result
        if start1 == start2 {
            println!(
                "WARN: Hash collision detected - both 'worker-alpha' and 'worker-bravo' produced start index {}", start1
            );
        }
    }

    #[test]
    fn rotated_workspace_order_covers_all_workspaces() {
        let workspaces = vec![
            PathBuf::from("/ws1"),
            PathBuf::from("/ws2"),
            PathBuf::from("/ws3"),
        ];

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry,
            telemetry,
            "any-worker".to_string(),
        );

        let rotated = strand.rotated_workspace_order();

        // Should have all workspaces
        assert_eq!(rotated.len(), workspaces.len());

        // Should contain each workspace exactly once
        for ws in &workspaces {
            assert_eq!(rotated.iter().filter(|&x| x == ws).count(), 1);
        }
    }

    #[test]
    fn rotation_starts_at_computed_index() {
        let workspaces = vec![
            PathBuf::from("/ws0"),
            PathBuf::from("/ws1"),
            PathBuf::from("/ws2"),
            PathBuf::from("/ws3"),
            PathBuf::from("/ws4"),
        ];

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        // Create a strand with a known qualified_id
        let strand = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry,
            telemetry,
            "test-worker".to_string(),
        );

        let rotated = strand.rotated_workspace_order();
        let start_index = strand.compute_start_index();

        // First element in rotated order should be workspace at start_index
        assert_eq!(rotated[0], workspaces[start_index]);

        // Elements should be in rotated order: [start..end, 0..start]
        let expected: Vec<PathBuf> = workspaces[start_index..]
            .iter()
            .chain(workspaces[..start_index].iter())
            .cloned()
            .collect();
        assert_eq!(rotated, expected);
    }

    #[test]
    fn two_workers_with_different_ids_have_different_rotations() {
        let workspaces = vec![
            PathBuf::from("/ws0"),
            PathBuf::from("/ws1"),
            PathBuf::from("/ws2"),
            PathBuf::from("/ws3"),
        ];

        let temp_dir = tempfile::tempdir().unwrap();
        let registry1 = crate::registry::Registry::new(temp_dir.path());
        let registry2 = crate::registry::Registry::new(temp_dir.path());
        let telemetry1 = Telemetry::new("test-worker-1".to_string());
        let telemetry2 = Telemetry::new("test-worker-2".to_string());

        let strand1 = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry1,
            telemetry1,
            "worker-alpha".to_string(),
        );

        let strand2 = ExploreStrand::new_for_test(
            workspaces,
            PathBuf::from("/home"),
            registry2,
            telemetry2,
            "worker-bravo".to_string(),
        );

        let rotated1 = strand1.rotated_workspace_order();
        let rotated2 = strand2.rotated_workspace_order();

        // Rotations should likely be different (de-herding effect)
        // Note: Hash collisions can produce same rotation, but are unlikely
        let start1 = strand1.compute_start_index();
        let start2 = strand2.compute_start_index();

        // Verify both cover all workspaces
        assert_eq!(rotated1.len(), 4);
        assert_eq!(rotated2.len(), 4);

        // Verify rotations differ (unless hash collision)
        if start1 != start2 {
            assert_ne!(
                rotated1, rotated2,
                "rotations should differ for different workers"
            );

            // Verify they start at different positions
            assert_ne!(rotated1[0], rotated2[0]);
        } else {
            println!(
                "WARN: Hash collision - both workers start at index {}",
                start1
            );
        }
    }

    #[test]
    fn rotation_with_single_workspace_returns_same_order() {
        let workspaces = vec![PathBuf::from("/only-workspace")];

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry,
            telemetry,
            "any-worker".to_string(),
        );

        let rotated = strand.rotated_workspace_order();

        // Should return the same single workspace
        assert_eq!(rotated, workspaces);
    }

    #[test]
    fn rotation_with_empty_workspaces_returns_empty() {
        let workspaces = vec![];

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new_for_test(
            workspaces.clone(),
            PathBuf::from("/home"),
            registry,
            telemetry,
            "any-worker".to_string(),
        );

        let rotated = strand.rotated_workspace_order();

        // Should return empty
        assert_eq!(rotated.len(), 0);
        assert_eq!(strand.compute_start_index(), 0);
    }

    /// `worker_scan_order` is the production scan order: a rotation of the
    /// already-ranked list, never a re-rank, filter, or drop, and stable for
    /// a given worker identity.
    #[test]
    fn worker_scan_order_is_a_rotation_preserving_every_workspace() {
        let ranked: Vec<PathBuf> = (0..6)
            .map(|i| PathBuf::from(format!("/ranked-ws{}", i)))
            .collect();

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());
        let strand = ExploreStrand::new_for_test(
            ranked.clone(),
            PathBuf::from("/home"),
            registry,
            telemetry,
            "worker-alpha".to_string(),
        );

        let order = strand.worker_scan_order(ranked.clone());

        // Same length, same members: rotated, not filtered or re-ranked.
        assert_eq!(order.len(), ranked.len());
        for ws in &ranked {
            assert_eq!(order.iter().filter(|&x| x == ws).count(), 1);
        }

        // Deterministic for a stable worker identity.
        assert_eq!(order, strand.worker_scan_order(ranked.clone()));

        // It must be a rotation of the ranked input: the ranked list with a
        // leading slice moved to the back.
        let rotations: Vec<Vec<PathBuf>> = (0..ranked.len())
            .map(|offset| {
                let mut rotated = ranked.clone();
                rotated.rotate_left(offset);
                rotated
            })
            .collect();
        assert!(
            rotations.contains(&order),
            "scan order {order:?} must be a rotation of the ranked list {ranked:?}"
        );
    }

    /// Distinct worker identities must not all land on the same first target,
    /// or concurrent workers would herd on one workspace's store.
    #[test]
    fn worker_scan_order_de_herds_worker_identities() {
        let ranked: Vec<PathBuf> = (0..4)
            .map(|i| PathBuf::from(format!("/ranked-ws{}", i)))
            .collect();

        let temp_dir = tempfile::tempdir().unwrap();
        let distinct: HashSet<Vec<PathBuf>> = (0..16)
            .map(|worker| {
                let registry = crate::registry::Registry::new(temp_dir.path());
                let telemetry = Telemetry::new(format!("worker-{worker}"));
                let strand = ExploreStrand::new_for_test(
                    ranked.clone(),
                    PathBuf::from("/home"),
                    registry,
                    telemetry,
                    format!("worker-{worker}"),
                );
                strand.worker_scan_order(ranked.clone())
            })
            .collect();

        assert!(
            distinct.len() > 1,
            "16 worker identities collapsed to one scan order; rotation is not de-herding"
        );
    }

    /// Fewer than two workspaces have nothing to rotate: the list passes
    /// through untouched so a lone workspace stays reachable.
    #[test]
    fn worker_scan_order_short_lists_are_unchanged() {
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());
        let strand = ExploreStrand::new_for_test(
            Vec::new(),
            PathBuf::from("/home"),
            registry,
            telemetry,
            "worker-alpha".to_string(),
        );

        assert_eq!(strand.worker_scan_order(Vec::new()), Vec::<PathBuf>::new());

        let single = vec![PathBuf::from("/only-ws")];
        assert_eq!(strand.worker_scan_order(single.clone()), single);
    }

    #[test]
    fn rotation_hash_distribution_is_reasonable() {
        // Test that rotation distributes workers across different start indices
        let workspaces: Vec<PathBuf> = (0..10)
            .map(|i| PathBuf::from(format!("/ws{}", i)))
            .collect();

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());

        let mut start_counts = [0usize; 10];

        // Test 50 different worker IDs
        for i in 0..50 {
            let telemetry = Telemetry::new(format!("test-worker-{}", i));
            let strand = ExploreStrand::new_for_test(
                workspaces.clone(),
                PathBuf::from("/home"),
                registry.clone(),
                telemetry,
                format!("worker-{}", i),
            );

            let start = strand.compute_start_index();
            start_counts[start] += 1;
        }

        // With 10 workspaces and 50 workers, expect roughly 5 workers per start index
        // Allow some variance (2-8 workers per start index is acceptable)
        let min = *start_counts.iter().min().unwrap();
        let max = *start_counts.iter().max().unwrap();

        assert!(
            min >= 2,
            "distribution too skewed: minimum count is {} (expected >= 2)",
            min
        );
        assert!(
            max <= 8,
            "distribution too skewed: maximum count is {} (expected <= 8)",
            max
        );

        // Verify total is 50
        assert_eq!(start_counts.iter().sum::<usize>(), 50);
    }

    // ── Deadlock Scenario Tests ────────────────────────────────────────────────────

    /// Unit test for multi-workspace deadlock with excluded first workspace.
    ///
    /// DEADLOCK SCENARIO (from bf-1d64q):
    /// - Workspace 1 has candidates but all are excluded (blocked/deferred/human labels)
    /// - Workspace 2 has valid unassigned candidates
    /// - EXPECTED: Strand advances past workspace 1 to workspace 2 and returns candidates
    /// - BUG: Strand returns NoWork prematurely, never checking workspace 2
    ///
    /// This test uses fixture-based mock stores to simulate the scenario and proves
    /// the bug exists by failing on the current implementation.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn test_deadlock_multi_workspace_with_excluded_first_workspace() {
        let temp_root = tempfile::tempdir().unwrap();
        let workspace1 = temp_root.path().join("workspace1");
        let workspace2 = temp_root.path().join("workspace2");
        let home = PathBuf::from("/home/test");

        // Create .beads/ directories so has_beads_dir() returns true
        fs::create_dir_all(&workspace1).unwrap();
        fs::create_dir_all(&workspace2).unwrap();
        fs::create_dir(workspace1.join(".beads")).unwrap();
        fs::create_dir(workspace2.join(".beads")).unwrap();

        // Create a mock store factory that returns different states per workspace
        let mock_factory = Arc::new(ExcludedFirstMockFactory::new(
            workspace1.clone(),
            workspace2.clone(),
        ));

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new_with_store_factory(
            vec![workspace1.clone(), workspace2.clone()],
            home,
            registry,
            telemetry,
            "test-worker".to_string(),
            mock_factory,
            300,
        );

        let store = DummyStore;
        let result = strand.evaluate(&store, &HashSet::new()).await;

        // Verify that workspace 2's candidate was returned
        match result {
            StrandResult::BeadFound(candidates) => {
                assert_eq!(
                    candidates.len(),
                    1,
                    "should find 1 candidate from workspace 2"
                );
                assert_eq!(candidates[0].id, BeadId::from("ws2-valid-bead".to_string()));
                assert_eq!(candidates[0].workspace, workspace2);
                assert!(
                    candidates[0].assignee.is_none(),
                    "candidate should be unassigned"
                );
                assert!(
                    !candidates[0]
                        .labels
                        .iter()
                        .any(|l| l == "blocked" || l == "deferred" || l == "human"),
                    "candidate should not have excluded labels"
                );
            }
            StrandResult::NoWork => {
                panic!(
                    "deadlock bug reproduced: strand returned NoWork instead of finding workspace 2's candidate.\n\
                     This proves the strand is not advancing past workspace 1 even though all its candidates are excluded."
                );
            }
            StrandResult::WorkCreated => {
                panic!("unexpected WorkCreated result");
            }
            StrandResult::WorkPerformed { .. } => {
                panic!("unexpected WorkPerformed result");
            }
            StrandResult::Error(e) => {
                panic!("unexpected Error result: {:?}", e);
            }
            StrandResult::Split(_, _) => {
                panic!("unexpected Split result");
            }
            StrandResult::Skipped { .. } => {
                panic!("unexpected Skipped result");
            }
            StrandResult::FoundButExcluded => {
                panic!("unexpected FoundButExcluded result");
            }
        }
    }

    /// Mock factory returning a valid, claimable candidate for BOTH workspaces,
    /// used to prove explore aggregates across all workspaces.
    struct BothValidMockFactory {
        workspace1: PathBuf,
        workspace2: PathBuf,
    }

    #[async_trait::async_trait]
    impl StoreFactory for BothValidMockFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            if workspace == self.workspace1 || workspace == self.workspace2 {
                Ok(Arc::new(ValidBeadStore::new(workspace.to_path_buf())))
            } else {
                Err(anyhow::anyhow!(
                    "unexpected workspace: {}",
                    workspace.display()
                ))
            }
        }
    }

    /// Regression for bf-4df1e / bf-47bfm: when several workspaces each have a
    /// claimable candidate, explore must return candidates from ALL of them in a
    /// single cycle (aggregate) rather than returning on the first non-empty
    /// workspace. Previously a first-match return let a race-lost/excluded early
    /// bead (caught by the outer waterfall but not by explore's own filter) stall
    /// the whole fleet, since the remaining workspaces were never scanned.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn aggregates_candidates_across_all_workspaces() {
        let temp_root = tempfile::tempdir().unwrap();
        let workspace1 = temp_root.path().join("workspace1");
        let workspace2 = temp_root.path().join("workspace2");
        let home = PathBuf::from("/home/test");

        fs::create_dir_all(&workspace1).unwrap();
        fs::create_dir_all(&workspace2).unwrap();
        fs::create_dir(workspace1.join(".beads")).unwrap();
        fs::create_dir(workspace2.join(".beads")).unwrap();

        let factory = Arc::new(BothValidMockFactory {
            workspace1: workspace1.clone(),
            workspace2: workspace2.clone(),
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new_with_store_factory(
            vec![workspace1.clone(), workspace2.clone()],
            home,
            registry,
            telemetry,
            "test-worker".to_string(),
            factory,
            300,
        );

        let store = DummyStore;
        let StrandResult::BeadFound(candidates) = strand.evaluate(&store, &HashSet::new()).await
        else {
            panic!("expected BeadFound with aggregated candidates from both workspaces");
        };

        assert_eq!(
            candidates.len(),
            2,
            "explore must aggregate the candidate from BOTH workspaces, not stop at the first"
        );
        let scanned: HashSet<PathBuf> = candidates.iter().map(|b| b.workspace.clone()).collect();
        assert!(
            scanned.contains(&workspace1) && scanned.contains(&workspace2),
            "aggregated candidates should include both workspace1 and workspace2, got {:?}",
            scanned
        );
    }

    /// Unit test proving the explore strand deadlock scenario.
    ///
    /// DEADLOCK SCENARIO (from bf-1d64q):
    /// 1. Workspace 1 has candidates but all are assigned or excluded
    /// 2. Workspace 2 has valid unassigned candidates
    /// 3. EXPECTED: Strand advances past workspace 1 to workspace 2
    /// 4. BUG: Strand returns NoWork prematurely, never checking workspace 2
    ///
    /// This test demonstrates the bug and proves the fix works. The test uses
    /// injected store factories to simulate the scenario where:
    /// - Workspace 1's store returns 2 candidates, but all have assignees (filtered out)
    /// - Workspace 2's store returns 1 valid unassigned candidate
    ///
    /// The test verifies that workspace 2's candidates ARE returned, proving
    /// that the strand advances past workspace 1 after filtering out unclaimable
    /// candidates.
    ///
    /// This test was previously quarantined due to spawn_blocking deadlock when using
    /// #[tokio::test] with the default current-thread runtime. The test creates a real
    /// Registry instance that performs blocking file I/O via spawn_blocking, which can
    /// exhaust the limited blocking thread pool. This test now uses an explicit multi-threaded
    /// runtime with 512 blocking threads to prevent deadlock.
    #[test]
    fn deadlock_scenario_assigned_beads_allow_advancement() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();
            let workspace1 = temp_root.path().join("workspace1");
            let workspace2 = temp_root.path().join("workspace2");
            let home = PathBuf::from("/home/test");

            // Create .beads/ directories so has_beads_dir() returns true
            fs::create_dir_all(&workspace1).unwrap();
            fs::create_dir_all(&workspace2).unwrap();
            fs::create_dir(workspace1.join(".beads")).unwrap();
            fs::create_dir(workspace2.join(".beads")).unwrap();

            // Create a mock store factory
            let mock_factory = Arc::new(DeadlockMockStoreFactory::new(
                workspace1.clone(),
                workspace2.clone(),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());

            let strand = ExploreStrand::new_with_store_factory(
                vec![workspace1.clone(), workspace2.clone()],
                home,
                registry,
                telemetry,
                "test-worker".to_string(),
                mock_factory.clone(),
                300,
            );

            let store = DummyStore;
            let result = strand.evaluate(&store, &HashSet::new()).await;

            // Verify that both workspaces were queried
            let call_count = mock_factory.call_count();
            assert!(
                call_count >= 2,
                "both workspaces should be queried (at minimum), got: {}",
                call_count
            );

            // Verify that workspace 2's candidate was returned
            match result {
                StrandResult::BeadFound(candidates) => {
                    assert_eq!(
                        candidates.len(),
                        1,
                        "should find 1 candidate from workspace 2"
                    );
                    assert_eq!(candidates[0].id, BeadId::from("ws2-valid-bead".to_string()));
                    assert_eq!(candidates[0].workspace, workspace2);
                    assert!(
                        candidates[0].assignee.is_none(),
                        "candidate should be unassigned"
                    );
                }
                StrandResult::NoWork => {
                    panic!("deadlock bug reproduced: strand returned NoWork instead of finding workspace 2's candidate");
                }
                StrandResult::WorkCreated => {
                    panic!("unexpected WorkCreated result");
                }
                StrandResult::WorkPerformed { .. } => {
                    panic!("unexpected WorkPerformed result");
                }
                StrandResult::Error(e) => {
                    panic!("unexpected Error result: {:?}", e);
                }
                StrandResult::Split(_, _) => {
                    panic!("unexpected Split result");
                }
                StrandResult::Skipped { .. } => {
                    panic!("unexpected Skipped result");
                }
                StrandResult::FoundButExcluded => {
                    panic!("unexpected FoundButExcluded result");
                }
            }
        });
    }

    /// Unit test for when workspace 1 has only excluded beads (blocked label).
    ///
    /// This proves that the strand advances when candidates are excluded by
    /// the Filters (deferred/human/blocked labels), not just when assigned.
    ///
    /// This test was previously quarantined due to spawn_blocking deadlock when using
    /// #[tokio::test] with the default current-thread runtime. The test creates a real
    /// Registry instance that performs blocking file I/O via spawn_blocking, which can
    /// exhaust the limited blocking thread pool. This test now uses an explicit multi-threaded
    /// runtime with 512 blocking threads to prevent deadlock.
    #[test]
    fn deadlock_scenario_excluded_beads_allow_advancement() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();
            let workspace1 = temp_root.path().join("workspace1");
            let workspace2 = temp_root.path().join("workspace2");
            let home = PathBuf::from("/home/test");

            // Create .beads/ directories so has_beads_dir() returns true
            fs::create_dir_all(&workspace1).unwrap();
            fs::create_dir_all(&workspace2).unwrap();
            fs::create_dir(workspace1.join(".beads")).unwrap();
            fs::create_dir(workspace2.join(".beads")).unwrap();

            // Create a mock store factory for excluded beads scenario
            let mock_factory = Arc::new(ExcludedBeadsMockFactory::new(
                workspace1.clone(),
                workspace2.clone(),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());

            let strand = ExploreStrand::new_with_store_factory(
                vec![workspace1.clone(), workspace2.clone()],
                home,
                registry,
                telemetry,
                "test-worker".to_string(),
                mock_factory.clone(),
                300,
            );

            let store = DummyStore;
            let result = strand.evaluate(&store, &HashSet::new()).await;

            // Verify that workspace 2's candidate was returned
            match result {
                StrandResult::BeadFound(candidates) => {
                    assert_eq!(
                        candidates.len(),
                        1,
                        "should find 1 candidate from workspace 2"
                    );
                    assert_eq!(candidates[0].id, BeadId::from("ws2-valid-bead".to_string()));
                    assert_eq!(candidates[0].workspace, workspace2);
                }
                StrandResult::NoWork => {
                    panic!("deadlock bug reproduced: strand returned NoWork even though workspace 2 has valid candidates");
                }
                StrandResult::WorkCreated => {
                    panic!("unexpected WorkCreated result");
                }
                StrandResult::WorkPerformed { .. } => {
                    panic!("unexpected WorkPerformed result");
                }
                StrandResult::Error(e) => {
                    panic!("unexpected Error result: {:?}", e);
                }
                StrandResult::Split(_, _) => {
                    panic!("unexpected Split result");
                }
                StrandResult::Skipped { .. } => {
                    panic!("unexpected Skipped result");
                }
                StrandResult::FoundButExcluded => {
                    panic!("unexpected FoundButExcluded result");
                }
            }
        });
    }

    /// Unit test for the excluded AND assigned edge case.
    ///
    /// This tests the specific edge case where beads are BOTH:
    /// 1. Assigned (assignee != None)
    /// 2. Excluded (have blocked/deferred/human labels)
    ///
    /// DEADLOCK SCENARIO:
    /// - Workspace 1: ready() returns beads that are BOTH assigned AND excluded
    /// - Workspace 2: ready() returns valid unassigned candidates
    /// - EXPECTED: Strand filters out doubly-unclaimable beads and advances to workspace 2
    /// - BUG: Strand returns NoWork prematurely, never checking workspace 2
    ///
    /// This is a critical edge case because:
    /// - The defensive filtering logic checks BOTH conditions (assignee_ok AND labels_ok)
    /// - A bead that fails EITHER condition should be filtered out
    /// - A bead that fails BOTH conditions should DEFINITELY be filtered out
    ///
    /// This test was previously quarantined due to spawn_blocking deadlock when using
    /// #[tokio::test] with the default current-thread runtime. The test creates a real
    /// Registry instance that performs blocking file I/O via spawn_blocking, which can
    /// exhaust the limited blocking thread pool. This test now uses an explicit multi-threaded
    /// runtime with 512 blocking threads to prevent deadlock.
    #[test]
    fn deadlock_scenario_excluded_and_assigned_beads_allow_advancement() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();
            let workspace1 = temp_root.path().join("workspace1");
            let workspace2 = temp_root.path().join("workspace2");
            let home = PathBuf::from("/home/test");

            // Create .beads/ directories so has_beads_dir() returns true
            fs::create_dir_all(&workspace1).unwrap();
            fs::create_dir_all(&workspace2).unwrap();
            fs::create_dir(workspace1.join(".beads")).unwrap();
            fs::create_dir(workspace2.join(".beads")).unwrap();

            // Create a mock store factory for excluded AND assigned beads scenario
            let mock_factory = Arc::new(ExcludedAndAssignedMockFactory::new(
                workspace1.clone(),
                workspace2.clone(),
            ));

            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());

            let strand = ExploreStrand::new_with_store_factory(
                vec![workspace1.clone(), workspace2.clone()],
                home,
                registry,
                telemetry,
                "test-worker".to_string(),
                mock_factory.clone(),
                300,
            );

            let store = DummyStore;
            let result = strand.evaluate(&store, &HashSet::new()).await;

            // Verify that both workspaces were queried
            let call_count = mock_factory.call_count();
            assert!(
                call_count >= 2,
                "both workspaces should be queried (at minimum), got: {}",
                call_count
            );

            // Verify that workspace 2's candidate was returned (proving advancement past workspace 1)
            match result {
                StrandResult::BeadFound(candidates) => {
                    assert_eq!(
                        candidates.len(),
                        1,
                        "should find 1 candidate from workspace 2"
                    );
                    assert_eq!(candidates[0].id, BeadId::from("ws2-valid-bead".to_string()));
                    assert_eq!(candidates[0].workspace, workspace2);
                    assert!(
                        candidates[0].assignee.is_none(),
                        "candidate should be unassigned"
                    );
                    assert!(
                        !candidates[0]
                            .labels
                            .iter()
                            .any(|l| l == "blocked" || l == "deferred" || l == "human"),
                        "candidate should not have excluded labels"
                    );
                }
                StrandResult::NoWork => {
                    panic!(
                            "deadlock bug reproduced: strand returned NoWork instead of finding workspace 2's candidate.\n\
                             This proves the strand is not advancing past workspace 1 even though all its candidates are BOTH excluded AND assigned."
                        );
                }
                StrandResult::WorkCreated => {
                    panic!("unexpected WorkCreated result");
                }
                StrandResult::WorkPerformed { .. } => {
                    panic!("unexpected WorkPerformed result");
                }
                StrandResult::Error(e) => {
                    panic!("unexpected Error result: {:?}", e);
                }
                StrandResult::Split(_, _) => {
                    panic!("unexpected Split result");
                }
                StrandResult::Skipped { .. } => {
                    panic!("unexpected Skipped result");
                }
                StrandResult::FoundButExcluded => {
                    panic!("unexpected FoundButExcluded result");
                }
            }
        });
    }

    // ── Mock Store Factories ─────────────────────────────────────────────────────

    /// Mock store factory for excluded-first-workspace deadlock scenario.
    ///
    /// Simulates the classic deadlock scenario:
    /// - Workspace 1: ready() returns candidates with excluded labels (blocked/deferred/human)
    /// - Workspace 2: ready() returns valid unassigned candidates
    ///
    /// The bug is that the strand checks workspace 1, finds no valid candidates after
    /// filtering, and returns NoWork without ever checking workspace 2.
    struct ExcludedFirstMockFactory {
        workspace1: PathBuf,
        workspace2: PathBuf,
    }

    impl ExcludedFirstMockFactory {
        fn new(workspace1: PathBuf, workspace2: PathBuf) -> Self {
            ExcludedFirstMockFactory {
                workspace1,
                workspace2,
            }
        }
    }

    #[async_trait::async_trait]
    impl StoreFactory for ExcludedFirstMockFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            if workspace == self.workspace1 {
                Ok(Arc::new(ExcludedCandidatesStore::new(
                    self.workspace1.clone(),
                )))
            } else if workspace == self.workspace2 {
                Ok(Arc::new(ValidBeadStore::new(self.workspace2.clone())))
            } else {
                Err(anyhow::anyhow!(
                    "unexpected workspace: {}",
                    workspace.display()
                ))
            }
        }
    }

    /// Mock store factory for the deadlock scenario.
    ///
    /// Simulates:
    /// - Workspace 1: ready() returns 2 beads, but all have assignees (filtered out)
    /// - Workspace 2: ready() returns 1 valid unassigned bead
    struct DeadlockMockStoreFactory {
        workspace1: PathBuf,
        workspace2: PathBuf,
        call_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl DeadlockMockStoreFactory {
        fn new(workspace1: PathBuf, workspace2: PathBuf) -> Self {
            DeadlockMockStoreFactory {
                workspace1,
                workspace2,
                call_count: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }

        fn call_count(&self) -> u32 {
            self.call_count.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl StoreFactory for DeadlockMockStoreFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            self.call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            if workspace == self.workspace1 {
                Ok(Arc::new(AssignedBeadsStore::new(self.workspace1.clone())))
            } else if workspace == self.workspace2 {
                Ok(Arc::new(ValidBeadStore::new(self.workspace2.clone())))
            } else {
                Err(anyhow::anyhow!(
                    "unexpected workspace: {}",
                    workspace.display()
                ))
            }
        }
    }

    /// Store factory for the workspace-health admission regression.
    ///
    /// The bad workspace opens successfully but fails its read-only inventory
    /// probe until `repaired` is set. This distinguishes schema/read failures
    /// from a factory that simply cannot construct a store.
    struct InventoryHealthFactory {
        bad_workspace: PathBuf,
        healthy_workspace: PathBuf,
        repaired: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl StoreFactory for InventoryHealthFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            if workspace == self.bad_workspace {
                if self.repaired.load(std::sync::atomic::Ordering::SeqCst) {
                    Ok(Arc::new(ValidBeadStore::new(workspace.to_path_buf())))
                } else {
                    Ok(Arc::new(ValidBeadStore::with_inventory_error(
                        workspace.to_path_buf(),
                        "file is not a database",
                    )))
                }
            } else if workspace == self.healthy_workspace {
                Ok(Arc::new(ValidBeadStore::new(workspace.to_path_buf())))
            } else {
                Err(anyhow::anyhow!(
                    "unexpected workspace: {}",
                    workspace.display()
                ))
            }
        }
    }

    /// Store factory for proving that one unavailable workspace does not stop
    /// Explore from scanning the remaining workspaces.
    struct UnavailableWorkspaceFactory {
        unavailable: PathBuf,
        healthy: PathBuf,
    }

    #[async_trait::async_trait]
    impl StoreFactory for UnavailableWorkspaceFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            if workspace == self.unavailable {
                anyhow::bail!("workspace is unavailable");
            }
            if workspace == self.healthy {
                return Ok(Arc::new(ValidBeadStore::new(self.healthy.clone())));
            }
            anyhow::bail!("unexpected workspace: {}", workspace.display());
        }
    }

    /// Mock store factory for excluded beads scenario.
    ///
    /// Simulates:
    /// - Workspace 1: ready() returns beads with "blocked" label (excluded by filters)
    /// - Workspace 2: ready() returns 1 valid unassigned bead
    struct ExcludedBeadsMockFactory {
        workspace1: PathBuf,
        workspace2: PathBuf,
        call_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl ExcludedBeadsMockFactory {
        fn new(workspace1: PathBuf, workspace2: PathBuf) -> Self {
            ExcludedBeadsMockFactory {
                workspace1,
                workspace2,
                call_count: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl StoreFactory for ExcludedBeadsMockFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            self.call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            if workspace == self.workspace1 {
                Ok(Arc::new(BlockedBeadsStore::new(self.workspace1.clone())))
            } else if workspace == self.workspace2 {
                Ok(Arc::new(ValidBeadStore::new(self.workspace2.clone())))
            } else {
                Err(anyhow::anyhow!(
                    "unexpected workspace: {}",
                    workspace.display()
                ))
            }
        }
    }

    /// Mock store factory for excluded AND assigned beads scenario.
    ///
    /// Simulates the critical edge case where beads are BOTH:
    /// 1. Assigned (assignee != None)
    /// 2. Excluded (have blocked/deferred/human labels)
    ///
    /// This tests that the defensive filtering correctly handles beads that fail
    /// BOTH filtering conditions (doubly-unclaimable).
    struct ExcludedAndAssignedMockFactory {
        workspace1: PathBuf,
        workspace2: PathBuf,
        call_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl ExcludedAndAssignedMockFactory {
        fn new(workspace1: PathBuf, workspace2: PathBuf) -> Self {
            ExcludedAndAssignedMockFactory {
                workspace1,
                workspace2,
                call_count: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }

        fn call_count(&self) -> u32 {
            self.call_count.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl StoreFactory for ExcludedAndAssignedMockFactory {
        async fn create_store(
            &self,
            workspace: &Path,
        ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
            self.call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            if workspace == self.workspace1 {
                Ok(Arc::new(ExcludedAndAssignedStore::new(
                    self.workspace1.clone(),
                )))
            } else if workspace == self.workspace2 {
                Ok(Arc::new(ValidBeadStore::new(self.workspace2.clone())))
            } else {
                Err(anyhow::anyhow!(
                    "unexpected workspace: {}",
                    workspace.display()
                ))
            }
        }
    }

    // ── Mock BeadStore Implementations ───────────────────────────────────────────

    /// Mock store that returns candidates with excluded labels.
    ///
    /// Simulates a workspace that has candidates but all are excluded by the filters
    /// (deferred, human, or blocked labels). After filtering, no valid candidates remain.
    struct ExcludedCandidatesStore {
        workspace: PathBuf,
    }

    impl ExcludedCandidatesStore {
        fn new(workspace: PathBuf) -> Self {
            ExcludedCandidatesStore { workspace }
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for ExcludedCandidatesStore {
        fn has_valid_store(&self) -> bool {
            true
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            // Return candidates with various excluded labels
            // These will be filtered out by the strand's Filters
            Ok(vec![
                Bead {
                    id: BeadId::from("ws1-blocked-bead".to_string()),
                    title: "Blocked Bead".to_string(),
                    body: None,
                    priority: 1,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: vec!["blocked".to_string()],
                    workspace: self.workspace.clone(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                },
                Bead {
                    id: BeadId::from("ws1-deferred-bead".to_string()),
                    title: "Deferred Bead".to_string(),
                    body: None,
                    priority: 2,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: vec!["deferred".to_string()],
                    workspace: self.workspace.clone(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                },
                Bead {
                    id: BeadId::from("ws1-human-bead".to_string()),
                    title: "Human Bead".to_string(),
                    body: None,
                    priority: 3,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: vec!["human".to_string()],
                    workspace: self.workspace.clone(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                },
            ])
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    /// Mock store whose only ready bead carries the pre-ADR-022 quarantine
    /// marking: a bare `deferred` beside a lapsed `quarantine-until` window.
    /// Removes are recorded so a test can assert exactly which labels the
    /// strand lifted.
    struct QuarantineMarkedStore {
        #[allow(dead_code)]
        workspace: PathBuf,
        bead: std::sync::Mutex<Bead>,
        removed: std::sync::Mutex<Vec<String>>,
    }

    impl QuarantineMarkedStore {
        fn new(workspace: PathBuf, id: &str, labels: Vec<&str>) -> Self {
            QuarantineMarkedStore {
                bead: std::sync::Mutex::new(Bead {
                    id: BeadId::from(id.to_string()),
                    title: "Quarantine-marked bead".to_string(),
                    body: None,
                    priority: 0,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: labels.into_iter().map(|s| s.to_string()).collect(),
                    workspace: workspace.clone(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                }),
                workspace,
                removed: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn removals(&self) -> Vec<String> {
            self.removed.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for QuarantineMarkedStore {
        fn has_valid_store(&self) -> bool {
            true
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            // The real store admits this bead via the marking-aware label
            // decision; the strand's own guard must admit it too.
            Ok(vec![self.bead.lock().unwrap().clone()])
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![self.bead.lock().unwrap().clone()])
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
        async fn labels(&self, _id: &BeadId) -> Result<Vec<String>> {
            Ok(self.bead.lock().unwrap().labels.clone())
        }
        async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
            Ok(())
        }
        async fn remove_label(&self, _id: &BeadId, label: &str) -> Result<()> {
            self.removed.lock().unwrap().push(label.to_string());
            self.bead.lock().unwrap().labels.retain(|l| l != label);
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
    }

    /// Factory handing every workspace the same quarantine-marked store.
    struct QuarantineMarkedFactory {
        workspace: PathBuf,
        store: Arc<QuarantineMarkedStore>,
    }

    #[async_trait::async_trait]
    impl StoreFactory for QuarantineMarkedFactory {
        async fn create_store(&self, workspace: &Path) -> Result<Arc<dyn BeadStore>> {
            if workspace == self.workspace {
                Ok(self.store.clone())
            } else {
                Err(anyhow::anyhow!(
                    "unexpected workspace: {}",
                    workspace.display()
                ))
            }
        }
    }

    /// Regression for needle-28efee3b: a remote store whose only ready bead
    /// carries the legacy quarantine marking — bare `deferred` beside a
    /// `quarantine-until` window that lapsed a day ago — must surface that
    /// bead as a candidate. The marking is lifted through the store, and the
    /// `failure-count` history survives the lift.
    #[test]
    fn expired_quarantine_marking_is_a_candidate_and_is_lifted() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();
            let workspace = temp_root.path().join("remote-workspace");
            let home = PathBuf::from("/home/test");

            fs::create_dir_all(workspace.join(".beads")).unwrap();

            let past = (Utc::now() - chrono::Duration::hours(24)).to_rfc3339();
            let store = Arc::new(QuarantineMarkedStore::new(
                workspace.clone(),
                "loom-expired-marked",
                vec!["deferred", "failure-count:1", &format!("quarantine-until:{past}")],
            ));
            let factory = Arc::new(QuarantineMarkedFactory {
                workspace: workspace.clone(),
                store: store.clone(),
            });

            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());

            let strand = ExploreStrand::new_with_store_factory(
                vec![workspace.clone()],
                home,
                registry,
                telemetry,
                "test-worker".to_string(),
                factory,
                300,
            );

            let store_bead_store = DummyStore;
            let result = strand.evaluate(&store_bead_store, &HashSet::new()).await;

            match result {
                StrandResult::BeadFound(candidates) => {
                    assert_eq!(candidates.len(), 1, "the expired marking must be a candidate");
                    let candidate = &candidates[0];
                    assert_eq!(candidate.id, BeadId::from("loom-expired-marked".to_string()));
                    assert_eq!(candidate.workspace, workspace);
                    assert!(
                        !candidate
                            .labels
                            .iter()
                            .any(|l| l == "deferred" || l.starts_with("quarantine-until:")),
                        "the returned snapshot must not carry the lifted marking: {:?}",
                        candidate.labels
                    );
                }
                StrandResult::NoWork => panic!(
                    "needle-28efee3b reproduced: an expired quarantine marking starved the only ready bead"
                ),
                other => panic!("unexpected strand result: {other:?}"),
            }

            let removals = store.removals();
            assert!(
                removals.contains(&"deferred".to_string()),
                "the bare deferred marker must be lifted: {removals:?}"
            );
            assert!(
                removals
                    .iter()
                    .any(|label| label.starts_with("quarantine-until:")),
                "the lapsed window must be lifted: {removals:?}"
            );
            assert!(
                !removals.contains(&"failure-count:1".to_string()),
                "the failure-count history must not be dropped when lifting: {removals:?}"
            );
        });
    }

    /// Mock store that returns only assigned beads.
    struct AssignedBeadsStore {
        workspace: PathBuf,
        query_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl AssignedBeadsStore {
        fn new(workspace: PathBuf) -> Self {
            AssignedBeadsStore {
                workspace,
                query_count: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for AssignedBeadsStore {
        fn has_valid_store(&self) -> bool {
            true
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            // For tests, always return assigned beads on first call to avoid
            // triggering the empty candidate path that leads to cleanup_orphaned_in_progress
            // which can deadlock in test environments with spawn_blocking.
            let count = self
                .query_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            if count == 0 {
                // First query: return assigned beads (filtered out by strand)
                Ok(vec![
                    Bead {
                        id: BeadId::from("ws1-assigned-bead-1".to_string()),
                        title: "Assigned Bead 1".to_string(),
                        body: None,
                        priority: 1,
                        status: BeadStatus::Open,
                        assignee: Some("other-worker-1".to_string()),
                        labels: vec![],
                        workspace: self.workspace.clone(),
                        dependencies: vec![],
                        dependents: vec![],
                        comments: vec![],
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    },
                    Bead {
                        id: BeadId::from("ws1-assigned-bead-2".to_string()),
                        title: "Assigned Bead 2".to_string(),
                        body: None,
                        priority: 1,
                        status: BeadStatus::Open,
                        assignee: Some("other-worker-2".to_string()),
                        labels: vec![],
                        workspace: self.workspace.clone(),
                        dependencies: vec![],
                        dependents: vec![],
                        comments: vec![],
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    },
                ])
            } else {
                // Re-query: return empty to continue test scenario
                Ok(vec![])
            }
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    /// Mock store that returns beads with "blocked" label (excluded by filters).
    struct BlockedBeadsStore {
        workspace: PathBuf,
        query_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl BlockedBeadsStore {
        fn new(workspace: PathBuf) -> Self {
            BlockedBeadsStore {
                workspace,
                query_count: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for BlockedBeadsStore {
        fn has_valid_store(&self) -> bool {
            true
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            let count = self
                .query_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            if count == 0 {
                // First query: return beads with "blocked" label (excluded by filters)
                Ok(vec![Bead {
                    id: BeadId::from("ws1-blocked-bead".to_string()),
                    title: "Blocked Bead".to_string(),
                    body: None,
                    priority: 1,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: vec!["blocked".to_string()],
                    workspace: self.workspace.clone(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                }])
            } else {
                // Re-query: still no valid beads
                Ok(vec![])
            }
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    /// Mock store that returns beads that are BOTH excluded AND assigned.
    ///
    /// This simulates the critical edge case where beads are doubly-unclaimable:
    /// 1. They have an assignee (assigned to another worker)
    /// 2. They have excluded labels (blocked/deferred/human)
    ///
    /// The defensive filtering should remove these beads because they fail
    /// BOTH filtering conditions (assignee_ok AND labels_ok).
    struct ExcludedAndAssignedStore {
        workspace: PathBuf,
        query_count: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl ExcludedAndAssignedStore {
        fn new(workspace: PathBuf) -> Self {
            ExcludedAndAssignedStore {
                workspace,
                query_count: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for ExcludedAndAssignedStore {
        fn has_valid_store(&self) -> bool {
            true
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            let count = self
                .query_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            if count == 0 {
                // First query: return beads that are BOTH assigned AND excluded
                // These should be filtered out by the defensive filtering
                Ok(vec![
                    Bead {
                        id: BeadId::from("ws1-both-1".to_string()),
                        title: "Assigned and Blocked Bead 1".to_string(),
                        body: None,
                        priority: 1,
                        status: BeadStatus::Open,
                        assignee: Some("other-worker-1".to_string()),
                        labels: vec!["blocked".to_string()],
                        workspace: self.workspace.clone(),
                        dependencies: vec![],
                        dependents: vec![],
                        comments: vec![],
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    },
                    Bead {
                        id: BeadId::from("ws1-both-2".to_string()),
                        title: "Assigned and Deferred Bead 2".to_string(),
                        body: None,
                        priority: 2,
                        status: BeadStatus::Open,
                        assignee: Some("other-worker-2".to_string()),
                        labels: vec!["deferred".to_string()],
                        workspace: self.workspace.clone(),
                        dependencies: vec![],
                        dependents: vec![],
                        comments: vec![],
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    },
                    Bead {
                        id: BeadId::from("ws1-both-3".to_string()),
                        title: "Assigned and Human Bead 3".to_string(),
                        body: None,
                        priority: 3,
                        status: BeadStatus::Open,
                        assignee: Some("other-worker-3".to_string()),
                        labels: vec!["human".to_string()],
                        workspace: self.workspace.clone(),
                        dependencies: vec![],
                        dependents: vec![],
                        comments: vec![],
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    },
                ])
            } else {
                // Re-query after cross-workspace mend: still no valid beads
                Ok(vec![])
            }
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![])
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    /// Mock store that returns a valid unassigned bead.
    struct ValidBeadStore {
        workspace: PathBuf,
        inventory_error: Option<String>,
    }

    impl ValidBeadStore {
        fn new(workspace: PathBuf) -> Self {
            ValidBeadStore {
                workspace,
                inventory_error: None,
            }
        }

        fn with_inventory_error(workspace: PathBuf, error: impl Into<String>) -> Self {
            ValidBeadStore {
                workspace,
                inventory_error: Some(error.into()),
            }
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for ValidBeadStore {
        fn has_valid_store(&self) -> bool {
            true
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            if let Some(error) = &self.inventory_error {
                anyhow::bail!("{error}");
            }
            Ok(vec![Bead {
                id: BeadId::from("ws2-valid-bead".to_string()),
                title: "Valid Unassigned Bead".to_string(),
                body: None,
                priority: 1,
                status: BeadStatus::Open,
                assignee: None,
                labels: vec![],
                workspace: self.workspace.clone(),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }])
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            if let Some(error) = &self.inventory_error {
                anyhow::bail!("{error}");
            }
            Ok(vec![])
        }
        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            anyhow::bail!("not implemented")
        }
        async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
            anyhow::bail!("not implemented")
        }
        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    // ── Regression Tests: 2026-07-19/20 Incident (plan.md Phase 8.4) ─────────

    /// Regression Test 1: Empty workspaces config triggers full discovery.
    ///
    /// Test: ExploreStrand::new() with an empty `config.workspaces` and a
    /// `workspace_root` containing several `.beads/`-having directories produces
    /// a worker that scans all of them, not a hardcoded subset.
    ///
    /// This is the DEFAULT behavior and should be the normal case for the fleet.
    /// When `workspaces` is empty, the strand MUST run recursive discovery under
    /// `workspace_root` and find every directory containing a `.beads/` subdirectory.
    #[test]
    fn regression_empty_workspaces_config_triggers_full_discovery() {
        let root = tempfile::tempdir().unwrap();

        // Create multiple workspaces with .beads/ directories
        let workspace1 = root.path().join("workspace1");
        let workspace2 = root.path().join("workspace2");
        let workspace3 = root.path().join("workspace3");
        let workspace4 = root.path().join("workspace4");

        for ws in &[&workspace1, &workspace2, &workspace3, &workspace4] {
            fs::create_dir(ws).unwrap();
            fs::create_dir(ws.join(".beads")).unwrap();
            fs::create_dir(ws.join(".git")).unwrap();
        }

        // Create a non-workspace directory (no .beads/)
        let not_a_workspace = root.path().join("not-a-workspace");
        fs::create_dir(&not_a_workspace).unwrap();

        // Empty workspaces config with a valid root
        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // EMPTY — should trigger discovery
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // The strand MUST have discovered all 4 workspaces with .beads/
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            4,
            "empty workspaces config must discover all .beads/ directories under workspace_root"
        );

        // All workspaces should be present
        assert!(
            strand.workspaces.lock().unwrap().contains(&workspace1),
            "workspace1 should be discovered"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&workspace2),
            "workspace2 should be discovered"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&workspace3),
            "workspace3 should be discovered"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&workspace4),
            "workspace4 should be discovered"
        );

        // Non-workspace should NOT be present
        assert!(
            !strand.workspaces.lock().unwrap().contains(&not_a_workspace),
            "directory without .beads/ should not be discovered"
        );
    }

    /// Regression Test 2: Non-empty workspaces config is a pin, never falls back to discovery.
    ///
    /// Test: ExploreStrand::new() with a non-empty `config.workspaces` (simulating
    /// a deliberate pin) scans exactly that list, never falling back to discovery.
    ///
    /// This preserves the exception mechanism. When `workspaces` is explicitly
    /// set, auto-discovery MUST be disabled and the strand MUST use only the
    /// explicitly listed paths. This is the PINNED mode and should emit a WARN log.
    #[test]
    fn regression_non_empty_workspaces_config_is_pinned_never_discovers() {
        let root = tempfile::tempdir().unwrap();

        // Create the directories that ARE in the explicit list
        let pinned1 = root.path().join("pinned-workspace1");
        let pinned2 = root.path().join("pinned-workspace2");

        for ws in &[&pinned1, &pinned2] {
            fs::create_dir(ws).unwrap();
            fs::create_dir(ws.join(".beads")).unwrap();
        }

        // Create additional workspaces that are NOT in the explicit list
        let unpinned1 = root.path().join("unpinned-workspace1");
        let unpinned2 = root.path().join("unpinned-workspace2");

        for ws in &[&unpinned1, &unpinned2] {
            fs::create_dir(ws).unwrap();
            fs::create_dir(ws.join(".beads")).unwrap();
        }

        // Non-empty workspaces config — explicit pin list
        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![pinned1.clone(), pinned2.clone()], // PINNED — should NOT discover
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // The strand MUST have ONLY the 2 pinned workspaces
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            2,
            "non-empty workspaces config must use only the explicit list, not discover additional workspaces"
        );

        // Pinned workspaces should be present
        assert!(
            strand.workspaces.lock().unwrap().contains(&pinned1),
            "pinned workspace 1 should be in the list"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&pinned2),
            "pinned workspace 2 should be in the list"
        );

        // Unpinned workspaces must NOT be present — even though they have .beads/
        assert!(
            !strand.workspaces.lock().unwrap().contains(&unpinned1),
            "unpinned workspace 1 should NOT be discovered when workspaces list is non-empty"
        );
        assert!(
            !strand.workspaces.lock().unwrap().contains(&unpinned2),
            "unpinned workspace 2 should NOT be discovered when workspaces list is non-empty"
        );
    }

    /// Regression Test 3: Fixture reproducing the exact 2026-07-19/20 incident.
    ///
    /// Test: A `workspace_root` containing `commitgraph` and `twitterapi-proxy`
    /// (both with `.beads/`) alongside other known repos — with an empty `workspaces`
    /// config, all are discovered, not just a previously hand-listed subset.
    ///
    /// This reproduces the EXACT incident scenario. At the time of the incident,
    /// the fleet config had a static 24-entry list that didn't include the two
    /// newly-added repos. This test proves that with empty config (the intended
    /// default), discovery finds everything without manual list maintenance.
    #[test]
    fn regression_fixture_2026_07_19_incident_all_workspaces_discovered() {
        let root = tempfile::tempdir().unwrap();

        // Create the 24 "known repos" from the original static list
        let known_repos = [
            "NEEDLE",
            "bead-forge",
            "CLASP",
            "SIGIL",
            "ARMOR",
            "spaxel",
            "mta-my-way",
            "kalshi-tape",
            "kalshi-weather",
            "duck-e",
            "vista",
            "botburrow-agents",
            "news-trader",
            "domain-check",
            "AgentScribe",
            "telegram-claude-bridge",
            "forge",
            "declarative-config",
            "nixos-asterisk",
            "perles-orchestration-control-plane",
            "junk-drawer",
            "private-dotfiles",
            "hoop",
            "FABRIC",
        ];

        for repo_name in &known_repos {
            let ws = root.path().join(repo_name);
            fs::create_dir(&ws).unwrap();
            fs::create_dir(ws.join(".beads")).unwrap();
            fs::create_dir(ws.join(".git")).unwrap();
        }

        // Create the two newly-added repos that were missing from the static list
        let commitgraph = root.path().join("commitgraph");
        let twitterapi_proxy = root.path().join("twitterapi-proxy");

        fs::create_dir(&commitgraph).unwrap();
        fs::create_dir(commitgraph.join(".beads")).unwrap();
        fs::create_dir(commitgraph.join(".git")).unwrap();
        fs::create_dir(&twitterapi_proxy).unwrap();
        fs::create_dir(twitterapi_proxy.join(".beads")).unwrap();
        fs::create_dir(twitterapi_proxy.join(".git")).unwrap();

        // Empty workspaces config — the INTENDED default
        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // EMPTY — should discover ALL repos including the new ones
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // The strand MUST have discovered ALL 26 repos (24 original + 2 new)
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            26,
            "with empty workspaces config, all repos including newly-added ones must be discovered"
        );

        // The two previously-missing repos MUST be present
        assert!(
            strand.workspaces.lock().unwrap().contains(&commitgraph),
            "commitgraph must be discovered (was missing from static list in incident)"
        );
        assert!(
            strand
                .workspaces
                .lock()
                .unwrap()
                .contains(&twitterapi_proxy),
            "twitterapi-proxy must be discovered (was missing from static list in incident)"
        );

        // All original repos should still be present
        for repo_name in &known_repos {
            let ws = root.path().join(repo_name);
            assert!(
                strand.workspaces.lock().unwrap().contains(&ws),
                "{} should still be discovered",
                repo_name
            );
        }
    }

    /// Regression Test 4: Discovery handles non-existent workspace_root gracefully.
    ///
    /// Test: ExploreStrand::new() with empty `config.workspaces` and a
    /// `workspace_root` that doesn't exist returns an empty workspace list
    /// (not an error).
    ///
    /// This is a defensive test — discovery should fail gracefully when the
    /// configured root doesn't exist, not panic or error. Workers in this state
    /// will simply have no workspaces to explore (which is valid).
    #[test]
    fn regression_discovery_with_nonexistent_root_returns_empty() {
        let nonexistent_root = PathBuf::from("/this/path/definitely/does/not/exist/xyz123");

        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // EMPTY — should attempt discovery
            workspace_root: nonexistent_root,
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // Should return empty list, not panic or error
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            0,
            "non-existent workspace_root should result in empty workspace list"
        );
    }

    /// Regression Test 5: Discovery filters correctly, only finding .beads/ directories.
    ///
    /// Test: ExploreStrand::new() with empty `config.workspaces` and a
    /// `workspace_root` containing a mix of `.beads/`-having directories,
    /// non-workspace directories, and files — discovers ONLY the directories
    /// that actually contain `.beads/`.
    ///
    /// This proves that discovery is selective, not indiscriminate. It should
    /// only find valid workspace directories, not every directory under the root.
    #[test]
    fn regression_discovery_filters_only_beads_directories() {
        let root = tempfile::tempdir().unwrap();

        // Create valid workspaces (have .beads/)
        let valid1 = root.path().join("valid-workspace1");
        let valid2 = root.path().join("valid-workspace2");
        fs::create_dir(&valid1).unwrap();
        fs::create_dir(valid1.join(".beads")).unwrap();
        fs::create_dir(valid1.join(".git")).unwrap();
        fs::create_dir(&valid2).unwrap();
        fs::create_dir(valid2.join(".beads")).unwrap();
        fs::create_dir(valid2.join(".git")).unwrap();

        // Create directories without .beads/
        let no_beads1 = root.path().join("no-beads-dir1");
        let no_beads2 = root.path().join("no-beads-dir2");
        fs::create_dir(&no_beads1).unwrap();
        fs::create_dir(&no_beads2).unwrap();

        // Create a file (not a directory) — should be ignored
        let a_file = root.path().join("not-a-directory.txt");
        fs::write(&a_file, b"some content").unwrap();

        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // EMPTY — should trigger discovery
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // Should discover only the 2 valid workspaces
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            2,
            "discovery should find only directories with .beads/"
        );

        assert!(
            strand.workspaces.lock().unwrap().contains(&valid1),
            "valid workspace 1 should be discovered"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&valid2),
            "valid workspace 2 should be discovered"
        );

        // Directories without .beads/ should NOT be present
        assert!(
            !strand.workspaces.lock().unwrap().contains(&no_beads1),
            "directory without .beads/ should not be discovered"
        );
        assert!(
            !strand.workspaces.lock().unwrap().contains(&no_beads2),
            "directory without .beads/ should not be discovered"
        );
    }

    /// Regression Test 6: Pinned mode with directories that don't exist.
    ///
    /// Test: ExploreStrand::new() with a non-empty `config.workspaces` that
    /// includes paths that don't exist — the strand includes them in the list
    /// anyway (validation happens later during strand evaluation).
    ///
    /// This is a defensive test proving that the pinned mode doesn't validate
    /// existence at construction time. The strand faithfully uses whatever
    /// list it's given — failures during evaluation are handled gracefully.
    #[test]
    fn regression_pinned_mode_includes_nonexistent_paths_in_list() {
        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![
                PathBuf::from("/nonexistent/path/1"),
                PathBuf::from("/nonexistent/path/2"),
                PathBuf::from("/another/fake/path"),
            ],
            workspace_root: fixture_root("irrelevant"),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 15,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // The strand should include the nonexistent paths in its list
        // (validation happens during strand evaluation, not construction)
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            3,
            "pinned mode should include all configured paths regardless of existence"
        );
    }

    /// Regression Test 7: Empty workspace_root with empty config.
    ///
    /// Test: ExploreStrand::new() with empty `config.workspaces` and a
    /// `workspace_root` that exists but is empty returns an empty workspace list.
    ///
    /// This is an edge case — the root directory exists but has no subdirectories.
    /// Discovery should return empty (no error), not panic.
    #[test]
    fn regression_empty_workspace_root_returns_empty_discovery() {
        let root = tempfile::tempdir().unwrap(); // Root exists but is empty

        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // EMPTY — should trigger discovery
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // Should return empty list (root has no subdirectories)
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            0,
            "empty workspace_root should result in empty discovery list"
        );
    }

    /// Regression Test 8: Discovery order is deterministic.
    ///
    /// Test: ExploreStrand::new() with empty `config.workspaces` and multiple
    /// workspaces — the discovered list is in a deterministic order (filesystem
    /// order, which is stable for a given set of directory names).
    ///
    /// This test verifies that discovery produces consistent results across
    /// multiple runs given the same filesystem state. Determinism is a core
    /// NEEDLE principle.
    #[test]
    fn regression_discovery_order_is_deterministic() {
        let root = tempfile::tempdir().unwrap();

        // Create workspaces in alphabetical order
        let workspace_names = vec!["alpha", "bravo", "charlie", "delta", "echo"];
        let mut workspaces = Vec::new();

        for name in &workspace_names {
            let ws = root.path().join(name);
            fs::create_dir(&ws).unwrap();
            fs::create_dir(ws.join(".beads")).unwrap();
            workspaces.push(ws);
        }

        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // EMPTY — should trigger discovery
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");

        // Create two strands with the same config
        let temp_dir1 = tempfile::tempdir().unwrap();
        let registry1 = crate::registry::Registry::new(temp_dir1.path());
        let telemetry1 = Telemetry::new("test-worker-1".to_string());

        let strand1 = ExploreStrand::new(
            config.clone(),
            home.clone(),
            registry1,
            telemetry1,
            "test-worker-1".to_string(),
        );

        let temp_dir2 = tempfile::tempdir().unwrap();
        let registry2 = crate::registry::Registry::new(temp_dir2.path());
        let telemetry2 = Telemetry::new("test-worker-2".to_string());

        let strand2 = ExploreStrand::new(
            config,
            home,
            registry2,
            telemetry2,
            "test-worker-2".to_string(),
        );

        // Both strands should have the same workspace list
        assert_eq!(
            strand1.workspaces.lock().unwrap().len(),
            strand2.workspaces.lock().unwrap().len(),
            "both strands should discover the same number of workspaces"
        );

        // Order should be the same (filesystem order is deterministic)
        assert_eq!(
            *strand1.workspaces.lock().unwrap(),
            *strand2.workspaces.lock().unwrap(),
            "discovery order should be deterministic across multiple strand constructions"
        );
    }

    /// Regression Test 9: Empty configuration discovers nested workspaces.
    ///
    /// Test: ExploreStrand::new() with empty `config.workspaces` recursively
    /// discovers every directory under `workspace_root` that contains a
    /// `.beads/` subdirectory.
    #[test]
    fn regression_empty_config_discovers_nested_beads_workspaces() {
        let root = tempfile::tempdir().unwrap();

        // Create a valid workspace at the top level
        let top_level = root.path().join("top-level-workspace");
        fs::create_dir(&top_level).unwrap();
        fs::create_dir(top_level.join(".beads")).unwrap();
        fs::create_dir(top_level.join(".git")).unwrap();

        // Create a nested subdirectory WITH .beads/ (must be discovered)
        let parent_dir = root.path().join("parent-dir");
        fs::create_dir(&parent_dir).unwrap();
        let nested_dir = parent_dir.join("nested-workspace");
        fs::create_dir(&nested_dir).unwrap();
        fs::create_dir(nested_dir.join(".beads")).unwrap();
        fs::create_dir(nested_dir.join(".git")).unwrap();

        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // EMPTY — should trigger discovery
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/home/test");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand =
            ExploreStrand::new(config, home, registry, telemetry, "test-worker".to_string());

        // Both the direct and nested workspaces must be discovered.
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            2,
            "empty workspaces config should recursively discover .beads/ directories"
        );

        assert!(
            strand.workspaces.lock().unwrap().contains(&top_level),
            "top-level workspace should be discovered"
        );

        // Nested workspace should be discovered in the default empty-list mode.
        assert!(
            strand.workspaces.lock().unwrap().contains(&nested_dir),
            "nested workspace should be discovered when workspaces config is empty"
        );

        // Parent directory without .beads/ should not be discovered
        assert!(
            !strand.workspaces.lock().unwrap().contains(&parent_dir),
            "parent directory without .beads/ should NOT be discovered"
        );
    }

    /// ADR-004: an empty list remains an auto-discovery contract after startup.
    /// A newly created nested workspace must be admitted by re-discovery without
    /// requiring a worker restart.
    #[test]
    fn adr004_empty_workspaces_rediscover_newly_created_nested_workspace() {
        let root = tempfile::tempdir().unwrap();
        let initial = root.path().join("initial");
        fs::create_dir_all(initial.join(".beads")).unwrap();
        fs::create_dir(initial.join(".git")).unwrap();

        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![],
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 1,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };
        let registry_root = tempfile::tempdir().unwrap();
        let strand = ExploreStrand::new(
            config,
            PathBuf::from("/home/test"),
            crate::registry::Registry::new(registry_root.path()),
            Telemetry::new("test-worker".to_string()),
            "test-worker".to_string(),
        );

        let new_workspace = root.path().join("nested").join("created-after-startup");
        fs::create_dir_all(new_workspace.join(".beads")).unwrap();
        fs::create_dir(new_workspace.join(".git")).unwrap();

        assert_eq!(strand.rediscover_workspaces(), 1);
        assert_eq!(
            *strand.workspaces.lock().unwrap(),
            vec![initial, new_workspace],
            "empty workspaces config must rediscover a newly created nested .beads workspace"
        );
    }

    /// ADR-004: a non-empty list is a pin, including after startup. A newly
    /// created workspace under the discovery root must remain out of scope.
    #[test]
    fn adr004_pinned_workspaces_ignore_newly_created_workspace() {
        let root = tempfile::tempdir().unwrap();
        let pinned = root.path().join("pinned");
        fs::create_dir_all(pinned.join(".beads")).unwrap();
        fs::create_dir(pinned.join(".git")).unwrap();

        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![pinned.clone()],
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 1,
            starvation_threshold_minutes: 0,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 8,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };
        let registry_root = tempfile::tempdir().unwrap();
        let strand = ExploreStrand::new(
            config,
            PathBuf::from("/home/test"),
            crate::registry::Registry::new(registry_root.path()),
            Telemetry::new("test-worker".to_string()),
            "test-worker".to_string(),
        );

        let new_workspace = root.path().join("created-after-startup");
        fs::create_dir_all(new_workspace.join(".beads")).unwrap();
        fs::create_dir(new_workspace.join(".git")).unwrap();

        assert_eq!(strand.rediscover_workspaces(), 0);
        assert_eq!(
            *strand.workspaces.lock().unwrap(),
            vec![pinned],
            "non-empty workspaces config must keep the scan surface pinned"
        );
    }

    /// A workspace created after startup wakes Explore even while an empty-scan
    /// backoff would otherwise defer the next remote scan.
    #[test]
    fn filesystem_wakeup_makes_new_workspace_selectable() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let ws1 = root.path().join("workspace1");
            fs::create_dir(&ws1).unwrap();
            fs::create_dir(ws1.join(".beads")).unwrap();
            fs::create_dir(ws1.join(".git")).unwrap();

            let config = ExploreConfig {
                enabled: true,
                workspaces: vec![],
                workspace_root: root.path().to_path_buf(),
                rediscovery_cycles: 60,
                starvation_threshold_minutes: 15,
                scan_interval_cycles: 8,
                max_scan_interval_cycles: 8,
                stale_claim_ttl: 300,
                tiers: Vec::new(),
            };
            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());
            let ws2 = root.path().join("workspace2");

            let mut strand = ExploreStrand::new(
                config,
                PathBuf::from("/some/other/home"),
                registry,
                telemetry,
                "test-worker-rediscovery".to_string(),
            );
            strand.store_factory = Arc::new(BothValidMockFactory {
                workspace1: ws1.clone(),
                workspace2: ws2.clone(),
            });

            // The worker starts with only workspace1 visible.
            assert_eq!(strand.workspaces.lock().unwrap().len(), 1);
            assert!(strand.workspaces.lock().unwrap().contains(&ws1));

            // Simulate a repository appearing after worker startup.
            fs::create_dir(&ws2).unwrap();
            fs::create_dir(ws2.join(".beads")).unwrap();
            fs::create_dir(ws2.join(".git")).unwrap();

            // The new child changes the bounded discovery surface. The wakeup
            // must bypass the empty-scan backoff and rediscover immediately.
            let result = strand.evaluate(&DummyStore, &HashSet::new()).await;
            let StrandResult::BeadFound(candidates) = result else {
                panic!("the initially discovered workspace should yield selectable work");
            };
            assert!(
                candidates.iter().any(|bead| bead.workspace == ws2),
                "the first scan after a filesystem change should include the new workspace"
            );
            assert!(strand.workspaces.lock().unwrap().contains(&ws2));

            // A bead added to an already-known workspace must also wake the
            // strand through the store watcher, rather than waiting for the
            // empty-scan backoff that the first candidate scan established.
            let issues = ws1.join(".beads").join("issues.jsonl");
            fs::write(&issues, "{\"id\":\"post-startup-bead\"}\n").unwrap();
            let result = strand.evaluate(&DummyStore, &HashSet::new()).await;
            assert!(
                matches!(result, StrandResult::BeadFound(_)),
                "a changed bead store should wake Explore before idle backoff"
            );
        });
    }

    /// A stable discovery surface still uses the configured periodic cadence,
    /// rather than scanning on every selection cycle.
    #[test]
    fn periodic_rediscovery_makes_new_workspace_selectable() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let ws1 = root.path().join("workspace1");
            fs::create_dir(&ws1).unwrap();
            fs::create_dir(ws1.join(".beads")).unwrap();
            fs::create_dir(ws1.join(".git")).unwrap();

            let ws2 = root.path().join("workspace2");
            fs::create_dir(&ws2).unwrap();
            fs::create_dir(ws2.join(".beads")).unwrap();
            fs::create_dir(ws2.join(".git")).unwrap();

            let config = ExploreConfig {
                enabled: true,
                workspaces: vec![],
                workspace_root: root.path().to_path_buf(),
                rediscovery_cycles: 2,
                starvation_threshold_minutes: 15,
                scan_interval_cycles: 1,
                max_scan_interval_cycles: 1,
                stale_claim_ttl: 300,
                tiers: Vec::new(),
            };
            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker-periodic-rediscovery".to_string());
            let mut strand = ExploreStrand::new(
                config,
                PathBuf::from("/some/other/home"),
                registry,
                telemetry,
                "test-worker-periodic-rediscovery".to_string(),
            );
            strand.store_factory = Arc::new(BothValidMockFactory {
                workspace1: ws1.clone(),
                workspace2: ws2.clone(),
            });

            // Make the new workspace part of the baseline so this test covers
            // the periodic path rather than the filesystem-change wakeup.
            *strand.workspace_discovery_snapshot.lock().unwrap() =
                ExploreStrand::capture_workspace_discovery_snapshot(root.path());
            strand
                .workspaces
                .lock()
                .unwrap()
                .retain(|path| path == &ws1);

            let first = strand.evaluate(&DummyStore, &HashSet::new()).await;
            assert!(matches!(first, StrandResult::BeadFound(_)));
            assert!(!strand.workspaces.lock().unwrap().contains(&ws2));

            let second = strand.evaluate(&DummyStore, &HashSet::new()).await;
            let StrandResult::BeadFound(candidates) = second else {
                panic!("periodic rediscovery should make the new workspace selectable");
            };
            assert!(candidates.iter().any(|bead| bead.workspace == ws2));
            assert!(strand.workspaces.lock().unwrap().contains(&ws2));
        });
    }

    /// A workspace that cannot be opened is skipped while the scan continues
    /// to a healthy workspace discovered in the same cycle.
    #[test]
    fn unavailable_workspace_does_not_halt_scan() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let unavailable = root.path().join("unavailable");
            let healthy = root.path().join("healthy");
            for workspace in [&unavailable, &healthy] {
                fs::create_dir(workspace).unwrap();
                fs::create_dir(workspace.join(".beads")).unwrap();
                fs::create_dir(workspace.join(".git")).unwrap();
            }

            let config = ExploreConfig {
                enabled: true,
                workspaces: vec![],
                workspace_root: root.path().to_path_buf(),
                rediscovery_cycles: 1,
                starvation_threshold_minutes: 15,
                scan_interval_cycles: 1,
                max_scan_interval_cycles: 1,
                stale_claim_ttl: 300,
                tiers: Vec::new(),
            };
            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());
            let mut strand = ExploreStrand::new(
                config,
                PathBuf::from("/some/other/home"),
                registry,
                telemetry,
                "test-worker-unavailable".to_string(),
            );
            strand.store_factory = Arc::new(UnavailableWorkspaceFactory {
                unavailable: unavailable.clone(),
                healthy: healthy.clone(),
            });

            let result = strand.evaluate(&DummyStore, &HashSet::new()).await;
            let StrandResult::BeadFound(candidates) = result else {
                panic!("an unavailable workspace must not prevent healthy work from being found");
            };

            assert!(
                candidates.iter().all(|bead| bead.workspace == healthy),
                "only the healthy workspace should contribute candidates"
            );
        });
    }

    /// Test: Periodic re-discovery is skipped in pinned mode (explicit workspaces list).
    ///
    /// When config.workspaces is non-empty (pinned mode), periodic re-discovery
    /// should be skipped even if rediscovery_cycles > 0. This preserves the
    /// "explicit workspaces override" constraint.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn periodic_rediscovery_skipped_in_pinned_mode() {
        let root = tempfile::tempdir().unwrap();

        // Create a workspace that exists but is NOT in the explicit list
        let unlisted_ws = root.path().join("unlisted-workspace");
        fs::create_dir(&unlisted_ws).unwrap();
        fs::create_dir(unlisted_ws.join(".beads")).unwrap();

        // Configure with explicit workspaces list (pinned mode)
        let pinned_ws = PathBuf::from("/pinned/workspace");
        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![pinned_ws.clone()], // NON-EMPTY — pinned mode
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 2, // Should be ignored in pinned mode
            starvation_threshold_minutes: 15,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 1,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/some/other/home");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new(
            config,
            home,
            registry,
            telemetry,
            "test-worker-pinned".to_string(),
        );

        // Initial state: should have the explicit pinned workspace only
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            1,
            "pinned mode should use explicit list"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&pinned_ws),
            "pinned workspace should be in list"
        );

        // Run through 2 cycles (enough to trigger rediscovery in auto-discovery mode)
        let store = DummyStore;
        let _ = strand.evaluate(&store, &HashSet::new()).await; // Cycle 1
        let _ = strand.evaluate(&store, &HashSet::new()).await; // Cycle 2 - would trigger rediscovery in auto mode

        // In pinned mode, the workspace list should NOT change
        // (unlisted_ws should NOT be discovered)
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            1,
            "pinned mode should not re-discover"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&pinned_ws),
            "pinned workspace should still be in list"
        );
        assert!(
            !strand.workspaces.lock().unwrap().contains(&unlisted_ws),
            "unlisted workspace should NOT be discovered in pinned mode"
        );
    }

    /// Test: `rediscovery_cycles = 0` disables refreshes after construction.
    ///
    /// NOTE: This test is quarantined due to spawn_blocking deadlock in test environments.
    /// See deadlock_scenario_assigned_beads_allow_advancement for details.
    #[tokio::test]
    #[ignore]
    async fn rediscovery_can_be_disabled_by_config() {
        let root = tempfile::tempdir().unwrap();

        // Create initial workspace
        let ws1 = root.path().join("workspace1");
        fs::create_dir(&ws1).unwrap();
        fs::create_dir(ws1.join(".beads")).unwrap();
        fs::create_dir(ws1.join(".git")).unwrap();

        // rediscovery_cycles = 0 disables re-discovery after construction.
        let config = ExploreConfig {
            enabled: true,
            workspaces: vec![], // Auto-discovery mode
            workspace_root: root.path().to_path_buf(),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 15,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 1,
            stale_claim_ttl: 300,
            tiers: Vec::new(),
        };

        let home = PathBuf::from("/some/other/home");
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(temp_dir.path());
        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new(
            config,
            home,
            registry,
            telemetry,
            "test-worker-everycycle".to_string(),
        );

        // Initial state
        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            1,
            "initial discovery should find 1 workspace"
        );

        // A new repo appears after construction.
        let ws2 = root.path().join("workspace2");
        fs::create_dir(&ws2).unwrap();
        fs::create_dir(ws2.join(".beads")).unwrap();
        fs::create_dir(ws2.join(".git")).unwrap();

        // A selection cycle must not refresh the list when re-discovery is disabled.
        let store = DummyStore;
        let _ = strand.evaluate(&store, &HashSet::new()).await;

        assert_eq!(
            strand.workspaces.lock().unwrap().len(),
            1,
            "new workspace should not be discovered when rediscovery_cycles = 0"
        );
        assert!(
            strand.workspaces.lock().unwrap().contains(&ws1),
            "original workspace should still be in list"
        );
        assert!(
            !strand.workspaces.lock().unwrap().contains(&ws2),
            "new workspace should remain undiscovered when periodic refresh is disabled"
        );
    }

    /// Test that cross-workspace mend applies stale_claim_ttl for age-based reclaim.
    ///
    /// This test verifies that the Explore strand properly threads the Mend config's
    /// stale_claim_ttl through to cleanup_orphaned_in_progress, enabling age-based
    /// reclaim even in remote stores where the assignee PID is still alive (--count 1 case).
    ///
    /// Scenario:
    /// - Remote workspace has an in_progress bead with assignee PID alive
    /// - The bead's updated_at is older than stale_claim_ttl (simulating a stuck claim)
    /// - Explore's cross-workspace cleanup should release the bead based on age
    ///
    /// This test uses a custom store factory to inject a fixture store with controlled state.
    #[tokio::test]
    #[ignore]
    async fn cross_workspace_mend_applies_stale_claim_ttl() {
        use std::time::SystemTime;

        let temp_root = tempfile::tempdir().unwrap();
        let remote_workspace = temp_root.path().join("remote-workspace");
        let home = PathBuf::from("/home/test");

        // Create .beads/ directory
        fs::create_dir_all(&remote_workspace).unwrap();
        fs::create_dir(remote_workspace.join(".beads")).unwrap();

        // Create a registry with a live worker entry (PID exists)
        let registry_dir = tempfile::tempdir().unwrap();
        let registry = crate::registry::Registry::new(registry_dir.path());

        // Register a "live" worker with a valid PID (this process's PID)
        let live_worker = crate::registry::WorkerEntry {
            id: "test-worker".to_string(),
            pid: std::process::id(),
            workspace: PathBuf::from("/test/workspace"),
            agent: "test-adapter".to_string(),
            model: None,
            provider: None,
            started_at: SystemTime::now().into(),
            beads_processed: 0,
            beads_completed: 0,
            config_reload_generation: 0,
            otlp_degraded: None,
            state: None,
        };

        // Create a registry entry that will appear as "live" (PID check passes)
        registry.register(live_worker).unwrap();

        // Test threshold: 60 seconds
        let stale_claim_ttl = 60u64;

        // Create a bead that's older than the threshold
        let old_bead = crate::types::Bead {
            id: BeadId::from("old-stuck-bead".to_string()),
            title: "Old stuck bead".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::InProgress,
            assignee: Some("test-worker".to_string()), // Same as live worker
            labels: vec![],
            workspace: remote_workspace.clone(),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![],
            created_at: Utc::now() - chrono::Duration::seconds(600), // Created 10 min ago
            updated_at: Utc::now() - chrono::Duration::seconds(stale_claim_ttl as i64 + 10), // Updated 70s ago (older than threshold)
        };

        // Create a custom store factory that returns a fixture store with our old bead
        struct StuckBeadFactory {
            old_bead: Bead,
            workspace: PathBuf,
            should_release: Arc<std::sync::atomic::AtomicBool>,
        }

        struct StuckBeadStore {
            old_bead: Bead,
            _workspace: PathBuf,
            should_release: Arc<std::sync::atomic::AtomicBool>,
        }

        #[async_trait::async_trait]
        impl StoreFactory for StuckBeadFactory {
            async fn create_store(
                &self,
                workspace: &Path,
            ) -> Result<Arc<dyn BeadStore>, anyhow::Error> {
                if workspace == self.workspace {
                    Ok(Arc::new(StuckBeadStore {
                        old_bead: self.old_bead.clone(),
                        _workspace: workspace.to_path_buf(),
                        should_release: self.should_release.clone(),
                    }))
                } else {
                    Err(anyhow::anyhow!("unexpected workspace"))
                }
            }
        }

        #[async_trait::async_trait]
        impl BeadStore for StuckBeadStore {
            fn has_valid_store(&self) -> bool {
                true
            }

            async fn list_all(&self) -> Result<Vec<Bead>> {
                Ok(vec![self.old_bead.clone()])
            }

            async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
                // Return empty to trigger the orphan cleanup path
                Ok(vec![])
            }

            async fn show(&self, _id: &BeadId) -> Result<Bead> {
                anyhow::bail!("not implemented")
            }

            async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
                anyhow::bail!("not implemented")
            }

            async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
                anyhow::bail!("not implemented")
            }

            async fn release(&self, _id: &BeadId) -> Result<()> {
                // Mark that release was called
                self.should_release
                    .store(true, std::sync::atomic::Ordering::SeqCst);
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

            async fn labels(&self, _id: &BeadId) -> Result<Vec<String>> {
                Ok(vec![])
            }

            async fn add_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
                Ok(())
            }

            async fn remove_label(&self, _id: &BeadId, _label: &str) -> Result<()> {
                Ok(())
            }

            async fn create_bead(
                &self,
                _title: &str,
                _body: &str,
                _labels: &[&str],
            ) -> Result<BeadId> {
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

            async fn add_dependency(
                &self,
                _blocker_id: &BeadId,
                _blocked_id: &BeadId,
            ) -> Result<()> {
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
        }

        let should_release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let factory = Arc::new(StuckBeadFactory {
            old_bead: old_bead.clone(),
            workspace: remote_workspace.clone(),
            should_release: should_release.clone(),
        });

        // Create Explore strand with explicit stale_claim_ttl
        let _config = ExploreConfig {
            enabled: true,
            workspaces: vec![remote_workspace.clone()],
            workspace_root: fixture_root("needle-test-root"),
            rediscovery_cycles: 0,
            starvation_threshold_minutes: 15,
            scan_interval_cycles: 1,
            max_scan_interval_cycles: 1,
            stale_claim_ttl, // Explicit threshold for this test
            tiers: Vec::new(),
        };

        let telemetry = Telemetry::new("test-worker".to_string());

        let strand = ExploreStrand::new_with_store_factory(
            vec![remote_workspace.clone()],
            home,
            registry,
            telemetry,
            "test-worker".to_string(),
            factory,
            stale_claim_ttl,
        );

        // Run Explore evaluation
        let store = DummyStore;
        let _ = strand.evaluate(&store, &HashSet::new()).await;

        // Verify that the bead was released
        assert!(
            should_release.load(std::sync::atomic::Ordering::SeqCst),
            "old stuck bead should be released based on age threshold even though assignee PID is alive"
        );
    }

    // ── Frontier Ranking Tests (Phase 19.1) ───────────────────────────────────────

    /// Mock store for testing frontier ranking with controlled bead priorities.
    struct FrontierRankingStore {
        _workspace: PathBuf,
        beads: Vec<Bead>,
        ready_calls: Option<Arc<std::sync::Mutex<Vec<PathBuf>>>>,
        claim_results: Option<Arc<std::sync::Mutex<VecDeque<ClaimResult>>>>,
    }

    impl FrontierRankingStore {
        fn new(workspace: PathBuf, beads: Vec<Bead>) -> Self {
            Self {
                _workspace: workspace,
                beads,
                ready_calls: None,
                claim_results: None,
            }
        }

        fn with_ready_calls(
            workspace: PathBuf,
            beads: Vec<Bead>,
            ready_calls: Arc<std::sync::Mutex<Vec<PathBuf>>>,
        ) -> Self {
            Self {
                _workspace: workspace,
                beads,
                ready_calls: Some(ready_calls),
                claim_results: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl BeadStore for FrontierRankingStore {
        fn has_valid_store(&self) -> bool {
            true
        }

        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(vec![])
        }

        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            if let Some(ready_calls) = &self.ready_calls {
                ready_calls.lock().unwrap().push(self._workspace.clone());
            }
            Ok(self.beads.clone())
        }

        async fn show(&self, _id: &BeadId) -> Result<Bead> {
            self.beads
                .iter()
                .find(|bead| bead.id == *_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("bead not found: {_id}"))
        }

        async fn claim(&self, id: &BeadId, actor: &str) -> Result<ClaimResult> {
            if let Some(result) = self
                .claim_results
                .as_ref()
                .and_then(|results| results.lock().unwrap().pop_front())
            {
                return Ok(result);
            }

            let mut claimed = self.show(id).await?;
            claimed.status = BeadStatus::InProgress;
            claimed.assignee = Some(actor.to_string());
            Ok(ClaimResult::Claimed(claimed))
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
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
    }

    /// Mock factory for frontier ranking tests.
    struct FrontierRankingFactory {
        workspaces: std::collections::HashMap<PathBuf, Vec<Bead>>,
        ready_calls: Option<Arc<std::sync::Mutex<Vec<PathBuf>>>>,
        claim_results: Option<Arc<std::sync::Mutex<VecDeque<ClaimResult>>>>,
    }

    impl FrontierRankingFactory {
        fn new(workspaces: Vec<(PathBuf, Vec<Bead>)>) -> Self {
            Self {
                workspaces: workspaces.into_iter().collect(),
                ready_calls: None,
                claim_results: None,
            }
        }

        fn with_ready_calls(mut self, ready_calls: Arc<std::sync::Mutex<Vec<PathBuf>>>) -> Self {
            self.ready_calls = Some(ready_calls);
            self
        }

        fn with_claim_results(
            mut self,
            claim_results: Arc<std::sync::Mutex<VecDeque<ClaimResult>>>,
        ) -> Self {
            self.claim_results = Some(claim_results);
            self
        }
    }

    #[async_trait::async_trait]
    impl StoreFactory for FrontierRankingFactory {
        async fn create_store(&self, workspace: &Path) -> Result<Arc<dyn BeadStore>> {
            if let Some(beads) = self.workspaces.get(workspace) {
                let mut store = match &self.ready_calls {
                    Some(ready_calls) => FrontierRankingStore::with_ready_calls(
                        workspace.to_path_buf(),
                        beads.clone(),
                        ready_calls.clone(),
                    ),
                    None => FrontierRankingStore::new(workspace.to_path_buf(), beads.clone()),
                };
                store.claim_results = self.claim_results.clone();
                Ok(Arc::new(store))
            } else {
                Err(anyhow::anyhow!("unknown workspace"))
            }
        }
    }

    fn tier_test_bead(id: &str, priority: u8) -> Bead {
        Bead {
            id: BeadId::from(id),
            title: id.to_string(),
            body: None,
            priority,
            status: BeadStatus::Open,
            assignee: None,
            labels: Vec::new(),
            workspace: PathBuf::new(),
            dependencies: Vec::new(),
            dependents: Vec::new(),
            comments: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn tier_test_strand(
        root: &Path,
        workspaces: Vec<(PathBuf, Vec<Bead>)>,
        tiers: Vec<crate::config::ExploreTier>,
        telemetry: Telemetry,
    ) -> ExploreStrand {
        for (workspace, _) in &workspaces {
            fs::create_dir_all(workspace.join(".beads")).unwrap();
        }
        let paths = workspaces.iter().map(|(path, _)| path.clone()).collect();
        let mut strand = ExploreStrand::new_with_store_factory(
            paths,
            root.join("home"),
            Registry::new(&root.join("registry")),
            telemetry,
            "tier-test-worker".to_string(),
            Arc::new(FrontierRankingFactory::new(workspaces)),
            300,
        );
        strand.tier_config.workspace_root = root.to_path_buf();
        strand.tier_config.tiers = tiers;
        strand.tier_claim_root = root.join("state");
        strand
    }

    fn tier_test_config(
        name: &str,
        path: &Path,
        max_share: Option<f64>,
    ) -> crate::config::ExploreTier {
        crate::config::ExploreTier {
            name: name.to_string(),
            workspaces: vec![path.display().to_string()],
            max_share,
        }
    }

    #[tokio::test]
    async fn tiered_roaming_drains_higher_tiers_before_lower_and_untiered() {
        let root = tempfile::tempdir().unwrap();
        let tier1 = root.path().join("tier1");
        let tier2 = root.path().join("tier2");
        let filler = root.path().join("filler");
        let untiered = root.path().join("untiered");
        let tiers = vec![
            tier_test_config("tier1", &tier1, None),
            tier_test_config("tier2", &tier2, None),
            tier_test_config("filler", &filler, None),
        ];
        let workspaces = vec![
            (tier1.clone(), vec![tier_test_bead("top", 3)]),
            (
                tier2.clone(),
                (0..10)
                    .map(|i| tier_test_bead(&format!("second-{i}"), 0))
                    .collect(),
            ),
            (filler.clone(), vec![tier_test_bead("filler", 0)]),
            (untiered.clone(), vec![tier_test_bead("untiered", 0)]),
        ];
        let helper = TestHelper::new("tier-test-worker");
        let strand = tier_test_strand(
            root.path(),
            workspaces.clone(),
            tiers.clone(),
            helper.telemetry_handle(),
        );
        let StrandResult::BeadFound(candidates) =
            strand.evaluate(&DummyStore, &HashSet::new()).await
        else {
            panic!("expected tiered candidates");
        };
        assert_eq!(candidates[0].workspace, tier1);
        assert_eq!(candidates[1].workspace, tier2);
        assert_eq!(candidates[11].workspace, filler);
        assert_eq!(candidates[12].workspace, untiered);
        helper.sync().await;
        let summaries = helper.events_by_type("explore.scan_summary");
        assert!(summaries.iter().any(|event| event.data["exclusion_reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.contains(&serde_json::json!("selected_tier:tier1")))));
        assert!(summaries.iter().any(|event| event.data["exclusion_reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.contains(&serde_json::json!(
                "lower_tiers_skipped:higher_tier_claimable"
            )))));

        let mut drained = workspaces.clone();
        drained[0].1.clear();
        let strand = tier_test_strand(
            root.path(),
            drained,
            tiers,
            Telemetry::new("tier-drain".to_string()),
        );
        let StrandResult::BeadFound(candidates) =
            strand.evaluate(&DummyStore, &HashSet::new()).await
        else {
            panic!("expected tier-2 candidates after tier 1 drains");
        };
        assert_eq!(candidates[0].workspace, tier2);

        // The empty tier list retains the historical global bead ordering.
        let strand = tier_test_strand(
            root.path(),
            workspaces,
            Vec::new(),
            Telemetry::new("tier-legacy".to_string()),
        );
        let StrandResult::BeadFound(candidates) =
            strand.evaluate(&DummyStore, &HashSet::new()).await
        else {
            panic!("expected legacy candidates");
        };
        assert_eq!(candidates[0].priority, 0);
        assert_ne!(candidates[0].workspace, tier1);
    }

    #[tokio::test]
    async fn capped_tier_defers_to_other_work_but_remains_fallback() {
        let root = tempfile::tempdir().unwrap();
        let tooling = root.path().join("tooling");
        let income = root.path().join("income");
        let tiers = vec![
            tier_test_config("tooling", &tooling, Some(0.25)),
            tier_test_config("income", &income, None),
        ];
        let ledger = root.path().join("state");
        for _ in 0..26 {
            crate::claim::record_tier_claim(&ledger, &tooling).unwrap();
        }
        for _ in 0..74 {
            crate::claim::record_tier_claim(&ledger, &income).unwrap();
        }
        let both = vec![
            (tooling.clone(), vec![tier_test_bead("tooling", 0)]),
            (income.clone(), vec![tier_test_bead("income", 3)]),
        ];
        let strand = tier_test_strand(
            root.path(),
            both,
            tiers.clone(),
            Telemetry::new("tier-cap".to_string()),
        );
        let StrandResult::BeadFound(candidates) =
            strand.evaluate(&DummyStore, &HashSet::new()).await
        else {
            panic!("expected candidates");
        };
        assert_eq!(candidates[0].workspace, income);
        let strand = tier_test_strand(
            root.path(),
            vec![(tooling.clone(), vec![tier_test_bead("tooling", 0)])],
            tiers,
            Telemetry::new("tier-fallback".to_string()),
        );
        let StrandResult::BeadFound(candidates) =
            strand.evaluate(&DummyStore, &HashSet::new()).await
        else {
            panic!("expected capped-tier fallback");
        };
        assert_eq!(candidates[0].workspace, tooling);
    }

    /// Regression for poisoned-frontier, multi-worker herding, and empty-home
    /// roaming scenarios. Excluded work must not rank its workspace ahead of
    /// claimable work, workers must rotate across the frontier, and a roamer
    /// must claim from a large remote queue while per-workspace timing emits.
    #[test]
    fn frontier_ranking_and_empty_home_roaming_preserve_claimability_and_timing() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();

            // Create three workspaces with equal P0 counts (so they rank top 3)
            let ws1 = temp_root.path().join("ws1");
            let ws2 = temp_root.path().join("ws2");
            let ws3 = temp_root.path().join("ws3");

            for ws in &[&ws1, &ws2, &ws3] {
                fs::create_dir(ws).unwrap();
                fs::create_dir(ws.join(".beads")).unwrap();
            }

            // Each workspace has 1 P0 bead (equal ranking)
            let p0_bead = |id: &str| Bead {
                id: BeadId::from(id.to_string()),
                title: format!("P0 Bead {}", id),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: vec![],
                workspace: PathBuf::new(),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };

            let workspaces_data = vec![
                (ws1.clone(), vec![p0_bead("ws1-p0")]),
                (ws2.clone(), vec![p0_bead("ws2-p0")]),
                (ws3.clone(), vec![p0_bead("ws3-p0")]),
            ];

            let calls1 = Arc::new(std::sync::Mutex::new(Vec::new()));
            let calls2 = Arc::new(std::sync::Mutex::new(Vec::new()));
            let factory1 = Arc::new(
                FrontierRankingFactory::new(workspaces_data.clone())
                    .with_ready_calls(calls1.clone()),
            );
            let factory2 = Arc::new(
                FrontierRankingFactory::new(workspaces_data).with_ready_calls(calls2.clone()),
            );

            // Create two workers with different IDs
            let home = PathBuf::from("/home/test");

            let temp_dir1 = tempfile::tempdir().unwrap();
            let registry1 = crate::registry::Registry::new(temp_dir1.path());
            let telemetry1 = Telemetry::new("test-worker-1".to_string());

            let strand1 = ExploreStrand::new_with_store_factory(
                vec![ws1.clone(), ws2.clone(), ws3.clone()],
                home.clone(),
                registry1,
                telemetry1,
                "worker-alpha".to_string(),
                factory1,
                300,
            );

            let probe_order =
                strand1.worker_scan_order(vec![ws1.clone(), ws2.clone(), ws3.clone()]);
            let worker2_id = (0..128)
                .map(|index| format!("worker-bravo-{index}"))
                .find(|worker_id| {
                    let candidate = ExploreStrand::new_for_test(
                        vec![ws1.clone(), ws2.clone(), ws3.clone()],
                        home.clone(),
                        crate::registry::Registry::new(tempfile::tempdir().unwrap().path()),
                        Telemetry::new(worker_id.clone()),
                        worker_id.clone(),
                    );
                    candidate.worker_scan_order(vec![ws1.clone(), ws2.clone(), ws3.clone()])
                        != probe_order
                })
                .expect("worker identities should produce more than one frontier rotation");

            let temp_dir2 = tempfile::tempdir().unwrap();
            let registry2 = crate::registry::Registry::new(temp_dir2.path());
            let telemetry2 = Telemetry::new("test-worker-2".to_string());

            let strand2 = ExploreStrand::new_with_store_factory(
                vec![ws1.clone(), ws2.clone(), ws3.clone()],
                home,
                registry2,
                telemetry2,
                worker2_id,
                factory2,
                300,
            );

            let store = DummyStore;

            // Run both strands
            let exclusions = HashSet::from([BeadId::from("ws1-p0".to_string())]);
            let result1 = strand1.evaluate(&store, &exclusions).await;
            let result2 = strand2.evaluate(&store, &exclusions).await;

            // Both should find candidates
            let StrandResult::BeadFound(candidates1) = result1 else {
                panic!("worker-alpha should find candidates");
            };
            let StrandResult::BeadFound(candidates2) = result2 else {
                panic!("worker-bravo should find candidates");
            };

            let workspaces1: HashSet<_> = candidates1.iter().map(|c| &c.workspace).collect();
            let workspaces2: HashSet<_> = candidates2.iter().map(|c| &c.workspace).collect();

            assert_eq!(
                workspaces1.len(),
                2,
                "worker-alpha should find both claimable workspaces"
            );
            assert_eq!(
                workspaces2.len(),
                2,
                "worker-bravo should find both claimable workspaces"
            );
            assert!(
                workspaces1.contains(&&ws2) && workspaces1.contains(&&ws3),
                "worker-alpha should skip the excluded workspace"
            );
            assert!(
                workspaces2.contains(&&ws2) && workspaces2.contains(&&ws3),
                "worker-bravo should skip the excluded workspace"
            );

            let calls1 = calls1.lock().unwrap().clone();
            let calls2 = calls2.lock().unwrap().clone();
            let probe_order2 =
                strand2.worker_scan_order(vec![ws1.clone(), ws2.clone(), ws3.clone()]);
            assert_eq!(calls1, probe_order);
            assert_eq!(calls2, probe_order2);
            assert_ne!(calls1, calls2, "workers should spread their first probes");

            assert_explore_emits_per_workspace_timing_event().await;
            assert_empty_home_roamer_claims_from_a_large_frontier_within_three_cycles().await;
        });
    }

    /// Explore must preserve the difference between contention and an
    /// operational claim failure at the boundary where its candidates enter
    /// the claimer. A race is retryable work and advances to the next Explore
    /// candidate; a backend/CLI failure is an error, does not advance within
    /// the same claim call, and repeated failures escalate through telemetry.
    #[test]
    fn explore_claim_race_advances_but_real_error_escalates() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            fn bead(id: &str, workspace: &Path) -> Bead {
                Bead {
                    id: BeadId::from(id),
                    title: id.to_string(),
                    body: None,
                    priority: 1,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: vec![],
                    workspace: workspace.to_path_buf(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                }
            }

            let temp_root = tempfile::tempdir().unwrap();
            let workspace = temp_root.path().join("remote");
            fs::create_dir_all(workspace.join(".beads")).unwrap();
            let home = temp_root.path().join("home");
            let lost = bead("explore-race-lost", &workspace);
            let next = bead("explore-race-next", &workspace);

            let race_results = Arc::new(std::sync::Mutex::new(VecDeque::from([
                ClaimResult::RaceLost {
                    claimed_by: "other-worker".to_string(),
                },
            ])));
            let race_helper = TestHelper::new("explore-race-test");
            let race_strand = ExploreStrand::new_with_store_factory(
                vec![workspace.clone()],
                home.clone(),
                Registry::new(&temp_root.path().join("race-registry")),
                race_helper.telemetry_handle(),
                "explore-race-test".to_string(),
                Arc::new(
                    FrontierRankingFactory::new(vec![(
                        workspace.clone(),
                        vec![lost.clone(), next.clone()],
                    )])
                    .with_claim_results(race_results.clone()),
                ),
                300,
            );
            let dummy_store = DummyStore;
            let StrandResult::BeadFound(candidates) = race_strand
                .evaluate(&dummy_store, &HashSet::new())
                .await
            else {
                panic!("Explore should return both candidates before the race");
            };
            assert_eq!(
                candidates.iter().map(|candidate| &candidate.id).collect::<Vec<_>>(),
                vec![&lost.id, &next.id]
            );

            let mut race_store =
                FrontierRankingStore::new(workspace.clone(), vec![lost.clone(), next.clone()]);
            race_store.claim_results = Some(race_results);
            let race_store = Arc::new(race_store);
            let claimer = Claimer::new(
                race_store,
                temp_root.path().join("race-locks"),
                5,
                0,
                race_helper.telemetry_handle(),
            );
            let outcome = claimer
                .claim_next(&candidates, "explore-race-test", &HashSet::new(), "explore")
                .await
                .unwrap();
            assert!(matches!(
                outcome,
                crate::types::ClaimOutcome::Claimed(ref claimed) if claimed.id == next.id
            ));

            // The outer worker's next Explore pass carries the race exclusion;
            // the frontier must advance without hiding the remaining bead.
            let StrandResult::BeadFound(remaining) = race_strand
                .evaluate(&dummy_store, &HashSet::from([lost.id.clone()]))
                .await
            else {
                panic!("Explore should advance past a race-lost bead");
            };
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].id, next.id);
            race_helper.sync().await;
            assert_eq!(race_helper.events_by_type("bead.claim.race_lost").len(), 1);
            assert!(race_helper
                .events_by_type("bead.claim.error_threshold")
                .is_empty());

            let error_bead = bead("explore-claim-error", &workspace);
            let error_next = bead("explore-claim-next", &workspace);
            let error_results = Arc::new(std::sync::Mutex::new(VecDeque::from([
                ClaimResult::ClaimError {
                    reason: "CLI claim failed: exit status 1".to_string(),
                },
                ClaimResult::ClaimError {
                    reason: "CLI claim failed: exit status 1".to_string(),
                },
                ClaimResult::ClaimError {
                    reason: "CLI claim failed: exit status 1".to_string(),
                },
            ])));
            let error_helper = TestHelper::new("explore-error-test");
            let error_strand = ExploreStrand::new_with_store_factory(
                vec![workspace.clone()],
                home,
                Registry::new(&temp_root.path().join("error-registry")),
                error_helper.telemetry_handle(),
                "explore-error-test".to_string(),
                Arc::new(
                    FrontierRankingFactory::new(vec![(
                        workspace.clone(),
                        vec![error_bead.clone(), error_next],
                    )])
                    .with_claim_results(error_results.clone()),
                ),
                300,
            );
            let StrandResult::BeadFound(error_candidates) = error_strand
                .evaluate(&dummy_store, &HashSet::new())
                .await
            else {
                panic!("Explore should return the operational-error candidate");
            };

            let mut error_store = FrontierRankingStore::new(workspace, vec![error_bead.clone()]);
            error_store.claim_results = Some(error_results.clone());
            let error_store = Arc::new(error_store);
            let error_claimer = Claimer::new(
                error_store,
                temp_root.path().join("error-locks"),
                5,
                0,
                error_helper.telemetry_handle(),
            );
            let first = error_claimer
                .claim_next(
                    &error_candidates,
                    "explore-error-test",
                    &HashSet::new(),
                    "explore",
                )
                .await
                .unwrap();
            assert!(matches!(first, crate::types::ClaimOutcome::StoreError(_)));
            assert_eq!(
                error_results.lock().unwrap().len(),
                2,
                "a real claim error must stop the candidate loop rather than trying the next Explore bead"
            );

            for attempt in 2..=3 {
                let result = error_claimer
                    .claim_one(
                        &error_candidates[0].id,
                        "explore-error-test",
                        &HashSet::new(),
                        Some("explore"),
                    )
                    .await
                    .unwrap();
                if attempt < 3 {
                    assert!(matches!(result, ClaimResult::ClaimError { .. }));
                } else {
                    assert!(matches!(result, ClaimResult::Suspect { consecutive_errors: 3, .. }));
                }
            }
            error_helper.sync().await;
            assert_eq!(error_helper.events_by_type("bead.claim.failed").len(), 3);
            let thresholds = error_helper.events_by_type("bead.claim.error_threshold");
            assert_eq!(thresholds.len(), 1);
            assert_eq!(thresholds[0].data["consecutive_errors"], serde_json::json!(3));
            assert!(error_helper
                .events_by_type("bead.claim.race_lost")
                .is_empty());
        });
    }

    /// Test that a workspace with one P0 ready bead outranks one with ten P3 beads.
    #[test]
    fn frontier_ranking_p0_count_trumps_total_ready_count() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();

            // Create two workspaces
            let ws_p0 = temp_root.path().join("ws-p0");
            let ws_p3 = temp_root.path().join("ws-p3");

            for ws in &[&ws_p0, &ws_p3] {
                fs::create_dir(ws).unwrap();
                fs::create_dir(ws.join(".beads")).unwrap();
            }

            // ws_p0: 1 P0 bead
            let p0_bead = Bead {
                id: BeadId::from("p0-bead".to_string()),
                title: "P0 Bead".to_string(),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: vec![],
                workspace: PathBuf::new(),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };

            // ws_p3: 10 P3 beads
            let p3_beads: Vec<Bead> = (0..10)
                .map(|i| Bead {
                    id: BeadId::from(format!("p3-bead-{}", i)),
                    title: format!("P3 Bead {}", i),
                    body: None,
                    priority: 3,
                    status: BeadStatus::Open,
                    assignee: None,
                    labels: vec![],
                    workspace: PathBuf::new(),
                    dependencies: vec![],
                    dependents: vec![],
                    comments: vec![],
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                })
                .collect();

            let workspaces_data = vec![(ws_p0.clone(), vec![p0_bead]), (ws_p3.clone(), p3_beads)];

            let factory = Arc::new(FrontierRankingFactory::new(workspaces_data));

            let home = PathBuf::from("/home/test");
            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());

            let strand = ExploreStrand::new_with_store_factory(
                vec![ws_p0.clone(), ws_p3.clone()],
                home,
                registry,
                telemetry,
                "test-worker".to_string(),
                factory,
                300,
            );

            let store = DummyStore;
            let result = strand.evaluate(&store, &HashSet::new()).await;

            let StrandResult::BeadFound(candidates) = result else {
                panic!("should find candidates");
            };

            // The P0 workspace should be ranked first
            // (P0 count is primary sort key, not total ready count)
            assert_eq!(
                candidates[0].workspace, ws_p0,
                "workspace with 1 P0 bead should outrank workspace with 10 P3 beads"
            );
        });
    }

    /// Test that frontier ranking ordering is deterministic across runs.
    #[test]
    fn frontier_ranking_is_deterministic_across_runs() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();

            // Create multiple workspaces with varying bead priorities
            let workspaces: Vec<PathBuf> = (0..5)
                .map(|i| {
                    let ws = temp_root.path().join(format!("ws{}", i));
                    fs::create_dir(&ws).unwrap();
                    fs::create_dir(ws.join(".beads")).unwrap();
                    ws
                })
                .collect();

            // Give each workspace a different bead profile
            let workspaces_data: Vec<(PathBuf, Vec<Bead>)> = workspaces
                .iter()
                .enumerate()
                .map(|(i, ws)| {
                    let beads = match i {
                        0 => vec![Bead {
                            // ws0: 1 P0, 1 P3
                            id: BeadId::from("ws0-p0".to_string()),
                            title: "P0".to_string(),
                            body: None,
                            priority: 0,
                            status: BeadStatus::Open,
                            assignee: None,
                            labels: vec![],
                            workspace: PathBuf::new(),
                            dependencies: vec![],
                            dependents: vec![],
                            comments: vec![],
                            created_at: Utc::now(),
                            updated_at: Utc::now(),
                        }],
                        1 => (0..2)
                            .map(|j| Bead {
                                id: BeadId::from(format!("ws1-p{}", j)),
                                title: format!("P{}", j),
                                body: None,
                                priority: j as u8,
                                status: BeadStatus::Open,
                                assignee: None,
                                labels: vec![],
                                workspace: PathBuf::new(),
                                dependencies: vec![],
                                dependents: vec![],
                                comments: vec![],
                                created_at: Utc::now(),
                                updated_at: Utc::now(),
                            })
                            .collect(),
                        2 => (0..3)
                            .map(|j| Bead {
                                id: BeadId::from(format!("ws2-p{}", j)),
                                title: format!("P{}", j),
                                body: None,
                                priority: j as u8,
                                status: BeadStatus::Open,
                                assignee: None,
                                labels: vec![],
                                workspace: PathBuf::new(),
                                dependencies: vec![],
                                dependents: vec![],
                                comments: vec![],
                                created_at: Utc::now(),
                                updated_at: Utc::now(),
                            })
                            .collect(),
                        3 => (0..1)
                            .map(|j| Bead {
                                id: BeadId::from(format!("ws3-p{}", j)),
                                title: format!("P{}", j),
                                body: None,
                                priority: (j + 2) as u8,
                                status: BeadStatus::Open,
                                assignee: None,
                                labels: vec![],
                                workspace: PathBuf::new(),
                                dependencies: vec![],
                                dependents: vec![],
                                comments: vec![],
                                created_at: Utc::now(),
                                updated_at: Utc::now(),
                            })
                            .collect(),
                        _ => vec![],
                    };
                    (ws.clone(), beads)
                })
                .collect();

            let factory = Arc::new(FrontierRankingFactory::new(workspaces_data));

            let home = PathBuf::from("/home/test");

            // Run the same worker twice with the same configuration
            let mut first_order = None;

            for run in 0..2 {
                let temp_dir = tempfile::tempdir().unwrap();
                let registry = crate::registry::Registry::new(temp_dir.path());
                let telemetry = Telemetry::new(format!("test-worker-{}", run));

                let strand = ExploreStrand::new_with_store_factory(
                    workspaces.clone(),
                    home.clone(),
                    registry,
                    telemetry,
                    "same-worker-id".to_string(),
                    factory.clone(),
                    300,
                );

                let store = DummyStore;
                let result = strand.evaluate(&store, &HashSet::new()).await;

                let StrandResult::BeadFound(candidates) = result else {
                    panic!("run {} should find candidates", run);
                };

                let order: Vec<PathBuf> = candidates.iter().map(|b| b.workspace.clone()).collect();

                if run == 0 {
                    first_order = Some(order);
                } else {
                    let first_order = first_order.as_ref().unwrap();
                    assert_eq!(
                        &order, first_order,
                        "frontier ranking should produce identical ordering across runs"
                    );
                }
            }
        });
    }

    /// Test that oldest bead age is used as a tiebreaker (descending order).
    #[test]
    fn frontier_ranking_oldest_bead_age_is_tiebreaker() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();

            let ws1 = temp_root.path().join("ws1");
            let ws2 = temp_root.path().join("ws2");

            for ws in &[&ws1, &ws2] {
                fs::create_dir(ws).unwrap();
                fs::create_dir(ws.join(".beads")).unwrap();
            }

            // Both workspaces have 1 P0 bead with same ready count
            // ws1 has older bead
            let old_p0 = Bead {
                id: BeadId::from("old-p0".to_string()),
                title: "Old P0".to_string(),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: vec![],
                workspace: PathBuf::new(),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now() - chrono::Duration::hours(24), // 1 day old
                updated_at: Utc::now(),
            };

            let new_p0 = Bead {
                id: BeadId::from("new-p0".to_string()),
                title: "New P0".to_string(),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: vec![],
                workspace: PathBuf::new(),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now() - chrono::Duration::minutes(30), // 30 min old
                updated_at: Utc::now(),
            };

            let workspaces_data = vec![(ws1.clone(), vec![old_p0]), (ws2.clone(), vec![new_p0])];

            let factory = Arc::new(FrontierRankingFactory::new(workspaces_data));

            let home = PathBuf::from("/home/test");
            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());

            let strand = ExploreStrand::new_with_store_factory(
                vec![ws1.clone(), ws2.clone()],
                home,
                registry,
                telemetry,
                "test-worker".to_string(),
                factory,
                300,
            );

            let store = DummyStore;
            let result = strand.evaluate(&store, &HashSet::new()).await;

            let StrandResult::BeadFound(candidates) = result else {
                panic!("should find candidates");
            };

            // ws1 (with older bead) should rank first
            assert_eq!(
                candidates[0].workspace, ws1,
                "workspace with older ready bead should rank higher"
            );
        });
    }

    /// Test that path is used as final tiebreaker (ascending order).
    #[test]
    fn frontier_ranking_path_is_final_tiebreaker() {
        let runtime = create_test_runtime();
        runtime.block_on(async {
            let temp_root = tempfile::tempdir().unwrap();

            let ws_a = temp_root.path().join("aaa-workspace");
            let ws_z = temp_root.path().join("zzz-workspace");

            for ws in &[&ws_a, &ws_z] {
                fs::create_dir(ws).unwrap();
                fs::create_dir(ws.join(".beads")).unwrap();
            }

            // Both have identical bead profiles (same P0 count, ready count, age)
            let same_bead = Bead {
                id: BeadId::from("same-bead".to_string()),
                title: "Same".to_string(),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: vec![],
                workspace: PathBuf::new(),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };

            let workspaces_data = vec![
                (ws_a.clone(), vec![same_bead.clone()]),
                (ws_z.clone(), vec![same_bead]),
            ];

            let factory = Arc::new(FrontierRankingFactory::new(workspaces_data));

            let home = PathBuf::from("/home/test");
            let temp_dir = tempfile::tempdir().unwrap();
            let registry = crate::registry::Registry::new(temp_dir.path());
            let telemetry = Telemetry::new("test-worker".to_string());

            let strand = ExploreStrand::new_with_store_factory(
                vec![ws_a.clone(), ws_z.clone()],
                home,
                registry,
                telemetry,
                "test-worker".to_string(),
                factory,
                300,
            );

            let store = DummyStore;
            let result = strand.evaluate(&store, &HashSet::new()).await;

            let StrandResult::BeadFound(candidates) = result else {
                panic!("should find candidates");
            };

            // ws_a (alphabetically first) should rank first
            assert_eq!(
                candidates[0].workspace, ws_a,
                "workspace with alphabetically first path should rank higher when all else is equal"
            );
        });
    }

    async fn assert_infra_work_is_admitted_and_internal_artifacts_are_named() {
        fn bead(id: &str, labels: &[&str], body: &str) -> Bead {
            Bead {
                id: BeadId::from(id.to_string()),
                title: id.to_string(),
                body: Some(body.to_string()),
                priority: 1,
                status: BeadStatus::Open,
                assignee: None,
                labels: labels.iter().map(|label| (*label).to_string()).collect(),
                workspace: PathBuf::new(),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        }

        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote");
        fs::create_dir_all(remote.join(".beads")).unwrap();
        let state = tempfile::tempdir().unwrap();
        let helper = TestHelper::new("infra-label-regression");
        let strand = ExploreStrand::new_with_store_factory(
            vec![remote.clone()],
            root.path().join("home"),
            Registry::new(state.path()),
            helper.telemetry_handle(),
            "infra-label-regression".to_string(),
            Arc::new(FrontierRankingFactory::new(vec![(
                remote,
                vec![
                    bead(
                        "ordinary-infra",
                        &["infra", "phase:1"],
                        "Repair bead filtering in the application.",
                    ),
                    bead("new-internal", &["needle-internal"], "Operator alert."),
                    bead(
                        "legacy-internal",
                        &["infra"],
                        "## Gate Execution Error\nGate failed.",
                    ),
                ],
            )])),
            300,
        );

        let result = strand.evaluate(&DummyStore, &HashSet::new()).await;
        let StrandResult::BeadFound(candidates) = result else {
            panic!("ordinary infra work should be admitted: {result:?}");
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id.as_ref(), "ordinary-infra");

        helper.sync().await;
        let summaries = helper.events_by_type("explore.scan_summary");
        assert_eq!(summaries.len(), 1);
        let reasons = summaries[0].data["exclusion_reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|reason| reason == "internal_artifact_2"));
        assert!(reasons
            .iter()
            .any(|reason| reason == "internal_artifact:new-internal"));
        assert!(reasons
            .iter()
            .any(|reason| reason == "internal_artifact:legacy-internal"));
        assert!(!reasons.iter().any(|reason| reason == "filtered_2"));
    }

    // ── Reserved lanes (N-T59, needle-bc162127) ──────────────────────────────

    #[tokio::test]
    async fn nt59_explore_never_admits_an_unlabelled_bead_for_a_lane_worker() {
        fn candidate(id: &str, labels: Vec<&str>) -> Bead {
            Bead {
                id: BeadId::from(id.to_string()),
                title: id.to_string(),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: labels.into_iter().map(|s| s.to_string()).collect(),
                workspace: fixture_root("nt59-remote"),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        }

        let temp_root = tempfile::tempdir().unwrap();
        let pinned = vec![temp_root.path().to_path_buf()];
        let home = temp_root.path().join("home");
        let filters = Filters {
            assignee: None,
            exclude_labels: vec![
                "deferred".to_string(),
                "human".to_string(),
                "blocked".to_string(),
            ],
            exclude_ids: HashSet::new(),
        };
        let candidates = vec![
            candidate("unlabelled", vec![]),
            candidate("lane-bead", vec!["learning-loop"]),
            candidate("lane-blocked", vec!["learning-loop", "blocked"]),
        ];

        // `when_empty: normal` deliberately: the fallback governs Pluck's
        // home-workspace selection, never Explore's admission, so a roaming
        // lane worker cannot quietly leave its lane.
        let lane_worker = make_test_explore_strand(true, pinned.clone(), home.clone()).with_lane(
            Some(crate::config::PluckLaneConfig {
                label: "learning-loop".to_string(),
                workers: vec!["test-worker".to_string()],
                when_empty: crate::config::LaneWhenEmpty::Normal,
            }),
        );
        let admitted = lane_worker
            .admit_candidates(&DummyStore, candidates.clone(), &filters)
            .await;
        let ids: Vec<String> = admitted
            .candidates
            .iter()
            .map(|b| b.id.to_string())
            .collect();
        assert_eq!(
            ids,
            vec!["lane-bead".to_string()],
            "a lane worker roaming other workspaces must see only its lane's beads"
        );

        let ordinary = make_test_explore_strand(true, pinned, home);
        let admitted = ordinary
            .admit_candidates(&DummyStore, candidates, &filters)
            .await;
        let ids: Vec<String> = admitted
            .candidates
            .iter()
            .map(|b| b.id.to_string())
            .collect();
        assert_eq!(
            ids,
            vec!["unlabelled".to_string(), "lane-bead".to_string()],
            "an ordinary worker's admission must be unchanged, lane beads included"
        );
    }

    /// Regression for needle-5e98691f, on the path that leaked: the global
    /// roster binds the worker, but its home workspace's `.needle.yaml`
    /// overrides `strands.pluck` without a `lanes` key (as
    /// /home/coding/NEEDLE/.needle.yaml does). The pre-fix workspace merge
    /// replaced the whole `PluckConfig`, so the roster was gone before
    /// `StrandRunner::from_config` ever resolved `lane_for`, and Explore
    /// admitted an unlabelled remote bead for the lane-bound worker. The
    /// merge runs for real here, and the binding it leaves must make
    /// admission reject the unlabelled candidate.
    #[tokio::test]
    async fn workspace_pluck_override_leaves_explore_lane_bound() {
        // The workspace layer exactly as NEEDLE's file declares it: a pluck
        // block, no `lanes` key.
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join(".needle.yaml"),
            "strands:\n  pluck:\n    exclude_labels: []\n    split_after_failures: 0\n",
        )
        .unwrap();
        let overrides = crate::config::ConfigLoader::load_workspace(ws.path())
            .unwrap()
            .expect("the workspace file declares a pluck block");
        let mut config = crate::config::Config::default();
        config.strands.pluck.lanes = vec![crate::config::PluckLaneConfig {
            label: "subgov-codex-productive".to_string(),
            workers: vec!["codex-sol-pdftract".to_string()],
            when_empty: crate::config::LaneWhenEmpty::Idle,
        }];
        let mut sources = crate::config::SourceMap::new();
        crate::config::ConfigLoader::apply_workspace(
            &mut config,
            &overrides,
            ws.path(),
            &mut sources,
        );

        // Bind exactly as `StrandRunner::from_config` does.
        let lane = config
            .strands
            .pluck
            .lane_for("codex-gpt-6-sol-xhigh-codex-sol-pdftract")
            .expect("the workspace pluck override must not unbind the worker")
            .clone();

        fn candidate(id: &str, labels: Vec<&str>) -> Bead {
            Bead {
                id: BeadId::from(id.to_string()),
                title: id.to_string(),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: labels.into_iter().map(|s| s.to_string()).collect(),
                workspace: fixture_root("lane-merge-remote"),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        }

        let temp_root = tempfile::tempdir().unwrap();
        let pinned = vec![temp_root.path().to_path_buf()];
        let home = temp_root.path().join("home");
        let filters = Filters {
            assignee: None,
            exclude_labels: vec![
                "deferred".to_string(),
                "human".to_string(),
                "blocked".to_string(),
            ],
            exclude_ids: HashSet::new(),
        };

        let strand = make_test_explore_strand(true, pinned, home).with_lane(Some(lane));
        let admitted = strand
            .admit_candidates(
                &DummyStore,
                vec![candidate("readling-bf50da3d", vec![])],
                &filters,
            )
            .await;
        assert!(
            admitted.candidates.is_empty(),
            "a lane-bound worker whose binding survived the workspace merge must \
             claim nothing in a remote workspace whose only ready bead lacks the \
             lane label"
        );
    }

    /// Candidate-level claimability: a bead named in `filters.exclude_ids` is
    /// dropped before ranking/aggregation, so an excluded candidate can never
    /// make its workspace look claimable ahead of one with real work.
    #[tokio::test]
    async fn admit_candidates_drops_excluded_ids() {
        fn candidate(id: &str) -> Bead {
            Bead {
                id: BeadId::from(id.to_string()),
                title: id.to_string(),
                body: None,
                priority: 0,
                status: BeadStatus::Open,
                assignee: None,
                labels: vec![],
                workspace: fixture_root("excluded-ids-remote"),
                dependencies: vec![],
                dependents: vec![],
                comments: vec![],
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        }

        let temp_root = tempfile::tempdir().unwrap();
        let pinned = vec![temp_root.path().to_path_buf()];
        let home = temp_root.path().join("home");
        let filters = Filters {
            assignee: None,
            exclude_labels: vec![
                "deferred".to_string(),
                "human".to_string(),
                "blocked".to_string(),
            ],
            exclude_ids: HashSet::from([BeadId::from("already-tried".to_string())]),
        };
        let candidates = vec![candidate("already-tried"), candidate("fresh-work")];

        let strand = make_test_explore_strand(true, pinned, home);
        let admitted = strand
            .admit_candidates(&DummyStore, candidates, &filters)
            .await;
        let ids: Vec<String> = admitted
            .candidates
            .iter()
            .map(|b| b.id.to_string())
            .collect();
        assert_eq!(
            ids,
            vec!["fresh-work".to_string()],
            "the excluded candidate must be dropped; only claimable work survives admission"
        );
    }
}
