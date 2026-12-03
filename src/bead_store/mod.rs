//! Abstract bead store interface and CLI implementations.
//!
//! NEEDLE interacts with beads exclusively through the `BeadStore` trait. The
//! default implementation shells out to `bf` (bead-forge) with `--json` output.
//! JSON parsing failures are explicit errors — never silently treated as empty
//! results (v1 bug).
//!
//! The trait is `Send + Sync` because it is called from async worker tasks.
//!
//! `CliBeadStore` binds one backend descriptor to one executable, preventing
//! command grammar and binary identity from being mixed accidentally.
//!
//! IMPORTANT: authors of the `bead-rs`/beads_rust descriptor must probe the
//! actual beads_rust binary (including its help and output), not infer its
//! dialect from this module, `CliBeadStore`, or the bead-forge descriptor.
//!
//! Depends on: `types`.

pub mod backend;
/// Runtime backend capability snapshots and N-T11 transition gates.
pub mod capabilities;
mod cli_store;
mod strategies;
mod sync_guard;
mod version_handshake;

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;

use crate::claim::{ClaimCapabilities, ClaimHandle, ClaimRenewal};
use crate::process_guard::ProcessGuardSync;
use crate::types::{Bead, BeadId, BeadStatus, ClaimResult, ClaimStatus};
use tracing::{debug, warn};

// Re-export the implementations so consumers don't need to change their imports
pub use backend::{
    builtin_bead_backends, load_bead_backends, BeadBackend, BeadBackendCapabilities,
    BeadBackendErrorMarkers, BeadBackendQuirk, BeadOperationSpec, ParseShape,
};
pub(crate) use cli_store::operation_failed_with;
pub use cli_store::{
    discover_native_bead_binary, first_native_bead_binary, is_bead_route_router, CliBeadStore,
    BEAD_ROUTE_ROUTER_MARKER,
};
pub use version_handshake::{check_bead_forge_version, run_version_handshake, VersionCheck};

/// Label prefix of the soft retry cooldown a failed attempt leaves on a bead.
///
/// Unlike `quarantine-until:`, this window is a scheduling preference rather
/// than a hold: [`CliBeadStore::ready`] never filters on it, and Pluck holds a
/// cooling bead back only while other candidates exist (needle-ebe67029).
pub(crate) const RETRY_COOLDOWN_LABEL_PREFIX: &str = "retry-cooldown-until:";

/// Parse an `<prefix><rfc3339>` expiry label into its instant.
///
/// A malformed label is treated as absent so it cannot starve work forever.
fn until_label_instant(label: &str, prefix: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let trimmed = label.trim();
    if trimmed.len() < prefix.len() || !trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed[prefix.len()..].trim())
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc))
}

/// Parse a `quarantine-until:<rfc3339>` label into its expiry instant.
///
/// Quarantine is an expiring readiness constraint, not a bead status. A
/// malformed label is treated as absent so it cannot starve work forever.
pub(crate) fn quarantine_until(label: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    until_label_instant(label, "quarantine-until:")
}

/// Parse a `retry-cooldown-until:<rfc3339>` label into its expiry instant.
pub(crate) fn retry_cooldown_until(label: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    until_label_instant(label, RETRY_COOLDOWN_LABEL_PREFIX)
}

/// Return the bead's latest still-running retry cooldown expiry, if any.
///
/// The cooldown is soft: a bead inside it is still eligible work. Only Pluck
/// consults this, and only to prefer other candidates when some exist.
pub(crate) fn active_retry_cooldown_until(
    bead: &Bead,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    bead.labels
        .iter()
        .filter_map(|label| retry_cooldown_until(label))
        .max()
        .filter(|until| *until > now)
}

/// Return the bead's latest active quarantine expiry, if any.
///
/// This lives at the bead-store boundary so Pluck, Explore, generation gates,
/// and any future ready-queue consumer all enforce the same fleet-wide hold.
pub(crate) fn active_quarantine_until(
    bead: &Bead,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    bead.labels
        .iter()
        .filter_map(|label| quarantine_until(label))
        .max()
        .filter(|until| *until > now)
}

/// Whether `labels` carry the bare `deferred` label as the marker of an
/// expired quarantine rather than of an operator hold.
///
/// The pre-ADR-022 quarantine path parked a failing bead by adding the bare
/// `deferred` label beside its `quarantine-until` window. The window expires;
/// the bare label never lifts on its own, and the pass that re-evaluates an
/// expired quarantine filters the bead out before it ever reaches that pass —
/// so in a workspace no worker calls home, a single failed attempt hid the
/// bead from the whole fleet (needle-28efee3b). That marking is recognized by
/// its shape: a bare `deferred` beside a `failure-count` and a
/// `quarantine-until` window, none of them still active. A bare `deferred`
/// without the rest of the trio still reads as an operator hold.
pub(crate) fn expired_quarantine_marking(
    labels: &[String],
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let bare_deferred = labels
        .iter()
        .any(|label| label.trim().eq_ignore_ascii_case("deferred"));
    bare_deferred
        && labels
            .iter()
            .any(|label| label.trim().starts_with("failure-count:"))
        && labels.iter().any(|label| quarantine_until(label).is_some())
        && !labels
            .iter()
            .filter_map(|label| quarantine_until(label))
            .any(|until| until > now)
}

/// Whether `bead` is excluded by `filters`' label list at `now`.
///
/// Shared by every ready-queue consumer — [`crate::bead_store::cli_store`]'s
/// `ready`, Pluck's and Explore's in-strand guards — so a label's
/// exclusivity cannot drift between the store layer and the strands. The one
/// exception is [`expired_quarantine_marking`]: its bare `deferred` is the
/// remnant of a lapsed hold, not a live one, so it does not exclude.
pub(crate) fn excluded_by_labels(
    bead: &Bead,
    filters: &Filters,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let expired_marking = expired_quarantine_marking(&bead.labels, now);
    bead.labels.iter().any(|label| {
        filters.exclude_labels.contains(label) && !(expired_marking && label == "deferred")
    })
}

/// The highest `quarantine-round:N` on the bead, if any.
///
/// Round 3 is the last quarantine round (ADR-022): its expiry is the trigger
/// for the rung-4 analysis dispatch, so reading the round off the labels is
/// shared logic rather than a Pluck detail.
pub(crate) fn quarantine_round(bead: &Bead) -> Option<u32> {
    const PREFIX: &str = "quarantine-round:";
    bead.labels
        .iter()
        .filter_map(|label| {
            let trimmed = label.trim();
            trimmed
                .strip_prefix(PREFIX)
                .and_then(|round| round.parse::<u32>().ok())
        })
        .max()
}

/// Whether the bead has exhausted quarantine and is waiting on its rung-4
/// analysis dispatch (Phase 19 rung 4, ADR-022 decision 3).
///
/// True exactly when the bead is open, carries `quarantine-round:3` — the
/// ladder's last round — and no future `quarantine-until` remains. A bead in
/// an earlier round whose window expired is a normal candidate again; a round-3
/// bead whose window is still running is still quarantined. A round-3 bead
/// with no window at all reads as expired rather than stuck forever, matching
/// the malformed-label rule of [`quarantine_until`].
pub(crate) fn awaiting_analysis_dispatch(bead: &Bead, now: chrono::DateTime<chrono::Utc>) -> bool {
    bead.status == BeadStatus::Open
        && quarantine_round(bead)
            .map(|round| round >= 3)
            .unwrap_or(false)
        && active_quarantine_until(bead, now).is_none()
}

/// Label prefix attributing a bead to the actor that created it.
///
/// The bead backend records no creator — bead-rs `created` events always name
/// actor `system`, whatever ran the CLI — so attribution has to be written
/// onto the bead at creation time. Consumers (the Phase 19.4 post-dispatch
/// audit in particular) close, fold and defer beads out of a dispatch window,
/// so a bead with no creator label reads as *foreign*: it was created by an
/// operator, another agent, or a backend that predates attribution, and it is
/// never a candidate for automated mutation.
pub const CREATOR_LABEL_PREFIX: &str = "creator:";

/// The label attributing a bead to `actor`.
pub fn creator_label(actor: &str) -> String {
    format!("{CREATOR_LABEL_PREFIX}{actor}")
}

/// The actor that created this bead, if the bead carries attribution.
///
/// `None` means "not created by me" for every caller: an unattributable bead
/// is out of scope for any automated close, fold or defer, no matter when it
/// was created.
pub fn creator_of(bead: &Bead) -> Option<&str> {
    let actor = bead.labels.iter().find_map(|label| {
        label
            .strip_prefix(CREATOR_LABEL_PREFIX)
            .filter(|rest| !rest.is_empty())
    });
    actor
}

/// Open the bead store explicitly bound by the target workspace's resolved
/// configuration. This is the production entry point: executable discovery
/// alone is never treated as evidence of store ownership.
///
/// `actor` is the identity beads created through this store are attributed to.
/// Dispatching workers pass their qualified id so the post-dispatch audit can
/// recognize their own creations; utility paths that never audit what they
/// create pass `None`, which leaves the beads unattributed — and therefore
/// foreign to every other worker's audit.
pub fn open_configured(
    config: &crate::config::BeadCliConfig,
    workspace: PathBuf,
    model: Option<String>,
    harness: Option<String>,
    harness_version: Option<String>,
) -> Result<Arc<dyn BeadStore>> {
    version_handshake::warn_for_legacy_workspace(&workspace, config.path.as_deref());

    // Keep the historical public signature compatible while ensuring every
    // production store open observes the host-level transition policy. The
    // workspace file only supplies backend identity; authority-changing
    // transition switches come from the resolved global config.
    let transitions = crate::config::ConfigLoader::load_resolved(
        &workspace,
        crate::config::CliOverrides {
            workspace: Some(workspace.clone()),
            ..Default::default()
        },
    )
    .with_context(|| {
        format!(
            "failed to load transition policy for workspace {}",
            workspace.display()
        )
    })?
    .0
    .transitions;

    open_configured_with_transitions(
        config,
        workspace,
        model,
        harness,
        harness_version,
        &transitions,
    )
}

/// Open a configured backend after negotiating the transition capabilities
/// required by `transitions`.
///
/// This explicit variant is used by callers that already resolved config. The
/// compatibility wrapper above resolves the same global policy for older
/// callers, while tests and embedders can pass a policy without mutating
/// process-wide configuration.
pub fn open_configured_with_transitions(
    config: &crate::config::BeadCliConfig,
    workspace: PathBuf,
    model: Option<String>,
    harness: Option<String>,
    harness_version: Option<String>,
    transitions: &crate::config::TransitionsConfig,
) -> Result<Arc<dyn BeadStore>> {
    transitions
        .validate()
        .map_err(|error| anyhow::anyhow!("invalid transition configuration: {error}"))?;
    if matches!(config.backend, crate::config::BeadBackend::Auto) {
        bail!(
            "workspace {} has no authoritative bead backend binding; set bead_cli.backend in {}",
            workspace.display(),
            workspace.join(".needle.yaml").display()
        );
    }

    let (backend, binary, _source) =
        crate::config::resolve_bead_cli(config).with_context(|| {
            format!(
                "failed to resolve bead_cli.backend for workspace {}",
                workspace.display()
            )
        })?;
    verify_backend_identity(&backend, &binary, &workspace)?;
    let (
        attempt_outcome_supported,
        atomic_resolution_supported,
        manifest_supported,
        claim_capabilities,
    ) = if backend == crate::config::Backend::Bead {
        let (runtime_capabilities, attempt_outcome_supported, claim_capabilities) =
            verify_bead_rs_capabilities(&binary, &workspace)?;
        let manifest_supported = runtime_capabilities
            .commands
            .iter()
            .any(|command| command == "manifest");
        runtime_capabilities
            .ensure_transition_support(&capabilities::enabled_plan_transitions(transitions))?;
        if transitions.fenced_claim.enabled && !claim_capabilities.fully_fenced() {
            bail!(
                "backend bead-rs does not provide a renewable fenced claim handle with stdin credential transport; refusing protected execution"
            );
        }
        (
            attempt_outcome_supported,
            runtime_capabilities.advertises(capabilities::TransitionCapability::AtomicResolution),
            manifest_supported,
            claim_capabilities,
        )
    } else {
        (false, false, false, ClaimCapabilities::default())
    };

    match backend {
        crate::config::Backend::Bead => {
            let descriptor = builtin_bead_backends()
                .into_iter()
                .find(|candidate| candidate.name == "bead-rs")
                .ok_or_else(|| anyhow::anyhow!("built-in bead-rs descriptor is missing"))?;
            Ok(Arc::new(
                CliBeadStore::new(
                    descriptor,
                    binary,
                    workspace,
                    model,
                    harness,
                    harness_version,
                )?
                .with_attempt_outcome_support(attempt_outcome_supported)
                .with_atomic_resolution_support(atomic_resolution_supported)
                .with_manifest_support(manifest_supported)
                .with_claim_capabilities(claim_capabilities),
            ))
        }
    }
}

