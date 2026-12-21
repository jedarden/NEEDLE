//! Scheduled retention sweeps for workspaces without a live NEEDLE worker.
//!
//! The normal Mend strand cleans traces while a workspace is active.  This
//! module supplies the complementary operator-facing sweep: discover real
//! `.beads` workspaces in a deterministic order, skip workspaces whose
//! worker is live, and delegate eligible mutations to the canonical trace
//! cleanup implementation. A live (unfinished) capture protects itself, not
//! its workspace: one abandoned capture — a crashed or killed attempt whose
//! outcome handling never ran — no longer blocks pruning of the finalized
//! captures around it, because both the plan and the executor classify
//! unfinished captures per directory and treat an abandoned one as a
//! failed capture for retention.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use fs2::FileExt;
use serde::Serialize;

use crate::config::{CliOverrides, Config, ConfigLoader};
use crate::registry::{is_pid_alive, Registry};
use crate::state_dir;
use crate::trace::{
    capture_is_unfinished, cleanup_traces_with_live_workers, latest_mtime_secs,
    unfinished_capture_abandoned, TraceCleanupOptions, TraceMetadata,
};

const CAPTURE_FILES: [&str; 5] = [
    "trace.jsonl",
    "stdout.txt",
    "stderr.txt",
    "test-output.txt",
    "prompt.md",
];
const DELETE_FILES: [&str; 8] = [
    "trace.jsonl",
    "stdout.txt",
    "stderr.txt",
    "test-output.txt",
    "prompt.md",
    "test_metrics.json",
    "compilation_errors.json",
    "metadata.json",
];

/// Machine-readable result printed by the scheduled command.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SweepSummary {
    pub dry_run: bool,
    pub workspaces_seen: u64,
    pub workspaces_swept: u64,
    pub workspaces_skipped_active: u64,
    /// Workspaces skipped because an unfinished capture might be live.
    ///
    /// Retention now classifies unfinished captures per directory: a live
    /// capture protects itself while the finalized captures around it age
    /// out, so a workspace is never skipped for containing one and this
    /// counter stays at zero. The field is kept for the JSON schema
    /// consumers (timers, disk-steward beads) that read it.
    pub workspaces_skipped_live_capture: u64,
    pub skipped_noncanonical: u64,
    pub traces_pruned: u64,
    pub traces_deleted: u64,
    pub bytes_reclaimed: u64,
    pub errors: u64,
}

#[derive(Debug, Default)]
pub(crate) struct WorkspacePlan {
    pub(crate) skipped_noncanonical: u64,
    pub(crate) traces_pruned: u64,
    pub(crate) traces_deleted: u64,
    bytes_reclaimable: u64,
}

/// Run one deterministic sweep.
pub fn sweep(root: &Path, explicit_workspaces: &[PathBuf], dry_run: bool) -> Result<SweepSummary> {
    let (root_config, _) = ConfigLoader::load_resolved(root, CliOverrides::default())?;
    state_dir::set_configured(root_config.paths.state_dir.clone());
    let (live_workspaces, live_worker_ids) = live_worker_workspaces(&root_config)?;
    let (workspaces, discovery_errors) = if explicit_workspaces.is_empty() {
        discover_workspaces_report(root)?
    } else {
        let mut paths = explicit_workspaces.to_vec();
        paths.sort();
        paths.dedup();
        (paths, 0)
    };

    let mut summary = SweepSummary {
        dry_run,
        workspaces_seen: workspaces.len() as u64,
        errors: discovery_errors,
        ..SweepSummary::default()
    };

    for workspace in workspaces {
        let Some(workspace_identity) = real_path(&workspace) else {
            summary.errors += 1;
            continue;
        };
        if live_workspaces.contains(&workspace_identity) {
            summary.workspaces_skipped_active += 1;
            continue;
        }

        let result = sweep_workspace(&workspace_identity, &live_worker_ids, dry_run);
        match result {
            Ok(plan) => {
                summary.workspaces_swept += 1;
                summary.traces_pruned += plan.traces_pruned;
                summary.traces_deleted += plan.traces_deleted;
                summary.skipped_noncanonical += plan.skipped_noncanonical;
                summary.bytes_reclaimed = summary
                    .bytes_reclaimed
                    .saturating_add(plan.bytes_reclaimable);
            }
            Err(error) => {
                tracing::warn!(workspace = %workspace_identity.display(), error = %error, "trace retention sweep skipped workspace");
                summary.errors += 1;
            }
        }
    }

    Ok(summary)
}

