//! Atomic bead claiming with per-workspace flock serialization.
//!
//! The Claimer wraps `BeadStore.claim()` with coordination that prevents
//! thundering herd. A per-workspace flock serializes claim operations so
//! workers take turns rather than racing on the same bead.
//!
//! Depends on: `types`, `bead_store`, `telemetry`.

use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use fs2::FileExt;

use crate::bead_store::BeadStore;
use crate::build_status::{BuildStatusChecker, CiWorkflowRun};
use crate::telemetry::{EventKind, Telemetry};
use crate::types::{Bead, BeadId, BeadStatus, ClaimOutcome, ClaimResult, ClaimStatus};

/// Flock timeout: maximum time to wait for the workspace lock.
const FLOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Flock poll interval: time between lock acquisition attempts.
const FLOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum time a live claim verification may wait for the target backend.
///
/// Verification is a precondition for spawning an agent. An unavailable or
/// hung backend must therefore fail closed instead of holding the dispatch
/// at an unbounded await.
pub(crate) const CLAIM_VERIFICATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Number of consecutive claim errors before marking a bead suspect.
const CLAIM_ERROR_THRESHOLD: u32 = 3;

/// Maximum claim-related history entries allowed before a bead is quarantined.
///
/// A single claim can append more than one history entry (for example,
/// `claimed` plus `assignee_changed`), so this is intentionally a hard safety
/// budget rather than a claim-attempt count.  The backend is checked before
/// each mutation whenever it exposes event history.
const MAX_CLAIM_EVENTS_PER_BEAD: u32 = 100;

/// A small, shared rolling window of accepted fleet claims. The ledger lives
/// under NEEDLE's state root so all workers on the host see the same share.
const TIER_CLAIM_WINDOW: usize = 100;

#[derive(serde::Serialize, serde::Deserialize)]
struct TierClaimRecord {
    workspace: PathBuf,
    timestamp: chrono::DateTime<Utc>,
}

fn with_tier_claim_lock<T>(root: &Path, run: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    std::fs::create_dir_all(root)
        .with_context(|| format!("cannot create tier claim root {}", root.display()))?;
    let lock_path = root.join("tier-claims.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open tier claim lock {}", lock_path.display()))?;
    lock.lock_exclusive()
        .with_context(|| format!("cannot lock tier claim ledger {}", lock_path.display()))?;
    let result = run(&root.join("tier-claims.json"));
    let unlock = FileExt::unlock(&lock);
    result.and_then(|value| {
        unlock.context("cannot unlock tier claim ledger")?;
        Ok(value)
    })
}

fn read_tier_claim_records(path: &Path) -> Result<Vec<TierClaimRecord>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("cannot parse tier claim ledger {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => {
            Err(error).with_context(|| format!("cannot read tier claim ledger {}", path.display()))
        }
    }
}

pub(crate) fn recent_claim_workspaces(root: &Path) -> Result<Vec<PathBuf>> {
    with_tier_claim_lock(root, |path| {
        Ok(read_tier_claim_records(path)?
            .into_iter()
            .map(|record| record.workspace)
            .collect())
    })
}

pub(crate) fn record_tier_claim(root: &Path, workspace: &Path) -> Result<()> {
    with_tier_claim_lock(root, |path| {
        let mut records = read_tier_claim_records(path)?;
        records.push(TierClaimRecord {
            workspace: workspace.to_path_buf(),
            timestamp: Utc::now(),
        });
        if records.len() > TIER_CLAIM_WINDOW {
            records.drain(..records.len() - TIER_CLAIM_WINDOW);
        }
        let next = path.with_extension("json.next");
        std::fs::write(&next, serde_json::to_vec(&records)?)
            .with_context(|| format!("cannot write tier claim ledger {}", next.display()))?;
        std::fs::rename(&next, path)
            .with_context(|| format!("cannot publish tier claim ledger {}", path.display()))
    })
}

/// Read a claim status with the bounded timeout used by every verification
/// stage. Keeping this at the store boundary prevents one caller from
/// accidentally treating a hung target backend as an unverifiable-but-safe
/// success path.
pub(crate) async fn claim_status_with_timeout(
    store: &dyn BeadStore,
    bead_id: &BeadId,
) -> Result<ClaimStatus> {
    tokio::time::timeout(CLAIM_VERIFICATION_TIMEOUT, store.claim_status(bead_id))
        .await
        .map_err(|_| {
            anyhow!(
                "claim verification query timed out after {}s for bead {}",
                CLAIM_VERIFICATION_TIMEOUT.as_secs(),
                bead_id
            )
        })?
}

/// Claim-time circuit breaker for a workspace whose build is failing.
///
/// A gate that is permanently red carries no signal, so workers learn to
/// route around it: 575 recorded DoD bypasses and 35 consecutive red
/// `needle-ci` runs happened while work kept landing on a broken main. This
/// gate is the stop. When the newest run of the workspace's CI workflow has
/// failed, a claim is refused unless the bead carries a bypass label — a
/// build-fix bead must stay claimable, because the fix is the way back to
/// green.
///
/// The gate fails open. A pending run, a template that has never run, and a
/// CI endpoint that cannot be reached are all "no verdict", and no verdict
/// never blocks a claim: the alternative turns every CI outage into a fleet-
/// wide work stoppage, which is the opposite failure to the one this exists
/// to prevent.
pub struct CircuitGate {
    checker: BuildStatusChecker,
    /// Workspace whose build state the gate guards.
    workspace: PathBuf,
    /// Labels that keep a bead claimable while the circuit is open.
    bypass_labels: Vec<String>,
    /// CI template to consult. Derived from the workspace's git remote when
    /// left unset; pinning it spares the subprocess and keeps tests hermetic.
    template: Option<String>,
}

/// What the gate decided about one claim attempt.
#[derive(Debug, Clone)]
enum CircuitVerdict {
    /// The claim may proceed: no verdict, an open-and-shut pass, or a bead
    /// that carries a bypass label.
    Admit,
    /// The claim is refused: the circuit is open and the bead does not fix it.
    Refuse(Box<CircuitRefusal>),
}

/// The evidence behind a refusal, for the reason string and telemetry.
#[derive(Debug, Clone)]
struct CircuitRefusal {
    workspace: PathBuf,
    template: String,
    run: CiWorkflowRun,
    bypass_labels: Vec<String>,
    failing_sha: String,
}

impl CircuitRefusal {
    /// Human-readable refusal reason, recorded on the claim attempt.
    fn reason(&self) -> String {
        format!(
            "circuit open: {} ({}) ended {} in {}; only beads labeled {:?} are claimable until CI is green (sha {})",
            self.run.name,
            self.template,
            self.run.phase,
            self.workspace.display(),
            self.bypass_labels,
            self.failing_sha,
        )
    }
}

impl CircuitGate {
    /// Gate the claims of `workspace` on its CI workflow, keeping beads
    /// labeled with any of `bypass_labels` claimable while the circuit is
    /// open.
    pub fn new(
        checker: BuildStatusChecker,
        workspace: PathBuf,
        bypass_labels: Vec<String>,
    ) -> Self {
        Self {
            checker,
            workspace,
            bypass_labels,
            template: None,
        }
    }

    /// Pin the CI workflow template instead of deriving it from the
    /// workspace's git remote on every verdict.
    pub fn with_template(mut self, template: impl Into<String>) -> Self {
        self.template = Some(template.into());
        self
    }

    /// Decide whether `bead` may be claimed right now.
    ///
    /// The gate only covers beads belonging to its own workspace. A bead from
    /// another repository is that repository's circuit to trip, never this
    /// one's — circuit state is per-workspace and never couples workspaces
    /// together.
    async fn verdict(&self, bead: &Bead) -> CircuitVerdict {
        if !self.covers(bead) {
            return CircuitVerdict::Admit;
        }
        let workspace = self.workspace_for(bead);
        // Without a nameable CI template there is no verdict to fail on.
        let template = match &self.template {
            Some(template) => template.clone(),
            None => match crate::build_status::template_for_workspace(&workspace).await {
                Ok(template) => template,
                Err(error) => {
                    tracing::debug!(
                        workspace = %workspace.display(),
                        error = %error,
                        "No CI workflow template for workspace; circuit gate admits the claim"
                    );
                    return CircuitVerdict::Admit;
                }
            },
        };

        let commit_sha = crate::build_status::main_branch_sha(&workspace).await;
        let Some(run) = (if self.template.is_some() {
            self.checker.newest_run_for_template(&template).await
        } else {
            self.checker
                .newest_run_for_workspace(&workspace, &template, commit_sha.as_deref())
                .await
        }) else {
            return CircuitVerdict::Admit;
        };
        if run.status().is_passing() || run.status().is_unknown() {
            tracing::debug!(
                workspace = %workspace.display(),
                workflow = %run.name,
                phase = %run.phase,
                "CI circuit closed; claim proceeds"
            );
            return CircuitVerdict::Admit;
        }
        if self.bypasses(bead) {
            tracing::info!(
                workspace = %workspace.display(),
                bead_id = %bead.id,
                labels = ?bead.labels,
                workflow = %run.name,
                phase = %run.phase,
                "CI circuit is open but the bead carries a bypass label; claim proceeds"
            );
            return CircuitVerdict::Admit;
        }

        let failing_sha = run
            .commit_sha
            .clone()
            .or(commit_sha)
            .unwrap_or_else(|| "unknown".to_string());
        CircuitVerdict::Refuse(Box::new(CircuitRefusal {
            workspace,
            template,
            run,
            bypass_labels: self.bypass_labels.clone(),
            failing_sha,
        }))
    }

    /// Whether this gate has jurisdiction over `bead`.
    ///
    /// Beads from the home store come back with an unset source path; an
    /// explicit path counts only when it *is* the gated workspace.
    fn covers(&self, bead: &Bead) -> bool {
        workspace_is_unset(&bead.workspace) || bead.workspace == self.workspace
    }

    fn workspace_for(&self, bead: &Bead) -> PathBuf {
        if workspace_is_unset(&bead.workspace) {
            self.workspace.clone()
        } else {
            bead.workspace.clone()
        }
    }

    /// Whether `bead` is a way back to green (carries a bypass label).
    fn bypasses(&self, bead: &Bead) -> bool {
        bead.labels.iter().any(|label| {
            label.eq_ignore_ascii_case("ci-red")
                || self
                    .bypass_labels
                    .iter()
                    .any(|allowed| label.eq_ignore_ascii_case(allowed))
        })
    }
}

/// Whether a bead's recorded workspace is unset (empty or cwd-relative ".").
fn workspace_is_unset(path: &Path) -> bool {
    path.as_os_str().is_empty() || path == std::path::Path::new(".")
}

/// The resolved target-workspace bead store for a bead in flight.
///
/// Captured once at selection/claim time — when the worker resolves and opens
/// the store a claim will land in — and threaded unchanged into the
/// dispatch-time claim verification. Bead IDs are only unique per store, so a
/// remote-workspace bead's ID can collide with an unrelated bead in the
/// worker's home store; verifying against anything but the store the claim was
/// made through can therefore answer "still claimed" about a different bead.
///
/// The store is carried as an owned handle precisely so it is never
/// reconstructed from a path and never silently downgraded to the home store:
/// a caller without a context must abort, not fall back.
#[derive(Clone)]
pub struct ResolvedStoreContext {
    store: Arc<dyn BeadStore>,
    workspace: PathBuf,
}

impl ResolvedStoreContext {
    /// Bind a resolved store to the workspace it was opened for.
    pub fn new(store: Arc<dyn BeadStore>, workspace: PathBuf) -> Self {
        ResolvedStoreContext { store, workspace }
    }

    /// The store the claim was resolved against.
    pub fn store(&self) -> Arc<dyn BeadStore> {
        Arc::clone(&self.store)
    }

    /// The workspace this store was resolved for (telemetry/diagnostic use).
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Stable, non-path identifier used to bind a claim handle to this target
    /// store without copying unrelated filesystem state into telemetry.
    pub fn workspace_identity(&self) -> String {
        use sha2::{Digest, Sha256};
        let canonical =
            std::fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone());
        let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
        format!("sha256:{digest:x}")
    }
}

/// The secret fencing credential returned by a backend claim.
///
/// Its debug representation is always redacted. Do not add `Serialize` or a
/// `Display` implementation: durable telemetry and prompts use
/// [`ClaimHandleMetadata`] instead.
#[derive(Clone, PartialEq, Eq)]
pub struct FencingCredential(String);

impl FencingCredential {
    /// Construct a credential from a claim or renewal response.
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    /// Borrow the exact opaque credential for one guarded backend request.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for FencingCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FencingCredential(<redacted>)")
    }
}

/// Negotiated claim protections for one target backend.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ClaimCapabilities {
    /// The backend atomically issues fencing credentials with claims.
    pub fenced_claim: bool,
    /// The backend supports compare-and-swap lease renewal.
    pub renewable_lease: bool,
    /// Claim-owned writes reject stale fencing credentials.
    pub guarded_mutations: bool,
    /// Credentials can be sent to the backend without appearing in argv.
    pub credential_stdin: bool,
}

impl ClaimCapabilities {
    /// Whether the backend can safely keep this attempt protected for its
    /// full lifetime, including non-argv credential transport.
    pub fn fully_fenced(&self) -> bool {
        self.fenced_claim && self.renewable_lease && self.guarded_mutations && self.credential_stdin
    }
}

/// Safe, non-secret identity of one worker's claim, held from claim to outcome.
///
/// `starting_revision` never changes. `current_revision`, credential, and
/// expiry change together only after the backend confirms a renewal using the
/// previous credential as its compare-and-swap value.
#[derive(Clone, PartialEq, Eq)]
pub struct ClaimHandle {
    pub bead_id: BeadId,
    pub target_workspace_identity: String,
    pub assignee: String,
    pub starting_revision: Option<u64>,
    pub current_revision: Option<u64>,
    pub claim_epoch: Option<u64>,
    fencing_credential: Option<FencingCredential>,
    pub lease_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub capabilities: ClaimCapabilities,
}

impl std::fmt::Debug for ClaimHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClaimHandle")
            .field("bead_id", &self.bead_id)
            .field("target_workspace_identity", &self.target_workspace_identity)
            .field("assignee", &self.assignee)
            .field("starting_revision", &self.starting_revision)
            .field("current_revision", &self.current_revision)
            .field("claim_epoch", &self.claim_epoch)
            .field("fencing_credential", &self.fencing_credential)
            .field("lease_expires_at", &self.lease_expires_at)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

impl ClaimHandle {
    /// Create an explicitly unprotected legacy handle. The absence of fencing
    /// is represented in capabilities and is never inferred from a later read.
    pub fn unprotected(
        bead_id: BeadId,
        target_workspace_identity: String,
        assignee: String,
        revision: Option<u64>,
        claim_epoch: Option<u64>,
        capabilities: ClaimCapabilities,
    ) -> Self {
        Self {
            bead_id,
            target_workspace_identity,
            assignee,
            starting_revision: revision,
            current_revision: revision,
            claim_epoch,
            fencing_credential: None,
            lease_expires_at: None,
            capabilities,
        }
    }