fn verify_backend_identity(
    backend: &crate::config::Backend,
    binary: &Path,
    workspace: &Path,
) -> Result<()> {
    use regex::Regex;
    use std::io::Read;
    use std::process::Stdio;

    // Get the backend descriptor for this backend type
    let descriptor_name = match backend {
        crate::config::Backend::Bead => "bead-rs",
    };

    let descriptor = builtin_bead_backends()
        .into_iter()
        .find(|d| d.name == descriptor_name)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "built-in backend descriptor '{}' not found",
                descriptor_name
            )
        })?;

    let child = spawn_with_etxtbsy_retry_sync_child(
        || {
            std::process::Command::new(binary)
                .args(&descriptor.version_command)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        },
        5,  // max_attempts
        20, // backoff_ms
    )
    .with_context(|| {
        format!(
            "failed to inspect bead CLI identity at {}",
            binary.display()
        )
    })?;
    let mut guard = ProcessGuardSync::new(child);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        match guard.get_mut().map(|c| c.try_wait()) {
            Some(Ok(Some(status))) => {
                break status;
            }
            Some(Ok(None)) => {
                // Still running, check timeout
            }
            Some(Err(e)) => {
                bail!(
                    "failed waiting for bead CLI identity at {}: {}",
                    binary.display(),
                    e
                );
            }
            None => {
                bail!("child already consumed");
            }
        }
        if std::time::Instant::now() >= deadline {
            // Kill the child process - guard will wait on drop
            if let Some(child) = guard.get_mut() {
                let _ = child.kill();
            }
            let _ = guard.wait();
            bail!(
                "timed out verifying bead backend identity for workspace {} at {}",
                workspace.display(),
                binary.display()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut stream) = guard.get_mut().and_then(|c| c.stdout.take()) {
        stream.read_to_end(&mut stdout)?;
    }
    if let Some(mut stream) = guard.get_mut().and_then(|c| c.stderr.take()) {
        stream.read_to_end(&mut stderr)?;
    }
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    let identity = format!("{stdout}{stderr}");

    if !status.success() {
        bail!(
            "bead backend identity check failed for workspace {}: {} --version exited with code {} (output: {:?})",
            workspace.display(),
            binary.display(),
            status.code().unwrap_or(-1),
            identity.trim()
        );
    }

    // Parse the version output using the descriptor's identity_pattern
    let identity_pattern = Regex::new(&descriptor.identity_pattern).with_context(|| {
        format!(
            "invalid identity_pattern regex for backend '{}': {:?}",
            descriptor.name, descriptor.identity_pattern
        )
    })?;

    let trimmed_output = identity.trim_start();
    if !identity_pattern.is_match(trimmed_output) {
        bail!(
            "bead backend identity mismatch for workspace {}: binary at {} reported version {:?}, which does not match expected pattern {:?} for backend '{}'",
            workspace.display(),
            binary.display(),
            trimmed_output,
            descriptor.identity_pattern,
            descriptor.name
        );
    }

    // Extract the backend name from the version output
    // The pattern captures the name at the start (e.g., "bf " or "bead ")
    let captured_name = trimmed_output
        .split_whitespace()
        .next()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "bead backend identity extraction failed for workspace {}: binary at {} reported empty version output",
                workspace.display(),
                binary.display()
            )
        })?;

    // Map the captured name to the expected backend name
    // Both "bf" and "bead" should map to their respective backend names
    let expected_names = match descriptor.name.as_str() {
        "bead-forge" => vec!["bf", "bead-forge"],
        "bead-rs" => vec!["bead", "bead-rs"],
        _ => vec![descriptor.name.as_str()],
    };

    if !expected_names.contains(&captured_name) {
        bail!(
            "bead backend identity mismatch for workspace {}: binary at {} reported name {:?}, but expected one of {:?} for backend '{}'",
            workspace.display(),
            binary.display(),
            captured_name,
            expected_names,
            descriptor.name
        );
    }

    // ADR-001 axis 3, detection half: the probe that proved identity also
    // carried the version. Classify it against the descriptor's declared
    // defect ranges so an incompatible backend is named at startup instead
    // of silently leaning on the workarounds its quirks keep in effect.
    version_handshake::warn_for_backend_quirks_once(&descriptor, trimmed_output);

    Ok(())
}

/// Derive the expected backend name from the binary filename.
///
/// Maps binary names to their corresponding backend names:
/// - "bead" -> "bead-rs"
/// - "bf" -> "bead-forge"
/// - Other names are returned as-is (for extensibility)
fn derive_expected_backend_from_filename(binary: &Path) -> String {
    // Check if the path ends with a separator or looks like a directory
    let path_str = binary.to_string_lossy();
    if path_str.ends_with('/') || path_str.ends_with('\\') {
        return "unknown".to_string();
    }

    binary
        .file_name()
        .and_then(|name| name.to_str())
        .map(|filename| {
            match filename {
                "bead" => "bead-rs",
                "bf" => "bead-forge",
                _ => filename, // Return as-is for unknown binaries
            }
        })
        .unwrap_or("unknown")
        .to_string()
}

/// Probe and validate the bead-rs capability document. Returns the exact
/// normalized runtime snapshot together with whether the backend advertises
/// `attempt_outcome.supported` (the `resolve` command).
fn verify_bead_rs_capabilities(
    binary: &Path,
    workspace: &Path,
) -> Result<(
    capabilities::BeadRuntimeCapabilities,
    bool,
    ClaimCapabilities,
)> {
    // Derive expected backend from binary filename BEFORE probing capabilities
    let expected_backend = derive_expected_backend_from_filename(binary);

    let output = spawn_with_etxtbsy_retry_sync(
        || {
            std::process::Command::new(binary)
                .args(["capabilities", "--profile", "native-v1"])
                .current_dir(workspace)
                .output()
        },
        5,
        20,
    )
    .with_context(|| {
        format!(
            "failed to probe bead-rs capabilities at {}",
            binary.display()
        )
    })?;
    if !output.status.success() {
        bail!(
            "bead-rs capability probe failed for workspace {} at {}: {}",
            workspace.display(),
            binary.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let capabilities: serde_json::Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("invalid bead-rs capability JSON from {}", binary.display()))?;
    let runtime_capabilities = capabilities::parse_runtime_capabilities(&capabilities)
        .with_context(|| format!("invalid capability snapshot from {}", binary.display()))?;

    // Extract actual backend from capabilities response
    let actual_backend = capabilities
        .get("implementation")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");

    // Compare actual vs expected backend identity.
    //
    // Only a filename that *maps* to a known backend ("bead" -> bead-rs,
    // "bf" -> bead-forge) carries an identity claim worth enforcing; that is
    // the spoofing case this check exists for. Any other filename — a
    // wrapper, a versioned path, `bead-rs` itself, a test fixture — makes no
    // such claim, and rejecting it merely because the name is not literally
    // the implementation string turns a legitimate install into a hard
    // failure. Those binaries are still held to the capability contract
    // below, which requires implementation == "bead-rs".
    let filename_implies_backend = binary
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|filename| matches!(filename, "bead" | "bf"));

    if filename_implies_backend && actual_backend != expected_backend {
        tracing::error!(
            workspace = %workspace.display(),
            binary = %binary.display(),
            expected_backend = %expected_backend,
            actual_backend = %actual_backend,
            "backend identity verification failed: mismatch between expected and actual implementation"
        );
        bail!(
            "backend identity mismatch for workspace {}: binary '{}' implies backend '{}', but capabilities reported implementation '{}'",
            workspace.display(),
            binary.display(),
            expected_backend,
            actual_backend
        );
    }

    tracing::info!(
        workspace = %workspace.display(),
        binary = %binary.display(),
        backend = %actual_backend,
        expected_backend = %expected_backend,
        "backend identity verification passed: actual matches expected"
    );

    // Verify atomic_claim requirement
    // Whatever the binary is called, `verify_bead_rs_capabilities` only
    // accepts a bead-rs implementation.
    if actual_backend != "bead-rs" {
        bail!(
            "bead-rs capability mismatch for workspace {}: binary {} reports implementation '{}', expected 'bead-rs'",
            workspace.display(),
            binary.display(),
            actual_backend
        );
    }

    if capabilities
        .get("atomic_claim")
        .and_then(|value| value.as_bool())
        != Some(true)
    {
        bail!(
            "bead-rs capability mismatch for workspace {}: expected atomic_claim=true",
            workspace.display()
        );
    }
    // Verify all required statuses are present
    for status in ["open", "in_progress", "deferred", "closed"] {
        let present = capabilities["statuses"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value == status));
        if !present {
            bail!(
                "bead-rs capability mismatch for workspace {}: missing status {status}",
                workspace.display()
            );
        }
    }

    // Reject unexpected statuses like 'blocked' (a derived presentation status, not stored)
    if let Some(statuses) = capabilities["statuses"].as_array() {
        for status in statuses {
            if let Some(status_str) = status.as_str() {
                if !["open", "in_progress", "deferred", "closed"].contains(&status_str) {
                    bail!(
                        "bead-rs capability mismatch for workspace {}: unexpected status '{status_str}' in capabilities (only open, in_progress, deferred, and closed are valid stored statuses)",
                        workspace.display()
                    );
                }
            }
        }
    }
    for schema_ref in [
        "urn:bead-rs:schema:issue:native-v1",
        "urn:bead-rs:schema:event:native-v1",
        "urn:bead-rs:schema:field-guide:native-v1",
    ] {
        let present = capabilities["schemas"].as_array().is_some_and(|schemas| {
            schemas
                .iter()
                .any(|schema| schema["schema_ref"] == schema_ref)
        });
        if !present {
            bail!(
                "bead-rs capability mismatch for workspace {}: missing schema {schema_ref}",
                workspace.display()
            );
        }
    }
    for command in ["ref", "data", "query"] {
        let present = capabilities["commands"]
            .as_array()
            .is_some_and(|values| values.iter().any(|value| value == command));
        if !present {
            bail!(
                "bead-rs capability mismatch for workspace {}: missing command {command}",
                workspace.display()
            );
        }
    }
    // Optional: attempt-outcome-v1 (`bead resolve`). Absent on older
    // releases, which is a capability gap NEEDLE tolerates, not a mismatch.
    let attempt_outcome_supported = capabilities["attempt_outcome"]["supported"]
        .as_bool()
        .unwrap_or(false);
    let handle = &capabilities["claim_handle"];
    let claim_capabilities = ClaimCapabilities {
        fenced_claim: runtime_capabilities
            .advertises(capabilities::TransitionCapability::ClaimFencing)
            && handle["fenced_claim"].as_bool() == Some(true),
        renewable_lease: handle["renewable_lease"].as_bool() == Some(true),
        guarded_mutations: handle["guarded_mutations"].as_bool() == Some(true),
        credential_stdin: handle["credential_transport"].as_str() == Some("stdin"),
    };
    Ok((
        runtime_capabilities,
        attempt_outcome_supported,
        claim_capabilities,
    ))
}

/// Load a target workspace's configuration and open only its explicitly bound
/// bead backend. The historical function name is retained while strand call
/// sites migrate to receiving a pre-resolved backend context.
pub fn discover_default(
    workspace: PathBuf,
    model: Option<String>,
    harness: Option<String>,
    harness_version: Option<String>,
) -> Result<Arc<dyn BeadStore>> {
    let (config, _) = crate::config::ConfigLoader::load_resolved(
        &workspace,
        crate::config::CliOverrides {
            workspace: Some(workspace.clone()),
            ..Default::default()
        },
    )
    .with_context(|| {
        format!(
            "failed to load bead backend binding for workspace {}",
            workspace.display()
        )
    })?;
    open_configured(&config.bead_cli, workspace, model, harness, harness_version)
}

// Re-export operation strategies for backend descriptors
pub use strategies::{
    execute_claim_auto_strategy, execute_claim_strategy, execute_create_id_strategy,
    execute_import_strategy, execute_labels_strategy, execute_split_strategy,
    parse_labels_strategy, validate_strategy_name, ClaimAutoStrategy, ClaimStrategy,
    ClaimStrategyOperations, CompareAndSetOutcome, CreateIdStrategy, ImportStrategy,
    LabelsStrategy, OperationStrategy, ParsedStrategy, SequentialSplitError, SplitStrategy,
    SplitStrategyOperations,
};

// ─── Corruption detection ────────────────────────────────────────────────────

/// Known error strings that indicate SQLite database corruption.
const CORRUPTION_MARKERS: &[&str] = &[
    "database disk image is malformed",
    "database or disk is full",
    "attempt to write a readonly database",
    "file is not a database",
];

// ─── Version handshake ───────────────────────────────────────────────────────

// ─── ETXTBSY retry helper ─────────────────────────────────────────────────────