/// Discover workspaces without following symlinks.  Sorting both directory
/// entries and the final result keeps repeated timer runs reproducible.
pub fn discover_workspaces(root: &Path) -> Result<Vec<PathBuf>> {
    Ok(discover_workspaces_report(root)?.0)
}

fn discover_workspaces_report(root: &Path) -> Result<(Vec<PathBuf>, u64)> {
    if !is_real_dir(root) {
        return Ok((Vec::new(), 0));
    }
    let mut found = Vec::new();
    let mut errors = 0;
    // The configured scan root can itself be a workspace (for example the
    // lab user's home bead store) while also containing sibling workspaces.
    // Include the root and keep walking there; nested workspaces still stop
    // descent so their internal directories are not treated as repositories.
    discover_from(root, &mut found, &mut errors, true)?;
    found.sort();
    found.dedup();
    Ok((found, errors))
}

fn discover_from(
    path: &Path,
    found: &mut Vec<PathBuf>,
    errors: &mut u64,
    descend_into_workspace: bool,
) -> Result<()> {
    let beads_dir = path.join(".beads");
    if is_real_dir(&beads_dir) && is_real_dir(&beads_dir.join("traces")) {
        found.push(path.to_path_buf());
        if !descend_into_workspace {
            return Ok(());
        }
    }

    let mut entries = match sorted_entries(path) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "trace retention discovery skipped unreadable directory");
            *errors += 1;
            return Ok(());
        }
    };
    for entry in entries.drain(..) {
        let name = entry.file_name();
        let name = name.and_then(|name| name.to_str());
        if name.is_some_and(|name| {
            name.starts_with('.')
                || matches!(name, "target" | "node_modules" | "scratch" | "backups")
        }) {
            continue;
        }
        if is_real_dir(&entry) {
            discover_from(&entry, found, errors, false)?;
        }
    }
    Ok(())
}