    /// Construct a protected handle from the backend's successful claim
    /// response, never from a later query for the current owner's token.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fenced(
        bead_id: BeadId,
        target_workspace_identity: String,
        assignee: String,
        revision: Option<u64>,
        claim_epoch: Option<u64>,
        fencing_credential: String,
        lease_expires_at: chrono::DateTime<chrono::Utc>,
        capabilities: ClaimCapabilities,
    ) -> Self {
        Self {
            bead_id,
            target_workspace_identity,
            assignee,
            starting_revision: revision,
            current_revision: revision,
            claim_epoch,
            fencing_credential: Some(FencingCredential::new(fencing_credential)),
            lease_expires_at: Some(lease_expires_at),
            capabilities,
        }
    }

    /// Whether this handle is a negotiated, renewable fenced claim.
    pub fn is_protected(&self) -> bool {
        self.capabilities.fenced_claim
            && self.capabilities.renewable_lease
            && self.capabilities.guarded_mutations
            && self.capabilities.credential_stdin
            && self.fencing_credential.is_some()
            && self.lease_expires_at.is_some()
    }

    /// The exact current credential for one guarded store operation.
    pub(crate) fn fencing_credential(&self) -> Option<&FencingCredential> {
        self.fencing_credential.as_ref()
    }

    /// Immutable, redacted fields suitable for prompt context, telemetry,
    /// trace metadata, and attempt resolution.
    pub fn metadata(&self) -> ClaimHandleMetadata {
        ClaimHandleMetadata {
            bead_id: self.bead_id.clone(),
            target_workspace_identity: self.target_workspace_identity.clone(),
            assignee: self.assignee.clone(),
            starting_revision: self.starting_revision,
            current_revision: self.current_revision,
            claim_epoch: self.claim_epoch,
            lease_expires_at: self.lease_expires_at,
            capabilities: self.capabilities.clone(),
            protected: self.is_protected(),
        }
    }

    /// Identity fields shared with the pre-existing dispatch verifier.
    pub fn claim_identity(&self) -> ClaimIdentity {
        ClaimIdentity {
            actor: self.assignee.clone(),
            revision: self.current_revision,
            claim_epoch: self.claim_epoch,
        }
    }

    /// Compare the whole retained ownership identity before accepting a
    /// renewed handle. The starting revision and backend identity cannot move.
    pub fn accepts_renewal(&self, previous: &Self, expected_credential: &str) -> bool {
        self.bead_id == previous.bead_id
            && self.target_workspace_identity == previous.target_workspace_identity
            && self.assignee == previous.assignee
            && self.starting_revision == previous.starting_revision
            && previous
                .fencing_credential()
                .is_some_and(|credential| credential.expose() == expected_credential)
            && self.is_protected()
    }

    /// Build the next handle from a backend renewal receipt that was accepted
    /// against this exact current credential.
    pub(crate) fn renewed(
        &self,
        current_revision: u64,
        claim_epoch: Option<u64>,
        fencing_credential: String,
        lease_expires_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let mut renewed = self.clone();
        renewed.current_revision = Some(current_revision);
        if let Some(claim_epoch) = claim_epoch {
            renewed.claim_epoch = Some(claim_epoch);
        }
        renewed.fencing_credential = Some(FencingCredential::new(fencing_credential));
        renewed.lease_expires_at = Some(lease_expires_at);
        renewed
    }
}

/// Serializable, credential-free view of a [`ClaimHandle`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClaimHandleMetadata {
    pub bead_id: BeadId,
    pub target_workspace_identity: String,
    pub assignee: String,
    pub starting_revision: Option<u64>,
    pub current_revision: Option<u64>,
    pub claim_epoch: Option<u64>,
    pub lease_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub capabilities: ClaimCapabilities,
    pub protected: bool,
}

/// Result of compare-and-swap lease renewal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimRenewal {
    /// Backend atomically renewed the exact previous handle.
    Renewed(ClaimHandle),
    /// Backend rejected renewal because ownership or the lease was lost.
    LostOwnership,
    /// Backend does not implement fenced lease renewal.
    Unsupported,
}

/// The full claim identity captured when a claim landed, and the expected
/// half of the dispatch-time identity check.
///
/// A claim is more than `status + assignee`: a bead that was released and
/// re-claimed — even by the same worker name — and a bead whose revision
/// moved underneath the claim both look "still claimed" to a two-field
/// check. The identity therefore records the revision and claim epoch the
/// store reported when the claim was captured, and dispatch-time
/// verification requires all four fields to match exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimIdentity {
    /// The actor the claim was made with (the worker's qualified ID).
    pub actor: String,
    /// Bead revision observed at capture time (`None` when the backend does
    /// not expose revisions).
    pub revision: Option<u64>,
    /// Claim epoch observed at capture time (`None` when the backend does
    /// not expose claim epochs).
    pub claim_epoch: Option<u64>,
}

impl ClaimIdentity {
    /// Capture the identity of a claim this worker just took in `store`.
    ///
    /// Reads the claim back through the live store and refuses to produce an
    /// identity for anything other than this worker's own `in_progress`
    /// claim: an identity captured from a foreign or released claim would
    /// verify nothing at dispatch.
    pub async fn capture(store: &dyn BeadStore, bead_id: &BeadId, actor: &str) -> Result<Self> {
        let live = claim_status_with_timeout(store, bead_id).await?;
        anyhow::ensure!(
            live.status == BeadStatus::InProgress,
            "cannot capture claim identity for {bead_id}: bead is {:?}, not in_progress",
            live.status
        );
        anyhow::ensure!(
            live.assignee.as_deref() == Some(actor),
            "cannot capture claim identity for {bead_id}: live assignee is {:?}, not {actor}",
            live.assignee
        );
        Ok(ClaimIdentity {
            actor: actor.to_string(),
            revision: live.revision,
            claim_epoch: live.claim_epoch,
        })
    }

    /// Convert this held identity into the full conditional-release guard.
    ///
    /// The recovery path must use exactly the identity captured at claim time;
    /// it must never replace missing fields with a later store read.
    pub fn as_claim_status(&self) -> ClaimStatus {
        ClaimStatus {
            status: BeadStatus::InProgress,
            assignee: Some(self.actor.clone()),
            revision: self.revision,
            claim_epoch: self.claim_epoch,
        }
    }

    /// The identity fields that fail to match a live [`ClaimStatus`].
    ///
    /// `revision` and `claim_epoch` must match exactly when both sides are
    /// known, and must be simultaneously absent when either side is unknown:
    /// a backend that starts or stops reporting a field mid-claim has moved
    /// the state underneath the claim, which fails closed.
    pub fn mismatches(&self, live: &ClaimStatus) -> Vec<&'static str> {
        let mut failed = Vec::new();
        if live.status != BeadStatus::InProgress {
            failed.push("status");
        }
        if live.assignee.as_deref() != Some(self.actor.as_str()) {
            failed.push("assignee");
        }
        if !observed_matches(self.revision, live.revision) {
            failed.push("revision");
        }
        if !observed_matches(self.claim_epoch, live.claim_epoch) {
            failed.push("claim_epoch");
        }
        failed
    }
}