/// Retry wrapper for subprocess spawns that handle ETXTBSY (errno 26).
///
/// ETXTBSY ("Text file busy") occurs when the kernel blocks execution of a binary
/// that has a write-mode file descriptor still open. This is a genuine race condition:
///
/// 1. A process writes a binary to disk and closes the file descriptor.
/// 2. The kernel's page cache and filesystem synchronization haven't fully completed.
/// 3. Another process immediately attempts to `exec()` the same binary.
/// 4. The kernel returns ETXTBSY (errno 26) because the file is still marked for write.
///
/// This is most common with:
/// - Freshly-extracted upgrade binaries executed immediately
/// - Test fixtures written and chmod'd immediately before use
/// - Any binary that's written to disk and executed in quick succession
///
/// The race is narrow (typically <100ms) but real. Retrying with a short backoff
/// is the correct fix — the file descriptor is already closed, we're just waiting
/// for the kernel to finish its internal bookkeeping.
///
/// # Parameters
///
/// * `spawn_fn` - An async function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 5)
/// * `backoff_ms` - Backoff delay between retries in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(T)` - The subprocess output on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
///
/// # When to use this helper
///
/// Use this wrapper whenever spawning a subprocess that may have been written to
/// disk immediately before execution:
///
/// - Freshly-installed or updated binaries
/// - Test fixtures created during test setup
/// - Any executable extracted from an archive and immediately run
///
/// Do NOT use this for long-running processes or stable system binaries — the
/// retry overhead is unnecessary and ETXTBSY is unlikely in those cases.
///
/// # Example
///
/// ```no_run
/// use std::path::Path;
/// use needle::bead_store::spawn_with_etxtbsy_retry;
///
/// # async fn example() -> Result<(), std::io::Error> {
/// let binary_path = Path::new("/path/to/binary");
/// let output = spawn_with_etxtbsy_retry(
///     || async {
///         tokio::process::Command::new(binary_path)
///             .arg("--version")
///             .output()
///             .await
///     },
///     5,
///     20,
/// ).await?;
/// # Ok(())
/// # }
/// ```
pub async fn spawn_with_etxtbsy_retry<F, Fut, T>(
    spawn_fn: F,
    max_attempts: u32,
    backoff_ms: u64,
) -> std::io::Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    let mut last_err = None;
    for attempt in 0..max_attempts {
        match spawn_fn().await {
            Ok(output) => {
                if attempt > 0 {
                    debug!(
                        attempt = attempt + 1,
                        max_attempts = max_attempts,
                        function = "spawn_with_etxtbsy_retry",
                        "Retry succeeded for {function_name} after {attempts} attempts",
                        function_name = "spawn_with_etxtbsy_retry",
                        attempts = attempt + 1
                    );
                }
                return Ok(output);
            }
            Err(e) if e.raw_os_error() == Some(26) && attempt + 1 < max_attempts => {
                last_err = Some(e);
                warn!(
                    "Retry attempt {}/{max_attempts} for 'spawn_with_etxtbsy_retry' due to ETXTBSY",
                    attempt + 1
                );
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.expect("loop always sets last_err before exhausting MAX_ATTEMPTS"))
}

/// Retry wrapper for `Command::spawn()` calls that handle ETXTBSY (errno 26).
///
/// Specialized version of `spawn_with_etxtbsy_retry` for subprocess spawns that
/// return a `Child` process. Use this when you need to interact with the spawned
/// process (e.g., for timeout handling with `kill_on_drop`).
///
/// # Parameters
///
/// * `spawn_fn` - An async function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 5)
/// * `backoff_ms` - Backoff delay between retries in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(Child)` - The spawned child process on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
pub async fn spawn_with_etxtbsy_retry_child<F, Fut>(
    spawn_fn: F,
    max_attempts: u32,
    backoff_ms: u64,
) -> std::io::Result<tokio::process::Child>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<tokio::process::Child>>,
{
    spawn_with_etxtbsy_retry(spawn_fn, max_attempts, backoff_ms).await
}

/// Retry wrapper for subprocess spawns with exponential backoff for ETXTBSY (errno 26).
///
/// This variant uses **exponential backoff** with jitter, making it more suitable for
/// high-concurrency scenarios where multiple processes might race for the same binary.
/// Exponential backoff prevents thundering herd problems that linear backoff can cause.
///
/// The backoff formula is: `base_ms * 2^attempt + random_jitter`, where:
/// - `base_ms` is the initial delay (default: 20ms)
/// - `attempt` is the current retry number (0-indexed)
/// - `random_jitter` is ±25% of the calculated delay to prevent synchronization
///
/// Example backoff sequence with base_ms=20:
/// - Attempt 1: ~20ms (15-25ms with jitter)
/// - Attempt 2: ~40ms (30-50ms with jitter)
/// - Attempt 3: ~80ms (60-100ms with jitter)
/// - Attempt 4: ~160ms (120-200ms with jitter)
/// - Attempt 5: ~320ms (240-400ms with jitter)
///
/// # Parameters
///
/// * `spawn_fn` - An async function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 10)
/// * `base_ms` - Base backoff delay in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(T)` - The subprocess output on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
///
/// # When to use exponential vs linear backoff
///
/// Use exponential backoff when:
/// - Spawning multiple processes concurrently that might race for the same binary
/// - Running in high-concurrency environments (CI, parallel tests)
/// - Dealing with slow filesystems where the race window might be longer
///
/// Use linear backoff (`spawn_with_etxtbsy_retry`) when:
/// - Spawning a single process in isolation
/// - The race window is known to be very short (<50ms)
/// - Minimal latency is more important than thundering herd prevention
///
/// # Example
///
/// ```no_run
/// use std::path::Path;
/// use needle::bead_store::spawn_with_etxtbsy_retry_exponential;
///
/// # async fn example() -> Result<(), std::io::Error> {
/// let binary_path = Path::new("/path/to/freshly-written-binary");
/// let output = spawn_with_etxtbsy_retry_exponential(
///     || async {
///         tokio::process::Command::new(binary_path)
///             .arg("--version")
///             .output()
///             .await
///     },
///     10,
///     20,
/// ).await?;
/// # Ok(())
/// # }
/// ```
pub async fn spawn_with_etxtbsy_retry_exponential<F, Fut, T>(
    spawn_fn: F,
    max_attempts: u32,
    base_ms: u64,
) -> std::io::Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    use rand::Rng;

    const ETXTBSY_ERRNO: i32 = 26;
    const JITTER_PERCENT: f64 = 0.25; // ±25% jitter

    let mut last_err = None;
    let mut rng = rand::thread_rng();

    for attempt in 0..max_attempts {
        match spawn_fn().await {
            Ok(output) => {
                if attempt > 0 {
                    debug!(
                        attempt = attempt + 1,
                        max_attempts = max_attempts,
                        function = "spawn_with_etxtbsy_retry_exponential",
                        "Retry succeeded for {function_name} after {attempts} attempts",
                        function_name = "spawn_with_etxtbsy_retry_exponential",
                        attempts = attempt + 1
                    );
                }
                return Ok(output);
            }
            Err(e) if e.raw_os_error() == Some(ETXTBSY_ERRNO) && attempt + 1 < max_attempts => {
                last_err = Some(e);

                // Calculate exponential backoff: base_ms * 2^attempt
                let exponential_delay = base_ms * (1 << attempt);

                // Add jitter to prevent synchronization
                let jitter_range = (exponential_delay as f64 * JITTER_PERCENT) as u64;
                let jitter = rng.gen_range(0..=jitter_range * 2);
                let delay = exponential_delay
                    .saturating_add(jitter)
                    .saturating_sub(jitter_range);

                warn!(
                    "Retry attempt {}/{max_attempts} for 'spawn_with_etxtbsy_retry_exponential' due to ETXTBSY",
                    attempt + 1
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            Err(e) => return Err(e),
        }
    }

    Err(last_err.expect("loop always sets last_err before exhausting max_attempts"))
}

/// Retry wrapper for `Command::spawn()` with exponential backoff for ETXTBSY (errno 26).
///
/// Specialized version of `spawn_with_etxtbsy_retry_exponential` for subprocess spawns that
/// return a `Child` process. Use this when you need to interact with the spawned process
/// (e.g., for timeout handling with `kill_on_drop`).
///
/// # Parameters
///
/// * `spawn_fn` - An async function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 10)
/// * `base_ms` - Base backoff delay in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(Child)` - The spawned child process on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
pub async fn spawn_with_etxtbsy_retry_exponential_child<F, Fut>(
    spawn_fn: F,
    max_attempts: u32,
    base_ms: u64,
) -> std::io::Result<tokio::process::Child>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<tokio::process::Child>>,
{
    spawn_with_etxtbsy_retry_exponential(spawn_fn, max_attempts, base_ms).await
}

// ─── Synchronous ETXTBSY retry helpers ──────────────────────────────────────────────

/// Synchronous retry wrapper for subprocess spawns that handle ETXTBSY (errno 26).
///
/// This is the sync equivalent of `spawn_with_etxtbsy_retry`, using `std::thread::sleep`
/// instead of `tokio::time::sleep`. Use this for synchronous `std::process::Command` spawns
/// in non-async contexts.
///
/// # Parameters
///
/// * `spawn_fn` - A function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 5)
/// * `backoff_ms` - Backoff delay between retries in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(T)` - The subprocess output on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
pub fn spawn_with_etxtbsy_retry_sync<F, T>(
    spawn_fn: F,
    max_attempts: u32,
    backoff_ms: u64,
) -> std::io::Result<T>
where
    F: Fn() -> std::io::Result<T>,
{
    let mut last_err = None;
    for attempt in 0..max_attempts {
        match spawn_fn() {
            Ok(output) => {
                if attempt > 0 {
                    debug!(
                        attempt = attempt + 1,
                        max_attempts = max_attempts,
                        function = "spawn_with_etxtbsy_retry_sync",
                        "Retry succeeded for {function_name} after {attempts} attempts",
                        function_name = "spawn_with_etxtbsy_retry_sync",
                        attempts = attempt + 1
                    );
                }
                return Ok(output);
            }
            Err(e) if e.raw_os_error() == Some(26) && attempt + 1 < max_attempts => {
                last_err = Some(e);
                warn!(
                    "Retry attempt {}/{max_attempts} for 'spawn_with_etxtbsy_retry_sync' due to ETXTBSY",
                    attempt + 1
                );
                std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.expect("loop always sets last_err before exhausting MAX_ATTEMPTS"))
}

/// Synchronous retry wrapper for `Command::spawn()` calls that handle ETXTBSY (errno 26).
///
/// Specialized version of `spawn_with_etxtbsy_retry_sync` for subprocess spawns that
/// return a `std::process::Child` process. Use this when you need to interact with the spawned
/// process (e.g., for timeout handling) in synchronous contexts.
///
/// # Parameters
///
/// * `spawn_fn` - A function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 5)
/// * `backoff_ms` - Backoff delay between retries in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(Child)` - The spawned child process on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
pub fn spawn_with_etxtbsy_retry_sync_child<F>(
    spawn_fn: F,
    max_attempts: u32,
    backoff_ms: u64,
) -> std::io::Result<std::process::Child>
where
    F: Fn() -> std::io::Result<std::process::Child>,
{
    spawn_with_etxtbsy_retry_sync(spawn_fn, max_attempts, backoff_ms)
}

/// Synchronous retry wrapper for subprocess spawns with exponential backoff for ETXTBSY (errno 26).
///
/// This is the sync equivalent of `spawn_with_etxtbsy_retry_exponential`, using `std::thread::sleep`
/// instead of `tokio::time::sleep`. Use this for synchronous `std::process::Command` spawns
/// in non-async contexts.
///
/// # Parameters
///
/// * `spawn_fn` - A function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 10)
/// * `base_ms` - Base backoff delay in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(T)` - The subprocess output on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
pub fn spawn_with_etxtbsy_retry_sync_exponential<F, T>(
    spawn_fn: F,
    max_attempts: u32,
    base_ms: u64,
) -> std::io::Result<T>
where
    F: Fn() -> std::io::Result<T>,
{
    use rand::Rng;

    const ETXTBSY_ERRNO: i32 = 26;
    const JITTER_PERCENT: f64 = 0.25; // ±25% jitter

    let mut last_err = None;
    let mut rng = rand::thread_rng();

    for attempt in 0..max_attempts {
        match spawn_fn() {
            Ok(output) => {
                if attempt > 0 {
                    debug!(
                        attempt = attempt + 1,
                        max_attempts = max_attempts,
                        function = "spawn_with_etxtbsy_retry_sync_exponential",
                        "Retry succeeded for {function_name} after {attempts} attempts",
                        function_name = "spawn_with_etxtbsy_retry_sync_exponential",
                        attempts = attempt + 1
                    );
                }
                return Ok(output);
            }
            Err(e) if e.raw_os_error() == Some(ETXTBSY_ERRNO) && attempt + 1 < max_attempts => {
                last_err = Some(e);

                // Calculate exponential backoff: base_ms * 2^attempt
                let exponential_delay = base_ms * (1 << attempt);

                // Add jitter to prevent synchronization
                let jitter_range = (exponential_delay as f64 * JITTER_PERCENT) as u64;
                let jitter = rng.gen_range(0..=jitter_range * 2);
                let delay = exponential_delay
                    .saturating_add(jitter)
                    .saturating_sub(jitter_range);

                warn!(
                    "Retry attempt {}/{max_attempts} for 'spawn_with_etxtbsy_retry_sync_exponential' due to ETXTBSY",
                    attempt + 1
                );
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            Err(e) => return Err(e),
        }
    }

    Err(last_err.expect("loop always sets last_err before exhausting max_attempts"))
}

/// Synchronous retry wrapper for `Command::spawn()` with exponential backoff for ETXTBSY (errno 26).
///
/// Specialized version of `spawn_with_etxtbsy_retry_sync_exponential` for subprocess spawns that
/// return a `std::process::Child` process. Use this when you need to interact with the spawned
/// process (e.g., for timeout handling) in synchronous contexts.
///
/// # Parameters
///
/// * `spawn_fn` - A function that attempts to spawn the subprocess
/// * `max_attempts` - Maximum number of retry attempts (default: 10)
/// * `base_ms` - Base backoff delay in milliseconds (default: 20)
///
/// # Returns
///
/// * `Ok(Child)` - The spawned child process on success
/// * `Err(io::Error)` - The last error if all attempts are exhausted
pub fn spawn_with_etxtbsy_retry_sync_exponential_child<F>(
    spawn_fn: F,
    max_attempts: u32,
    base_ms: u64,
) -> std::io::Result<std::process::Child>
where
    F: Fn() -> std::io::Result<std::process::Child>,
{
    spawn_with_etxtbsy_retry_sync_exponential(spawn_fn, max_attempts, base_ms)
}

/// Parse backend name from a binary's version output.
///
/// Runs the binary with `--version` (or a custom version command) and parses
/// stdout to extract the backend identity (e.g., "bf", "bead", "bead-forge",
/// "bead-rs").
///
/// # Arguments
///
/// * `binary` - Path to the binary to execute
/// * `version_args` - Optional custom version arguments (defaults to `["--version"]`)
///
/// # Returns
///
/// * `Ok(String)` - The extracted backend name
/// * `Err` - If the binary cannot be spawned, exits with an error code, or
///   produces unparseable output
///
/// # Examples
///
/// ```no_run
/// use std::path::PathBuf;
/// use needle::bead_store::parse_backend_name_from_version;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let binary = PathBuf::from("/usr/bin/bf");
/// let backend_name = parse_backend_name_from_version(&binary, None).await?;
/// assert!(backend_name == "bf" || backend_name == "bead-forge");
/// # Ok(())
/// # }
/// ```
pub async fn parse_backend_name_from_version(
    binary: &Path,
    version_args: Option<&[&str]>,
) -> Result<String> {
    use std::process::Stdio;

    let args = version_args.unwrap_or(&["--version"]);

    let output = spawn_with_etxtbsy_retry_exponential(
        || async {
            tokio::process::Command::new(binary)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
        },
        5,  // max_attempts
        20, // base_ms
    )
    .await
    .with_context(|| {
        format!(
            "failed to spawn binary for version check: {} {:?}",
            binary.display(),
            args
        )
    })?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "binary {} {:?} exited with code {}: {}",
            binary.display(),
            args,
            output.status.code().unwrap_or(-1),
            format!("{stdout}{stderr}").trim()
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined_output = format!("{stdout}{stderr}");

    // Extract the backend name from the version output
    // The pattern captures the name at the start (e.g., "bf " or "bead ")
    let trimmed_output = combined_output.trim_start();
    let captured_name = trimmed_output.split_whitespace().next().ok_or_else(|| {
        anyhow::anyhow!("binary {} produced empty version output", binary.display())
    })?;

    Ok(captured_name.to_string())
}

// ─── Corruption detection ────────────────────────────────────────────────────

/// Known error strings that indicate SQLite database is locked (transient).
pub const LOCK_MARKERS: &[&str] = &[
    "database is locked",
    "sqlite error: 5", // SQLITE_BUSY = database is locked
    "sqlite error: 6", // SQLITE_LOCKED = table is locked
];

/// Known error strings that indicate br sync conflicts.
pub const SYNC_CONFLICT_MARKERS: &[&str] = &["SYNC_CONFLICT", "JSONL is newer", "sync conflict"];

/// Check if an error message indicates SQLite database corruption.
///
/// Returns `true` if the message contains any known corruption marker.
pub fn is_corruption_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    CORRUPTION_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Check if an error message indicates a br sync conflict.
///
/// Returns `true` if the message contains any known sync conflict marker.
pub fn is_sync_conflict(msg: &str) -> bool {
    SYNC_CONFLICT_MARKERS
        .iter()
        .any(|marker| msg.contains(marker))
}

/// Check if an error message indicates SQLite database is locked (transient condition).
///
/// Returns `true` if the message contains any known lock marker.
pub fn is_lock_error(msg: &str) -> bool {
    LOCK_MARKERS.iter().any(|marker| msg.contains(marker))
}

/// Check if a workspace has a valid bead store (i.e., has a `.beads/` directory).
///
/// Returns `true` if the workspace contains a `.beads/` directory, `false` otherwise.
/// This is used by strands to distinguish between "no home store configured" (expected,
/// benign for roam-only workers) and "home store is broken" (unexpected, problem).
///
/// # Arguments
///
/// * `workspace` - Path to the workspace directory to check
///
/// # Examples
///
/// ```no_run
/// use needle::bead_store::has_valid_bead_store;
/// use std::path::PathBuf;
///
/// let workspace = PathBuf::from("/home/coding/myproject");
/// if has_valid_bead_store(&workspace) {
///     println!("Workspace has a valid bead store");
/// } else {
///     println!("Workspace has no bead store - strand should return Skipped");
/// }
/// ```
pub fn has_valid_bead_store(workspace: &Path) -> bool {
    workspace.join(".beads").is_dir()
}

/// Outcome of a database recovery attempt.
#[derive(Debug)]
pub enum RecoveryOutcome {
    /// `br doctor --repair` fixed the issue.
    Repaired(RepairReport),
    /// Full rebuild (rm db + br sync --import) succeeded.
    Rebuilt,
    /// Recovery failed — JSONL itself may be corrupt or missing.
    Failed(anyhow::Error),
}

/// Error returned when SYNC_CONFLICT recovery fails after retry.
///
/// This is a distinct error type so callers can detect when br sync
/// recovery was attempted but the retry still failed. The caller may
/// choose to emit a failure event and continue rather than blocking.
#[derive(Debug, thiserror::Error)]
#[error("SYNC_CONFLICT recovery failed: {reason}")]
pub struct SyncRecoveryError {
    pub reason: String,
}

// ─── Filters ─────────────────────────────────────────────────────────────────

/// One attempt's outcome as handed to the backend's attempt ledger
/// (`bead resolve --action none`, attempt-outcome-v1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptResolution {
    /// The bead the attempt ran against.
    pub bead_id: BeadId,
    /// The attempt's ledger ID — the idempotency key on the backend side.
    pub attempt_id: String,
    /// Semantic outcome class: `verified_success`, `work_failure`,
    /// `infrastructure_failure`, `cancelled` or `indeterminate`.
    pub outcome: String,
    /// The claimant identity (the assignee the claim was made under).
    pub actor: String,
    /// Optional short reason (the ledger row's terminal reason).
    pub reason: Option<String>,
    /// Optional `NAMESPACE:VALUE` evidence reference (e.g. `commit:<sha>`).
    pub evidence_ref: Option<String>,
}

/// The lifecycle mutation included in an atomic attempt resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionAction {
    Close,
    Release,
    Quarantine,
    Block,
}

impl ResolutionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Release => "release",
            Self::Quarantine => "quarantine",
            Self::Block => "block",
        }
    }
}