fn sorted_entries(path: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(path)
        .with_context(|| format!("failed to read workspace root {}", path.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|entry| !matches!(entry.file_name(), Some(name) if name == ".needle"))
        .collect::<Vec<_>>();
    entries.sort();
    Ok(entries)
}

fn live_worker_workspaces(config: &Config) -> Result<(HashSet<PathBuf>, HashSet<String>)> {
    let registry = Registry::new(&state_dir::root_for(&config.workspace.home).join("state"));
    let mut live = HashSet::new();
    let mut live_ids = HashSet::new();
    for worker in registry.list_all()? {
        if is_pid_alive(worker.pid) {
            if let Some(workspace) = real_path(&worker.workspace) {
                live.insert(workspace);
            }
            live_ids.insert(worker.id);
        }
    }
    Ok((live, live_ids))
}

fn sweep_workspace(
    workspace: &Path,
    live_worker_ids: &HashSet<String>,
    dry_run: bool,
) -> Result<WorkspacePlan> {
    let (config, _) = ConfigLoader::load_resolved(workspace, CliOverrides::default())?;
    let traces_dir = workspace.join(".beads").join("traces");
    if !is_real_dir(&traces_dir) {
        return Ok(WorkspacePlan::default());
    }

    sweep_traces(
        &traces_dir,
        config.strands.learning.trace_retention_failed_days,
        config.strands.learning.trace_retention_success_days,
        config.attempt_archive.enabled,
        config.attempt_archive.prune_local_after_spool,
        live_worker_ids,
        dry_run,
    )
}

pub(crate) fn sweep_traces(
    traces_dir: &Path,
    retention_days_failed: u32,
    retention_days_success: u32,
    archive_enabled: bool,
    prune_local_after_spool: bool,
    live_worker_ids: &HashSet<String>,
    dry_run: bool,
) -> Result<WorkspacePlan> {
    // A dry run is read-only, including its coordination behavior: creating a
    // lock file under every scanned workspace would make a fleet preview
    // mutate repositories outside the NEEDLE checkout.
    if dry_run {
        return plan_workspace(
            traces_dir,
            retention_days_failed,
            retention_days_success,
            archive_enabled,
            prune_local_after_spool,
            live_worker_ids,
        );
    }

    let lock = retention_lock(traces_dir)?;
    // The plan pass validates the tree (symlink rejection) and estimates
    // the reclaimable bytes for dry runs; the executor below re-derives the
    // applied counts from its own mutations.
    plan_workspace(
        traces_dir,
        retention_days_failed,
        retention_days_success,
        archive_enabled,
        prune_local_after_spool,
        live_worker_ids,
    )?;

    let before = directory_bytes(traces_dir)?;
    let cleanup = cleanup_traces_with_live_workers(
        traces_dir,
        retention_days_failed,
        retention_days_success,
        TraceCleanupOptions {
            archive_enabled,
            prune_local_after_spool,
        },
        live_worker_ids,
    )?;
    let after = directory_bytes(traces_dir)?;
    drop(lock);

    Ok(WorkspacePlan {
        traces_pruned: u64::from(cleanup.traces_pruned),
        traces_deleted: u64::from(cleanup.traces_deleted),
        skipped_noncanonical: u64::from(cleanup.skipped_noncanonical),
        bytes_reclaimable: before.saturating_sub(after),
    })
}

fn retention_lock(traces_dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(traces_dir.join(".retention.lock"))
        .context("failed to open trace retention lock")?;
    file.lock_exclusive()
        .context("failed to acquire trace retention lock")?;
    Ok(file)
}

/// Sweep-wide parameters shared by every capture inspection in one
/// workspace pass.
struct CaptureContext<'a> {
    now: u64,
    retention_days_failed: u32,
    retention_days_success: u32,
    /// Whether `prune_local_after_spool` requires a `spooled.json` marker
    /// before any capture may be deleted.
    archive_gate_required: bool,
    live_worker_ids: &'a HashSet<String>,
}

fn plan_workspace(
    traces_dir: &Path,
    retention_days_failed: u32,
    retention_days_success: u32,
    archive_enabled: bool,
    prune_local_after_spool: bool,
    live_worker_ids: &HashSet<String>,
) -> Result<WorkspacePlan> {
    reject_symlinks(traces_dir)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ctx = CaptureContext {
        now,
        retention_days_failed,
        retention_days_success,
        archive_gate_required: archive_enabled && prune_local_after_spool,
        live_worker_ids,
    };
    let mut plan = WorkspacePlan::default();

    for bead_dir in sorted_entries(traces_dir)? {
        if !is_real_dir(&bead_dir) {
            if is_symlink(&bead_dir) {
                anyhow::bail!("trace tree contains a symlink");
            }
            continue;
        }

        inspect_capture(&bead_dir, true, &ctx, &mut plan)?;

        for attempt_dir in sorted_entries(&bead_dir)? {
            if is_symlink(&attempt_dir) {
                anyhow::bail!("trace tree contains a symlink");
            }
            if is_real_dir(&attempt_dir) {
                inspect_capture(&attempt_dir, false, &ctx, &mut plan)?;
            }
        }
    }
    Ok(plan)
}