/// Exact match over an optionally-reported field: both unknown, or both
/// known and equal.
fn observed_matches(expected: Option<u64>, actual: Option<u64>) -> bool {
    match (expected, actual) {
        (None, None) => true,
        (Some(e), Some(a)) => e == a,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

/// Atomic bead claimer with workspace-level flock serialization.
pub struct Claimer {
    store: Arc<dyn BeadStore>,
    lock_dir: PathBuf,
    max_retries: u32,
    retry_backoff_ms: u64,
    telemetry: Telemetry,
    /// Optional build-status circuit breaker (see [`CircuitGate`]).
    circuit: Option<CircuitGate>,
    /// Track consecutive claim errors per bead ID.
    claim_errors: Arc<std::sync::Mutex<HashMap<BeadId, u32>>>,
    /// Track total claim events emitted per bead ID for circuit-breaking.
    claim_events: Arc<std::sync::Mutex<HashMap<BeadId, u32>>>,
    /// Optional leased-claim request used by the worker's Pluck path.
    claim_lease: std::sync::Mutex<Option<(u64, String)>>,
    /// Handle returned by the exact successful claim call, consumed by the
    /// worker before it starts dispatch.
    last_claim_handle: std::sync::Mutex<Option<ClaimHandle>>,
}

impl Claimer {
    /// Create a new Claimer.
    ///
    /// - `store`: bead store for verify + claim operations
    /// - `lock_dir`: directory for flock files (default: the process temp dir)
    /// - `max_retries`: maximum claim attempts before giving up (default: 5)
    /// - `retry_backoff_ms`: base backoff between retries in ms (default: 100)
    /// - `telemetry`: telemetry emitter
    pub fn new(
        store: Arc<dyn BeadStore>,
        lock_dir: PathBuf,
        max_retries: u32,
        retry_backoff_ms: u64,
        telemetry: Telemetry,
    ) -> Self {
        Claimer {
            store,
            lock_dir,
            max_retries,
            retry_backoff_ms,
            telemetry,
            circuit: None,
            claim_errors: Arc::new(std::sync::Mutex::new(HashMap::new())),
            claim_events: Arc::new(std::sync::Mutex::new(HashMap::new())),
            claim_lease: std::sync::Mutex::new(None),
            last_claim_handle: std::sync::Mutex::new(None),
        }
    }

    /// Request a leased claim when the target backend negotiates fencing.
    /// Older backends return an explicitly unprotected handle; they are never
    /// described as protected execution.
    pub fn set_claim_lease(&self, ttl_secs: u64, workspace_identity: String) {
        *self
            .claim_lease
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((ttl_secs, workspace_identity));
    }

    /// Take the exact handle returned by the most recent successful claim.
    pub fn take_claim_handle(&self) -> Option<ClaimHandle> {
        self.last_claim_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    /// Clear the previous attempt's handle before selecting another bead.
    pub fn clear_claim_handle(&self) {
        *self
            .last_claim_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    fn requested_claim_lease(&self) -> Option<(u64, String)> {
        self.claim_lease
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Attach a claim-time build-status circuit breaker.
    ///
    /// Without a gate the claimer claims whatever selection hands it; with
    /// one, claims in the gated workspace are refused while that workspace's
    /// newest CI run is failing (see [`CircuitGate`]). The gate fails open —
    /// a pending run, a missing verdict, or an unreachable CI endpoint never
    /// refuses a claim, so a CI outage cannot stop the fleet.
    pub fn with_circuit_gate(mut self, gate: CircuitGate) -> Self {
        self.circuit = Some(gate);
        self
    }

    /// Record a claim error for a bead and check if the threshold is reached.
    ///
    /// Returns `Some((consecutive_errors, last_error))` if the bead has reached
    /// the error threshold, `None` otherwise. This is distinct from race-lost:
    /// claim errors are CLI/store failures, not contention.
    fn record_claim_error(&self, bead_id: &BeadId, error: &str) -> Option<(u32, String)> {
        let mut errors = self.claim_errors.lock().unwrap();
        let count = errors.entry(bead_id.clone()).or_insert(0);
        *count += 1;
        let consecutive = *count;
        let last_error = error.to_string();

        if consecutive >= CLAIM_ERROR_THRESHOLD {
            // Reset the counter after reaching threshold so subsequent attempts
            // start fresh (avoids emitting the same error repeatedly)
            errors.remove(bead_id);
            Some((consecutive, last_error))
        } else {
            None
        }
    }

    /// Clear claim errors for a bead (e.g., after a successful claim).
    fn clear_claim_errors(&self, bead_id: &BeadId) {
        let mut errors = self.claim_errors.lock().unwrap();
        errors.remove(bead_id);
    }

    /// Check the in-memory fallback budget for backends that do not expose
    /// claim history in their `show` projection.
    ///
    /// Returns `Some(total_events)` after the budget is exhausted.
    fn check_event_limit(&self, bead_id: &BeadId) -> Option<u32> {
        let mut events = self.claim_events.lock().unwrap();
        let count = events.entry(bead_id.clone()).or_insert(0);
        *count += 1;
        let total = *count;

        if total > MAX_CLAIM_EVENTS_PER_BEAD {
            Some(total)
        } else {
            None
        }
    }

    async fn trip_event_limit(&self, bead_id: &BeadId, event_count: u32) -> Result<String> {
        let reason = format!(
            "claim history for bead {bead_id} reached {event_count} claim events (limit {MAX_CLAIM_EVENTS_PER_BEAD}); quarantining to prevent event-log runaway"
        );
        if let Err(error) = self.store.block(bead_id).await {
            let failure = format!("{reason}; quarantine failed: {error}");
            tracing::error!(%bead_id, %error, "failed to quarantine bead after claim history limit");
            self.telemetry.emit(
                EventKind::ClaimFailed {
                    bead_id: bead_id.clone(),
                    reason: failure.clone(),
                },
                Utc::now(),
            )?;
            return Err(anyhow!(failure));
        }
        self.telemetry.emit(
            EventKind::ClaimFailed {
                bead_id: bead_id.clone(),
                reason: reason.clone(),
            },
            chrono::Utc::now(),
        )?;
        Ok(reason)
    }

    /// Attempt to claim the next available bead from the candidate list.
    ///
    /// Iterates candidates in priority order, skipping those in the exclusion
    /// set. For each candidate, acquires a per-workspace flock, verifies the
    /// bead is still claimable, and attempts the claim.
    ///
    /// The `strand` parameter is the name of the strand that initiated the claim
    /// (e.g., "pluck", "mend"). This is emitted in telemetry for the
    /// `needle.beads.claimed` metric's `strand` attribute.
    ///
    /// Returns:
    /// - `Claimed(bead)`: successfully claimed a bead
    /// - `AllRaceLost`: tried candidates, all race-lost
    /// - `NoCandidates`: no candidates after filtering exclusions
    /// - `StoreError(e)`: bead store or flock error
    ///
    /// NOTE: The caller is responsible for creating the `bead.claim` span
    /// to ensure proper parent/child hierarchy (bead.claim should be a child
    /// of bead.lifecycle, not strand.{name}).
    pub async fn claim_next(
        &self,
        candidates: &[Bead],
        actor: &str,
        exclusions: &HashSet<BeadId>,
        strand: &str,
    ) -> Result<ClaimOutcome> {
        self.clear_claim_handle();
        let eligible: Vec<&Bead> = candidates
            .iter()
            .filter(|b| !exclusions.contains(&b.id))
            .collect();

        if eligible.is_empty() {
            return Ok(ClaimOutcome::NoCandidates);
        }

        let mut attempts = 0u32;

        for candidate in &eligible {
            if attempts >= self.max_retries {
                tracing::Span::current().record("needle.claim.result", "max_retries_exceeded");
                // Set Error status on the bead.claim span
                tracing::Span::current().record("otel.status_code", 2u64);
                tracing::Span::current().record("otel.status_description", "max_retries_exceeded");
                return Ok(ClaimOutcome::AllRaceLost);
            }

            attempts += 1;
            let bead_id = &candidate.id;

            // Set bead_id and retry_number as span attributes.
            tracing::Span::current().record("needle.bead.id", bead_id.as_ref());
            tracing::Span::current().record("needle.claim.retry_number", attempts);

            self.telemetry.emit(
                EventKind::ClaimAttempt {
                    bead_id: bead_id.clone(),
                    attempt: attempts,
                },
                chrono::Utc::now(),
            )?;

            // Compute workspace lock path
            let lock_path = workspace_lock_path(&self.lock_dir, &candidate.workspace);

            // Acquire flock with timeout
            let lock_file = match acquire_flock(&lock_path).await {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!(bead_id = %bead_id, error = %e, "flock timeout, skipping");
                    self.telemetry.emit(
                        EventKind::ClaimFailed {
                            bead_id: bead_id.clone(),
                            reason: format!("flock timeout: {e}"),
                        },
                        chrono::Utc::now(),
                    )?;
                    // Set Error status on the bead.claim span
                    tracing::Span::current().record("otel.status_code", 2u64);
                    tracing::Span::current()
                        .record("otel.status_description", format!("flock timeout: {e}"));
                    return Ok(ClaimOutcome::StoreError(e));
                }
            };

            // Verify bead is still claimable (status=open, no assignee)
            let (current, claim_event_count) =
                match self.store.show_with_claim_history(bead_id).await {
                    Ok(b) => b,
                    Err(e) => {
                        drop(lock_file);
                        self.telemetry.emit(
                            EventKind::ClaimFailed {
                                bead_id: bead_id.clone(),
                                reason: format!("verify failed: {e}"),
                            },
                            chrono::Utc::now(),
                        )?;
                        // Set Error status on the bead.claim span
                        tracing::Span::current().record("otel.status_code", 2u64);
                        tracing::Span::current()
                            .record("otel.status_description", format!("verify failed: {e}"));
                        return Ok(ClaimOutcome::StoreError(e));
                    }
                };

            if current.status != BeadStatus::Open || current.assignee.is_some() {
                drop(lock_file);
                // Distinguish stale-assignee from race-lost: race_lost means another worker
                // won the race (status changed), not that this bead has a leftover assignee.
                if current.status == BeadStatus::Open && current.assignee.is_some() {
                    self.telemetry.emit(
                        EventKind::ClaimFailed {
                            bead_id: bead_id.clone(),
                            reason: "stale assignee".to_string(),
                        },
                        chrono::Utc::now(),
                    )?;
                } else {
                    self.telemetry.emit(
                        EventKind::ClaimRaceLost {
                            bead_id: bead_id.clone(),
                        },
                        chrono::Utc::now(),
                    )?;
                }
                // Apply backoff before trying next candidate (same as store.claim RaceLost path)
                if attempts < self.max_retries {
                    tokio::time::sleep(Duration::from_millis(
                        self.retry_backoff_ms * u64::from(attempts),
                    ))
                    .await;
                }
                continue;
            }

            let in_memory_limit = if claim_event_count.is_none() {
                self.check_event_limit(bead_id)
            } else {
                None
            };
            if let Some(event_count) = claim_event_count.or(in_memory_limit) {
                if event_count >= MAX_CLAIM_EVENTS_PER_BEAD {
                    drop(lock_file);
                    let reason = self.trip_event_limit(bead_id, event_count).await?;
                    return Ok(ClaimOutcome::Suspect {
                        bead_id: bead_id.clone(),
                        consecutive_errors: event_count,
                        last_error: reason,
                    });
                }
            }

            // Attempt claim via store
            let requested_lease = self.requested_claim_lease();
            let result = if let Some((lease_ttl_secs, workspace_identity)) = requested_lease {
                self.store
                    .claim_with_lease(bead_id, actor, &workspace_identity, lease_ttl_secs)
                    .await
                    .map(|attempt| {
                        if matches!(attempt.result, ClaimResult::Claimed(_)) {
                            *self
                                .last_claim_handle
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = attempt.handle;
                        }
                        attempt.result
                    })
            } else {
                self.store.claim(bead_id, actor).await
            };
            drop(lock_file);

            match result {
                Ok(ClaimResult::Claimed(bead)) => {
                    tracing::Span::current().record("needle.claim.result", "succeeded");
                    // Clear error counter on successful claim
                    self.clear_claim_errors(bead_id);
                    self.telemetry.set_workspace(bead.workspace.clone());
                    // Update basename cell using workspace_label pattern
                    let workspace_basename = bead
                        .workspace
                        .file_name()
                        .and_then(|name| name.to_str())
                        .filter(|name| !name.is_empty())
                        .map(|name| name.to_string());
                    self.telemetry.set_workspace_basename(workspace_basename);
                    self.telemetry.emit(
                        EventKind::ClaimSuccess {
                            bead_id: bead_id.clone(),
                            priority: candidate.priority as i32,
                            strand: strand.to_string(),
                        },
                        chrono::Utc::now(),
                    )?;
                    #[cfg(not(test))]
                    if let Err(error) =
                        record_tier_claim(&crate::state_dir::state_root(), &bead.workspace)
                    {
                        tracing::warn!(workspace = %bead.workspace.display(), %error, "tier claim ledger could not record accepted claim");
                    }
                    return Ok(ClaimOutcome::Claimed(bead));
                }
                Ok(ClaimResult::RaceLost { .. }) => {
                    tracing::Span::current().record("needle.claim.result", "race_lost");
                    self.telemetry.emit(
                        EventKind::ClaimRaceLost {
                            bead_id: bead_id.clone(),
                        },
                        chrono::Utc::now(),
                    )?;
                    if attempts < self.max_retries {
                        tokio::time::sleep(Duration::from_millis(
                            self.retry_backoff_ms * u64::from(attempts),
                        ))
                        .await;
                    }
                    continue;
                }
                Ok(ClaimResult::NotClaimable { reason }) => {
                    tracing::Span::current().record("needle.claim.result", &reason);
                    self.telemetry.emit(
                        EventKind::ClaimFailed {
                            bead_id: bead_id.clone(),
                            reason: reason.clone(),
                        },
                        chrono::Utc::now(),
                    )?;
                    continue;
                }
                Ok(ClaimResult::ClaimError { reason }) => {
                    tracing::Span::current().record("needle.claim.result", &reason);
                    self.telemetry.emit(
                        EventKind::ClaimFailed {
                            bead_id: bead_id.clone(),
                            reason: reason.clone(),
                        },
                        chrono::Utc::now(),
                    )?;
                    // Record claim error and check if threshold reached
                    if let Some((consecutive, last_error)) =
                        self.record_claim_error(bead_id, &reason)
                    {
                        self.telemetry.emit(
                            EventKind::ClaimErrorThreshold {
                                bead_id: bead_id.clone(),
                                consecutive_errors: consecutive,
                                last_error: last_error.clone(),
                            },
                            chrono::Utc::now(),
                        )?;
                        // Set Error status on the bead.claim span
                        tracing::Span::current().record("otel.status_code", 2u64);
                        tracing::Span::current().record("otel.status_description", &last_error);
                        return Ok(ClaimOutcome::Suspect {
                            bead_id: bead_id.clone(),
                            consecutive_errors: consecutive,
                            last_error,
                        });
                    }
                    // A claim error is an operational failure, not a race. Stop
                    // here so a candidate list containing only failed CLI/store
                    // operations cannot be reported as AllRaceLost. The single-
                    // bead boundary maps this outcome to ClaimResult::ClaimError.
                    tracing::Span::current().record("otel.status_code", 2u64);
                    tracing::Span::current().record("otel.status_description", &reason);
                    return Ok(ClaimOutcome::StoreError(anyhow!(reason)));
                }
                Ok(ClaimResult::Suspect {
                    bead_id: id,
                    consecutive_errors,
                    last_error,
                }) => {
                    // Bead is already marked suspect — propagate Suspect immediately
                    tracing::warn!(
                        bead_id = %id,
                        consecutive_errors,
                        %last_error,
                        "bead already marked suspect, propagating without retry"
                    );
                    // Set Error status on the bead.claim span
                    tracing::Span::current().record("otel.status_code", 2u64);
                    tracing::Span::current().record(
                        "otel.status_description",
                        format!(
                            "suspect: {} consecutive errors: {}",
                            consecutive_errors, last_error
                        ),
                    );
                    return Ok(ClaimOutcome::Suspect {
                        bead_id: id,
                        consecutive_errors,
                        last_error,
                    });
                }
                Err(e) => {
                    let reason = format!("store error: {e}");
                    tracing::Span::current().record("needle.claim.result", &reason);
                    self.telemetry.emit(
                        EventKind::ClaimFailed {
                            bead_id: bead_id.clone(),
                            reason: reason.clone(),
                        },
                        chrono::Utc::now(),
                    )?;
                    // Record claim error and check if threshold reached
                    if let Some((consecutive, last_error)) =
                        self.record_claim_error(bead_id, &reason)
                    {
                        self.telemetry.emit(
                            EventKind::ClaimErrorThreshold {
                                bead_id: bead_id.clone(),
                                consecutive_errors: consecutive,
                                last_error: last_error.clone(),
                            },
                            chrono::Utc::now(),
                        )?;
                        // Set Error status on the bead.claim span
                        tracing::Span::current().record("otel.status_code", 2u64);
                        tracing::Span::current().record("otel.status_description", &last_error);
                        return Ok(ClaimOutcome::Suspect {
                            bead_id: bead_id.clone(),
                            consecutive_errors: consecutive,
                            last_error,
                        });
                    }
                    // Set Error status on the bead.claim span
                    tracing::Span::current().record("otel.status_code", 2u64);
                    tracing::Span::current().record("otel.status_description", reason);
                    return Ok(ClaimOutcome::StoreError(e));
                }
            }
        }

        // Exhausted all eligible candidates without success. At this point every
        // attempted candidate was a genuine race loss or a normal not-claimable
        // result; operational failures return above with StoreError.
        tracing::Span::current().record("needle.claim.result", "all_race_lost");
        // Set Error status on the bead.claim span
        tracing::Span::current().record("otel.status_code", 2u64);
        tracing::Span::current().record("otel.status_description", "all_race_lost");
        Ok(ClaimOutcome::AllRaceLost)
    }

    /// Convenience: claim a single bead by ID (fetches the bead, then delegates
    /// to `claim_next` with a single-element candidate list).
    ///
    /// The `exclusions` parameter allows the caller to pass beads that should
    /// be skipped (e.g., beads that recently lost a claim race). This prevents
    /// tight loops when multiple workers are racing on the same bead.
    ///
    /// The `strand` parameter is optional; if not provided, defaults to "unknown".
    pub async fn claim_one(
        &self,
        bead_id: &BeadId,
        actor: &str,
        exclusions: &HashSet<BeadId>,
        strand: Option<&str>,
    ) -> Result<ClaimResult> {
        let bead = self.store.show(bead_id).await?;

        // If the bead is in the exclusion set, return NotClaimable immediately
        // without attempting the claim. This prevents tight loops when the worker
        // has already lost a race on this bead.
        if exclusions.contains(bead_id) {
            return Ok(ClaimResult::NotClaimable {
                reason: "bead is excluded".to_string(),
            });
        }

        // Build-status circuit breaker. Selection may still surface a bead in
        // a workspace whose build is red — the point of this gate is that the
        // claim does not land. The refusal is a normal NotClaimable, so the
        // worker excludes the bead and moves on rather than erroring.
        if let Some(gate) = &self.circuit {
            if let CircuitVerdict::Refuse(refusal) = gate.verdict(&bead).await {
                let reason = refusal.reason();
                let _ = self.telemetry.emit(
                    EventKind::ClaimBlockedCircuitOpen {
                        bead_id: bead_id.clone(),
                        workspace: refusal.workspace.display().to_string(),
                        template: refusal.template.clone(),
                        phase: refusal.run.phase.clone(),
                    },
                    Utc::now(),
                );
                let _ = self.telemetry.emit(
                    EventKind::StrandCircuitOpen {
                        workspace: refusal.workspace.display().to_string(),
                        sha: refusal.failing_sha.clone(),
                    },
                    Utc::now(),
                );
                tracing::warn!(
                    bead_id = %bead_id,
                    workflow = %refusal.run.name,
                    phase = %refusal.run.phase,
                    "Claim refused: build circuit is open"
                );
                return Ok(ClaimResult::NotClaimable { reason });
            }
        }

        match self
            .claim_next(&[bead], actor, exclusions, strand.unwrap_or("unknown"))
            .await?
        {
            ClaimOutcome::Claimed(b) => Ok(ClaimResult::Claimed(b)),
            ClaimOutcome::AllRaceLost => Ok(ClaimResult::RaceLost {
                claimed_by: "(race)".to_string(),
            }),
            ClaimOutcome::NoCandidates => Ok(ClaimResult::NotClaimable {
                reason: "no candidates".to_string(),
            }),
            ClaimOutcome::StoreError(e) => Ok(ClaimResult::ClaimError {
                reason: e.to_string(),
            }),
            ClaimOutcome::Suspect {
                bead_id,
                consecutive_errors,
                last_error,
            } => Ok(ClaimResult::Suspect {
                bead_id,
                consecutive_errors,
                last_error,
            }),
        }
    }

    /// Verify the full claim identity of a bead at dispatch time.
    ///
    /// This prevents double-dispatch by checking the live bead store immediately
    /// before agent execution. The claim's whole identity must still hold:
    /// `status == in_progress`, `assignee == expected.actor`, and the revision
    /// and claim epoch captured at claim time must match the live store
    /// exactly. A released-and-re-claimed bead (new epoch, same actor name) or
    /// a bead written underneath the claim (moved revision) therefore aborts
    /// the dispatch even though a status+assignee check alone would pass.
    ///
    /// Verification reads only through [`target`]'s store — the
    /// [`ResolvedStoreContext`] captured when selection resolved and opened the
    /// store the claim landed in. It never queries the claimer's own (possibly
    /// home) store, so a colliding bead ID elsewhere cannot answer for the
    /// target bead.
    ///
    /// This uses the `claim_status` method which queries the live database directly
    /// and includes revision and claim-epoch information. The verification
    /// happens immediately before the agent process is spawned, minimizing
    /// (but not pretending to eliminate) the interval between the live read
    /// and dispatch.
    ///
    /// Returns:
    /// - `Ok(true)`: the live store still shows exactly the captured claim identity
    /// - `Ok(false)`: any identity field moved (dispatch should abort); the
    ///   failure carries the per-field mismatch in structured telemetry
    /// - `Err(e)`: store error
    pub async fn verify_claim_at_dispatch(
        &self,
        target: &ResolvedStoreContext,
        bead_id: &BeadId,
        expected: &ClaimIdentity,
    ) -> Result<bool> {
        // Emit start event
        self.telemetry.emit(
            EventKind::ClaimVerifyStarted {
                bead_id: bead_id.clone(),
                expected_actor: expected.actor.clone(),
            },
            chrono::Utc::now(),
        )?;

        // Use claim_status to query the resolved target store with revision
        // and claim-epoch information
        match claim_status_with_timeout(target.store().as_ref(), bead_id).await {
            Ok(claim_status) => {
                let failed_fields = expected.mismatches(&claim_status);
                let is_valid = failed_fields.is_empty();
                if !is_valid {
                    tracing::warn!(
                        bead_id = %bead_id,
                        target_workspace = %target.workspace().display(),
                        expected_actor = %expected.actor,
                        failed_fields = ?failed_fields,
                        actual_status = ?claim_status.status,
                        actual_assignee = ?claim_status.assignee,
                        expected_revision = ?expected.revision,
                        actual_revision = ?claim_status.revision,
                        expected_claim_epoch = ?expected.claim_epoch,
                        actual_claim_epoch = ?claim_status.claim_epoch,
                        "atomic claim verification at dispatch failed - aborting"
                    );
                    self.telemetry.emit(
                        EventKind::ClaimVerifyFailed {
                            bead_id: bead_id.clone(),
                            expected_actor: expected.actor.clone(),
                            actual_status: format!("{:?}", claim_status.status),
                            actual_assignee: claim_status
                                .assignee
                                .clone()
                                .unwrap_or_else(|| "(none)".to_string()),
                            target_workspace: target.workspace().display().to_string(),
                            category: crate::telemetry::ClaimVerifyErrorCategory::ClaimMismatch,
                            failed_fields: failed_fields
                                .iter()
                                .map(|field| field.to_string())
                                .collect(),
                        },
                        chrono::Utc::now(),
                    )?;
                } else {
                    tracing::debug!(
                        bead_id = %bead_id,
                        target_workspace = %target.workspace().display(),
                        expected_actor = %expected.actor,
                        revision = ?claim_status.revision,
                        claim_epoch = ?claim_status.claim_epoch,
                        "atomic claim verification at dispatch passed"
                    );
                    // Emit success event, recording the workspace whose store
                    // was verified and the claim epoch it answered with.
                    self.telemetry.emit(
                        EventKind::ClaimVerifySuccess {
                            bead_id: bead_id.clone(),
                            expected_actor: expected.actor.clone(),
                            workspace: target.workspace().display().to_string(),
                            claim_epoch: claim_status.claim_epoch,
                        },
                        chrono::Utc::now(),
                    )?;
                }
                Ok(is_valid)
            }
            Err(e) => {
                tracing::warn!(
                    bead_id = %bead_id,
                    error = %e,
                    "atomic claim verification at dispatch encountered store error"
                );
                // The verification could not complete, so the live claim is
                // unknown — a different situation from `ClaimVerifyFailed`
                // above (which means the store answered and the identity did
                // not match). Emitting here keeps one emission per failed
                // verification: the caller aborts on the returned `Err` and
                // must not emit a second event for the same attempt.
                let category = crate::telemetry::ClaimVerifyErrorCategory::classify(&e);
                let _ = self.telemetry.emit(
                    EventKind::ClaimVerifyError {
                        bead_id: bead_id.clone(),
                        expected_actor: expected.actor.clone(),
                        stage: "dispatch_time".to_string(),
                        target_workspace: Some(target.workspace().display().to_string()),
                        category,
                        detail: crate::telemetry::redact_claim_credentials(&format!("{e:#}")),
                    },
                    chrono::Utc::now(),
                );
                Err(e)
            }
        }
    }

    /// Atomically claim the next available bead using server-side selection.
    ///
    /// This is the preferred method for multi-worker scenarios. It calls
    /// `BeadStore::claim_auto()` which atomically finds and claims a bead in
    /// a single transaction, guaranteeing that concurrent workers receive
    /// distinct beads.
    ///
    /// The `strand` parameter is the name of the strand that initiated the claim
    /// (e.g., "pluck", "mend"). This is emitted in telemetry for the
    /// `needle.beads.claimed` metric's `strand` attribute.
    ///
    /// Returns:
    /// - `Claimed(bead)`: successfully claimed a bead
    /// - `NotClaimable(reason)`: no beads available to claim
    /// - `StoreError(e)`: bead store error
    pub async fn claim_auto(&self, actor: &str, strand: &str) -> Result<ClaimResult> {
        self.telemetry.emit(
            EventKind::ClaimAttempt {
                bead_id: BeadId::from("(auto)".to_string()),
                attempt: 1,
            },
            chrono::Utc::now(),
        )?;

        match self.store.claim_auto(actor).await {
            Ok(ClaimResult::Claimed(bead)) => {
                let claim_event_count = match self.store.show_with_claim_history(&bead.id).await {
                    Ok((_, count)) => count,
                    Err(error) => {
                        tracing::warn!(
                            bead_id = %bead.id,
                            %error,
                            "unable to inspect claim history after atomic claim"
                        );
                        None
                    }
                };
                let in_memory_count = if claim_event_count.is_none() {
                    Some(self.check_event_limit(&bead.id).unwrap_or(0))
                } else {
                    None
                };
                let event_count = claim_event_count.or(in_memory_count).unwrap_or(0);
                if event_count >= MAX_CLAIM_EVENTS_PER_BEAD {
                    let reason = self.trip_event_limit(&bead.id, event_count).await?;
                    return Ok(ClaimResult::NotClaimable { reason });
                }
                tracing::Span::current().record("needle.bead.id", bead.id.as_ref());
                tracing::Span::current().record("needle.claim.result", "succeeded");
                self.telemetry.set_workspace(bead.workspace.clone());
                // Update basename cell using workspace_label pattern
                let workspace_basename = bead
                    .workspace
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .map(|name| name.to_string());
                self.telemetry.set_workspace_basename(workspace_basename);
                self.telemetry.emit(
                    EventKind::ClaimSuccess {
                        bead_id: bead.id.clone(),
                        priority: bead.priority as i32,
                        strand: strand.to_string(),
                    },
                    chrono::Utc::now(),
                )?;
                #[cfg(not(test))]
                if let Err(error) =
                    record_tier_claim(&crate::state_dir::state_root(), &bead.workspace)
                {
                    tracing::warn!(workspace = %bead.workspace.display(), %error, "tier claim ledger could not record accepted claim");
                }
                Ok(ClaimResult::Claimed(bead))
            }
            Ok(ClaimResult::NotClaimable { reason }) => {
                tracing::Span::current().record("needle.claim.result", &reason);
                self.telemetry.emit(
                    EventKind::ClaimFailed {
                        bead_id: BeadId::from("(auto)".to_string()),
                        reason: reason.clone(),
                    },
                    chrono::Utc::now(),
                )?;
                Ok(ClaimResult::NotClaimable { reason })
            }
            Ok(other) => {
                // RaceLost shouldn't happen with claim_auto, but handle it
                tracing::warn!(?other, "claim_auto returned unexpected result");
                Ok(other)
            }
            Err(e) => {
                let reason = format!("store error: {e}");
                tracing::Span::current().record("needle.claim.result", &reason);
                tracing::Span::current().record("otel.status_code", 2u64);
                tracing::Span::current().record("otel.status_description", &reason);
                self.telemetry.emit(
                    EventKind::ClaimFailed {
                        bead_id: BeadId::from("(auto)".to_string()),
                        reason: reason.clone(),
                    },
                    chrono::Utc::now(),
                )?;
                Err(e)
            }
        }
    }
}

/// Compute a deterministic lock file path for a workspace.
///
/// Uses a simple hash (not crypto) of the workspace path. All workers
/// compute the same hash for the same workspace.
fn workspace_lock_path(lock_dir: &Path, workspace: &Path) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    workspace.hash(&mut hasher);
    let hash = hasher.finish();
    lock_dir.join(format!("needle-claim-{:016x}.lock", hash))
}

/// Acquire an exclusive flock with a 10-second timeout.
///
/// Returns the locked file on success. The lock is released when the
/// file is dropped (flock auto-releases on close).
pub async fn acquire_flock(lock_path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)?;

    let deadline = Instant::now() + FLOCK_TIMEOUT;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(anyhow!(
                        "flock timeout after {}s on {}",
                        FLOCK_TIMEOUT.as_secs(),
                        lock_path.display()
                    ));
                }
                tokio::time::sleep(FLOCK_POLL_INTERVAL).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

// ─── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bead_store::{BeadStore, Filters, RepairReport};
    use crate::telemetry::test_utils::MemorySink;
    use crate::telemetry::Telemetry;
    use crate::test_fixtures::fixture_root;
    use crate::types::{Bead, BeadId, BeadStatus, ClaimResult};
    use async_trait::async_trait;
    use std::sync::Mutex;
    use tracing::Instrument;
    use tracing_subscriber::prelude::*;

    fn make_bead(id: &str, workspace: &str) -> Bead {
        Bead {
            id: BeadId::from(id),
            title: format!("Test bead {id}"),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: None,
            labels: vec![],
            workspace: PathBuf::from(workspace),
            dependencies: vec![],
            dependents: vec![],
            comments: vec![],
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// Mock bead store that returns configurable claim results.
    struct MockBeadStore {
        beads: Mutex<Vec<Bead>>,
        /// Claim results consumed in FIFO order; when empty, claims succeed.
        claim_results: Mutex<Vec<ClaimResult>>,
        claim_auto_result: Mutex<Option<ClaimResult>>,
        claim_event_count: Mutex<Option<u32>>,
        blocked_beads: Mutex<Vec<BeadId>>,
        /// Claim status served by `claim_status` when set; derived from the
        /// bead (with no revision/epoch) otherwise.
        claim_status: Mutex<Option<ClaimStatus>>,
        /// Error served by `claim_status` when set; simulates a store that
        /// cannot answer (issue not found, malformed response, timeout, …).
        claim_status_error: Mutex<Option<String>>,
    }

    impl MockBeadStore {
        fn new(beads: Vec<Bead>) -> Self {
            MockBeadStore {
                beads: Mutex::new(beads),
                claim_results: Mutex::new(vec![]),
                claim_auto_result: Mutex::new(None),
                claim_event_count: Mutex::new(None),
                blocked_beads: Mutex::new(Vec::new()),
                claim_status: Mutex::new(None),
                claim_status_error: Mutex::new(None),
            }
        }

        fn with_claim_results(self, results: Vec<ClaimResult>) -> Self {
            *self.claim_results.lock().unwrap() = results;
            self
        }

        fn with_claim_event_count(self, count: u32) -> Self {
            *self.claim_event_count.lock().unwrap() = Some(count);
            self
        }

        fn with_claim_auto_result(self, result: ClaimResult) -> Self {
            *self.claim_auto_result.lock().unwrap() = Some(result);
            self
        }

        fn with_claim_status(self, status: ClaimStatus) -> Self {
            *self.claim_status.lock().unwrap() = Some(status);
            self
        }

        fn with_claim_status_error(self, message: &str) -> Self {
            *self.claim_status_error.lock().unwrap() = Some(message.to_string());
            self
        }
    }

    #[async_trait]
    impl BeadStore for MockBeadStore {
        async fn list_all(&self) -> Result<Vec<Bead>> {
            Ok(self.beads.lock().unwrap().clone())
        }
        async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
            Ok(self.beads.lock().unwrap().clone())
        }

        async fn show(&self, id: &BeadId) -> Result<Bead> {
            self.beads
                .lock()
                .unwrap()
                .iter()
                .find(|b| b.id == *id)
                .cloned()
                .ok_or_else(|| anyhow!("bead not found: {id}"))
        }

        async fn show_with_claim_history(&self, id: &BeadId) -> Result<(Bead, Option<u32>)> {
            let bead = self.show(id).await?;
            Ok((bead, *self.claim_event_count.lock().unwrap()))
        }

        async fn claim_status(&self, id: &BeadId) -> Result<ClaimStatus> {
            if let Some(error) = self.claim_status_error.lock().unwrap().clone() {
                return Err(anyhow::anyhow!(error));
            }
            if let Some(status) = self.claim_status.lock().unwrap().clone() {
                return Ok(status);
            }
            let bead = self.show(id).await?;
            Ok(ClaimStatus {
                status: bead.status,
                assignee: bead.assignee,
                revision: None,
                claim_epoch: None,
            })
        }

        async fn claim(&self, id: &BeadId, actor: &str) -> Result<ClaimResult> {
            {
                let mut results = self.claim_results.lock().unwrap();
                if !results.is_empty() {
                    return Ok(results.remove(0));
                }
            }
            // Default: claim succeeds
            let mut bead = self
                .beads
                .lock()
                .unwrap()
                .iter()
                .find(|b| b.id == *id)
                .cloned()
                .ok_or_else(|| anyhow!("bead not found: {id}"))?;
            bead.status = BeadStatus::InProgress;
            bead.assignee = Some(actor.to_string());
            Ok(ClaimResult::Claimed(bead))
        }

        async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
            if let Some(result) = self.claim_auto_result.lock().unwrap().take() {
                return Ok(result);
            }
            // Return NotClaimable for tests unless overridden
            Ok(ClaimResult::NotClaimable {
                reason: "no beads available".to_string(),
            })
        }

        async fn release(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        async fn block(&self, id: &BeadId) -> Result<()> {
            self.blocked_beads.lock().unwrap().push(id.clone());
            Ok(())
        }

        async fn flush(&self) -> Result<()> {
            Ok(())
        }

        async fn remove_dependency(
            &self,
            _blocked_id: &BeadId,
            _blocker_id: &BeadId,
        ) -> Result<()> {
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

        async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
            Ok(())
        }

        fn has_valid_store(&self) -> bool {
            true // Mock store always has a valid store
        }
    }

    fn make_claimer(store: Arc<dyn BeadStore>) -> Claimer {
        Claimer::new(
            store,
            std::env::temp_dir(),
            5,
            10, // short backoff for tests
            Telemetry::new("test-worker".to_string()),
        )
    }

    /// Wrap a resolved store context around `store` for dispatch-time
    /// verification tests. Verification reads only the context's store — the
    /// claimer's own store is deliberately irrelevant to the query.
    fn target_context<S: BeadStore + 'static>(
        store: &Arc<S>,
        workspace: &str,
    ) -> ResolvedStoreContext {
        ResolvedStoreContext::new(
            Arc::clone(store) as Arc<dyn BeadStore>,
            PathBuf::from(workspace),
        )
    }

    /// An identity for `actor` with no revision/epoch expectation — matches
    /// the mock store's derived claim status, which reports neither field.
    fn plain_identity(actor: &str) -> ClaimIdentity {
        ClaimIdentity {
            actor: actor.to_string(),
            revision: None,
            claim_epoch: None,
        }
    }

    #[tokio::test]
    async fn claim_identity_capture_persists_revision_and_epoch() {
        let bead = make_bead("needle-capture", "/tmp/ws");
        let store = MockBeadStore::new(vec![bead.clone()]).with_claim_status(ClaimStatus {
            status: BeadStatus::InProgress,
            assignee: Some("worker-1".to_string()),
            revision: Some(17),
            claim_epoch: Some(5),
        });

        let captured = ClaimIdentity::capture(&store, &bead.id, "worker-1")
            .await
            .expect("the worker's live claim should be capturable");

        assert_eq!(
            captured,
            ClaimIdentity {
                actor: "worker-1".to_string(),
                revision: Some(17),
                claim_epoch: Some(5),
            }
        );
    }

    #[tokio::test]
    async fn claim_identity_capture_refuses_unowned_or_inactive_claims() {
        let bead = make_bead("needle-refuse-capture", "/tmp/ws");
        for (status, assignee, expected_message) in [
            (BeadStatus::Open, Some("worker-1"), "not in_progress"),
            (BeadStatus::InProgress, Some("worker-2"), "not worker-1"),
        ] {
            let store = MockBeadStore::new(vec![bead.clone()]).with_claim_status(ClaimStatus {
                status,
                assignee: assignee.map(str::to_string),
                revision: Some(1),
                claim_epoch: Some(1),
            });

            let error = ClaimIdentity::capture(&store, &bead.id, "worker-1")
                .await
                .expect_err("an inactive or foreign claim must not be captured");
            assert!(
                error.to_string().contains(expected_message),
                "unexpected capture error: {error:#}"
            );
        }
    }

    #[test]
    fn claim_identity_names_every_moved_field() {
        let expected = ClaimIdentity {
            actor: "worker-1".to_string(),
            revision: Some(8),
            claim_epoch: Some(3),
        };
        let live = ClaimStatus {
            status: BeadStatus::Open,
            assignee: Some("worker-2".to_string()),
            revision: Some(9),
            claim_epoch: Some(4),
        };

        assert_eq!(
            expected.mismatches(&live),
            vec!["status", "assignee", "revision", "claim_epoch"]
        );
    }

    #[tokio::test]
    async fn successful_claims_update_workspace_for_the_same_telemetry_session() {
        let first = make_bead("needle-workspace-first", "/tmp/needle-workspace-first");
        let second = make_bead("needle-workspace-second", "/tmp/needle-workspace-second");
        let store = Arc::new(MockBeadStore::new(vec![first.clone(), second.clone()]));
        let (sink, events) = MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let claimer = Claimer::new(store, std::env::temp_dir(), 5, 10, telemetry.clone());

        claimer
            .claim_next(
                std::slice::from_ref(&first),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        claimer
            .claim_next(
                std::slice::from_ref(&second),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();

        drop(claimer);
        drop(telemetry);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let successes: Vec<_> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.event_type == "bead.claim.succeeded")
            .cloned()
            .collect();
        assert_eq!(successes.len(), 2);
        assert_eq!(
            successes[0].workspace.as_deref(),
            Some(first.workspace.as_path())
        );
        assert_eq!(
            successes[1].workspace.as_deref(),
            Some(second.workspace.as_path())
        );
    }

    #[tokio::test]
    async fn claim_next_empty_candidates_returns_no_candidates() {
        let store = Arc::new(MockBeadStore::new(vec![]));
        let claimer = make_claimer(store);
        let result = claimer
            .claim_next(&[], "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();
        assert!(matches!(result, ClaimOutcome::NoCandidates));
    }

    #[tokio::test]
    async fn claim_history_limit_quarantines_before_claim_mutation() {
        let bead = make_bead("needle-bloated", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()])
                .with_claim_event_count(MAX_CLAIM_EVENTS_PER_BEAD),
        );
        let claimer = make_claimer(store.clone());

        let result = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();

        match result {
            ClaimOutcome::Suspect {
                bead_id,
                last_error,
                ..
            } => {
                assert_eq!(bead_id, bead.id);
                assert!(last_error.contains("event-log runaway"));
            }
            other => panic!("expected event-limit suspect outcome, got {other:?}"),
        }
        assert_eq!(store.blocked_beads.lock().unwrap().as_slice(), &[bead.id]);
    }

    #[tokio::test]
    async fn claim_auto_history_limit_quarantines_after_atomic_claim() {
        let bead = make_bead("needle-bloated-auto", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()])
                .with_claim_auto_result(ClaimResult::Claimed(bead.clone()))
                .with_claim_event_count(MAX_CLAIM_EVENTS_PER_BEAD),
        );
        let claimer = make_claimer(store.clone());

        let result = claimer.claim_auto("worker-1", "test-strand").await.unwrap();

        match result {
            ClaimResult::NotClaimable { reason } => {
                assert!(reason.contains("event-log runaway"));
            }
            other => panic!("expected event-limit not-claimable outcome, got {other:?}"),
        }
        assert_eq!(store.blocked_beads.lock().unwrap().as_slice(), &[bead.id]);
    }

    #[tokio::test]
    async fn claim_next_all_excluded_returns_no_candidates() {
        let bead = make_bead("needle-abc", "/tmp/ws");
        let store = Arc::new(MockBeadStore::new(vec![bead.clone()]));
        let claimer = make_claimer(store);
        let mut exclusions = HashSet::new();
        exclusions.insert(BeadId::from("needle-abc"));

        let result = claimer
            .claim_next(&[bead], "worker-1", &exclusions, "test-strand")
            .await
            .unwrap();
        assert!(matches!(result, ClaimOutcome::NoCandidates));
    }

    #[tokio::test]
    async fn claim_next_happy_path_returns_claimed() {
        let bead = make_bead("needle-abc", "/tmp/ws");
        let store = Arc::new(MockBeadStore::new(vec![bead.clone()]));
        let claimer = make_claimer(store);

        let result = claimer
            .claim_next(&[bead], "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();
        match result {
            ClaimOutcome::Claimed(b) => {
                assert_eq!(b.id, BeadId::from("needle-abc"));
                assert_eq!(b.assignee, Some("worker-1".to_string()));
            }
            other => panic!("expected Claimed, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn claim_next_race_lost_tries_next_candidate() {
        let bead1 = make_bead("needle-aaa", "/tmp/ws");
        let bead2 = make_bead("needle-bbb", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![bead1.clone(), bead2.clone()]).with_claim_results(vec![
                ClaimResult::RaceLost {
                    claimed_by: "other-worker".to_string(),
                },
                // Second claim (bead2) uses the default → success
            ]),
        );
        let claimer = make_claimer(store);

        let result = claimer
            .claim_next(&[bead1, bead2], "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();
        match result {
            ClaimOutcome::Claimed(b) => {
                assert_eq!(b.id, BeadId::from("needle-bbb"));
            }
            other => panic!("expected Claimed on second candidate, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn claim_next_all_race_lost_returns_all_race_lost() {
        let bead1 = make_bead("needle-aaa", "/tmp/ws");
        let bead2 = make_bead("needle-bbb", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![bead1.clone(), bead2.clone()]).with_claim_results(vec![
                ClaimResult::RaceLost {
                    claimed_by: "x".to_string(),
                },
                ClaimResult::RaceLost {
                    claimed_by: "y".to_string(),
                },
            ]),
        );
        let claimer = make_claimer(store);

        let result = claimer
            .claim_next(&[bead1, bead2], "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();
        assert!(matches!(result, ClaimOutcome::AllRaceLost));
    }

    #[tokio::test]
    async fn claim_next_not_claimable_skips_to_next() {
        let bead1 = make_bead("needle-aaa", "/tmp/ws");
        let bead2 = make_bead("needle-bbb", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![bead1.clone(), bead2.clone()]).with_claim_results(vec![
                ClaimResult::NotClaimable {
                    reason: "bead is blocked".to_string(),
                },
                // Second claim uses default → success
            ]),
        );
        let claimer = make_claimer(store);

        let result = claimer
            .claim_next(&[bead1, bead2], "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();
        match result {
            ClaimOutcome::Claimed(b) => {
                assert_eq!(b.id, BeadId::from("needle-bbb"));
            }
            other => panic!("expected Claimed on second candidate, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn claim_one_happy_path() {
        let bead = make_bead("needle-abc", "/tmp/ws");
        let store = Arc::new(MockBeadStore::new(vec![bead]));
        let claimer = make_claimer(store);

        let result = claimer
            .claim_one(
                &BeadId::from("needle-abc"),
                "worker-1",
                &HashSet::new(),
                Some("test-strand"),
            )
            .await
            .unwrap();
        assert!(matches!(result, ClaimResult::Claimed(_)));
    }

    #[test]
    fn workspace_lock_path_is_deterministic() {
        let dir = std::env::temp_dir();
        let ws = Path::new("/home/coding/NEEDLE");
        let path1 = workspace_lock_path(&dir, ws);
        let path2 = workspace_lock_path(&dir, ws);
        assert_eq!(path1, path2);
        // Filename starts with needle-claim-
        let name = path1.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("needle-claim-"));
        assert!(name.ends_with(".lock"));
    }

    #[test]
    fn workspace_lock_path_differs_for_different_workspaces() {
        let dir = std::env::temp_dir();
        let path1 = workspace_lock_path(&dir, Path::new("/workspace/a"));
        let path2 = workspace_lock_path(&dir, Path::new("/workspace/b"));
        assert_ne!(path1, path2);
    }

    #[tokio::test]
    async fn flock_acquire_and_release() {
        let dir = std::env::temp_dir().join("needle-test-flock");
        std::fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join("test.lock");

        // Acquire lock
        let file = acquire_flock(&lock_path).await.unwrap();
        assert!(lock_path.exists());

        // Drop releases the lock
        drop(file);

        // Can re-acquire immediately
        let file2 = acquire_flock(&lock_path).await.unwrap();
        drop(file2);

        // Cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exclusion_set_prevents_reclaim() {
        let bead = make_bead("needle-abc", "/tmp/ws");
        let store = Arc::new(MockBeadStore::new(vec![bead.clone()]));
        let claimer = make_claimer(store);
        let mut exclusions = HashSet::new();
        exclusions.insert(BeadId::from("needle-abc"));

        let result = claimer
            .claim_next(&[bead], "worker-1", &exclusions, "test-strand")
            .await
            .unwrap();
        assert!(matches!(result, ClaimOutcome::NoCandidates));
    }

    #[tokio::test]
    async fn max_retries_caps_attempts() {
        // Create more candidates than max_retries, all race-lost
        let beads: Vec<Bead> = (0..10)
            .map(|i| make_bead(&format!("needle-{i:03}"), "/tmp/ws"))
            .collect();
        let results: Vec<ClaimResult> = (0..10)
            .map(|_| ClaimResult::RaceLost {
                claimed_by: "x".to_string(),
            })
            .collect();
        let store = Arc::new(MockBeadStore::new(beads.clone()).with_claim_results(results));
        // max_retries = 3 — should stop after 3 attempts
        let claimer = Claimer::new(
            store,
            std::env::temp_dir(),
            3,
            10,
            Telemetry::new("test-worker".to_string()),
        );

        let result = claimer
            .claim_next(&beads, "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();
        assert!(matches!(result, ClaimOutcome::AllRaceLost));
    }

    #[tokio::test]
    async fn claim_error_returns_store_error_not_race_lost() {
        // ClaimResult::ClaimError should be distinguished from RaceLost
        let bead = make_bead("needle-abc", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_results(vec![
                ClaimResult::ClaimError {
                    reason: "br update exited with code 1".to_string(),
                },
            ]),
        );
        let claimer = make_claimer(store);

        let result = claimer
            .claim_next(&[bead], "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();

        match result {
            ClaimOutcome::StoreError(error) => {
                assert!(error.to_string().contains("br update exited with code 1"));
            }
            other => panic!("expected StoreError, not a race outcome: {other:?}"),
        }
    }

    #[tokio::test]
    async fn consecutive_claim_errors_trigger_suspect_outcome() {
        // After N consecutive claim errors on the same bead, should return Suspect
        let bead = make_bead("needle-abc", "/tmp/ws");
        let error_result = ClaimResult::ClaimError {
            reason: "br update exited with code 1".to_string(),
        };

        // Set up store to always return ClaimError (empty queue → default behavior)
        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_results(vec![
                error_result.clone(),
                error_result.clone(),
                error_result.clone(),
            ]),
        );
        let claimer = make_claimer(store.clone());

        // First call: first error
        let result1 = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        assert!(matches!(result1, ClaimOutcome::StoreError(_)));

        // Second call: second error
        let result2 = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        assert!(matches!(result2, ClaimOutcome::StoreError(_)));

        // Third call: third error triggers Suspect
        let result3 = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();

        // After 3 errors (CLAIM_ERROR_THRESHOLD), should return Suspect
        match result3 {
            ClaimOutcome::Suspect {
                bead_id,
                consecutive_errors,
                last_error,
            } => {
                assert_eq!(bead_id, BeadId::from("needle-abc"));
                assert_eq!(consecutive_errors, 3);
                assert!(last_error.contains("br update exited with code 1"));
            }
            other => panic!("expected Suspect outcome on third call, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn successful_claim_clears_error_counter() {
        // A successful claim should reset the error counter for that bead
        let bead = make_bead("needle-abc", "/tmp/ws");
        let error_result = ClaimResult::ClaimError {
            reason: "br update exited with code 1".to_string(),
        };

        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_results(vec![
                // First call: error
                error_result.clone(),
            ]),
        );
        let claimer = make_claimer(store.clone());

        // First call: record an error
        let result1 = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        assert!(matches!(result1, ClaimOutcome::StoreError(_)));

        // Second call: successful claim (empty results queue → default MockBeadStore behavior)
        let result2 = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        assert!(matches!(result2, ClaimOutcome::Claimed(_)));

        // Error counter should be cleared after successful claim
        // Verify by calling again with error - should NOT trigger Suspect (counter reset)
        let store3 = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_results(vec![
                error_result.clone(),
                error_result.clone(),
                error_result.clone(),
            ]),
        );
        let claimer3 = Claimer::new(
            store3,
            std::env::temp_dir(),
            5,
            10,
            Telemetry::new("test-worker".to_string()),
        );

        // Need 3 errors to trigger Suspect again (counter was reset to 0)
        let _ = claimer3
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        let _ = claimer3
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        let result3 = claimer3
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();

        // Should trigger Suspect on the 3rd error (counter started from 0 after success)
        match result3 {
            ClaimOutcome::Suspect {
                consecutive_errors, ..
            } => {
                assert_eq!(consecutive_errors, 3);
            }
            other => panic!("expected Suspect after 3 errors, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn store_error_returns_store_error_outcome() {
        // When the store itself returns an Err (not ClaimResult), should get StoreError
        let bead = make_bead("needle-abc", "/tmp/ws");

        // Create a custom MockBeadStore that returns errors from show()
        struct FailingShowStore {
            beads: Mutex<Vec<Bead>>,
        }

        impl FailingShowStore {
            fn new(beads: Vec<Bead>) -> Self {
                FailingShowStore {
                    beads: Mutex::new(beads),
                }
            }
        }

        #[async_trait]
        impl BeadStore for FailingShowStore {
            async fn list_all(&self) -> Result<Vec<Bead>> {
                Ok(self.beads.lock().unwrap().clone())
            }
            async fn ready(&self, _filters: &Filters) -> Result<Vec<Bead>> {
                Ok(self.beads.lock().unwrap().clone())
            }

            async fn show(&self, id: &BeadId) -> Result<Bead> {
                self.beads
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|bead| bead.id == *id)
                    .cloned()
                    .ok_or_else(|| anyhow!("bead not found: {id}"))
            }

            async fn claim(&self, _id: &BeadId, _actor: &str) -> Result<ClaimResult> {
                Err(anyhow!("store error: claim failed"))
            }

            async fn claim_auto(&self, _actor: &str) -> Result<ClaimResult> {
                Ok(ClaimResult::NotClaimable {
                    reason: "no beads available".to_string(),
                })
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

            async fn remove_dependency(
                &self,
                _blocked_id: &BeadId,
                _blocker_id: &BeadId,
            ) -> Result<()> {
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

            async fn clear_assignee(&self, _id: &BeadId) -> Result<()> {
                Ok(())
            }

            fn has_valid_store(&self) -> bool {
                true
            }
        }

        let store = Arc::new(FailingShowStore::new(vec![bead.clone()]));
        let claimer = make_claimer(store);

        let result = claimer
            .claim_next(&[bead], "worker-1", &HashSet::new(), "test-strand")
            .await
            .unwrap();

        // StoreError is wrapped in Ok(), not Err()
        match result {
            ClaimOutcome::StoreError(e) => {
                assert!(e.to_string().contains("store error"));
            }
            other => panic!("expected StoreError outcome, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn suspect_outcome_includes_consecutive_count() {
        // Suspect outcome should include the count of consecutive errors
        let bead = make_bead("needle-xyz", "/tmp/ws");
        let error_result = ClaimResult::ClaimError {
            reason: "database locked".to_string(),
        };

        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_results(vec![
                error_result.clone(),
                error_result.clone(),
                error_result.clone(),
            ]),
        );
        let claimer = make_claimer(store);

        // Make 3 separate claim_next calls to accumulate errors
        let _ = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        let _ = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();
        let result = claimer
            .claim_next(
                std::slice::from_ref(&bead),
                "worker-1",
                &HashSet::new(),
                "test-strand",
            )
            .await
            .unwrap();

        match result {
            ClaimOutcome::Suspect {
                consecutive_errors, ..
            } => {
                // Should be 3 (threshold is 3)
                assert_eq!(consecutive_errors, 3);
            }
            other => panic!("expected Suspect, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn claim_one_preserves_suspect_outcome() {
        // claim_one should preserve Suspect outcome, not convert to ClaimError
        let bead = make_bead("needle-suspect", "/tmp/ws");
        let error_result = ClaimResult::ClaimError {
            reason: "corrupted database".to_string(),
        };

        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_results(vec![
                error_result.clone(),
                error_result.clone(),
                error_result.clone(),
            ]),
        );
        let claimer = make_claimer(store);

        // Make 3 separate calls to accumulate errors
        let bead_id = BeadId::from("needle-suspect");
        let first = claimer
            .claim_one(&bead_id, "worker-1", &HashSet::new(), Some("test-strand"))
            .await
            .unwrap();
        assert!(matches!(first, ClaimResult::ClaimError { .. }));
        let second = claimer
            .claim_one(&bead_id, "worker-1", &HashSet::new(), Some("test-strand"))
            .await
            .unwrap();
        assert!(matches!(second, ClaimResult::ClaimError { .. }));
        let result = claimer
            .claim_one(&bead_id, "worker-1", &HashSet::new(), Some("test-strand"))
            .await
            .unwrap();

        match result {
            ClaimResult::Suspect {
                bead_id,
                consecutive_errors,
                last_error,
            } => {
                assert_eq!(bead_id, BeadId::from("needle-suspect"));
                assert_eq!(consecutive_errors, 3);
                assert!(last_error.contains("corrupted database"));
            }
            other => panic!("expected Suspect result from claim_one, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_with_valid_claim() {
        // Test that verify_claim_at_dispatch returns true for a valid claim
        let bead = make_bead("needle-abc", "/tmp/ws");
        let mut bead_claimed = bead.clone();
        bead_claimed.status = BeadStatus::InProgress;
        bead_claimed.assignee = Some("worker-1".to_string());

        let store = Arc::new(MockBeadStore::new(vec![bead_claimed]));
        let claimer = make_claimer(store.clone());
        let target = target_context(&store, "/tmp/ws");

        let result = claimer
            .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
            .await
            .unwrap();

        assert!(result, "expected verification to pass for valid claim");
    }

    #[tokio::test]
    async fn each_claim_identity_field_mismatch_aborts_independently() {
        let expected = ClaimIdentity {
            actor: "worker-1".to_string(),
            revision: Some(11),
            claim_epoch: Some(4),
        };
        let cases = [
            (
                "status",
                ClaimStatus {
                    status: BeadStatus::Open,
                    assignee: Some("worker-1".to_string()),
                    revision: Some(11),
                    claim_epoch: Some(4),
                },
            ),
            (
                "assignee",
                ClaimStatus {
                    status: BeadStatus::InProgress,
                    assignee: Some("worker-2".to_string()),
                    revision: Some(11),
                    claim_epoch: Some(4),
                },
            ),
            (
                "revision",
                ClaimStatus {
                    status: BeadStatus::InProgress,
                    assignee: Some("worker-1".to_string()),
                    revision: Some(12),
                    claim_epoch: Some(4),
                },
            ),
            (
                "claim_epoch",
                ClaimStatus {
                    status: BeadStatus::InProgress,
                    assignee: Some("worker-1".to_string()),
                    revision: Some(11),
                    claim_epoch: Some(5),
                },
            ),
        ];

        for (field, live) in cases {
            assert_eq!(
                expected.mismatches(&live),
                vec![field],
                "the structured failure must name only the independently moved field"
            );
            let bead = make_bead(&format!("needle-moved-{field}"), "/tmp/ws");
            let store = Arc::new(MockBeadStore::new(vec![bead.clone()]).with_claim_status(live));
            let telemetry = Telemetry::new("test-worker".to_string());
            let claimer = Claimer::new(store.clone(), std::env::temp_dir(), 5, 10, telemetry);
            let target = target_context(&store, "/tmp/ws");

            let verified = claimer
                .verify_claim_at_dispatch(&target, &bead.id, &expected)
                .await
                .expect("a moved identity is a deterministic failed verification");
            assert!(!verified, "a {field} mismatch must abort dispatch");
        }
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_with_wrong_worker() {
        // Test that verify_claim_at_dispatch returns false when bead is assigned to different worker
        let bead = make_bead("needle-abc", "/tmp/ws");
        let mut bead_claimed = bead.clone();
        bead_claimed.status = BeadStatus::InProgress;
        bead_claimed.assignee = Some("worker-2".to_string());

        let store = Arc::new(MockBeadStore::new(vec![bead_claimed]));
        let claimer = make_claimer(store.clone());
        let target = target_context(&store, "/tmp/ws");

        let result = claimer
            .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
            .await
            .unwrap();

        assert!(!result, "expected verification to fail for wrong worker");
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_with_open_status() {
        // Test that verify_claim_at_dispatch returns false when bead is not in_progress
        let bead = make_bead("needle-abc", "/tmp/ws");
        let mut bead_open = bead.clone();
        bead_open.status = BeadStatus::Open;
        bead_open.assignee = Some("worker-1".to_string());

        let store = Arc::new(MockBeadStore::new(vec![bead_open]));
        let claimer = make_claimer(store.clone());
        let target = target_context(&store, "/tmp/ws");

        let result = claimer
            .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
            .await
            .unwrap();

        assert!(!result, "expected verification to fail for open status");
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_with_no_assignee() {
        // Test that verify_claim_at_dispatch returns false when bead has no assignee
        let bead = make_bead("needle-abc", "/tmp/ws");
        let mut bead_unassigned = bead.clone();
        bead_unassigned.status = BeadStatus::InProgress;
        bead_unassigned.assignee = None;

        let store = Arc::new(MockBeadStore::new(vec![bead_unassigned]));
        let claimer = make_claimer(store.clone());
        let target = target_context(&store, "/tmp/ws");

        let result = claimer
            .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
            .await
            .unwrap();

        assert!(!result, "expected verification to fail for unassigned bead");
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_reads_only_the_resolved_target_store() {
        // Two fixture stores hold beads with the SAME ID (bead IDs are only
        // unique per store). The home store's colliding bead is held by a
        // different worker; the target store's bead is held by us. Verification
        // through the resolved target context must judge the claim by the
        // target store's state — reading the home store would answer a
        // question the target store never asked and fail a valid dispatch.
        let mut home_bead = make_bead("needle-collide", "/tmp/home-ws");
        home_bead.status = BeadStatus::InProgress;
        home_bead.assignee = Some("worker-elsewhere".to_string());

        let mut target_bead = make_bead("needle-collide", "/tmp/target-ws");
        target_bead.status = BeadStatus::InProgress;
        target_bead.assignee = Some("worker-1".to_string());

        let home = Arc::new(MockBeadStore::new(vec![home_bead]));
        let target = Arc::new(MockBeadStore::new(vec![target_bead]));

        // The claimer itself is left holding the home store — exactly the
        // mutable state a home-store fallback would consult.
        let claimer = make_claimer(home.clone());
        let target_ctx = target_context(&target, "/tmp/target-ws");

        let result = claimer
            .verify_claim_at_dispatch(
                &target_ctx,
                &BeadId::from("needle-collide"),
                &plain_identity("worker-1"),
            )
            .await
            .unwrap();

        assert!(
            result,
            "verification must pass on the target store's claim even though \
             the home store's colliding bead names a different assignee"
        );
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_ignores_home_store_on_target_mismatch() {
        // Mirror of the collision test: the target store's colliding bead is
        // held by someone else while the home store's would have passed. A
        // home-store fallback would dispatch; the target store must abort it.
        let mut home_bead = make_bead("needle-collide-2", "/tmp/home-ws");
        home_bead.status = BeadStatus::InProgress;
        home_bead.assignee = Some("worker-1".to_string());

        let mut target_bead = make_bead("needle-collide-2", "/tmp/target-ws");
        target_bead.status = BeadStatus::InProgress;
        target_bead.assignee = Some("worker-elsewhere".to_string());

        let home = Arc::new(MockBeadStore::new(vec![home_bead]));
        let target = Arc::new(MockBeadStore::new(vec![target_bead]));

        let claimer = make_claimer(home.clone());
        let target_ctx = target_context(&target, "/tmp/target-ws");

        let result = claimer
            .verify_claim_at_dispatch(
                &target_ctx,
                &BeadId::from("needle-collide-2"),
                &plain_identity("worker-1"),
            )
            .await
            .unwrap();

        assert!(
            !result,
            "verification must fail on the target store's state even though \
             the home store's colliding bead is assigned to this worker"
        );
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_routes_to_the_target_store_not_the_home_store() {
        // Non-colliding pair: the bead exists only in the target store, and a
        // second bead exists only in the home store. Verifying the target-only
        // bead must succeed, and verifying the home-only bead through the
        // target context must fail with a store lookup error — proof the query
        // was routed to the target store, which has never heard of it.
        let mut target_only = make_bead("needle-target-only", "/tmp/target-ws");
        target_only.status = BeadStatus::InProgress;
        target_only.assignee = Some("worker-1".to_string());
        let home_only = make_bead("needle-home-only", "/tmp/home-ws");

        let home = Arc::new(MockBeadStore::new(vec![home_only]));
        let target = Arc::new(MockBeadStore::new(vec![target_only.clone()]));

        let claimer = make_claimer(home.clone());
        let target_ctx = target_context(&target, "/tmp/target-ws");

        let routed = claimer
            .verify_claim_at_dispatch(&target_ctx, &target_only.id, &plain_identity("worker-1"))
            .await
            .unwrap();
        assert!(
            routed,
            "the target-only bead verifies through the target store"
        );

        let home_only_in_target = claimer
            .verify_claim_at_dispatch(
                &target_ctx,
                &BeadId::from("needle-home-only"),
                &plain_identity("worker-1"),
            )
            .await
            .expect_err(
                "the home-only bead must not be visible through the target context — \
                 a store lookup error proves the target store was queried",
            );
        assert!(
            home_only_in_target.to_string().contains("bead not found"),
            "expected a target-store lookup miss, got: {home_only_in_target}"
        );
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_emits_telemetry_on_failure() {
        // Test that verify_claim_at_dispatch emits ClaimVerifyFailed telemetry when verification fails
        let bead = make_bead("needle-tel-fail", "/tmp/ws");
        let mut bead_wrong_worker = bead.clone();
        bead_wrong_worker.status = BeadStatus::InProgress;
        bead_wrong_worker.assignee = Some("attacker-worker".to_string());

        let store = Arc::new(MockBeadStore::new(vec![bead_wrong_worker]));
        let (sink, events) = crate::telemetry::test_utils::MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let claimer = Claimer::new(store.clone(), std::env::temp_dir(), 5, 10, telemetry);
        let target = target_context(&store, "/tmp/ws");

        let _ = claimer
            .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
            .await
            .unwrap();

        drop(claimer);
        // Give telemetry writer time to flush
        tokio::time::sleep(Duration::from_millis(50)).await;

        let captured = events.lock().unwrap();
        let verify_failed = captured
            .iter()
            .find(|event| event.event_type == "bead.claim.verify_failed")
            .expect("ClaimVerifyFailed event must fire on verification failure");

        assert_eq!(verify_failed.bead_id, Some(bead.id.clone()));
        assert_eq!(verify_failed.data["expected_actor"], "worker-1");
        assert!(verify_failed.data["actual_status"]
            .to_string()
            .contains("InProgress"));
        assert_eq!(verify_failed.data["actual_assignee"], "attacker-worker");
        assert_eq!(verify_failed.data["target_workspace"], "/tmp/ws");
        assert_eq!(verify_failed.data["category"], "claim_mismatch");
        assert_eq!(
            verify_failed.data["failed_fields"],
            serde_json::json!(["assignee"]),
            "the failure must name the identity field that moved, not just carry a reason string"
        );
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_emits_telemetry_on_start() {
        // Test that verify_claim_at_dispatch emits ClaimVerifyStarted telemetry
        let bead = make_bead("needle-tel-start", "/tmp/ws");
        let mut bead_claimed = bead.clone();
        bead_claimed.status = BeadStatus::InProgress;
        bead_claimed.assignee = Some("worker-1".to_string());

        let store = Arc::new(MockBeadStore::new(vec![bead_claimed]));
        let (sink, events) = crate::telemetry::test_utils::MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let claimer = Claimer::new(store.clone(), std::env::temp_dir(), 5, 10, telemetry);
        let target = target_context(&store, "/tmp/ws");

        let _ = claimer
            .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
            .await
            .unwrap();

        drop(claimer);
        // Give telemetry writer time to flush
        tokio::time::sleep(Duration::from_millis(50)).await;

        let captured = events.lock().unwrap();
        let verify_started = captured
            .iter()
            .find(|event| event.event_type == "bead.claim.verify_started")
            .expect("ClaimVerifyStarted event must fire when verification starts");

        assert_eq!(verify_started.bead_id, Some(bead.id.clone()));
        assert_eq!(verify_started.data["expected_actor"], "worker-1");
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_emits_telemetry_on_success() {
        // Test that verify_claim_at_dispatch emits ClaimVerifySuccess telemetry
        // when verification passes, carrying the verified workspace and the
        // claim epoch the target store answered with.
        let bead = make_bead("needle-tel-success", "/tmp/ws");
        let mut bead_claimed = bead.clone();
        bead_claimed.status = BeadStatus::InProgress;
        bead_claimed.assignee = Some("worker-1".to_string());

        let store = Arc::new(MockBeadStore::new(vec![bead_claimed]).with_claim_status(
            ClaimStatus {
                status: BeadStatus::InProgress,
                assignee: Some("worker-1".to_string()),
                revision: Some(11),
                claim_epoch: Some(4),
            },
        ));
        let (sink, events) = crate::telemetry::test_utils::MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let claimer = Claimer::new(store.clone(), std::env::temp_dir(), 5, 10, telemetry);
        let target = target_context(&store, "/tmp/ws");

        let verified = claimer
            .verify_claim_at_dispatch(
                &target,
                &bead.id,
                &ClaimIdentity {
                    actor: "worker-1".to_string(),
                    revision: Some(11),
                    claim_epoch: Some(4),
                },
            )
            .await
            .unwrap();
        assert!(verified, "matching four-field identity must verify");

        drop(claimer);
        // Give telemetry writer time to flush
        tokio::time::sleep(Duration::from_millis(50)).await;

        let captured = events.lock().unwrap();
        let verify_success = captured
            .iter()
            .find(|event| event.event_type == "bead.claim.verify_success")
            .expect("ClaimVerifySuccess event must fire when verification passes");

        assert_eq!(verify_success.bead_id, Some(bead.id.clone()));
        assert_eq!(verify_success.data["expected_actor"], "worker-1");
        assert_eq!(
            verify_success.data["workspace"], "/tmp/ws",
            "success telemetry must name the workspace whose store was verified"
        );
        assert_eq!(
            verify_success.data["target_workspace"], "/tmp/ws",
            "success telemetry must expose the target workspace explicitly"
        );
        assert_eq!(
            verify_success.data["claim_epoch"], 4,
            "success telemetry must carry the verified claim epoch"
        );
        assert_eq!(verify_success.data["verified_epoch"], 4);
    }

    #[tokio::test]
    async fn verify_claim_at_dispatch_store_error_fails_closed_with_verify_error() {
        // A store that cannot answer (issue not found, malformed response,
        // timeout, unavailable CLI) must abort dispatch — the live claim is
        // unknown, so proceeding would be an unverified dispatch. The failure
        // emits exactly one `bead.claim.verify_error` naming the category and
        // never a `bead.claim.verify_failed` (the claim identity was never
        // compared, so counting a mismatch would be a lie).
        let bead = make_bead("needle-err-lookup", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_status_error(
                "bead not found: needle-err-lookup fencing_token=secret-token",
            ),
        );
        let (sink, events) = crate::telemetry::test_utils::MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let claimer = Claimer::new(store.clone(), std::env::temp_dir(), 5, 10, telemetry);
        let target = target_context(&store, "/tmp/ws");

        let result = claimer
            .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
            .await;

        assert!(
            result.is_err(),
            "a failed verification lookup must return Err (fail closed), not Ok(_)"
        );

        drop(claimer);
        // Give telemetry writer time to flush
        tokio::time::sleep(Duration::from_millis(50)).await;

        let captured = events.lock().unwrap();
        let errors: Vec<_> = captured
            .iter()
            .filter(|event| event.event_type == "bead.claim.verify_error")
            .collect();
        assert_eq!(
            errors.len(),
            1,
            "exactly one verify_error emission per failed verification, got {}",
            errors.len()
        );
        assert_eq!(errors[0].bead_id, Some(bead.id.clone()));
        assert_eq!(errors[0].data["expected_actor"], "worker-1");
        assert_eq!(errors[0].data["stage"], "dispatch_time");
        assert_eq!(errors[0].data["target_workspace"], "/tmp/ws");
        assert_eq!(
            errors[0].data["category"], "lookup",
            "a missing issue must classify as lookup"
        );
        assert!(
            errors[0].data["detail"]
                .as_str()
                .unwrap()
                .contains("bead not found"),
            "detail must carry the error chain for grep-ability"
        );
        assert!(!errors[0].data["detail"]
            .as_str()
            .unwrap()
            .contains("secret-token"));

        assert!(
            !captured
                .iter()
                .any(|event| event.event_type == "bead.claim.verify_failed"),
            "a verification that never compared identity must not emit ClaimVerifyFailed"
        );
    }

    #[test]
    fn verify_error_categories_classify_by_error_text() {
        use crate::telemetry::ClaimVerifyErrorCategory;

        let cases = [
            (
                anyhow::anyhow!("bead not found: needle-x"),
                ClaimVerifyErrorCategory::Lookup,
            ),
            (
                anyhow::anyhow!("backend 'bead' operation 'show' timed out after 30s"),
                ClaimVerifyErrorCategory::Timeout,
            ),
            (
                anyhow::anyhow!("failed to parse status: 'bananas'"),
                ClaimVerifyErrorCategory::Parse,
            ),
            (
                anyhow::anyhow!(
                    "backend 'bead' operation 'show' failed using /usr/bin/bead: \
                     No such file or directory (os error 2)"
                ),
                ClaimVerifyErrorCategory::Capability,
            ),
            (
                anyhow::anyhow!("store shuffled its indexes inexplicably"),
                ClaimVerifyErrorCategory::Backend,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(
                ClaimVerifyErrorCategory::classify(&error),
                expected,
                "error {error:#} should classify as {expected:?}"
            );
        }
    }

    #[tokio::test]
    async fn verify_success_stays_one_to_one_with_verify_started() {
        // needle-e0054281 (GitHub #20, secondary observation): the reporter
        // counted three `bead.claim.verify_success` per `verify_started`
        // because the two stage re-checks around the canonical dispatch-time
        // verification reused the same event names. The re-checks now emit
        // `bead.claim.recheck_*`, so the canonical pair must stay exactly 1:1.
        // This pins the ratio across repeated verifications and asserts the
        // canonical path never emits a re-check event of its own.
        let bead = make_bead("needle-tel-ratio", "/tmp/ws");
        let mut bead_claimed = bead.clone();
        bead_claimed.status = BeadStatus::InProgress;
        bead_claimed.assignee = Some("worker-1".to_string());

        let store = Arc::new(MockBeadStore::new(vec![bead_claimed]));
        let (sink, events) = crate::telemetry::test_utils::MemorySink::new();
        let telemetry = Telemetry::with_sink("test-worker".to_string(), sink);
        let claimer = Claimer::new(store.clone(), std::env::temp_dir(), 5, 10, telemetry);
        let target = target_context(&store, "/tmp/ws");

        const ROUNDS: usize = 3;
        for _ in 0..ROUNDS {
            let verified = claimer
                .verify_claim_at_dispatch(&target, &bead.id, &plain_identity("worker-1"))
                .await
                .unwrap();
            assert!(verified, "expected each verification to pass");
        }

        drop(claimer);
        // Give telemetry writer time to flush
        tokio::time::sleep(Duration::from_millis(50)).await;

        let captured = events.lock().unwrap();
        let count = |event_type: &str| {
            captured
                .iter()
                .filter(|event| event.event_type == event_type)
                .count()
        };
        assert_eq!(
            count("bead.claim.verify_started"),
            ROUNDS,
            "each canonical verification emits exactly one verify_started"
        );
        assert_eq!(
            count("bead.claim.verify_success"),
            ROUNDS,
            "verify_success must stay 1:1 with verify_started (GitHub #20 counted 3:1)"
        );
        assert_eq!(
            count("bead.claim.recheck_succeeded"),
            0,
            "the canonical verification must not emit stage re-check events"
        );
    }

    // ─── Telemetry-contract tests (needle-d91ca5e9) ────────────────────────────
    //
    // The bf-3uj6i span refactor replaced the `Entered` guard held across the
    // claim await with `.instrument()`, and converted the worker-side
    // `Span::current().record()` calls to explicit `claim_span.record()`.
    // These tests pin the telemetry contract across that refactor: every
    // EventKind emission and every declared `bead.claim` span attribute must
    // still be observable by a downstream layer.

    /// Captures every `record()` delivered to a layer, tagged by span name.
    #[derive(Clone, Default)]
    struct SpanRecordSink {
        records: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl SpanRecordSink {
        /// All records delivered for spans with the given name, in order.
        fn recorded_on(&self, span_name: &str) -> Vec<String> {
            self.records
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == span_name)
                .map(|(_, kv)| kv.clone())
                .collect()
        }
    }

    /// Visitor that stringifies recorded field values.
    struct FieldVisitor(Vec<(String, String)>);

    impl tracing::field::Visit for FieldVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.push((field.name().to_string(), value.to_string()));
        }
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.0.push((field.name().to_string(), value.to_string()));
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    impl<S> tracing_subscriber::Layer<S> for SpanRecordSink
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_record(
            &self,
            id: &tracing::Id,
            fields: &tracing::span::Record<'_>,
            ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let Some(span) = ctx.span(id) else { return };
            let name = span.metadata().name().to_string();
            let mut visitor = FieldVisitor(Vec::new());
            fields.record(&mut visitor);
            let mut records = self.records.lock().unwrap();
            for (key, value) in visitor.0 {
                records.push((name.clone(), format!("{key}={value}")));
            }
        }
    }

    /// Build a `bead.claim` span with exactly the fields `worker::do_claim`
    /// declares (src/worker/mod.rs), so tests observe the production shape.
    fn claim_span_for(bead_id: &BeadId) -> tracing::Span {
        let span = tracing::info_span!(
            "bead.claim",
            needle.bead.id = %bead_id.as_ref(),
            needle.claim.retry_number = tracing::field::Empty,
            needle.claim.result = tracing::field::Empty,
        );
        span.record("needle.claim.retry_number", 1u32);
        span
    }

    /// Collect captured events as (event_type, bead_id, data) tuples.
    fn captured_events(
        events: &Mutex<Vec<crate::telemetry::TelemetryEvent>>,
    ) -> Vec<(String, Option<BeadId>, serde_json::Value)> {
        events
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.event_type.clone(), e.bead_id.clone(), e.data.clone()))
            .collect()
    }

    #[test]
    fn claim_success_emits_events_and_span_attributes() {
        let recorder = SpanRecordSink::default();
        let subscriber = tracing_subscriber::registry().with(recorder.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let bead = make_bead("needle-tel-ok", "/tmp/ws");
        let store = Arc::new(MockBeadStore::new(vec![bead.clone()]));
        let (sink, events) = MemorySink::new();
        // Telemetry::with_sink() calls tokio::spawn() for its writer task, which
        // panics with "there is no reactor running" outside a runtime context.
        // The runtime here is only entered later via block_on, so enter it now.
        let telemetry = {
            let _guard = runtime.enter();
            Telemetry::with_sink("test-worker".to_string(), sink)
        };
        let claimer = Claimer::new(store, std::env::temp_dir(), 5, 10, telemetry.clone());

        let outcome = tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(
                claimer
                    .claim_next(
                        std::slice::from_ref(&bead),
                        "worker-1",
                        &HashSet::new(),
                        "test-strand",
                    )
                    .instrument(claim_span_for(&bead.id)),
            )
        })
        .unwrap();
        assert!(matches!(outcome, ClaimOutcome::Claimed(_)));

        drop(claimer);
        drop(telemetry);
        // The telemetry writer is a tokio::spawn'd task, so it only makes progress
        // while the runtime is being driven. block_on has already returned here, so
        // a std::thread::sleep would let the process idle without ever draining the
        // sink -- the events would never arrive and the assertions below would fail.
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });

        let captured = captured_events(&events);
        let attempt = captured
            .iter()
            .find(|(t, _, _)| t == "bead.claim.attempted")
            .expect("ClaimAttempt event must fire");
        assert_eq!(attempt.1, Some(bead.id.clone()));
        assert_eq!(attempt.2["attempt"], serde_json::json!(1));

        let success = captured
            .iter()
            .find(|(t, _, _)| t == "bead.claim.succeeded")
            .expect("ClaimSuccess event must fire");
        assert_eq!(success.2["priority"], serde_json::json!(1));
        assert_eq!(success.2["strand"], serde_json::json!("test-strand"));

        let recorded = recorder.recorded_on("bead.claim");
        assert!(
            recorded.contains(&format!("needle.bead.id={}", bead.id.as_ref())),
            "bead.claim must record needle.bead.id; got {recorded:?}"
        );
        assert!(
            recorded.contains(&"needle.claim.retry_number=1".to_string()),
            "bead.claim must record needle.claim.retry_number; got {recorded:?}"
        );
        assert!(
            recorded.contains(&"needle.claim.result=succeeded".to_string()),
            "bead.claim must record needle.claim.result=succeeded; got {recorded:?}"
        );
    }

    #[test]
    fn claim_race_lost_emits_event_and_records_result() {
        let recorder = SpanRecordSink::default();
        let subscriber = tracing_subscriber::registry().with(recorder.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let lost = make_bead("needle-tel-lost", "/tmp/ws");
        let won = make_bead("needle-tel-won", "/tmp/ws");
        let store = Arc::new(
            MockBeadStore::new(vec![lost.clone(), won.clone()]).with_claim_results(vec![
                ClaimResult::RaceLost {
                    claimed_by: "other-worker".to_string(),
                },
            ]),
        );
        let (sink, events) = MemorySink::new();
        // Telemetry::with_sink() calls tokio::spawn() for its writer task, which
        // panics with "there is no reactor running" outside a runtime context.
        // The runtime here is only entered later via block_on, so enter it now.
        let telemetry = {
            let _guard = runtime.enter();
            Telemetry::with_sink("test-worker".to_string(), sink)
        };
        let claimer = Claimer::new(store, std::env::temp_dir(), 5, 10, telemetry.clone());

        let outcome = tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(
                claimer
                    .claim_next(&[lost, won], "worker-1", &HashSet::new(), "test-strand")
                    .instrument(claim_span_for(&BeadId::from("needle-tel-lost"))),
            )
        })
        .unwrap();
        assert!(
            matches!(outcome, ClaimOutcome::Claimed(ref b) if b.id == BeadId::from("needle-tel-won"))
        );

        drop(claimer);
        drop(telemetry);
        // The telemetry writer is a tokio::spawn'd task, so it only makes progress
        // while the runtime is being driven. block_on has already returned here, so
        // a std::thread::sleep would let the process idle without ever draining the
        // sink -- the events would never arrive and the assertions below would fail.
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });

        let captured = captured_events(&events);
        let race_lost = captured
            .iter()
            .find(|(t, _, _)| t == "bead.claim.race_lost")
            .expect("ClaimRaceLost event must fire");
        assert_eq!(race_lost.1, Some(BeadId::from("needle-tel-lost")));
        assert_eq!(
            captured
                .iter()
                .filter(|(t, _, _)| t == "bead.claim.attempted")
                .count(),
            2
        );
        assert!(captured.iter().any(|(t, _, _)| t == "bead.claim.succeeded"));

        let recorded = recorder.recorded_on("bead.claim");
        assert!(
            recorded.contains(&"needle.claim.result=race_lost".to_string()),
            "bead.claim must record needle.claim.result=race_lost; got {recorded:?}"
        );
        assert!(
            recorded.contains(&"needle.claim.retry_number=2".to_string()),
            "second attempt must bump needle.claim.retry_number; got {recorded:?}"
        );
        assert!(
            recorded.contains(&"needle.claim.result=succeeded".to_string()),
            "bead.claim must record needle.claim.result=succeeded; got {recorded:?}"
        );
    }

    #[test]
    fn claim_error_threshold_emits_threshold_event_and_error_result() {
        let recorder = SpanRecordSink::default();
        let subscriber = tracing_subscriber::registry().with(recorder.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let bead = make_bead("needle-tel-err", "/tmp/ws");
        let error_result = ClaimResult::ClaimError {
            reason: "br update exited with code 1".to_string(),
        };
        let store = Arc::new(
            MockBeadStore::new(vec![bead.clone()]).with_claim_results(vec![
                error_result.clone(),
                error_result.clone(),
                error_result.clone(),
            ]),
        );
        let (sink, events) = MemorySink::new();
        // Telemetry::with_sink() calls tokio::spawn() for its writer task, which
        // panics with "there is no reactor running" outside a runtime context.
        // The runtime here is only entered later via block_on, so enter it now.
        let telemetry = {
            let _guard = runtime.enter();
            Telemetry::with_sink("test-worker".to_string(), sink)
        };
        let claimer = Claimer::new(store, std::env::temp_dir(), 5, 10, telemetry.clone());

        let mut last_outcome = None;
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..3 {
                // Fresh span per cycle, mirroring worker::do_claim.
                last_outcome = Some(
                    runtime
                        .block_on(
                            claimer
                                .claim_next(
                                    std::slice::from_ref(&bead),
                                    "worker-1",
                                    &HashSet::new(),
                                    "test-strand",
                                )
                                .instrument(claim_span_for(&bead.id)),
                        )
                        .unwrap(),
                );
            }
        });

        match last_outcome.expect("third claim must return an outcome") {
            ClaimOutcome::Suspect {
                consecutive_errors, ..
            } => assert_eq!(consecutive_errors, 3),
            other => panic!("expected Suspect on third claim, got {:?}", other),
        }

        drop(claimer);
        drop(telemetry);
        // The telemetry writer is a tokio::spawn'd task, so it only makes progress
        // while the runtime is being driven. block_on has already returned here, so
        // a std::thread::sleep would let the process idle without ever draining the
        // sink -- the events would never arrive and the assertions below would fail.
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });

        let captured = captured_events(&events);
        assert_eq!(
            captured
                .iter()
                .filter(|(t, _, _)| t == "bead.claim.failed")
                .count(),
            3,
            "each ClaimError must emit ClaimFailed"
        );
        let threshold = captured
            .iter()
            .find(|(t, _, _)| t == "bead.claim.error_threshold")
            .expect("ClaimErrorThreshold event must fire on the third consecutive error");
        assert_eq!(threshold.2["consecutive_errors"], serde_json::json!(3));
        assert_eq!(threshold.1, Some(BeadId::from("needle-tel-err")));

        let recorded = recorder.recorded_on("bead.claim");
        assert_eq!(
            recorded
                .iter()
                .filter(|kv| kv.starts_with("needle.claim.result="))
                .count(),
            3,
            "each attempt must record needle.claim.result; got {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|kv| kv.contains("br update exited with code 1")),
            "error reason must land on needle.claim.result; got {recorded:?}"
        );
    }

    // ── Circuit gate: a red build stops claims ─────────────────────────────
    //
    // The gate is the enforcement half of "a red gate must stop work". Each
    // test pins the CI template so no git subprocess runs, and injects the
    // newest run through the source trait.

    /// Source with a canned newest run (or none), standing in for the cluster.
    struct StaticCircuitSource {
        run: Option<CiWorkflowRun>,
        error: Option<String>,
    }

    #[async_trait]
    impl crate::build_status::CiStatusSource for StaticCircuitSource {
        async fn newest_run(&self, _template: &str) -> anyhow::Result<Option<CiWorkflowRun>> {
            if let Some(error) = &self.error {
                return Err(anyhow!("{}", error));
            }
            Ok(self.run.clone())
        }
    }

    fn ci_run(phase: &str) -> CiWorkflowRun {
        CiWorkflowRun {
            name: format!("needle-ci-{phase}"),
            phase: phase.to_string(),
            created_at: Some(chrono::Utc::now()),
            commit_sha: Some("deadbeef".to_string()),
            ..CiWorkflowRun::default()
        }
    }

    fn circuit_gate(run: Option<CiWorkflowRun>) -> CircuitGate {
        circuit_gate_at(fixture_root("claim-circuit-home"), run)
    }

    /// A gate for `home`, for tests that assert on the gated workspace path:
    /// fixture_root() returns a fresh directory on every call.
    fn circuit_gate_at(home: PathBuf, run: Option<CiWorkflowRun>) -> CircuitGate {
        CircuitGate::new(
            BuildStatusChecker::with_source(
                600,
                Arc::new(StaticCircuitSource { run, error: None }),
            ),
            home,
            vec!["fix-build".to_string(), "ci-red".to_string()],
        )
        .with_template("needle-ci")
    }

    fn claimer_with_gate(beads: Vec<Bead>, gate: CircuitGate) -> Claimer {
        Claimer::new(
            Arc::new(MockBeadStore::new(beads)),
            std::env::temp_dir(),
            5,
            10,
            Telemetry::new("test-worker".to_string()),
        )
        .with_circuit_gate(gate)
    }

    #[tokio::test]
    async fn circuit_gate_refuses_a_claim_while_ci_is_red() {
        let bead = make_bead("needle-open-1", "");
        let claimer = claimer_with_gate(vec![bead.clone()], circuit_gate(Some(ci_run("Failed"))));

        let result = claimer
            .claim_one(&bead.id, "worker-a", &HashSet::new(), Some("pluck"))
            .await
            .expect("a refused claim is not an error");

        match result {
            ClaimResult::NotClaimable { reason } => {
                assert!(
                    reason.contains("circuit open") && reason.contains("Failed"),
                    "refusal must name the open circuit, got: {reason}"
                );
            }
            other => panic!("expected NotClaimable from the open circuit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn circuit_gate_records_the_refusal_as_telemetry() {
        let home = fixture_root("claim-circuit-home");
        let (sink, events) = MemorySink::new();
        let bead = make_bead("needle-open-2", "");
        let claimer = Claimer::new(
            Arc::new(MockBeadStore::new(vec![bead.clone()])),
            std::env::temp_dir(),
            5,
            10,
            Telemetry::with_sink("test-worker".to_string(), sink),
        )
        .with_circuit_gate(circuit_gate_at(home.clone(), Some(ci_run("Error"))));

        let result = claimer
            .claim_one(&bead.id, "worker-a", &HashSet::new(), Some("pluck"))
            .await
            .expect("a refused claim is not an error");
        assert!(matches!(result, ClaimResult::NotClaimable { .. }));

        // The telemetry writer is a spawned task; drive the runtime briefly so
        // the event drains into the sink before asserting.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let captured = events.lock().unwrap().clone();
        let refusal = captured
            .iter()
            .find(|event| event.event_type == "bead.claim.circuit_open")
            .expect("the refusal must be recorded as bead.claim.circuit_open");
        assert_eq!(refusal.bead_id, Some(bead.id.clone()));
        assert_eq!(refusal.data["phase"], serde_json::json!("Error"));
        let circuit = captured
            .iter()
            .find(|event| event.event_type == "strand.circuit_open")
            .expect("the strand circuit event must be recorded");
        assert_eq!(
            circuit.data["workspace"],
            serde_json::json!(home.display().to_string())
        );
        assert_eq!(circuit.data["sha"], serde_json::json!("deadbeef"));
    }

    #[tokio::test]
    async fn circuit_gate_admits_the_bead_that_fixes_the_build() {
        let mut bead = make_bead("needle-fix-1", "");
        bead.labels = vec!["fix-build".to_string()];
        let claimer = claimer_with_gate(vec![bead.clone()], circuit_gate(Some(ci_run("Failed"))));

        let result = claimer
            .claim_one(&bead.id, "worker-a", &HashSet::new(), Some("pluck"))
            .await
            .expect("claim succeeds");
        assert!(
            matches!(result, ClaimResult::Claimed(_)),
            "a fix-build bead must stay claimable while CI is red, got {result:?}"
        );
    }

    #[tokio::test]
    async fn circuit_gate_never_blocks_on_green_pending_or_absent_ci() {
        for phase in ["Succeeded", "Running", "Pending"] {
            let bead = make_bead("needle-green", "");
            let claimer = claimer_with_gate(vec![bead.clone()], circuit_gate(Some(ci_run(phase))));
            let result = claimer
                .claim_one(&bead.id, "worker-a", &HashSet::new(), Some("pluck"))
                .await
                .expect("claim succeeds");
            assert!(
                matches!(result, ClaimResult::Claimed(_)),
                "phase {phase} must not block a claim, got {result:?}"
            );
        }

        // A workspace with no CI history at all has no verdict either.
        let bead = make_bead("needle-no-ci", "");
        let claimer = claimer_with_gate(vec![bead.clone()], circuit_gate(None));
        let result = claimer
            .claim_one(&bead.id, "worker-a", &HashSet::new(), Some("pluck"))
            .await
            .expect("claim succeeds");
        assert!(matches!(result, ClaimResult::Claimed(_)));
    }

    #[tokio::test]
    async fn circuit_gate_fails_open_when_ci_cannot_be_reached() {
        let bead = make_bead("needle-outage", "");
        let gate = CircuitGate::new(
            BuildStatusChecker::with_source(
                600,
                Arc::new(StaticCircuitSource {
                    run: None,
                    error: Some("connection refused".to_string()),
                }),
            ),
            fixture_root("claim-circuit-home"),
            vec!["fix-build".to_string()],
        )
        .with_template("needle-ci");
        let claimer = claimer_with_gate(vec![bead.clone()], gate);

        let result = claimer
            .claim_one(&bead.id, "worker-a", &HashSet::new(), Some("pluck"))
            .await
            .expect("claim succeeds");
        assert!(
            matches!(result, ClaimResult::Claimed(_)),
            "an unreachable CI source is no verdict, so it must not block: {result:?}"
        );
    }

    #[tokio::test]
    async fn circuit_gate_leaves_other_workspaces_alone() {
        // Circuit state is per-workspace: NEEDLE being red says nothing about
        // a bead that lives in another repository.
        let mut remote = make_bead("remote-bead-1", "/home/coding/other-repo");
        remote.workspace = PathBuf::from("/home/coding/other-repo");
        let claimer = claimer_with_gate(vec![remote.clone()], circuit_gate(Some(ci_run("Failed"))));

        let result = claimer
            .claim_one(&remote.id, "worker-a", &HashSet::new(), Some("explore"))
            .await
            .expect("claim succeeds");
        assert!(
            matches!(result, ClaimResult::Claimed(_)),
            "a red home workspace must not block another repo's bead, got {result:?}"
        );
    }

    #[tokio::test]
    async fn circuit_gate_matches_its_own_workspace_path() {
        let home = fixture_root("claim-circuit-home");
        let mut bead = make_bead("needle-ws-1", "");
        bead.workspace = home.clone();
        let claimer = claimer_with_gate(
            vec![bead.clone()],
            circuit_gate_at(home.clone(), Some(ci_run("Failed"))),
        );

        let result = claimer
            .claim_one(&bead.id, "worker-a", &HashSet::new(), Some("pluck"))
            .await
            .expect("a refused claim is not an error");
        assert!(
            matches!(result, ClaimResult::NotClaimable { .. }),
            "a bead whose workspace is the gated workspace is gated, got {result:?}"
        );
    }

    #[test]
    fn claim_handle_renewal_rotates_only_after_matching_the_retained_credential() {
        let capabilities = ClaimCapabilities {
            fenced_claim: true,
            renewable_lease: true,
            guarded_mutations: true,
            credential_stdin: true,
        };
        let now = Utc::now();
        let initial = ClaimHandle::fenced(
            BeadId::from("needle-handle-test"),
            "workspace-sha256".to_string(),
            "worker-a".to_string(),
            Some(7),
            Some(3),
            "initial-secret-credential".to_string(),
            now + chrono::Duration::seconds(60),
            capabilities,
        );
        let renewed = initial.renewed(
            8,
            Some(3),
            "rotated-secret-credential".to_string(),
            now + chrono::Duration::seconds(180),
        );

        assert!(renewed.accepts_renewal(&initial, "initial-secret-credential"));
        assert!(!renewed.accepts_renewal(&initial, "another-workers-credential"));
        assert_eq!(renewed.starting_revision, Some(7));
        assert_eq!(renewed.current_revision, Some(8));

        let debug = format!("{renewed:?}");
        let metadata = serde_json::to_string(&renewed.metadata()).unwrap();
        for secret in ["initial-secret-credential", "rotated-secret-credential"] {
            assert!(!debug.contains(secret));
            assert!(!metadata.contains(secret));
        }
    }
}