/// A claim result paired with the handle returned by the same claim request.
/// Legacy stores return an explicitly unprotected handle; they never mint one
/// from a subsequent query as if it were a fencing credential.
#[derive(Debug)]
pub struct ClaimAttemptResult {
    pub result: ClaimResult,
    pub handle: Option<ClaimHandle>,
}

/// Outcome of a claimant-owned conditional mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimMutationResult {
    /// The operation committed under the supplied retained handle.
    Applied,
    /// The supplied handle no longer owns this claim.
    LostOwnership,
    /// This store does not implement the requested guarded operation.
    Unsupported,
}

/// What the backend answered a resolution with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveReceipt {
    /// Backend receipt identifier.
    pub receipt_id: String,
    /// Bead state after the (no-op) action.
    pub resulting_state: Option<String>,
    /// Attempt tier after this outcome was folded in.
    pub resulting_attempt_tier: Option<u32>,
    /// Whether the backend had already recorded this attempt ID.
    pub is_replay: bool,
}

/// Filters applied when listing ready beads.
#[derive(Debug, Clone, Default)]
pub struct Filters {
    /// Only return beads assigned to this actor. `None` = no filter.
    pub assignee: Option<String>,
    /// Exclude beads that have any of these labels.
    pub exclude_labels: Vec<String>,
    /// Exclude beads with these IDs.
    pub exclude_ids: HashSet<BeadId>,
}

// ─── RepairReport ─────────────────────────────────────────────────────────────

/// Summary from `br doctor --repair`.
#[derive(Debug, Default)]
pub struct RepairReport {
    pub warnings: Vec<String>,
    pub fixed: Vec<String>,
}

/// Result of conditionally releasing a claim observed by a recovery process.
///
/// Recovery is deliberately distinct from an owner releasing its own claim:
/// the caller did not acquire the fencing token and must never adopt a newer
/// token after losing a race.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryReleaseOutcome {
    /// The exact claim described by the caller was released.
    Released,
    /// The claim changed before the conditional release committed.
    Conflict,
}

// ─── NewChild ─────────────────────────────────────────────────────────────────

/// A child bead to create during an atomic split (see [`BeadStore::split_bead`]).
///
/// Borrowed views only — the caller owns the backing strings/labels.
#[derive(Debug, Clone, Copy)]
pub struct NewChild<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub labels: &'a [&'a str],
    /// Workspace-local scheduling keys to attach in the same create
    /// transaction.  Empty for callers that do not need claim exclusion.
    pub resource_keys: &'a [&'a str],
}

/// Result of creating a bead with an atomic backend idempotency reference.
///
/// A repeated reference identifies the original bead instead of creating a
/// duplicate. Closed references remain visible so callers can decide how a
/// later recurrence should be handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DedupCreate {
    Created(BeadId),
    Existed(BeadId),
    ExistedClosed(BeadId),
}

/// Outcome-owned changes to an existing issue. Unmentioned fields are read
/// from the live backend record and left untouched. Label removals and adds
/// name exact labels; unrelated agent labels are never replaced as a set.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IssuePatch {
    pub status: Option<IssuePatchStatus>,
    pub remove_labels: Vec<String>,
    pub add_labels: Vec<String>,
}

/// The outcome status operations bead-rs can compose with label edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssuePatchStatus {
    /// Set manual blocking while retaining the issue's base status.
    ManualBlock,
    /// Set base status open and clear manual blocking.
    Open,
}

// ─── BeadStore trait ─────────────────────────────────────────────────────────

/// Abstract interface to the bead backend.
#[async_trait]
pub trait BeadStore: Send + Sync {
    /// Return the negotiated backend capability snapshot used for this store.
    ///
    /// Older/custom stores may not have a capability document; returning
    /// `None` preserves compatibility while the attempt ledger records that
    /// the snapshot was unavailable.
    fn negotiated_capabilities(&self) -> Option<serde_json::Value> {
        None
    }

    /// Whether an error indicates corruption according to this store's backend.
    fn is_corruption_error(&self, _message: &str) -> bool {
        false
    }

    /// Whether an error indicates a transient lock according to this store's backend.
    fn is_lock_error(&self, _message: &str) -> bool {
        false
    }

    /// Whether an error indicates a sync conflict according to this store's backend.
    fn is_sync_conflict(&self, _message: &str) -> bool {
        false
    }

    /// List all beads with no incomplete blockers (ready to work on).
    ///
    /// Returns an empty `Vec` when the queue is empty — that is not an error.
    /// Returns `Err` if JSON parsing or br invocation fails.
    async fn ready(&self, filters: &Filters) -> Result<Vec<Bead>>;

    /// List ALL beads in the workspace (no readiness/filter checks).
    ///
    /// Used by Knot strand for three-state verification — a DIFFERENT code
    /// path from `ready()` to avoid v1's false-positive bug.
    async fn list_all(&self) -> Result<Vec<Bead>>;

    /// List beads currently in progress in the workspace.
    ///
    /// Backends with a dedicated status-filtered operation should override
    /// this method. The default keeps older/custom backends compatible by
    /// filtering their full inventory in memory.
    async fn list_in_progress(&self) -> Result<Vec<Bead>> {
        Ok(self
            .list_all()
            .await?
            .into_iter()
            .filter(|bead| bead.status == BeadStatus::InProgress)
            .collect())
    }

    /// List the complete inventory with any backend-specific metadata needed
    /// to explain why the ready frontier omitted beads.
    ///
    /// The default is the ordinary full projection. Backends may override it
    /// when their list projection omits readiness facts such as manual blocks.
    async fn starvation_inventory(&self) -> Result<Vec<Bead>> {
        self.list_all().await
    }

    /// List open beads carrying the backend's manual-block marker.
    ///
    /// bead-rs exposes this as a derived `manual_blocked` field rather than a
    /// stored status. The default uses the already-enriched starvation
    /// inventory so older bead-rs binaries and test stores remain compatible.
    async fn manually_blocked_open(&self) -> Result<Vec<Bead>> {
        let beads = self.starvation_inventory().await?;
        Ok(beads
            .into_iter()
            .filter(|bead| {
                bead.status == BeadStatus::Open
                    && bead.labels.iter().any(|label| {
                        matches!(
                            label.trim().to_ascii_lowercase().as_str(),
                            "manual_blocked" | "manual-blocked" | "blocked:manual"
                        )
                    })
            })
            .collect())
    }

    /// Fetch a single bead by ID.
    async fn show(&self, id: &BeadId) -> Result<Bead>;

    /// Whether the backend currently excludes this bead through an explicit
    /// block. bead-rs keeps the base status as `open` after a blocked claim is
    /// released, so its implementation must read the manual-block overlay.
    async fn is_blocked(&self, id: &BeadId) -> Result<bool> {
        Ok(matches!(
            self.show(id).await?.status,
            BeadStatus::Blocked | BeadStatus::Deferred
        ))
    }

    /// Fetch a bead together with the number of claim-related history entries
    /// the backend exposed for it.
    ///
    /// Most backends do not include event history in their normal bead
    /// projection, so the default implementation reports no count.  A
    /// backend that does expose history can override this to let NEEDLE stop
    /// retrying a bead before another claim mutation grows its JSON record.
    async fn show_with_claim_history(&self, id: &BeadId) -> Result<(Bead, Option<u32>)> {
        Ok((self.show(id).await?, None))
    }

    /// Fetch operator/agent notes when the backend exposes them.
    ///
    /// Backends without a notes projection return `None`; this keeps notes a
    /// capability rather than forcing it into NEEDLE's common bead model.
    async fn notes(&self, _id: &BeadId) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether [`BeadStore::close_reason`] can return a closed bead's close
    /// reason on this backend.
    ///
    /// Callers that judge the close reason (the close-evidence gate) must
    /// skip backends that cannot expose it rather than treating every close
    /// on such a backend as evidence-free.
    fn exposes_close_reason(&self) -> bool {
        false
    }

    /// The close reason a closed bead was closed with, when the backend
    /// records one.
    ///
    /// `Ok(None)` means the backend exposes no reason for this bead —
    /// including when the bead is not closed. An inability to fetch is an
    /// `Err`, a missing reason is `Ok(None)`; callers distinguish the two.
    async fn close_reason(&self, _id: &BeadId) -> Result<Option<String>> {
        Ok(None)
    }

    /// Record one attempt's outcome in the backend's attempt ledger (bead-rs
    /// `resolve`, attempt-outcome-v1) without applying a lifecycle action —
    /// NEEDLE's guarded action path does that. Idempotent per attempt ID:
    /// a replay returns the original receipt.
    ///
    /// `Ok(None)` when the backend does not advertise attempt outcomes; that
    /// is a capability gap, not an error, and the NEEDLE ledger row remains
    /// the record.
    async fn resolve_attempt(
        &self,
        _resolution: &AttemptResolution,
    ) -> Result<Option<ResolveReceipt>> {
        Ok(None)
    }

    /// Attach a schema-governed JSON document to a bead under `namespace`
    /// (bead-rs `data set`). Replaces any document already in the namespace.
    ///
    /// Returns `Ok(false)` when the backend has no structured-data command:
    /// that is a capability gap, not an error, and callers keep a local copy.
    async fn set_data(
        &self,
        _id: &BeadId,
        _namespace: &str,
        _schema_ref: &str,
        _value: &serde_json::Value,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Read the document under `namespace` (bead-rs `data get`). `None` when
    /// the namespace is empty or the backend has no structured-data command.
    async fn get_data(&self, _id: &BeadId, _namespace: &str) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }

    /// Query the current claim state of a bead from the live store.
    ///
    /// This method reads directly from the live database (not from any cached
    /// snapshot) and returns the bead's current status, assignee, and revision.
    /// The revision field is used for optimistic concurrency control in atomic
    /// compare-and-set operations.
    ///
    /// Returns `Err` if the bead cannot be fetched or parsed. Returns a
    /// `ClaimStatus` with `revision: None` and `claim_epoch: None` for
    /// backends that don't support revisions or claim epochs (bead-forge).
    async fn claim_status(&self, id: &BeadId) -> Result<crate::types::ClaimStatus> {
        let bead = self.show(id).await?;
        Ok(crate::types::ClaimStatus {
            status: bead.status,
            assignee: bead.assignee,
            revision: None,
            claim_epoch: None,
        })
    }

    /// Validate that this store still belongs to the backend contract that
    /// opened it before a child process is created.
    ///
    /// In-memory stores and test doubles have no external backend contract, so
    /// the default is a successful no-op. CLI-backed stores override this with
    /// an identity and capability probe against their own configured target
    /// workspace. The dispatch gate calls this on the carried target store;
    /// callers must not substitute a home store when it fails.
    async fn validate_for_dispatch(&self) -> Result<()> {
        Ok(())
    }

    /// Attempt to atomically claim a bead (set status=in_progress, assignee=actor).
    ///
    /// Returns a `ClaimResult` describing the outcome:
    /// - `Claimed(bead)` — success, returns the full bead.
    /// - `RaceLost { claimed_by }` — another worker got there first.
    /// - `NotClaimable { reason }` — bead not in a claimable state.
    async fn claim(&self, id: &BeadId, actor: &str) -> Result<ClaimResult>;

    /// Claim one selected bead and return the ownership handle produced by
    /// that same operation. `lease_ttl_secs` is a request, not an assertion:
    /// the returned handle reports whether fencing and renewal were actually
    /// negotiated. Older stores retain compatibility by returning an
    /// explicitly unprotected handle.
    async fn claim_with_lease(
        &self,
        id: &BeadId,
        actor: &str,
        target_workspace_identity: &str,
        _lease_ttl_secs: u64,
    ) -> Result<ClaimAttemptResult> {
        let result = self.claim(id, actor).await?;
        let handle = if matches!(result, ClaimResult::Claimed(_)) {
            let status = self.claim_status(id).await?;
            (status.status == BeadStatus::InProgress && status.assignee.as_deref() == Some(actor))
                .then(|| {
                    ClaimHandle::unprotected(
                        id.clone(),
                        target_workspace_identity.to_string(),
                        actor.to_string(),
                        status.revision,
                        status.claim_epoch,
                        ClaimCapabilities::default(),
                    )
                })
        } else {
            None
        };
        Ok(ClaimAttemptResult { result, handle })
    }

    /// Atomically find and claim the next available bead (server-selected).
    ///
    /// This is the preferred method for multi-worker scenarios as it eliminates
    /// race conditions: the server selects the bead and assigns it in a single
    /// BEGIN IMMEDIATE transaction. Two workers calling this simultaneously will
    /// always receive distinct beads.
    ///
    /// Returns a `ClaimResult` describing the outcome:
    /// - `Claimed(bead)` — success, returns the full bead.
    /// - `NotClaimable { reason }` — no beads available to claim.
    async fn claim_auto(&self, actor: &str) -> Result<ClaimResult>;

    /// Renew a protected claim with compare-and-swap against the exact
    /// retained credential. Backends must not look up and adopt a current
    /// owner's newer token when this operation is unsupported.
    async fn renew_claim(
        &self,
        _handle: &ClaimHandle,
        _lease_ttl_secs: u64,
    ) -> Result<ClaimRenewal> {
        Ok(ClaimRenewal::Unsupported)
    }

    /// Release under the provided handle. Legacy stores can run an explicitly
    /// unprotected compatibility operation; a protected handle is never
    /// downgraded to an unguarded release by this default.
    async fn release_claim(&self, handle: &ClaimHandle) -> Result<ClaimMutationResult> {
        if handle.is_protected() {
            return Ok(ClaimMutationResult::Unsupported);
        }
        self.release(&handle.bead_id).await?;
        Ok(ClaimMutationResult::Applied)
    }

    /// Close under the provided handle. Protected callers must use a backend
    /// implementation that sends the exact credential as a guarded mutation.
    async fn close_claim(&self, handle: &ClaimHandle, reason: &str) -> Result<ClaimMutationResult> {
        if handle.is_protected() {
            return Ok(ClaimMutationResult::Unsupported);
        }
        self.close(&handle.bead_id, reason).await?;
        Ok(ClaimMutationResult::Applied)
    }

    /// Apply one backend-supported claim-owned update under the retained
    /// handle. `fields` is the typed backend update payload, excluding the
    /// credential itself.
    async fn update_claim(
        &self,
        _handle: &ClaimHandle,
        _fields: &serde_json::Value,
    ) -> Result<ClaimMutationResult> {
        Ok(ClaimMutationResult::Unsupported)
    }

    /// Apply an attempt resolution under the claim handle. A lost-ownership
    /// result is terminal and must never trigger an unguarded retry.
    async fn resolve_attempt_claim(
        &self,
        handle: &ClaimHandle,
        resolution: &AttemptResolution,
    ) -> Result<(ClaimMutationResult, Option<ResolveReceipt>)> {
        if handle.is_protected() {
            return Ok((ClaimMutationResult::Unsupported, None));
        }
        Ok((
            ClaimMutationResult::Applied,
            self.resolve_attempt(resolution).await?,
        ))
    }

    /// Apply the attempt outcome and lifecycle action in one backend
    /// transaction. Stores without an advertised atomic resolver refuse this
    /// method; callers must run their guarded compatibility sequence.
    async fn resolve_lifecycle_claim(
        &self,
        _handle: &ClaimHandle,
        _resolution: &AttemptResolution,
        _action: ResolutionAction,
    ) -> Result<(ClaimMutationResult, Option<ResolveReceipt>)> {
        Ok((ClaimMutationResult::Unsupported, None))
    }

    /// Perform a resource lock change on behalf of the exact claim.
    async fn resource_lock_claim(
        &self,
        _handle: &ClaimHandle,
        _resource_key: &str,
        _acquire: bool,
    ) -> Result<ClaimMutationResult> {
        Ok(ClaimMutationResult::Unsupported)
    }

    /// Release a claimed bead back to open (e.g., after agent failure).
    async fn release(&self, id: &BeadId) -> Result<()>;

    /// Release an abandoned claim only if it still matches an observed live
    /// claim state.
    ///
    /// Backends with revision and fencing support must override this method
    /// with an atomic compare-and-release. The default keeps older stores and
    /// test doubles compatible, but can only provide a best-effort preflight
    /// comparison before their ordinary release operation.
    async fn release_recovery(
        &self,
        id: &BeadId,
        expected: &ClaimStatus,
    ) -> Result<RecoveryReleaseOutcome> {
        if self.claim_status(id).await? != *expected {
            return Ok(RecoveryReleaseOutcome::Conflict);
        }
        self.release(id).await?;
        Ok(RecoveryReleaseOutcome::Released)
    }

    /// Quarantine a bead by setting status=blocked (e.g., after it exceeds the
    /// consecutive-failure threshold in `OutcomeConfig::quarantine_after_failures`).
    ///
    /// Unlike `release`, this deliberately does NOT clear the assignee or return
    /// the bead to a claimable state — the whole point is to stop Pluck from
    /// re-selecting it until a human (or a future auto-split) intervenes.
    async fn block(&self, id: &BeadId) -> Result<()>;

    /// Clear the assignee on a bead without changing its status.
    ///
    /// Used by mend to heal open beads with stale assignees (e.g., from manual
    /// assignment changes, race conditions, or other cases where beads become
    /// stuck with an assignee). Note: As of 2026-08-24, `bead reopen` clears the
    /// assignee, so this is not needed for reopened beads.
    async fn clear_assignee(&self, id: &BeadId) -> Result<()>;

    /// Clear a backend-specific manual-block overlay without changing the
    /// bead's open status or labels.
    async fn clear_manual_block(&self, _id: &BeadId) -> Result<()> {
        bail!("configured bead backend does not implement clear_manual_block")
    }

    /// Apply only the supplied outcome metadata to the current stored issue
    /// in one transaction. Stores without an atomic patch primitive fail
    /// closed; callers must not replace a dispatch-time issue snapshot.
    async fn patch_issue(&self, _id: &BeadId, _patch: &IssuePatch) -> Result<()> {
        bail!("configured bead backend does not implement atomic issue patching")
    }

    /// Flush local bead changes to JSONL before release.
    ///
    /// Runs `br sync --flush-only` to ensure any local writes are persisted
    /// to JSONL before attempting to release a bead. This prevents SYNC_CONFLICT
    /// errors when the JSONL has newer remote changes.
    async fn flush(&self) -> Result<()>;

    /// Reopen a closed (Done) bead back to open status.
    ///
    /// Used by validation gates when verification fails after an agent has
    /// already closed the bead.
    async fn reopen(&self, id: &BeadId) -> Result<()>;

    /// Close a bead with durable operator-visible reasoning.
    ///
    /// The historical worker path lets agents close their implementation bead
    /// directly, but asynchronous reconciler-owned beads need a first-class
    /// close operation.  Backends that do not expose the declared `close`
    /// operation retain the explicit error rather than silently pretending the
    /// CI lifecycle completed.
    async fn close(&self, _id: &BeadId, _reason: &str) -> Result<()> {
        bail!("configured bead backend does not implement close")
    }

    /// Update a bead's description (body) with new content.
    ///
    /// Used by the post-dispatch audit to fold verification-shaped bead
    /// content into the parent bead's description.
    ///
    /// Backends that do not support description updates return an error.
    async fn update_description(&self, _id: &BeadId, _description: &str) -> Result<()> {
        bail!("configured bead backend does not implement update_description")
    }

    /// Append to a bead's notes, preserving notes written concurrently.
    ///
    /// The contract is the one needle-4504fee0 was filed for: agent mutations
    /// made during a dispatch must survive the fleet's own bookkeeping. A
    /// backend whose only notes primitive replaces the whole field must
    /// implement this as a revision-guarded read-modify-write, and a write
    /// that keeps losing the revision race surfaces the conflict as an error
    /// instead of landing over whatever appeared mid-race.
    ///
    /// Backends that cannot honor that contract return an error — loud, never
    /// destructive.
    async fn append_notes(&self, _id: &BeadId, _note: &str) -> Result<()> {
        bail!("configured bead backend does not implement append_notes")
    }

    /// List all labels on a bead.
    async fn labels(&self, id: &BeadId) -> Result<Vec<String>>;

    /// Add a label to a bead.
    async fn add_label(&self, id: &BeadId, label: &str) -> Result<()>;

    /// Remove a label from a bead.
    async fn remove_label(&self, id: &BeadId, label: &str) -> Result<()>;

    /// Create a new bead and return its ID.
    async fn create_bead(&self, title: &str, body: &str, labels: &[&str]) -> Result<BeadId>;

    /// Create a new bead at an explicit backend priority and return its ID.
    ///
    /// Priority is part of the scheduling contract, not merely presentation:
    /// callers that need urgent work must not silently fall back to the
    /// backend's default. Backends with priority-aware creation override this
    /// method. The default only preserves the conventional P2 behavior used by
    /// [`Self::create_bead`].
    async fn create_bead_with_priority(
        &self,
        title: &str,
        body: &str,
        labels: &[&str],
        priority: u8,
    ) -> Result<BeadId> {
        if priority > 4 {
            bail!("bead priority must be between 0 and 4, got {priority}");
        }
        if priority == 2 {
            return self.create_bead(title, body, labels).await;
        }
        bail!(
            "configured bead backend does not implement explicit priority creation (requested P{priority})"
        )
    }

    /// Create a bead with a backend-enforced unique reference.
    ///
    /// This operation must be atomic with bead creation. Backends that cannot
    /// bind unique references fail explicitly instead of approximating the
    /// guarantee with a racy search-then-create sequence.
    async fn create_bead_with_unique_ref(
        &self,
        _title: &str,
        _body: &str,
        _labels: &[&str],
        _priority: u8,
        _unique_ref: &str,
    ) -> Result<DedupCreate> {
        bail!("configured bead backend does not implement atomic unique-ref creation")
    }

    /// Add a dependency link: `blocker_id` blocks `blocked_id`.
    ///
    /// Uses `br dep add <blocker_id> --blocks <blocked_id>`.
    async fn add_dependency(&self, blocker_id: &BeadId, blocked_id: &BeadId) -> Result<()>;