fn inspect_capture(
    path: &Path,
    has_attempt_children: bool,
    ctx: &CaptureContext<'_>,
    plan: &mut WorkspacePlan,
) -> Result<()> {
    let metadata_path = path.join("metadata.json");
    let metadata: Option<TraceMetadata> = if !is_real_file(&metadata_path) {
        None
    } else {
        let metadata_bytes = fs::read(&metadata_path).context("failed to read trace metadata")?;
        match serde_json::from_slice(&metadata_bytes) {
            Ok(metadata) => Some(metadata),
            Err(_) => {
                plan.skipped_noncanonical += 1;
                return Ok(());
            }
        }
    };

    // A live capture protects itself, never its workspace: an unfinished
    // capture — metadata absent while data exists (the dispatch died before
    // finalize), or started_at recorded without finished_at (outcome
    // handling never ran) — is skipped here but no longer blocks the
    // finalized captures around it. Once it is abandoned (untouched beyond
    // the abandonment window with no live owning worker) it is treated as a
    // failed capture for retention.
    let unfinished = capture_is_unfinished(metadata.as_ref());
    if unfinished {
        let has_data = capture_has_data(path)?;
        if metadata.is_none() && !has_data {
            return Ok(());
        }
        let owner = metadata
            .as_ref()
            .map_or("", |metadata| metadata.worker_id.as_str());
        if !unfinished_capture_abandoned(path, owner, ctx.now, ctx.live_worker_ids) {
            return Ok(());
        }
    }

    let age_days = match &metadata {
        Some(metadata) => {
            ctx.now
                .saturating_sub(metadata.captured_at.timestamp().max(0) as u64)
                / 86_400
        }
        // No metadata: the newest file activity is the only age signal.
        None => {
            let latest = latest_mtime_secs(path).unwrap_or(ctx.now);
            ctx.now.saturating_sub(latest) / 86_400
        }
    };
    let archive_gate_open = !ctx.archive_gate_required || is_real_file(&path.join("spooled.json"));
    let failed = match &metadata {
        Some(metadata) => unfinished || metadata.exit_code != 0,
        None => true,
    };
    let has_data = capture_has_data(path)?;
    if !archive_gate_open {
        return Ok(());
    }
    if failed && age_days > u64::from(ctx.retention_days_failed) {
        plan.traces_deleted += 1;
        plan.bytes_reclaimable = plan
            .bytes_reclaimable
            .saturating_add(if has_attempt_children {
                sum_named_files(path, &DELETE_FILES)?
            } else {
                directory_bytes(path)?
            });
    } else if !failed && has_data && age_days > u64::from(ctx.retention_days_success) {
        plan.traces_pruned += 1;
        plan.bytes_reclaimable = plan
            .bytes_reclaimable
            .saturating_add(sum_named_files(path, &CAPTURE_FILES)?);
    }
    Ok(())
}