    /// Atomically create `children` and link each as a blocker of `parent_id`.
    ///
    /// This is the "mitosis" / bead-splitting primitive. N child creations plus
    /// N dependency links must commit together: otherwise a crash between the
    /// `create` and the `dep add` (SIGKILL, OOM, pod eviction) leaves an orphaned
    /// child with no dependency link, and the parent never unblocks — plan.md
    /// Phase 5.3, Race 3.
    ///
    /// The parent is deliberately **not** closed: NEEDLE keeps a split parent
    /// open/blocked while its children are worked.
    ///
    /// The default implementation performs the historical non-atomic sequence
    /// (`create_bead` + `add_dependency`, one child at a time). Mock stores rely
    /// on it, and bf-backed stores fall back to it when the atomic path is
    /// unavailable. Backends that can run a transactional batch (bf) override
    /// this to make the whole split crash-safe.
    async fn split_bead(
        &self,
        parent_id: &BeadId,
        children: &[NewChild<'_>],
    ) -> Result<Vec<BeadId>> {
        let mut created = Vec::with_capacity(children.len());
        for child in children {
            let child_id = self
                .create_bead(child.title, child.body, child.labels)
                .await
                .with_context(|| format!("failed to create child bead: {}", child.title))?;
            self.add_dependency(&child_id, parent_id)
                .await
                .with_context(|| {
                    format!("failed to add dependency: {child_id} blocks {parent_id}")
                })?;
            created.push(child_id);
        }
        Ok(created)
    }

    /// Remove a dependency link: `blocker_id` blocks `blocked_id`.
    ///
    /// Uses `br dep remove <blocked_id> <blocker_id>`.
    async fn remove_dependency(&self, blocked_id: &BeadId, blocker_id: &BeadId) -> Result<()>;

    /// Run `br doctor --repair` and return the report.
    async fn doctor_repair(&self) -> Result<RepairReport>;

    /// Run `br doctor` (without `--repair`) to check database health.
    ///
    /// Returns warnings if any issues are detected, without attempting to fix them.
    async fn doctor_check(&self) -> Result<RepairReport>;

    /// Full database rebuild from the configured backend's durable checkpoint.
    ///
    /// The existing SQLite file set remains in a rollback backup until the
    /// public backend import and doctor verification both succeed.
    ///
    /// Returns `Err` if rebuild or verification fails; the original database
    /// is restored in that case.
    async fn full_rebuild(&self) -> Result<()>;

    /// Check if this store has a valid bead store (i.e., has a `.beads/` directory).
    ///
    /// Returns `true` if the workspace contains a `.beads/` directory, `false` otherwise.
    /// This is used by strands to distinguish between "no home store configured" (expected,
    /// benign for roam-only workers) and "home store is broken" (unexpected, problem).
    fn has_valid_store(&self) -> bool;

    /// An infrastructure pause preserves the current bead instead of trying
    /// to release or rework it against an untrusted checkpoint history.
    fn workspace_pause_reason(&self) -> Option<String> {
        None
    }

    /// Preserve a pause even when a caller cancels a timed-out flush future.
    fn pause_workspace(&self, _reason: String) {}
}

// ─── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use tokio::time::{Duration, Instant};