fn capture_has_data(path: &Path) -> Result<bool> {
    for name in CAPTURE_FILES {
        let child = path.join(name);
        if is_symlink(&child) {
            anyhow::bail!("trace tree contains a symlink");
        }
        if is_real_file(&child) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn sum_named_files(path: &Path, names: &[&str]) -> Result<u64> {
    let mut total: u64 = 0;
    for name in names {
        let child = path.join(name);
        if is_symlink(&child) {
            anyhow::bail!("trace tree contains a symlink");
        }
        if is_real_file(&child) {
            total = total.saturating_add(fs::metadata(child)?.len());
        }
    }
    Ok(total)
}

fn directory_bytes(path: &Path) -> Result<u64> {
    if !is_real_dir(path) {
        return Ok(0);
    }
    let mut total: u64 = 0;
    for entry in sorted_entries(path)? {
        if is_symlink(&entry) {
            anyhow::bail!("trace tree contains a symlink");
        }
        if is_real_file(&entry) {
            total = total.saturating_add(fs::metadata(&entry)?.len());
        } else if is_real_dir(&entry) {
            total = total.saturating_add(directory_bytes(&entry)?);
        }
    }
    Ok(total)
}

fn real_path(path: &Path) -> Option<PathBuf> {
    is_real_dir(path)
        .then(|| fs::canonicalize(path).ok())
        .flatten()
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_dir())
        .unwrap_or(false)
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn reject_symlinks(path: &Path) -> Result<()> {
    for entry in sorted_entries(path)? {
        if is_symlink(&entry) {
            anyhow::bail!("trace tree contains a symlink");
        }
        if is_real_dir(&entry) {
            reject_symlinks(&entry)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::LazyLock;

    use chrono::{Duration, Utc};
    use filetime::{set_file_mtime, FileTime};
    use tempfile::TempDir;

    use super::sweep_traces;
    use crate::trace::{
        cleanup_traces_with_live_workers, TraceCleanupOptions, TraceMetadata, STDOUT_FILE,
    };
    use crate::types::BeadId;

    static NO_LIVE_WORKERS: LazyLock<HashSet<String>> = LazyLock::new(HashSet::new);

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn finished_success_metadata(age_days: u64) -> TraceMetadata {
        let captured_at = Utc::now() - Duration::days(age_days as i64);
        TraceMetadata {
            bead_id: BeadId::from("needle-test"),
            worker_id: "needle-test-worker".to_string(),
            exit_code: 0,
            captured_at,
            started_at: Some(captured_at),
            finished_at: Some(captured_at + Duration::hours(1)),
            ..TraceMetadata::default()
        }
    }

    fn unfinished_metadata(worker_id: &str, age_days: u64) -> TraceMetadata {
        let started_at = Utc::now() - Duration::days(age_days as i64);
        TraceMetadata {
            bead_id: BeadId::from("needle-test"),
            worker_id: worker_id.to_string(),
            exit_code: 0,
            captured_at: started_at,
            started_at: Some(started_at),
            finished_at: None,
            ..TraceMetadata::default()
        }
    }

    /// Create `<traces>/<bead>/<attempt>/` with stdout.txt and metadata.json
    /// from `metadata`, aging every file `mtime_age_days` into the past.
    fn stage_attempt(
        traces_dir: &Path,
        bead: &str,
        attempt: &str,
        metadata: &TraceMetadata,
        mtime_age_days: u64,
    ) -> std::path::PathBuf {
        let dir = traces_dir.join(bead).join(attempt);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(STDOUT_FILE), "captured stdout\n").unwrap();
        std::fs::write(
            dir.join("metadata.json"),
            serde_json::to_string_pretty(metadata).unwrap(),
        )
        .unwrap();
        age_files(&dir, mtime_age_days);
        dir
    }

    fn age_files(dir: &Path, days: u64) {
        let time = FileTime::from_unix_time((now_secs().saturating_sub(days * 86_400)) as i64, 0);
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            set_file_mtime(entry.path(), time).unwrap();
        }
    }

    fn default_options() -> TraceCleanupOptions {
        TraceCleanupOptions::default()
    }

    /// The core regression: one unfinished capture must protect only itself.
    /// A finalized successful capture past its retention in the same tree is
    /// still pruned.
    #[test]
    fn trace_retention_prunes_finalized_sibling_of_fresh_unfinished_capture() {
        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");

        let finished = stage_attempt(
            &traces_dir,
            "needle-old",
            "attempt-old",
            &finished_success_metadata(3),
            3,
        );
        // A capture with data but no metadata.json: a dispatch that has not
        // reached finalize yet, freshly active.
        let live = traces_dir.join("needle-live").join("attempt-live");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join(STDOUT_FILE), "streaming\n").unwrap();

        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            default_options(),
            &NO_LIVE_WORKERS,
        )
        .unwrap();

        assert_eq!(summary.traces_pruned, 1);
        assert!(!finished.join(STDOUT_FILE).exists());
        assert!(finished.join("metadata.json").exists());
        assert!(
            live.join(STDOUT_FILE).exists(),
            "the fresh unfinished capture must be untouched"
        );
    }

    /// The same protection through the scheduled sweep's read-only plan: the
    /// workspace is no longer skipped, the live capture is simply not
    /// counted, and nothing is mutated.
    #[test]
    fn trace_retention_dry_run_plans_prune_despite_fresh_unfinished_capture() {
        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        stage_attempt(
            &traces_dir,
            "needle-old",
            "attempt-old",
            &finished_success_metadata(3),
            3,
        );
        let live = traces_dir.join("needle-live").join("attempt-live");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join(STDOUT_FILE), "streaming\n").unwrap();

        let plan = sweep_traces(&traces_dir, 7, 1, false, false, &NO_LIVE_WORKERS, true).unwrap();

        assert_eq!(plan.traces_pruned, 1);
        assert_eq!(plan.traces_deleted, 0);
        assert!(live.join(STDOUT_FILE).exists());
        assert!(
            traces_dir
                .join("needle-old")
                .join("attempt-old")
                .join(STDOUT_FILE)
                .exists(),
            "a dry run must not mutate anything"
        );
    }

    /// A started-at-without-finished_at capture beyond the abandonment
    /// window with no live owner is treated as a failed capture: deleted
    /// after the *failed* retention, not the success one — and a fresh one
    /// is left alone regardless of its recorded start date.
    #[test]
    fn trace_retention_abandoned_started_capture_uses_failed_retention() {
        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        let abandoned = stage_attempt(
            &traces_dir,
            "needle-crashed",
            "attempt-crashed",
            &unfinished_metadata("needle-dead-worker", 30),
            30,
        );
        let active = stage_attempt(
            &traces_dir,
            "needle-active",
            "attempt-active",
            &unfinished_metadata("needle-dead-worker", 30),
            0,
        );

        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            default_options(),
            &NO_LIVE_WORKERS,
        )
        .unwrap();

        assert_eq!(summary.traces_deleted, 1);
        assert!(!abandoned.exists(), "abandoned capture is deleted");
        assert!(
            active.exists(),
            "a recently-active unfinished capture is still live"
        );
    }

    /// A capture whose dispatch died before finalize (data, no metadata)
    /// is deleted under failed retention once abandoned — it is not
    /// skipped forever, and not counted as noncanonical.
    #[test]
    fn trace_retention_abandoned_data_without_metadata_is_deleted() {
        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        let dir = traces_dir.join("needle-orphan").join("attempt-orphan");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(STDOUT_FILE), "partial stdout\n").unwrap();
        std::fs::write(dir.join("trace.jsonl"), "{\"event\":1}\n").unwrap();
        age_files(&dir, 30);

        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            default_options(),
            &NO_LIVE_WORKERS,
        )
        .unwrap();

        assert_eq!(summary.traces_deleted, 1);
        assert_eq!(summary.skipped_noncanonical, 0);
        assert!(!dir.exists());
    }

    /// The live-worker bound: an untouched-but-recently-owned unfinished
    /// capture survives when its owner is alive, and is cleaned once the
    /// owner is gone.
    #[test]
    fn trace_retention_live_worker_protects_stale_unfinished_capture() {
        let metadata = unfinished_metadata("needle-live-1", 30);

        let protected_temp = TempDir::new().unwrap();
        let protected_traces = protected_temp.path().join("traces");
        let protected = stage_attempt(
            &protected_traces,
            "needle-owned",
            "attempt-owned",
            &metadata,
            30,
        );
        let mut live = HashSet::new();
        live.insert("needle-live-1".to_string());
        let summary =
            cleanup_traces_with_live_workers(&protected_traces, 7, 1, default_options(), &live)
                .unwrap();
        assert_eq!(summary.traces_deleted, 0);
        assert!(protected.exists());

        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        let dir = stage_attempt(&traces_dir, "needle-owned", "attempt-owned", &metadata, 30);
        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            default_options(),
            &NO_LIVE_WORKERS,
        )
        .unwrap();
        assert_eq!(summary.traces_deleted, 1);
        assert!(!dir.exists());
    }

    /// Fresh file activity beats a stale recorded start: a capture whose
    /// metadata says it began 30 days ago but whose files are being written
    /// right now is live and protected.
    #[test]
    fn trace_retention_fresh_file_activity_protects_unfinished_capture() {
        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        let dir = stage_attempt(
            &traces_dir,
            "needle-streaming",
            "attempt-streaming",
            &unfinished_metadata("needle-dead-worker", 30),
            30,
        );
        // The streaming writer keeps appending after the old start.
        std::fs::write(dir.join(STDOUT_FILE), "newer stream data\n").unwrap();

        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            default_options(),
            &NO_LIVE_WORKERS,
        )
        .unwrap();

        assert_eq!(summary.traces_deleted, 0);
        assert_eq!(summary.traces_pruned, 0);
        assert!(dir.join(STDOUT_FILE).exists());
    }

    /// Legacy flat layout: a bead-level capture without metadata aging out
    /// beside a live attempt directory takes only its own flat files; the
    /// attempt directory and the bead shell survive for the live capture.
    #[test]
    fn trace_retention_abandoned_flat_capture_beside_live_attempt_is_deleted_alone() {
        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        let bead = traces_dir.join("needle-mixed");
        std::fs::create_dir_all(&bead).unwrap();
        std::fs::write(bead.join(STDOUT_FILE), "legacy flat stdout\n").unwrap();
        std::fs::write(bead.join("trace.jsonl"), "{\"event\":\"legacy\"}\n").unwrap();
        age_files(&bead, 30);
        let live_attempt = bead.join("attempt-live");
        std::fs::create_dir_all(&live_attempt).unwrap();
        std::fs::write(live_attempt.join(STDOUT_FILE), "streaming\n").unwrap();

        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            default_options(),
            &NO_LIVE_WORKERS,
        )
        .unwrap();

        assert_eq!(summary.traces_deleted, 1);
        assert!(!bead.join(STDOUT_FILE).exists());
        assert!(!bead.join("trace.jsonl").exists());
        assert!(
            live_attempt.join(STDOUT_FILE).exists(),
            "the live attempt sibling must be untouched"
        );
    }

    /// The archive spool gate still applies to abandoned captures: without
    /// a spooled marker the capture waits; with one it is reclaimed.
    #[test]
    fn trace_retention_archive_gate_still_blocks_abandoned_capture() {
        let metadata = unfinished_metadata("needle-dead-worker", 30);

        let blocked_temp = TempDir::new().unwrap();
        let blocked_traces = blocked_temp.path().join("traces");
        let blocked = stage_attempt(
            &blocked_traces,
            "needle-spool",
            "attempt-unspooled",
            &metadata,
            30,
        );
        let summary = cleanup_traces_with_live_workers(
            &blocked_traces,
            7,
            1,
            TraceCleanupOptions {
                archive_enabled: true,
                prune_local_after_spool: true,
            },
            &NO_LIVE_WORKERS,
        )
        .unwrap();
        assert_eq!(summary.traces_deleted, 0);
        assert!(blocked.exists());

        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        let dir = stage_attempt(
            &traces_dir,
            "needle-spool",
            "attempt-spooled",
            &metadata,
            30,
        );
        std::fs::write(dir.join("spooled.json"), "{}\n").unwrap();
        // The spool marker is as old as the capture: fresh spool activity
        // would keep the capture protected, which the previous half covers.
        age_files(&dir, 30);
        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            TraceCleanupOptions {
                archive_enabled: true,
                prune_local_after_spool: true,
            },
            &NO_LIVE_WORKERS,
        )
        .unwrap();
        assert_eq!(summary.traces_deleted, 1);
        assert!(!dir.exists());
    }

    /// Finished captures keep their existing rules across the refactor: a
    /// finalized failure is deleted after the failed retention, and the
    /// planner's counts agree with the executor's.
    #[test]
    fn trace_retention_finished_failed_capture_still_deleted_and_plan_agrees() {
        let temp = TempDir::new().unwrap();
        let traces_dir = temp.path().join("traces");
        let mut metadata = finished_success_metadata(30);
        metadata.exit_code = 1;
        let dir = stage_attempt(
            &traces_dir,
            "needle-failed",
            "attempt-failed",
            &metadata,
            30,
        );

        let plan = sweep_traces(&traces_dir, 7, 1, false, false, &NO_LIVE_WORKERS, true).unwrap();
        assert_eq!(plan.traces_deleted, 1);

        let summary = cleanup_traces_with_live_workers(
            &traces_dir,
            7,
            1,
            default_options(),
            &NO_LIVE_WORKERS,
        )
        .unwrap();
        assert_eq!(summary.traces_deleted, 1);
        assert!(!dir.exists());
    }
}