    #[test]
    fn configured_store_rejects_auto_before_opening_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let config = crate::config::BeadCliConfig::default();
        let error = open_configured(&config, workspace.path().to_path_buf(), None, None, None)
            .err()
            .expect("auto must not authorize store access");
        assert!(error
            .to_string()
            .contains("no authoritative bead backend binding"));
    }

    /// The legacy compatibility probe is part of the store-open boundary, not
    /// an optional diagnostic a caller must remember to invoke. Exercise that
    /// boundary with an unbound legacy workspace: opening still fails closed,
    /// but the known-incompatible bead-forge version must be visible first so
    /// the failure cannot silently starve the workspace's low-priority tail.
    #[cfg(unix)]
    #[test]
    fn opening_legacy_workspace_warns_before_rejecting_unbound_backend() {
        use std::os::unix::fs::PermissionsExt;

        #[derive(Clone, Default)]
        struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

        struct CapturedLogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for CapturedLogWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
            type Writer = CapturedLogWriter;

            fn make_writer(&'a self) -> Self::Writer {
                CapturedLogWriter(Arc::clone(&self.0))
            }
        }

        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("legacy-workspace");
        std::fs::create_dir_all(workspace.join(".beads")).unwrap();
        std::fs::write(
            workspace.join(".beads/issues.jsonl"),
            "{\"id\":\"legacy-1\",\"status\":\"open\"}\n",
        )
        .unwrap();

        let bf = root.path().join("bf");
        std::fs::write(&bf, "#!/bin/sh\nprintf '%s\\n' 'bf 0.2.0'\n").unwrap();
        std::fs::set_permissions(&bf, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = crate::config::BeadCliConfig {
            backend: crate::config::BeadBackend::Auto,
            path: Some(bf),
        };
        let captured = CapturedLogs::default();
        let result = tracing::subscriber::with_default(
            tracing_subscriber::fmt()
                .with_writer(captured.clone())
                .with_ansi(false)
                .without_time()
                .finish(),
            || open_configured(&config, workspace, None, None, None),
        );

        let error = match result {
            Ok(_) => panic!("an unbound backend must still fail closed"),
            Err(error) => error,
        };
        assert!(error
            .to_string()
            .contains("no authoritative bead backend binding"));
        let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("incompatible bead-forge version detected"),
            "store startup must surface the incompatible legacy version, got: {logs}"
        );
        assert!(
            logs.contains("0.2.0") && logs.contains("--limit 0 returns empty set"),
            "startup warning must identify both the version and starvation cause, got: {logs}"
        );
    }

    fn labeled(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|s| (*s).to_string()).collect()
    }

    /// The legacy quarantine trio (needle-28efee3b) is recognized exactly by
    /// its shape; anything short of it stays an operator hold.
    #[test]
    fn expired_quarantine_marking_matches_only_the_full_trio() {
        let now = chrono::Utc::now();
        let past = (now - chrono::Duration::hours(1)).to_rfc3339();
        let future = (now + chrono::Duration::hours(1)).to_rfc3339();

        assert!(expired_quarantine_marking(
            &labeled(&[
                "deferred",
                "failure-count:1",
                &format!("quarantine-until:{past}")
            ]),
            now
        ));
        // Extra unrelated labels do not break the recognition.
        assert!(expired_quarantine_marking(
            &labeled(&[
                "phase-0",
                "deferred",
                "failure-count:3",
                &format!("quarantine-until:{past}"),
            ]),
            now
        ));
        // An active window means the quarantine still runs, not that it lapsed.
        assert!(!expired_quarantine_marking(
            &labeled(&[
                "deferred",
                "failure-count:1",
                &format!("quarantine-until:{future}")
            ]),
            now
        ));
        // A bare `deferred` with no failure-count is an operator hold.
        assert!(!expired_quarantine_marking(&labeled(&["deferred"]), now));
        assert!(!expired_quarantine_marking(
            &labeled(&["deferred", &format!("quarantine-until:{past}")]),
            now
        ));
        // A failure-count alone never marks.
        assert!(!expired_quarantine_marking(
            &labeled(&["failure-count:4", &format!("quarantine-until:{past}")]),
            now
        ));
    }

    /// The marking's `deferred` is the one excluded label that expires with
    /// its window; every other excluded label, and the bare `deferred` of an
    /// operator hold, still excludes.
    #[test]
    fn excluded_by_labels_spares_only_the_expired_marking() {
        let now = chrono::Utc::now();
        let past = (now - chrono::Duration::hours(1)).to_rfc3339();
        let filters = Filters {
            assignee: None,
            exclude_labels: vec![
                "deferred".to_string(),
                "human".to_string(),
                "blocked".to_string(),
            ],
            exclude_ids: std::collections::HashSet::new(),
        };
        let expired = |labels: &[&str]| {
            excluded_by_labels(
                &Bead {
                    labels: labeled(labels),
                    ..make_exclusion_probe_bead()
                },
                &filters,
                now,
            )
        };

        assert!(!expired(&[
            "deferred",
            "failure-count:1",
            &format!("quarantine-until:{past}"),
        ]));
        assert!(expired(&["deferred"]));
        assert!(expired(&["human"]));
        assert!(expired(&[
            "blocked",
            "failure-count:1",
            &format!("quarantine-until:{past}")
        ]));
    }

    fn make_exclusion_probe_bead() -> Bead {
        Bead {
            id: BeadId::from("probe".to_string()),
            title: "probe".to_string(),
            body: None,
            priority: 1,
            status: BeadStatus::Open,
            assignee: None,
            labels: Vec::new(),
            workspace: PathBuf::from("/tmp/probe"),
            dependencies: Vec::new(),
            dependents: Vec::new(),
            comments: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn filters_default_is_empty() {
        let f = Filters::default();
        assert!(f.assignee.is_none());
        assert!(f.exclude_labels.is_empty());
        assert!(f.exclude_ids.is_empty());
    }

    #[test]
    fn filters_with_exclude_ids_filters_beads() {
        use std::collections::HashSet;

        // Create a Filters with exclude_ids containing "bf-abc"
        let mut exclude_ids = HashSet::new();
        exclude_ids.insert(BeadId::from("bf-abc".to_string()));

        let filters = Filters {
            assignee: None,
            exclude_labels: vec![],
            exclude_ids,
        };

        // Verify the exclude_ids contains the expected bead ID
        assert!(filters
            .exclude_ids
            .contains(&BeadId::from("bf-abc".to_string())));
        assert_eq!(filters.exclude_ids.len(), 1);
    }

    // ── Corruption detection tests ──────────────────────────────────────────

    #[test]
    fn detects_malformed_db_error() {
        assert!(is_corruption_error(
            "Error: database disk image is malformed"
        ));
    }

    #[test]
    fn detects_locked_db_error() {
        assert!(is_lock_error("database is locked"));
        // Also verify that lock errors are NOT corruption errors (they're transient)
        assert!(!is_corruption_error("database is locked"));
    }

    #[test]
    fn detects_not_a_database_error() {
        assert!(is_corruption_error("file is not a database"));
    }

    #[test]
    fn detects_case_insensitive() {
        assert!(is_corruption_error(
            "ERROR: Database Disk Image Is Malformed"
        ));
    }

    #[test]
    fn non_corruption_error_returns_false() {
        assert!(!is_corruption_error("bead not found"));
        assert!(!is_corruption_error("connection refused"));
        assert!(!is_corruption_error(""));
    }

    #[test]
    fn corruption_in_longer_message() {
        let msg = "br [\"list\"] exited with code 1\nstderr: Error: database disk image is malformed\nstdout: ";
        assert!(is_corruption_error(msg));
    }

    // ── Sync conflict detection tests ─────────────────────────────────────

    #[test]
    fn sync_conflict_detects_sync_conflict_marker() {
        assert!(is_sync_conflict("Error: SYNC_CONFLICT detected"));
    }

    #[test]
    fn sync_conflict_detects_jsonl_is_newer() {
        assert!(is_sync_conflict("JSONL is newer than database"));
    }

    #[test]
    fn sync_conflict_detects_lowercase_marker() {
        assert!(is_sync_conflict("sync conflict on update"));
    }

    #[test]
    fn sync_conflict_in_longer_stderr() {
        let msg = "br [\"update\"] exited with code 6\nstderr: SYNC_CONFLICT\nstdout: ";
        assert!(is_sync_conflict(msg));
    }

    #[test]
    fn sync_conflict_returns_false_for_non_conflict() {
        assert!(!is_sync_conflict("bead not found"));
        assert!(!is_sync_conflict("database disk image is malformed"));
        assert!(!is_sync_conflict(""));
    }

    #[test]
    fn sync_conflict_is_case_sensitive() {
        // SYNC_CONFLICT is an exact marker, case matters
        assert!(!is_sync_conflict("sync_conflict"));
        assert!(is_sync_conflict("SYNC_CONFLICT"));
    }

    // ── has_valid_bead_store tests ─────────────────────────────────────────

    #[test]
    fn has_valid_bead_store_returns_false_for_nonexistent_directory() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let workspace = tmp_dir.path();
        assert!(!has_valid_bead_store(workspace));
    }

    #[test]
    fn has_valid_bead_store_returns_true_for_beads_directory() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let workspace = tmp_dir.path();
        std::fs::create_dir_all(workspace.join(".beads")).unwrap();
        assert!(has_valid_bead_store(workspace));
    }

    #[test]
    fn has_valid_bead_store_returns_false_for_file_instead_of_directory() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let workspace = tmp_dir.path();
        std::fs::write(workspace.join(".beads"), "not a directory").unwrap();
        assert!(!has_valid_bead_store(workspace));
    }

    // ── version handshake tests ────────────────────────────────────────────

    // Bead-forge version checking tests removed with bead-forge descriptor
    // (bead needle-9e4d6d9d)

    // ─── ETXTBSY retry tests ───────────────────────────────────────────────────────

    /// Helper function to create an ETXTBSY error (errno 26 on Unix).
    fn make_etxtbsy_error() -> io::Error {
        io::Error::from_raw_os_error(26)
    }

    /// Helper function to create a non-ETXTBSY error.
    fn make_other_error() -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, "not found")
    }

    #[tokio::test]
    async fn etxtbsy_retry_linear_succeeds_on_first_attempt() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result = spawn_with_etxtbsy_retry(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            5,
            20,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn etxtbsy_retry_linear_retries_on_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    if attempt < 2 {
                        // Fail first 2 attempts with ETXTBSY
                        Err::<_, io::Error>(make_etxtbsy_error())
                    } else {
                        Ok::<_, io::Error>(b"success".to_vec())
                    }
                }
            },
            5,
            20,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 3); // 2 failures + 1 success
    }

    #[tokio::test]
    async fn etxtbsy_retry_linear_exhausts_attempts() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    // Always fail with ETXTBSY
                    Err::<_, io::Error>(make_etxtbsy_error())
                }
            },
            3,
            20,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 3); // max attempts
    }

    #[tokio::test]
    async fn etxtbsy_retry_linear_fails_fast_on_non_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    // Fail with non-ETXTBSY error (should not retry)
                    Err::<_, io::Error>(make_other_error())
                }
            },
            5,
            20,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(call_count.load(Ordering::SeqCst), 1); // Should only be called once
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_succeeds_on_first_attempt() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result = spawn_with_etxtbsy_retry_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            10,
            20,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_retries_on_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    if attempt < 3 {
                        // Fail first 3 attempts with ETXTBSY
                        Err::<_, io::Error>(make_etxtbsy_error())
                    } else {
                        Ok::<_, io::Error>(b"success".to_vec())
                    }
                }
            },
            10,
            20,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 4); // 3 failures + 1 success
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_exhausts_attempts() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    // Always fail with ETXTBSY
                    Err::<_, io::Error>(make_etxtbsy_error())
                }
            },
            5,
            20,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 5); // max attempts
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_fails_fast_on_non_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    // Fail with non-ETXTBSY error (should not retry)
                    Err::<_, io::Error>(make_other_error())
                }
            },
            10,
            20,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(call_count.load(Ordering::SeqCst), 1); // Should only be called once
    }

    #[tokio::test]
    async fn etxtbsy_retry_linear_timing() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    if attempt < 2 {
                        Err::<_, io::Error>(make_etxtbsy_error())
                    } else {
                        Ok::<_, io::Error>(b"success".to_vec())
                    }
                }
            },
            5,
            50,
        )
        .await;

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 3); // 2 failures + 1 success

        // With 2 retries at 50ms each, should take ~100ms
        assert!(elapsed >= Duration::from_millis(90));
        assert!(elapsed < Duration::from_millis(200)); // Upper bound with tolerance
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_timing() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    if attempt < 3 {
                        Err::<_, io::Error>(make_etxtbsy_error())
                    } else {
                        Ok::<_, io::Error>(b"success".to_vec())
                    }
                }
            },
            10,
            20,
        )
        .await;

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 4); // 3 failures + 1 success

        // Exponential backoff: 20ms + 40ms + 80ms = ~140ms with jitter
        assert!(elapsed >= Duration::from_millis(100));
        assert!(elapsed < Duration::from_millis(300)); // Upper bound with jitter tolerance
    }

    #[tokio::test]
    async fn etxtbsy_retry_child_wrapper_works() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        // Create a mock child process result
        let result = spawn_with_etxtbsy_retry_child(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    // Return a mock child-like result (we just test the wrapper passes through)
                    Err::<_, io::Error>(make_etxtbsy_error())
                }
            },
            3,
            20,
        )
        .await;

        // Should fail after exhausting attempts
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_child_wrapper_works() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result = spawn_with_etxtbsy_retry_exponential_child(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Err::<_, io::Error>(make_etxtbsy_error())
                }
            },
            5,
            20,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 5);
    }

    // ─── Sync ETXTBSY retry tests ─────────────────────────────────────────────────────

    #[test]
    fn etxtbsy_retry_sync_linear_succeeds_on_first_attempt() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result = spawn_with_etxtbsy_retry_sync(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Ok::<_, io::Error>(b"success".to_vec())
            },
            5,
            20,
        );

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn etxtbsy_retry_sync_linear_retries_on_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            5,
            20,
        );

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 3); // 2 failures + 1 success
    }

    #[test]
    fn etxtbsy_retry_sync_linear_exhausts_attempts() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            3,
            20,
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 3); // max attempts
    }

    #[test]
    fn etxtbsy_retry_sync_linear_fails_fast_on_non_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_other_error())
            },
            5,
            20,
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(call_count.load(Ordering::SeqCst), 1); // Should only be called once
    }

    #[test]
    fn etxtbsy_retry_sync_linear_timing() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry_sync(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            5,
            50,
        );

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 3); // 2 failures + 1 success

        // With 2 retries at 50ms each, should take ~100ms
        assert!(elapsed >= Duration::from_millis(90));
        assert!(elapsed < Duration::from_millis(200)); // Upper bound with tolerance
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_succeeds_on_first_attempt() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Ok::<_, io::Error>(b"success".to_vec())
            },
            10,
            20,
        );

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_retries_on_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 3 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            10,
            20,
        );

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success".to_vec());
        assert_eq!(call_count.load(Ordering::SeqCst), 4); // 3 failures + 1 success
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_exhausts_attempts() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            5,
            20,
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 5); // max attempts
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_fails_fast_on_non_etxtbsy() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_other_error())
            },
            10,
            20,
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(call_count.load(Ordering::SeqCst), 1); // Should only be called once
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_timing() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 3 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            10,
            20,
        );

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 4); // 3 failures + 1 success

        // Exponential backoff: 20ms + 40ms + 80ms = ~140ms with jitter
        assert!(elapsed >= Duration::from_millis(100));
        assert!(elapsed < Duration::from_millis(300)); // Upper bound with jitter tolerance
    }

    #[test]
    fn etxtbsy_retry_sync_linear_child_wrapper_works() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        // Create a mock child process result
        let result = spawn_with_etxtbsy_retry_sync_child(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            3,
            20,
        );

        // Should fail after exhausting attempts
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_child_wrapper_works() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result = spawn_with_etxtbsy_retry_sync_exponential_child(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            5,
            20,
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn etxtbsy_retry_sync_linear_max_attempts_of_one() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            1, // Only one attempt - should fail immediately without retry
            20,
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 1); // Only called once
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_max_attempts_of_one() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            1, // Only one attempt - should fail immediately without retry
            20,
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(26));
        assert_eq!(call_count.load(Ordering::SeqCst), 1); // Only called once
    }

    #[test]
    fn etxtbsy_retry_sync_linear_zero_backoff() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry_sync(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            5,
            0, // Zero backoff - should retry immediately
        );

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
        // With zero backoff, should complete very quickly (< 10ms)
        assert!(elapsed < Duration::from_millis(50));
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_zero_base_backoff() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            5,
            0, // Zero base backoff - exponential backoff with 0 base means no delay
        );

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
        // With zero base backoff, should complete very quickly
        assert!(elapsed < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_jitter_randomization() {
        // This test verifies that jitter actually randomizes delays.
        // We run the same retry scenario multiple times and verify that
        // delays vary between runs (not always identical).
        const BASE_MS: u64 = 20;
        const NUM_RUNS: usize = 10;

        let mut elapsed_times = Vec::with_capacity(NUM_RUNS);

        for _ in 0..NUM_RUNS {
            let call_count = Arc::new(AtomicU32::new(0));
            let call_count_clone = Arc::clone(&call_count);

            let start = Instant::now();

            let result = spawn_with_etxtbsy_retry_exponential(
                || {
                    let count = Arc::clone(&call_count_clone);
                    async move {
                        let attempt = count.fetch_add(1, Ordering::SeqCst);
                        if attempt < 2 {
                            // Fail first 2 attempts with ETXTBSY to trigger 2 retry delays
                            Err::<_, io::Error>(make_etxtbsy_error())
                        } else {
                            Ok::<_, io::Error>(b"success".to_vec())
                        }
                    }
                },
                10,
                BASE_MS,
            )
            .await;

            let elapsed = start.elapsed();
            elapsed_times.push(elapsed);

            assert!(result.is_ok());
            assert_eq!(call_count.load(Ordering::SeqCst), 3); // 2 failures + 1 success
        }

        // Verify that not all elapsed times are identical (jitter is working)
        // With ±25% jitter on exponential backoff, times should vary
        let unique_times: std::collections::HashSet<_> =
            elapsed_times.iter().map(|d| d.as_millis()).collect();

        // We expect at least some variation across 10 runs
        // If jitter wasn't working, all times would be identical
        assert!(
            unique_times.len() > 1,
            "Expected jitter to create varying delays, but got {} unique times out of {} runs: {:?}",
            unique_times.len(),
            NUM_RUNS,
            elapsed_times
        );

        // Verify that times stay within reasonable bounds
        // Expected: 20ms + 40ms = ~60ms with jitter (15-75ms range)
        for elapsed in &elapsed_times {
            assert!(
                *elapsed >= Duration::from_millis(10),
                "Elapsed time {} too short (expected >=10ms with jitter)",
                elapsed.as_millis()
            );
            assert!(
                *elapsed < Duration::from_millis(150),
                "Elapsed time {} too long (expected <150ms with jitter)",
                elapsed.as_millis()
            );
        }
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_jitter_randomization() {
        // Sync version of the jitter randomization test
        const BASE_MS: u64 = 20;
        const NUM_RUNS: usize = 10;

        let mut elapsed_times = Vec::with_capacity(NUM_RUNS);

        for _ in 0..NUM_RUNS {
            let call_count = Arc::new(AtomicU32::new(0));
            let call_count_clone = Arc::clone(&call_count);

            let start = Instant::now();

            let result = spawn_with_etxtbsy_retry_sync_exponential(
                || {
                    let count = Arc::clone(&call_count_clone);
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    if attempt < 2 {
                        Err::<_, io::Error>(make_etxtbsy_error())
                    } else {
                        Ok::<_, io::Error>(b"success".to_vec())
                    }
                },
                10,
                BASE_MS,
            );

            let elapsed = start.elapsed();
            elapsed_times.push(elapsed);

            assert!(result.is_ok());
            assert_eq!(call_count.load(Ordering::SeqCst), 3);
        }

        // Verify jitter creates variation
        let unique_times: std::collections::HashSet<_> =
            elapsed_times.iter().map(|d| d.as_millis()).collect();

        assert!(
            unique_times.len() > 1,
            "Expected jitter to create varying delays in sync version, but got {} unique times out of {} runs: {:?}",
            unique_times.len(),
            NUM_RUNS,
            elapsed_times
        );

        // Verify times stay within reasonable bounds
        for elapsed in &elapsed_times {
            assert!(
                *elapsed >= Duration::from_millis(10),
                "Elapsed time {} too short (expected >=10ms with jitter)",
                elapsed.as_millis()
            );
            assert!(
                *elapsed < Duration::from_millis(150),
                "Elapsed time {} too long (expected <150ms with jitter)",
                elapsed.as_millis()
            );
        }
    }

    #[tokio::test]
    async fn etxtbsy_retry_exponential_backoff_sequence() {
        // Verify that exponential backoff actually grows exponentially.
        // With 5 retries, delays should be: ~20ms, ~40ms, ~80ms, ~160ms, ~320ms
        const BASE_MS: u64 = 20;
        const MAX_ATTEMPTS: u32 = 6; // 1 initial + 5 retries

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    // Always fail to trigger all retry delays
                    Err::<_, io::Error>(make_etxtbsy_error())
                }
            },
            MAX_ATTEMPTS,
            BASE_MS,
        )
        .await;

        let elapsed = start.elapsed();

        assert!(result.is_err());
        assert_eq!(call_count.load(Ordering::SeqCst), MAX_ATTEMPTS);

        // With 5 retries at exponential backoff: 20 + 40 + 80 + 160 + 320 = ~620ms
        // With ±25% jitter, this could range from ~465ms to ~775ms
        assert!(
            elapsed >= Duration::from_millis(400),
            "Exponential backoff took {}ms, expected >=400ms (5 retries at exponential backoff)",
            elapsed.as_millis()
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "Exponential backoff took {}ms, expected <1000ms (with jitter)",
            elapsed.as_millis()
        );
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_backoff_sequence() {
        // Sync version of exponential backoff sequence test
        const BASE_MS: u64 = 20;
        const MAX_ATTEMPTS: u32 = 6;

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result: std::io::Result<Vec<u8>> = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            MAX_ATTEMPTS,
            BASE_MS,
        );

        let elapsed = start.elapsed();

        assert!(result.is_err());
        assert_eq!(call_count.load(Ordering::SeqCst), MAX_ATTEMPTS);

        // Same bounds as async version
        assert!(
            elapsed >= Duration::from_millis(400),
            "Sync exponential backoff took {}ms, expected >=400ms",
            elapsed.as_millis()
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "Sync exponential backoff took {}ms, expected <1000ms",
            elapsed.as_millis()
        );
    }

    #[tokio::test]
    async fn etxtbsy_retry_linear_consistent_timing() {
        // Verify that linear backoff produces consistent timing (no jitter).
        // Multiple runs should produce similar elapsed times.
        const BACKOFF_MS: u64 = 30;
        const NUM_RUNS: usize = 5;

        let mut elapsed_times = Vec::with_capacity(NUM_RUNS);

        for _ in 0..NUM_RUNS {
            let call_count = Arc::new(AtomicU32::new(0));
            let call_count_clone = Arc::clone(&call_count);

            let start = Instant::now();

            let result = spawn_with_etxtbsy_retry(
                || {
                    let count = Arc::clone(&call_count_clone);
                    async move {
                        let attempt = count.fetch_add(1, Ordering::SeqCst);
                        if attempt < 2 {
                            Err::<_, io::Error>(make_etxtbsy_error())
                        } else {
                            Ok::<_, io::Error>(b"success".to_vec())
                        }
                    }
                },
                5,
                BACKOFF_MS,
            )
            .await;

            let elapsed = start.elapsed();
            elapsed_times.push(elapsed);

            assert!(result.is_ok());
            assert_eq!(call_count.load(Ordering::SeqCst), 3);
        }

        // With 2 retries at 30ms each, should be ~60ms every time (linear, no jitter)
        for elapsed in &elapsed_times {
            assert!(
                *elapsed >= Duration::from_millis(50),
                "Linear backoff took {}ms, expected >=50ms (2 retries at 30ms each)",
                elapsed.as_millis()
            );
            assert!(
                *elapsed < Duration::from_millis(100),
                "Linear backoff took {}ms, expected <100ms",
                elapsed.as_millis()
            );
        }
    }

    // ─── Retry timing and jitter tests ─────────────────────────────────────────────

    #[test]
    fn etxtbsy_retry_sync_exponential_backoff_increases_exponentially() {
        // Test that exponential backoff timing actually increases exponentially
        // With base_ms=10: 10ms, 20ms, 40ms, 80ms, 160ms...
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);

                if attempt < 4 {
                    // Fail first 4 attempts to measure backoff progression
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            10,
            10, // Small base_ms for faster test
        );

        let total_elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 5); // 4 failures + 1 success

        // Expected exponential backoff with ±25% jitter:
        // Attempt 0: 10ms ± 2.5ms (7.5-12.5ms)
        // Attempt 1: 20ms ± 5ms (15-25ms)
        // Attempt 2: 40ms ± 10ms (30-50ms)
        // Attempt 3: 80ms ± 20ms (60-100ms)
        // Total expected: 112.5-182.5ms

        // Verify total time is within expected range with jitter
        assert!(
            total_elapsed >= Duration::from_millis(100),
            "Total elapsed {}ms should be >= 100ms (lower bound of exponential backoff)",
            total_elapsed.as_millis()
        );
        assert!(
            total_elapsed < Duration::from_millis(200),
            "Total elapsed {}ms should be < 200ms (upper bound with jitter)",
            total_elapsed.as_millis()
        );
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_jitter_randomization_is_applied() {
        // Test that jitter actually randomizes the delay times
        // Run the same retry pattern multiple times and verify delays vary
        let mut elapsed_times = Vec::new();

        for _ in 0..10 {
            let call_count = Arc::new(AtomicU32::new(0));
            let call_count_clone = Arc::clone(&call_count);

            let start = Instant::now();

            let result = spawn_with_etxtbsy_retry_sync_exponential(
                || {
                    let count = Arc::clone(&call_count_clone);
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    if attempt < 2 {
                        Err::<_, io::Error>(make_etxtbsy_error())
                    } else {
                        Ok::<_, io::Error>(b"success".to_vec())
                    }
                },
                5,
                20, // base_ms=20: attempts 0,1 should be 20ms ± 5ms, 40ms ± 10ms
            );

            assert!(result.is_ok());
            elapsed_times.push(start.elapsed());
        }

        // With jitter, the 10 runs should have varying elapsed times
        // If all times are identical, jitter is not working
        let unique_times: std::collections::HashSet<_> =
            elapsed_times.iter().map(|d| d.as_millis()).collect();

        assert!(
            unique_times.len() > 1,
            "Jitter should produce varying delay times, but got {} identical results out of 10 runs",
            unique_times.len()
        );

        // Verify all times are within expected bounds (60-100ms for 2 retries with jitter)
        for elapsed in &elapsed_times {
            assert!(
                *elapsed >= Duration::from_millis(40),
                "Jitter delay {}ms should be >= 40ms (lower bound with 2 retries)",
                elapsed.as_millis()
            );
            assert!(
                *elapsed < Duration::from_millis(120),
                "Jitter delay {}ms should be < 120ms (upper bound with 2 retries)",
                elapsed.as_millis()
            );
        }
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_timing_bounds_with_jitter() {
        // Test that timing stays within expected bounds with jitter
        // Jitter is ±25% of the exponential delay
        const JITTER_PERCENT: f64 = 0.25;
        const BASE_MS: u64 = 20;

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        // Fail 3 times then succeed
        let result = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 3 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            10,
            BASE_MS,
        );

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 4); // 3 failures + 1 success

        // Calculate expected bounds:
        // Attempt 0: 20ms * 2^0 = 20ms ± 5ms (15-25ms)
        // Attempt 1: 20ms * 2^1 = 40ms ± 10ms (30-50ms)
        // Attempt 2: 20ms * 2^2 = 80ms ± 20ms (60-100ms)

        // Minimum total: (15 + 30 + 60) = 105ms
        let min_expected =
            ((BASE_MS + BASE_MS * 2 + BASE_MS * 4) as f64 * (1.0 - JITTER_PERCENT)) as u64;

        // Maximum total: (25 + 50 + 100) = 175ms
        let max_expected =
            ((BASE_MS + BASE_MS * 2 + BASE_MS * 4) as f64 * (1.0 + JITTER_PERCENT)) as u64;

        assert!(
            elapsed >= Duration::from_millis(min_expected),
            "Elapsed {}ms should be >= {}ms (minimum with jitter)",
            elapsed.as_millis(),
            min_expected
        );
        assert!(
            elapsed < Duration::from_millis(max_expected + 20), // +20ms for execution overhead
            "Elapsed {}ms should be < {}ms (maximum with jitter + overhead)",
            elapsed.as_millis(),
            max_expected + 20
        );
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_single_retry_timing() {
        // Test timing with just one retry (2 attempts total)
        const BASE_MS: u64 = 50;
        const JITTER_PERCENT: f64 = 0.25;

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        let result = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 1 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            5,
            BASE_MS,
        );

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 2); // 1 failure + 1 success

        // Single retry: 50ms ± 12.5ms (37.5-62.5ms)
        let min_expected = (BASE_MS as f64 * (1.0 - JITTER_PERCENT)) as u64;
        let max_expected = (BASE_MS as f64 * (1.0 + JITTER_PERCENT)) as u64;

        assert!(
            elapsed >= Duration::from_millis(min_expected),
            "Single retry elapsed {}ms should be >= {}ms",
            elapsed.as_millis(),
            min_expected
        );
        assert!(
            elapsed < Duration::from_millis(max_expected + 10),
            "Single retry elapsed {}ms should be < {}ms",
            elapsed.as_millis(),
            max_expected + 10
        );
    }

    #[test]
    fn etxtbsy_retry_sync_exponential_many_retries_timing() {
        // Test timing with many retries to verify exponential scaling
        const BASE_MS: u64 = 10;
        const JITTER_PERCENT: f64 = 0.25;

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        let start = Instant::now();

        // Fail 6 times then succeed (7 attempts total)
        let result = spawn_with_etxtbsy_retry_sync_exponential(
            || {
                let count = Arc::clone(&call_count_clone);
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt < 6 {
                    Err::<_, io::Error>(make_etxtbsy_error())
                } else {
                    Ok::<_, io::Error>(b"success".to_vec())
                }
            },
            10,
            BASE_MS,
        );

        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 7); // 6 failures + 1 success

        // Calculate expected delays:
        // 10ms, 20ms, 40ms, 80ms, 160ms, 320ms
        // Sum: 630ms ± 157.5ms (472.5-787.5ms)
        let base_sum =
            BASE_MS + BASE_MS * 2 + BASE_MS * 4 + BASE_MS * 8 + BASE_MS * 16 + BASE_MS * 32;
        let min_expected = (base_sum as f64 * (1.0 - JITTER_PERCENT)) as u64;
        let max_expected = (base_sum as f64 * (1.0 + JITTER_PERCENT)) as u64;

        assert!(
            elapsed >= Duration::from_millis(min_expected),
            "Many retries elapsed {}ms should be >= {}ms",
            elapsed.as_millis(),
            min_expected
        );
        assert!(
            elapsed < Duration::from_millis(max_expected + 50),
            "Many retries elapsed {}ms should be < {}ms",
            elapsed.as_millis(),
            max_expected + 50
        );
    }

    // ─── Unit tests for verify_backend_identity ETXTBSY retry integration ─────────────
    //
    // These tests verify that the ETXTBSY retry wrapper is correctly integrated at
    // the spawn site in verify_backend_identity(). They test the retry behavior
    // with simulated ETXTBSY errors to ensure:
    // - Transient ETXTBSY errors are retried and eventually succeed
    // - Max retry exhaustion is handled correctly with proper error propagation
    // - Non-ETXTBSY errors fail fast without unnecessary retries
    //
    // The retry wrappers themselves are exhaustively tested above - these tests
    // specifically verify the integration at the verify_backend_identity spawn site.

    #[test]
    fn verify_backend_identity_spawn_site_exhausts_retries_on_persistent_etxtbsy() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        // Test that the spawn wrapper at verify_backend_identity correctly exhausts
        // all retry attempts when ETXTBSY errors persist and propagates the error
        let result = spawn_with_etxtbsy_retry_sync_child(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                // Always fail with ETXTBSY (simulating persistently busy binary)
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            5,  // max_attempts (same as verify_backend_identity uses)
            20, // backoff_ms (same as verify_backend_identity uses)
        );

        // Verify that all retries were exhausted and error was propagated
        assert!(
            result.is_err(),
            "Should fail after exhausting all retry attempts"
        );
        let err = result.unwrap_err();
        assert_eq!(
            err.raw_os_error(),
            Some(26),
            "Error should be ETXTBSY (errno 26)"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            5,
            "Should have made exactly 5 attempts (max_attempts)"
        );
    }

    #[test]
    fn verify_backend_identity_spawn_site_fails_fast_on_non_etxtbsy_error() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        // Test that the spawn wrapper at verify_backend_identity fails fast
        // on non-ETXTBSY errors without retrying (e.g., binary not found)
        let result = spawn_with_etxtbsy_retry_sync_child(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                // Fail with non-ETXTBSY error (simulating binary not found)
                Err::<_, io::Error>(make_other_error())
            },
            5,  // max_attempts
            20, // backoff_ms
        );

        // Verify that it failed immediately without retrying
        assert!(result.is_err(), "Should fail on non-ETXTBSY error");
        let err = result.unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::NotFound,
            "Error should be NotFound (non-ETXTBSY)"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "Should have made only 1 attempt (no retries for non-ETXTBSY errors)"
        );
    }

    #[test]
    fn verify_backend_identity_spawn_site_retries_with_single_attempt() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = Arc::clone(&call_count);

        // Test edge case: max_attempts=1 means no retries, just one attempt
        let result = spawn_with_etxtbsy_retry_sync_child(
            || {
                let count = Arc::clone(&call_count_clone);
                count.fetch_add(1, Ordering::SeqCst);
                // Always fail with ETXTBSY
                Err::<_, io::Error>(make_etxtbsy_error())
            },
            1,  // max_attempts=1 (single attempt, no retries)
            20, // backoff_ms
        );

        // Verify that it failed immediately without any retries
        assert!(result.is_err(), "Should fail on ETXTBSY error");
        let err = result.unwrap_err();
        assert_eq!(
            err.raw_os_error(),
            Some(26),
            "Error should be ETXTBSY (errno 26)"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "Should have made exactly 1 attempt (max_attempts=1)"
        );
    }

    // ─── Integration tests for verify_backend_identity spawn site ─────────────────────
    //
    // These tests verify that the ETXTBSY retry wrapper is correctly integrated at
    // the spawn sites in verify_backend_identity() and verify_bead_rs_capabilities().
    //
    // Note: Shell scripts cannot trigger real ETXTBSY OS errors (errno 26) - they can
    // only exit with code 26. The retry logic checks raw_os_error() == Some(26), which
    // is an OS-level error, not a process exit code. These tests focus on error
    // propagation and spawn site correctness rather than simulating actual ETXTBSY.
    // The retry wrappers themselves are exhaustively tested in the ETXTBSY retry tests
    // above - these tests verify the integration at the specific spawn sites.

    // ─── Tests for parse_backend_name_from_version ─────────────────────────────────────

    // ─── Regression tests for capabilities accuracy ─────────────────────────────────────

    #[test]
    fn derive_expected_backend_from_filename_maps_common_binaries() {
        use std::path::Path;

        // Test "bead" -> "bead-rs"
        let bead_path = Path::new("/usr/local/bin/bead");
        assert_eq!(derive_expected_backend_from_filename(bead_path), "bead-rs");

        // Test "bf" -> "bead-forge"
        let bf_path = Path::new("/usr/local/bin/bf");
        assert_eq!(derive_expected_backend_from_filename(bf_path), "bead-forge");

        // Test unknown binary returns as-is
        let unknown_path = Path::new("/usr/local/bin/unknown-bead-cli");
        assert_eq!(
            derive_expected_backend_from_filename(unknown_path),
            "unknown-bead-cli"
        );
    }

    #[test]
    fn derive_expected_backend_from_filename_handles_paths_without_filename() {
        use std::path::Path;

        // Test path without filename returns "unknown"
        let empty_path = Path::new("/");
        assert_eq!(derive_expected_backend_from_filename(empty_path), "unknown");

        // Test path with trailing slash
        let trailing_path = Path::new("/usr/local/bin/");
        assert_eq!(
            derive_expected_backend_from_filename(trailing_path),
            "unknown"
        );
    }

    /// A bead CLI that models the backend side of the attempt-ledger
    /// idempotency contract: the first `resolve` of an attempt records it,
    /// every later `resolve` of the SAME attempt id is a replay that returns
    /// the original receipt. The receipt is therefore constant across calls
    /// and only `is_replay` flips.
    const RESOLVE_RECEIPT_FIXTURE: &str = r#"#!/bin/sh
if [ "${1:-}" = "resolve" ]; then
  count_file="$(dirname "$0")/resolve-count"
  count=0
  if [ -f "$count_file" ]; then
    count=$(cat "$count_file")
  fi
  count=$((count + 1))
  printf '%s\n' "$count" > "$count_file"
  if [ "$count" -ge 2 ]; then
    replay=true
  else
    replay=false
  fi
  printf '{"receipt_id":"receipt-attempt-1","is_replay":%s,"resulting_state":"in_progress","resulting_attempt_tier":1}\n' "$replay"
  exit 0
fi
printf '{"ok":true}\n'
exit 0
"#;

    fn resolve_fixture_script(dir: &Path) -> PathBuf {
        let script = dir.join("fake-bead");
        std::fs::write(&script, RESOLVE_RECEIPT_FIXTURE).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        script
    }

    fn receipt_resolution() -> AttemptResolution {
        AttemptResolution {
            bead_id: BeadId::from("needle-receipt"),
            attempt_id: "0192-attempt-1".to_string(),
            outcome: "verified_success".to_string(),
            actor: "needle-alpha".to_string(),
            reason: None,
            evidence_ref: None,
        }
    }

    #[tokio::test]
    async fn resolve_attempt_replay_returns_the_original_receipt() {
        let bead_rs = backend::builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let fake = resolve_fixture_script(temp.path());
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let store = CliBeadStore::new(bead_rs, fake, workspace, None, None, None)
            .unwrap()
            .with_attempt_outcome_support(true);

        let resolution = receipt_resolution();
        let first = store
            .resolve_attempt(&resolution)
            .await
            .unwrap()
            .expect("attempt outcomes are supported");
        assert_eq!(first.receipt_id, "receipt-attempt-1");
        assert!(!first.is_replay, "the first recording is not a replay");
        assert_eq!(first.resulting_attempt_tier, Some(1));

        let replay = store
            .resolve_attempt(&resolution)
            .await
            .unwrap()
            .expect("attempt outcomes stay supported");
        assert_eq!(
            replay.receipt_id, first.receipt_id,
            "a replay must return the original receipt, not a second one"
        );
        assert!(replay.is_replay, "the backend flags the replay");
    }

    #[tokio::test]
    async fn resolve_attempt_without_backend_support_is_a_capability_gap() {
        let bead_rs = backend::builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let fake = resolve_fixture_script(temp.path());
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        // No `with_attempt_outcome_support`: the capability was never
        // negotiated, so resolution is a silent no-op and the local ledger
        // row stays the record.
        let store = CliBeadStore::new(bead_rs, fake, workspace, None, None, None).unwrap();
        let resolved = store.resolve_attempt(&receipt_resolution()).await.unwrap();
        assert!(resolved.is_none());
    }
}
