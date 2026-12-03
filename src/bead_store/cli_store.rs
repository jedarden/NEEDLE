//! Descriptor-driven bead CLI command engine.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use async_trait::async_trait;
use serde::de::{self, SeqAccess, Visitor};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;

use crate::claim::{ClaimCapabilities, ClaimHandle, ClaimRenewal};
use crate::process_runner::{ProcessRequest, ProcessRunner, TokioProcessRunner};
use crate::types::{Bead, BeadId, BeadStatus, ClaimResult, ClaimStatus};

use super::{
    execute_create_id_strategy, execute_labels_strategy, validate_strategy_name, BeadBackend,
    BeadOperationSpec, BeadStore, ClaimAttemptResult, ClaimMutationResult, ClaimStrategy,
    DedupCreate, Filters, IssuePatch, IssuePatchStatus, NewChild, ParseShape, ParsedStrategy,
    RecoveryReleaseOutcome, RepairReport,
};

const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Explicit ceiling for inventory/frontier queries.
///
/// Backends must receive a positive limit: omitted limits may use a small
/// default and hide lower-priority work, while zero has backend-specific
/// meanings (including an empty result set). This is the largest value
/// accepted by the bead-rs CLI and is also understood by legacy stores.
const EXPLICIT_QUERY_LIMIT: &str = "999999";
/// Operations whose results must not be truncated by a backend default.
///
/// Keep this list at the CLI boundary rather than relying only on individual
/// callers to populate `{limit}`. Explore, capacity checks, and tests also use
/// `run_operation` directly, and a missing limit there can hide the lower
/// priority tail of a busy workspace.
const BOUNDED_QUERY_OPERATIONS: &[&str] =
    &["ready", "list_all", "list_in_progress", "manual_blocked"];

#[derive(Debug, thiserror::Error)]
#[error("backend '{backend}' operation '{operation}' exited with code {exit_code}: {stderr}")]
struct CliOperationFailure {
    backend: String,
    operation: String,
    exit_code: i32,
    stderr: String,
}

pub(crate) fn operation_failed_with(
    error: &anyhow::Error,
    operation: &str,
    exit_code: i32,
) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<CliOperationFailure>()
            .is_some_and(|failure| failure.operation == operation && failure.exit_code == exit_code)
    })
}

struct ParsedFencedClaim {
    bead_id: BeadId,
    assignee: String,
    revision: u64,
    claim_epoch: Option<u64>,
    fencing_token: String,
    lease_expires_at: chrono::DateTime<chrono::Utc>,
}

fn value_at<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a serde_json::Value> {
    keys.iter().find_map(|key| {
        if key.starts_with('/') {
            value.pointer(key)
        } else {
            value.get(*key)
        }
    })
}

fn parse_fenced_claim_response(value: &serde_json::Value) -> Result<ParsedFencedClaim> {
    let text = |keys: &[&str], field: &str| -> Result<String> {
        value_at(value, keys)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("leased claim response omitted {field}"))
    };
    let integer = |keys: &[&str], field: &str| -> Result<u64> {
        value_at(value, keys)
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| anyhow::anyhow!("leased claim response omitted {field}"))
    };
    let token_value = value_at(
        value,
        &[
            "fencing_token",
            "/lease/fencing_token",
            "/claim_handle/fencing_token",
        ],
    )
    .ok_or_else(|| anyhow::anyhow!("leased claim response omitted fencing_token"))?;
    let fencing_token = token_value
        .as_str()
        .map(str::to_string)
        .or_else(|| token_value.as_u64().map(|token| token.to_string()))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| anyhow::anyhow!("leased claim response had an invalid fencing_token"))?;
    let expiry = text(
        &[
            "lease_expires_at",
            "/lease/expires_at",
            "/claim_handle/lease_expires_at",
        ],
        "lease expiry",
    )?;
    let lease_expires_at = chrono::DateTime::parse_from_rfc3339(&expiry)
        .map_err(|_| anyhow::anyhow!("leased claim response had an invalid lease expiry"))?
        .with_timezone(&chrono::Utc);
    let bead_id = text(&["bead_id", "id", "/lease/issue_id"], "bead id")?;
    let assignee = text(&["assignee", "/lease/assignee"], "assignee")?;
    let revision = integer(
        &[
            "starting_revision",
            "revision",
            "/claim_handle/starting_revision",
        ],
        "starting revision",
    )?;
    let claim_epoch =
        value_at(value, &["claim_epoch", "/lease/claim_epoch"]).and_then(serde_json::Value::as_u64);

    Ok(ParsedFencedClaim {
        bead_id: BeadId::from(bead_id),
        assignee,
        revision,
        claim_epoch,
        fencing_token,
        lease_expires_at,
    })
}

/// One descriptor-bound CLI store. The descriptor and binary are inseparable.
pub struct CliBeadStore {
    backend: BeadBackend,
    binary: PathBuf,
    workspace: PathBuf,
    model: Option<String>,
    harness: Option<String>,
    harness_version: Option<String>,
    sync_pause: std::sync::Mutex<Option<String>>,
    /// Claim epochs acquired by this store instance. bead-rs requires the
    /// matching epoch on claimed-issue lifecycle mutations; retaining it here
    /// lets the backend-neutral `BeadStore` API present only credentials this
    /// process actually acquired.
    claim_tokens: std::sync::Mutex<HashMap<String, String>>,
    /// Exact runtime claim protections negotiated for this workspace.
    claim_capabilities: ClaimCapabilities,
    /// Whether `bead resolve` (attempt-outcome-v1) is available.
    attempt_outcome_supported: bool,
    atomic_resolution_supported: bool,
    /// Whether the selected runtime advertised the bead-rs manifest command.
    /// A descriptor may require an atomic split while an older binary still
    /// resolves; that combination must fail closed at split time.
    manifest_supported: bool,
    process_runner: std::sync::Arc<dyn ProcessRunner>,
}

impl CliBeadStore {
    pub fn new(
        backend: BeadBackend,
        binary: PathBuf,
        workspace: PathBuf,
        model: Option<String>,
        harness: Option<String>,
        harness_version: Option<String>,
    ) -> Result<Self> {
        backend.validate(Path::new("<resolved-backend>"))?;
        if !binary.is_file() {
            bail!("bead backend binary not found at {}", binary.display());
        }
        let manifest_supported =
            backend.capabilities.transactional_batch && backend.operations.contains_key("manifest");
        Ok(Self {
            backend,
            binary,
            workspace,
            model,
            harness,
            harness_version,
            sync_pause: std::sync::Mutex::new(None),
            claim_tokens: std::sync::Mutex::new(HashMap::new()),
            claim_capabilities: ClaimCapabilities::default(),
            attempt_outcome_supported: false,
            atomic_resolution_supported: false,
            manifest_supported,
            process_runner: std::sync::Arc::new(TokioProcessRunner),
        })
    }

    /// Replace the captured-process adapter used for bead CLI operations.
    pub fn with_process_runner(mut self, runner: std::sync::Arc<dyn ProcessRunner>) -> Self {
        self.process_runner = runner;
        self
    }

    /// Bind the manifest support observed during the runtime capability probe.
    /// This is separate from the static descriptor: a newer descriptor must
    /// not make an older installed binary look atomic by accident.
    pub fn with_manifest_support(mut self, supported: bool) -> Self {
        self.manifest_supported = supported;
        self
    }

    /// Record whether the backend advertised `attempt_outcome.supported` in
    /// its capability document. Off by default: an older bead-rs has no
    /// `resolve` command, and NEEDLE must not fail an attempt over it.
    pub fn with_attempt_outcome_support(mut self, supported: bool) -> Self {
        self.attempt_outcome_supported = supported;
        self
    }

    pub fn with_atomic_resolution_support(mut self, supported: bool) -> Self {
        self.atomic_resolution_supported = supported;
        self
    }

    /// Bind the claim protections explicitly advertised by the runtime.
    pub fn with_claim_capabilities(mut self, capabilities: ClaimCapabilities) -> Self {
        self.claim_capabilities = capabilities;
        self
    }

    pub fn backend(&self) -> &BeadBackend {
        &self.backend
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub(super) fn set_sync_pause(&self, reason: Option<String>) {
        let mut state = self
            .sync_pause
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *state != reason {
            if let Some(reason) = &reason {
                tracing::warn!(workspace = %self.workspace.display(), reason = %reason,
                    event_type = "workspace.sync.paused", "workspace dispatch paused");
            } else if state.is_some() {
                tracing::info!(workspace = %self.workspace.display(),
                    event_type = "workspace.sync.recovered", "workspace checkpoint recovered");
            }
            *state = reason;
        }
    }

    fn operation(&self, name: &str) -> Result<&BeadOperationSpec> {
        self.backend.operations.get(name).ok_or_else(|| {
            anyhow::anyhow!(
                "backend '{}' does not define operation '{}'",
                self.backend.name,
                name
            )
        })
    }

    /// Render argv, removing an optional flag plus placeholder when its value
    /// is absent. Required embedded placeholders fail explicitly.
    pub fn render_operation(
        &self,
        name: &str,
        values: &HashMap<&str, String>,
    ) -> Result<Vec<String>> {
        let spec = self.operation(name)?;
        let mut argv = Vec::with_capacity(spec.argv.len());
        for template in &spec.argv {
            let names = placeholders(template)?;
            if names.is_empty() {
                argv.push(template.clone());
                continue;
            }
            let mut rendered = template.clone();
            let mut omit = false;
            for placeholder in names {
                let value = self
                    .implicit_value(&placeholder)
                    .or_else(|| values.get(placeholder.as_str()).cloned());
                match value {
                    Some(value) if !value.is_empty() => {
                        rendered = rendered.replace(&format!("{{{placeholder}}}"), &value);
                    }
                    _ if template == &format!("{{{placeholder}}}")
                        && is_optional_placeholder(&placeholder) =>
                    {
                        omit = true;
                    }
                    _ => bail!(
                        "backend '{}' operation '{}' requires placeholder '{{{}}}'",
                        self.backend.name,
                        name,
                        placeholder
                    ),
                }
            }
            if omit {
                if argv
                    .last()
                    .is_some_and(|argument| argument.starts_with('-'))
                {
                    argv.pop();
                }
            } else {
                argv.push(rendered);
            }
        }
        Ok(argv)
    }

    fn implicit_value(&self, name: &str) -> Option<String> {
        match name {
            "model" => self.model.clone(),
            "harness" => self.harness.clone(),
            "harness_version" => self.harness_version.clone(),
            _ => None,
        }
    }

    fn explicit_query_values() -> HashMap<&'static str, String> {
        HashMap::from([("limit", EXPLICIT_QUERY_LIMIT.to_string())])
    }

    fn values_with_explicit_query_limit<'a>(
        name: &str,
        values: &HashMap<&'a str, String>,
    ) -> HashMap<&'a str, String> {
        let mut values = values.clone();
        if BOUNDED_QUERY_OPERATIONS.contains(&name) {
            // Do not let a legacy caller reintroduce `--limit 0`; the safe
            // positive ceiling is part of the store contract.
            values.insert("limit", EXPLICIT_QUERY_LIMIT.to_string());
        }
        values
    }

    async fn create_bead_at_priority(
        &self,
        title: &str,
        body: &str,
        labels: &[&str],
        priority: u8,
        require_explicit_priority: bool,
    ) -> Result<BeadId> {
        if priority > 4 {
            bail!("bead priority must be between 0 and 4, got {priority}");
        }
        let supports_priority = self
            .operation("create")?
            .argv
            .iter()
            .any(|argument| argument.contains("{priority}"));
        if require_explicit_priority && !supports_priority {
            bail!(
                "backend '{}' create operation does not render '{{priority}}'; refusing to silently create requested P{} work at its default priority",
                self.backend.name,
                priority
            );
        }

        let values = HashMap::from([
            ("title", title.to_string()),
            ("body", body.to_string()),
            ("priority", priority.to_string()),
        ]);
        let mut args = self.render_operation("create", &values)?;
        let labels_strategy = match self.strategy("labels")? {
            ParsedStrategy::Labels(strategy) => strategy,
            _ => bail!(
                "backend '{}' has invalid labels strategy",
                self.backend.name
            ),
        };
        args.extend(execute_labels_strategy(labels_strategy, labels));
        let stdout = self.run_argv("create", &args, DEFAULT_TIMEOUT_SECS).await?;
        let id_strategy = match self.strategy("create_id")? {
            ParsedStrategy::CreateId(strategy) => strategy,
            _ => bail!(
                "backend '{}' has invalid create_id strategy",
                self.backend.name
            ),
        };
        Ok(BeadId::from(execute_create_id_strategy(
            id_strategy,
            &stdout,
        )?))
    }

    fn validate_explicit_query_limit(&self, name: &str, args: &[String]) -> Result<()> {
        if !BOUNDED_QUERY_OPERATIONS.contains(&name) {
            return Ok(());
        }

        let Some(limit_index) = args.iter().position(|argument| argument == "--limit") else {
            bail!(
                "backend '{}' operation '{}' must declare --limit with a positive value; refusing an unbounded query",
                self.backend.name,
                name
            );
        };
        let Some(limit) = args.get(limit_index + 1) else {
            bail!(
                "backend '{}' operation '{}' passed --limit without a value; refusing an unbounded query",
                self.backend.name,
                name
            );
        };
        if limit
            .parse::<u64>()
            .ok()
            .filter(|limit| *limit > 0)
            .is_none()
        {
            bail!(
                "backend '{}' operation '{}' must use a positive --limit, got {:?}; refusing a potentially truncated query",
                self.backend.name,
                name,
                limit
            );
        }
        Ok(())
    }

    pub async fn run_operation(
        &self,
        name: &str,
        values: &HashMap<&str, String>,
    ) -> Result<String> {
        let rendered_values =
            Self::values_with_explicit_query_limit(name, &self.values_with_claim_token(values));
        let args = self.render_operation(name, &rendered_values)?;
        self.validate_explicit_query_limit(name, &args)?;
        let timeout_secs = self
            .operation(name)?
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        self.run_argv(name, &args, timeout_secs).await
    }

    /// Run a descriptor operation with its fencing credential over stdin.
    /// The credential is deliberately not inserted into `values`, rendered
    /// argv, the environment, or any diagnostic string.
    async fn run_operation_with_fencing_stdin(
        &self,
        name: &str,
        values: &HashMap<&str, String>,
        credential: &str,
    ) -> Result<String> {
        let rendered_values = Self::values_with_explicit_query_limit(name, values);
        let args = self.render_operation(name, &rendered_values)?;
        self.validate_explicit_query_limit(name, &args)?;
        let timeout_secs = self
            .operation(name)?
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        self.run_argv_with_fencing_stdin(name, &args, timeout_secs, credential)
            .await
    }

    fn values_with_claim_token<'a>(
        &self,
        values: &HashMap<&'a str, String>,
    ) -> HashMap<&'a str, String> {
        let mut rendered_values = values.clone();
        if !rendered_values.contains_key("fencing_token") {
            if let Some(id) = values.get("id") {
                if let Some(token) = self
                    .claim_tokens
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(id)
                    .cloned()
                {
                    rendered_values.insert("fencing_token", token);
                }
            }
        }
        rendered_values
    }

    pub(super) async fn run_argv(
        &self,
        name: &str,
        args: &[String],
        timeout_secs: u64,
    ) -> Result<String> {
        let guard = if super::sync_guard::guarded_operation(name) {
            self.prepare_checkpoint().await?
        } else {
            None
        };
        let result = self.run_argv_unchecked(name, args, timeout_secs).await;
        if guard.is_some() && name == "flush" {
            match result {
                Ok(output) => {
                    if let Err(error) = self.verify_checkpoint_published().await {
                        self.set_sync_pause(Some(format!("{error:#}")));
                        return Err(error);
                    }
                    return Ok(output);
                }
                Err(error) => {
                    self.set_sync_pause(Some(format!("{error:#}")));
                    return Err(error);
                }
            }
        }
        if let Err(error) = &result {
            let text = format!("{error:#}");
            if text.contains("checkpoint_integrity_failure")
                || text.contains("checkpoint_remote_advanced")
                || text.contains("covered-ahead integrity failure")
                || text.contains("checkpoint publication failed")
            {
                self.set_sync_pause(Some(text));
            }
        }
        result
    }

    async fn run_argv_with_fencing_stdin(
        &self,
        name: &str,
        args: &[String],
        timeout_secs: u64,
        credential: &str,
    ) -> Result<String> {
        let guard = if super::sync_guard::guarded_operation(name) {
            self.prepare_checkpoint().await?
        } else {
            None
        };
        let result = self
            .run_argv_unchecked_with_fencing_stdin(name, args, timeout_secs, credential)
            .await;
        if guard.is_some() && name == "flush" {
            match result {
                Ok(output) => {
                    if let Err(error) = self.verify_checkpoint_published().await {
                        self.set_sync_pause(Some(format!("{error:#}")));
                        return Err(error);
                    }
                    return Ok(output);
                }
                Err(error) => {
                    self.set_sync_pause(Some(format!("{error:#}")));
                    return Err(error);
                }
            }
        }
        if let Err(error) = &result {
            let text = format!("{error:#}");
            if text.contains("checkpoint_integrity_failure")
                || text.contains("checkpoint_remote_advanced")
                || text.contains("covered-ahead integrity failure")
                || text.contains("checkpoint publication failed")
            {
                self.set_sync_pause(Some(text));
            }
        }
        result
    }

    pub(super) async fn run_argv_unchecked(
        &self,
        name: &str,
        args: &[String],
        timeout_secs: u64,
    ) -> Result<String> {
        let request = ProcessRequest::new(self.binary.clone())
            .args(args)
            .current_dir(self.workspace.clone());
        let output = self
            .process_runner
            .output(request, Duration::from_secs(timeout_secs))
            .await
            .with_context(|| {
                format!(
                    "backend '{}' operation '{}' failed using {}",
                    self.backend.name,
                    name,
                    self.binary.display()
                )
            })?;
        let stdout = String::from_utf8(output.stdout).with_context(|| {
            format!(
                "backend '{}' operation '{}' stdout was not UTF-8",
                self.backend.name, name
            )
        })?;
        if !output.success {
            return Err(CliOperationFailure {
                backend: self.backend.name.clone(),
                operation: name.to_string(),
                exit_code: output.exit_code.unwrap_or(-1),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            }
            .into());
        }
        Ok(stdout)
    }

    async fn run_argv_unchecked_with_fencing_stdin(
        &self,
        name: &str,
        args: &[String],
        timeout_secs: u64,
        credential: &str,
    ) -> Result<String> {
        let mut input = credential.as_bytes().to_vec();
        input.push(b'\n');
        let request = ProcessRequest::new(self.binary.clone())
            .args(args)
            .current_dir(self.workspace.clone())
            .stdin(input);
        let output = self
            .process_runner
            .output(request, Duration::from_secs(timeout_secs))
            .await
            .with_context(|| {
                format!(
                    "backend '{}' operation '{}' failed using {}",
                    self.backend.name,
                    name,
                    self.binary.display()
                )
            })?;
        let stdout = String::from_utf8(output.stdout).with_context(|| {
            format!(
                "backend '{}' operation '{}' stdout was not UTF-8",
                self.backend.name, name
            )
        })?;
        if !output.success {
            let stderr = String::from_utf8_lossy(&output.stderr)
                .replace(credential, "<redacted>")
                .trim()
                .to_string();
            return Err(CliOperationFailure {
                backend: self.backend.name.clone(),
                operation: name.to_string(),
                exit_code: output.exit_code.unwrap_or(-1),
                stderr,
            }
            .into());
        }
        Ok(stdout)
    }

    pub fn parse_beads(&self, name: &str, output: &str) -> Result<Vec<Bead>> {
        let shape = self.operation(name)?.parse.ok_or_else(|| {
            anyhow::anyhow!(
                "backend '{}' operation '{}' has no declared parse shape",
                self.backend.name,
                name
            )
        })?;
        parse_beads(shape, output).with_context(|| {
            format!(
                "failed to parse backend '{}' operation '{}' as {:?}",
                self.backend.name, name, shape
            )
        })
    }

    fn parse_beads_with_claim_history(
        &self,
        name: &str,
        output: &str,
    ) -> Result<Vec<(Bead, Option<u32>)>> {
        let shape = self.operation(name)?.parse.ok_or_else(|| {
            anyhow::anyhow!(
                "backend '{}' operation '{}' has no declared parse shape",
                self.backend.name,
                name
            )
        })?;
        parse_beads_with_claim_history(shape, output).with_context(|| {
            format!(
                "failed to parse backend '{}' operation '{}' with claim history as {:?}",
                self.backend.name, name, shape
            )
        })
    }

    fn strategy(&self, name: &str) -> Result<ParsedStrategy> {
        let strategy = self.operation(name)?.strategy.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "backend '{}' operation '{}' has no strategy",
                self.backend.name,
                name
            )
        })?;
        validate_strategy_name(Path::new("<resolved-backend>"), name, strategy)
    }

    async fn mutate(&self, name: &str, values: &[(&str, String)]) -> Result<()> {
        let values = values.iter().cloned().collect();
        self.run_operation(name, &values).await?;
        Ok(())
    }

    async fn claim_auto_inner(&self, actor: &str) -> Result<ClaimResult> {
        let values = HashMap::from([("actor", actor.to_string())]);
        let stdout = self.run_operation("claim_auto", &values).await?;
        let json: serde_json::Value = serde_json::from_str(&stdout)
            .with_context(|| format!("{} claim returned invalid JSON", self.backend.name))?;
        let bead_id = json
            .get("bead_id")
            .or_else(|| json.pointer("/data/bead_id"))
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty());
        match bead_id {
            Some(id) => {
                let bead = self.show(&BeadId::from(id)).await?;
                self.remember_claim(&bead.id).await?;
                Ok(ClaimResult::Claimed(bead))
            }
            None => Ok(ClaimResult::NotClaimable {
                reason: "no beads available".to_string(),
            }),
        }
    }

    async fn remember_claim(&self, id: &BeadId) -> Result<()> {
        if self.backend.name != "bead-rs" {
            return Ok(());
        }
        let status = self.claim_status(id).await?;
        let Some(claim_epoch) = status.claim_epoch else {
            return Ok(());
        };
        self.claim_tokens
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_string(), claim_epoch.to_string());
        Ok(())
    }

    /// Add the bead-rs manual-block marker to the common bead projection.
    ///
    /// bead-rs deliberately keeps `manual_blocked` separate from the base
    /// `status` in `list --json`, while `why --json` exposes the effective
    /// blocking flag.  Pluck's starvation pass needs that flag when it joins
    /// the full inventory back to the ready frontier.  Represent it as an
    /// internal label so the common `Bead` model remains compatible with both
    /// backends and existing callers.
    async fn enrich_manual_block_labels(&self, beads: &mut [Bead]) {
        if self.backend.name != "bead-rs" {
            return;
        }

        for bead in beads.iter_mut() {
            if bead.status != BeadStatus::Open {
                continue;
            }

            let args = vec![
                "why".to_string(),
                "--id".to_string(),
                bead.id.to_string(),
                "--json".to_string(),
            ];
            let output = match self.run_argv("why", &args, DEFAULT_TIMEOUT_SECS).await {
                Ok(output) => output,
                Err(error) => {
                    tracing::debug!(
                        bead_id = %bead.id,
                        error = %error,
                        "Unable to inspect bead-rs manual block flag"
                    );
                    continue;
                }
            };

            let Ok(value) = serde_json::from_str::<serde_json::Value>(output.trim()) else {
                tracing::debug!(
                    bead_id = %bead.id,
                    "bead-rs why response was not JSON"
                );
                continue;
            };
            let value = value
                .as_array()
                .and_then(|items| items.first())
                .unwrap_or(&value);
            if value
                .get("manual_blocked")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                bead.labels.push("manual_blocked".to_string());
            }
        }
    }
}

#[async_trait]
impl BeadStore for CliBeadStore {
    fn negotiated_capabilities(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "backend": &self.backend.name,
            "atomic_claim": self.backend.capabilities.atomic_claim,
            "transactional_batch": self.backend.capabilities.transactional_batch,
            "velocity_metadata": self.backend.capabilities.velocity_metadata,
            "attempt_resolution": self.attempt_outcome_supported,
            "atomic_resolution": self.atomic_resolution_supported,
            "manifest": self.manifest_supported,
            "claim_handle": {
                "fenced_claim": self.claim_capabilities.fenced_claim,
                "renewable_lease": self.claim_capabilities.renewable_lease,
                "guarded_mutations": self.claim_capabilities.guarded_mutations,
                "credential_transport": if self.claim_capabilities.credential_stdin { "stdin" } else { "unsupported" },
                "protected_execution": self.claim_capabilities.fully_fenced(),
            },
        }))
    }

    fn pause_workspace(&self, reason: String) {
        self.set_sync_pause(Some(reason));
    }
    fn workspace_pause_reason(&self) -> Option<String> {
        self.sync_pause
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
    fn is_corruption_error(&self, message: &str) -> bool {
        self.backend
            .error_contains_any(message, &self.backend.error_markers.corruption)
    }

    fn is_lock_error(&self, message: &str) -> bool {
        self.backend
            .error_contains_any(message, &self.backend.error_markers.lock)
    }

    fn is_sync_conflict(&self, message: &str) -> bool {
        self.backend
            .error_contains_any(message, &self.backend.error_markers.sync_conflict)
    }

    async fn validate_for_dispatch(&self) -> Result<()> {
        // The store is bound to bead-rs at construction time, but the binary
        // may be replaced while a worker is between claim and spawn. Probe
        // the exact binary and target workspace again at the final gate so a
        // changed identity or capability set cannot authorize an agent.
        let binary = self.binary.clone();
        let workspace = self.workspace.clone();
        let backend_name = self.backend.name.clone();
        tokio::task::spawn_blocking(move || {
            if backend_name != "bead-rs" {
                bail!(
                    "unsupported target backend '{}' for dispatch verification",
                    backend_name
                );
            }

            super::verify_backend_identity(&crate::config::Backend::Bead, &binary, &workspace)
                .with_context(|| {
                    format!(
                        "target backend identity validation failed for workspace {}",
                        workspace.display()
                    )
                })?;
            super::verify_bead_rs_capabilities(&binary, &workspace)
                .map(|_| ())
                .with_context(|| {
                    format!(
                        "target backend capability validation failed for workspace {}",
                        workspace.display()
                    )
                })
        })
        .await
        .context("target backend validation task failed")??;
        Ok(())
    }

    async fn ready(&self, filters: &Filters) -> Result<Vec<Bead>> {
        let values = Self::explicit_query_values();
        let stdout = self.run_operation("ready", &values).await?;
        let mut beads = self.parse_beads("ready", &stdout)?;
        if let Some(assignee) = &filters.assignee {
            beads.retain(|bead| bead.assignee.as_ref() == Some(assignee));
        }
        let now = chrono::Utc::now();
        // Label exclusions go through the shared decision, so the expired
        // quarantine marking (needle-28efee3b) is admitted here exactly where
        // the strands' own filters admit it — an expired window is not a hold.
        beads.retain(|bead| {
            !filters.exclude_ids.contains(&bead.id)
                && !super::excluded_by_labels(bead, filters, now)
        });
        // An ADR-022 quarantine and an expiring deferral (N-T26) are both
        // time-bounded holds: drop them here so every consumer of `ready()` —
        // Pluck's tiers included — honours the expiry, not just the label form.
        beads.retain(|bead| {
            super::active_quarantine_until(bead, now).is_none()
                && crate::deferral::active_until(bead, now).is_none()
        });
        Ok(beads)
    }

    async fn list_all(&self) -> Result<Vec<Bead>> {
        let values = Self::explicit_query_values();
        let stdout = self.run_operation("list_all", &values).await?;
        self.parse_beads("list_all", &stdout)
    }

    async fn list_in_progress(&self) -> Result<Vec<Bead>> {
        // The operation is optional so descriptors written before workspace
        // capacity support continue to work through the trait's compatible
        // full-inventory fallback.
        if self.operation("list_in_progress").is_ok() {
            let values = Self::explicit_query_values();
            let stdout = self.run_operation("list_in_progress", &values).await?;
            return self.parse_beads("list_in_progress", &stdout);
        }

        let mut beads = self.list_all().await?;
        beads.retain(|bead| bead.status == BeadStatus::InProgress);
        Ok(beads)
    }

    async fn starvation_inventory(&self) -> Result<Vec<Bead>> {
        let mut beads = self.list_all().await?;
        self.enrich_manual_block_labels(&mut beads).await;
        Ok(beads)
    }

    async fn manually_blocked_open(&self) -> Result<Vec<Bead>> {
        if self.backend.name == "bead-rs" && self.operation("manual_blocked").is_ok() {
            let values = Self::explicit_query_values();
            match self.run_operation("manual_blocked", &values).await {
                Ok(stdout) => {
                    let mut beads = self.parse_beads("manual_blocked", &stdout)?;
                    for bead in &mut beads {
                        if !bead.labels.iter().any(|label| label == "manual_blocked") {
                            bead.labels.push("manual_blocked".to_string());
                        }
                    }
                    return Ok(beads);
                }
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        "bead-rs manual-blocked listing unavailable; falling back to why enrichment"
                    );
                }
            }
        }

        let mut beads = self.list_all().await?;
        self.enrich_manual_block_labels(&mut beads).await;
        Ok(beads
            .into_iter()
            .filter(|bead| {
                bead.status == BeadStatus::Open
                    && bead.labels.iter().any(|label| label == "manual_blocked")
            })
            .collect())
    }

    async fn show(&self, id: &BeadId) -> Result<Bead> {
        let values = HashMap::from([("id", id.to_string())]);

        // Run the show operation and capture any errors with full context
        let stdout = match self.run_operation("show", &values).await {
            Ok(output) => output,
            Err(error) => {
                let error_msg = error.to_string();

                // Check if this is a corruption error and provide specific guidance
                if self.is_corruption_error(&error_msg) {
                    return Err(error.context(format!(
                        "bead store database for '{}' appears to be corrupted - run 'bead doctor --repair' or recreate from checkpoint",
                        self.backend.name
                    )));
                }

                // Check if this is a lock error (temporary condition)
                if self.is_lock_error(&error_msg) {
                    return Err(error.context(format!(
                        "bead store for '{}' is locked - another process may be accessing it",
                        self.backend.name
                    )));
                }

                // Check for binary not found or permission errors
                if error_msg.contains("No such file or directory")
                    || error_msg.contains("not found")
                {
                    return Err(error.context(format!(
                        "bead backend binary '{}' not found - verify the binary path and permissions",
                        self.binary.display()
                    )));
                }

                if error_msg.contains("Permission denied")
                    || error_msg.contains("permission denied")
                {
                    return Err(error.context(format!(
                        "insufficient permissions to execute bead backend '{}'",
                        self.binary.display()
                    )));
                }

                // Generic backend error with context
                return Err(error.context(format!(
                    "failed to retrieve bead {} from backend '{}'",
                    id, self.backend.name
                )));
            }
        };

        // Parse the output with comprehensive error handling
        let beads = match self.parse_beads("show", &stdout) {
            Ok(parsed) => parsed,
            Err(error) => {
                let error_msg = error.to_string();

                // Check if this is a corruption error during parsing
                if self.is_corruption_error(&error_msg) {
                    return Err(error.context(format!(
                        "database corruption detected while parsing bead {} - the bead store may need recovery",
                        id
                    )));
                }

                // JSON parsing errors with specific context
                if error_msg.contains("JSON") || error_msg.contains("parse") {
                    return Err(error.context(format!(
                        "backend '{}' returned malformed JSON for bead {} - output could not be parsed",
                        self.backend.name, id
                    )));
                }

                // Generic parse error
                return Err(error.context(format!(
                    "failed to parse response from backend '{}' for bead {}",
                    self.backend.name, id
                )));
            }
        };

        // Extract the bead from the parsed results
        beads.into_iter().next().ok_or_else(|| {
            anyhow::anyhow!(
                "bead {} not found in backend '{}' - it may not exist or may have been closed",
                id,
                self.backend.name
            )
        })
    }

    async fn is_blocked(&self, id: &BeadId) -> Result<bool> {
        let values = HashMap::from([("id", id.to_string())]);
        let raw = self.run_operation("show", &values).await?;
        let value: serde_json::Value = serde_json::from_str(raw.trim())
            .with_context(|| format!("show response for {id} was not JSON"))?;
        let object = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&value);
        let status = object
            .get("status")
            .and_then(|v| v.as_str())
            .with_context(|| format!("show response for {id} omitted status"))?;
        let manual = object
            .get("manual_blocked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Ok(manual || matches!(status, "blocked" | "deferred"))
    }

    async fn show_with_claim_history(&self, id: &BeadId) -> Result<(Bead, Option<u32>)> {
        let values = HashMap::from([("id", id.to_string())]);
        let stdout = self.run_operation("show", &values).await?;
        let (bead, claim_events) = self
            .parse_beads_with_claim_history("show", &stdout)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("{} show {} returned no bead", self.backend.name, id))?;
        Ok((bead, claim_events))
    }

    async fn resolve_attempt(
        &self,
        resolution: &super::AttemptResolution,
    ) -> Result<Option<super::ResolveReceipt>> {
        if !self.attempt_outcome_supported || self.operation("resolve").is_err() {
            return Ok(None);
        }
        let values = HashMap::from([
            ("id", resolution.bead_id.to_string()),
            ("attempt_id", resolution.attempt_id.clone()),
            ("outcome", resolution.outcome.clone()),
            ("resolve_action", "none".to_string()),
            ("actor", resolution.actor.clone()),
            (
                "resolve_reason",
                resolution.reason.clone().unwrap_or_default(),
            ),
            (
                "evidence_ref",
                resolution.evidence_ref.clone().unwrap_or_default(),
            ),
        ]);
        let stdout = self.run_operation("resolve", &values).await?;
        let value: serde_json::Value = serde_json::from_str(stdout.trim()).with_context(|| {
            format!(
                "resolve for {} returned non-JSON output",
                resolution.bead_id
            )
        })?;
        let field = |name: &str| value.get(name).and_then(|v| v.as_str()).map(str::to_owned);
        Ok(Some(super::ResolveReceipt {
            receipt_id: field("receipt_id").unwrap_or_default(),
            resulting_state: field("resulting_state"),
            resulting_attempt_tier: value
                .get("resulting_attempt_tier")
                .and_then(|v| v.as_u64())
                .map(|t| t as u32),
            is_replay: value
                .get("is_replay")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        }))
    }

    async fn set_data(
        &self,
        id: &BeadId,
        namespace: &str,
        schema_ref: &str,
        value: &serde_json::Value,
    ) -> Result<bool> {
        if self.operation("data_set").is_err() {
            return Ok(false);
        }
        let values = HashMap::from([
            ("id", id.to_string()),
            ("key", namespace.to_string()),
            ("schema_ref", schema_ref.to_string()),
            ("value", serde_json::to_string(value)?),
        ]);
        self.run_operation("data_set", &values).await?;
        Ok(true)
    }

    async fn get_data(&self, id: &BeadId, namespace: &str) -> Result<Option<serde_json::Value>> {
        if self.operation("data_get").is_err() {
            return Ok(None);
        }
        let values = HashMap::from([("id", id.to_string()), ("key", namespace.to_string())]);
        let stdout = match self.run_operation("data_get", &values).await {
            Ok(stdout) => stdout,
            // bead-rs reports an empty namespace as a workspace error, not as
            // an empty document; that is the "no history yet" case.
            Err(e) if format!("{e:#}").contains("No structured data found") => return Ok(None),
            Err(e) => return Err(e),
        };
        let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
            .with_context(|| format!("data_get for {id} returned non-JSON output"))?;
        Ok(parsed.get("value").cloned().or(Some(parsed)))
    }

    async fn notes(&self, id: &BeadId) -> Result<Option<String>> {
        let values = HashMap::from([("id", id.to_string())]);
        let stdout = self.run_operation("show", &values).await?;
        let value: serde_json::Value = serde_json::from_str(stdout.trim())?;
        let object = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&value);
        Ok(object
            .get("notes")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string))
    }

    fn exposes_close_reason(&self) -> bool {
        // bead-rs projects `close_reason` through its safe query language;
        // the legacy bf `show --json` projection carries no close reason, so
        // the close-evidence gate skips those workspaces instead of judging
        // every close there as evidence-free.
        self.backend.name == "bead-rs"
    }

    async fn close_reason(&self, id: &BeadId) -> Result<Option<String>> {
        if !self.exposes_close_reason() {
            return Ok(None);
        }
        let query = serde_json::json!({
            "version": "v1",
            "predicates": [
                {"field": "id", "operator": "equals", "value": id.to_string()}
            ],
            "sort": [],
            "limit": 1,
        });
        let args = vec![
            "query".to_string(),
            "--json".to_string(),
            query.to_string(),
            "--output-json".to_string(),
        ];
        let raw = self
            .run_argv("close_reason", &args, DEFAULT_TIMEOUT_SECS)
            .await?;
        let value: serde_json::Value = serde_json::from_str(raw.trim())
            .with_context(|| format!("bead-rs query for {id} returned non-JSON output"))?;
        let object = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&value);
        Ok(object
            .get("close_reason")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string))
    }

    async fn claim_status(&self, id: &BeadId) -> Result<crate::types::ClaimStatus> {
        let values = HashMap::from([("id", id.to_string())]);
        let raw = self.run_operation("show", &values).await?;
        let value: serde_json::Value = serde_json::from_str(raw.trim())?;
        let value = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&value);

        let status_str = value
            .get("status")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("backend show response omitted status"))?;
        let status =
            serde_json::from_str::<BeadStatus>(&serde_json::to_string(status_str).unwrap())
                .with_context(|| format!("failed to parse status: {}", status_str))?;

        let assignee = value
            .get("assignee")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let revision = value.get("revision").and_then(|v| v.as_u64());

        // bead-rs stamps a monotonic claim epoch on every claim. It is the
        // fencing token that distinguishes a re-claim from every other state
        // change, so dispatch-time identity verification compares it exactly.
        let claim_epoch = value.get("claim_epoch").and_then(|v| v.as_u64());

        Ok(crate::types::ClaimStatus {
            status,
            assignee,
            revision,
            claim_epoch,
        })
    }

    async fn claim(&self, id: &BeadId, actor: &str) -> Result<ClaimResult> {
        if matches!(
            self.strategy("claim")?,
            ParsedStrategy::Claim(ClaimStrategy::BatchOp)
        ) {
            let result = self.claim_via_batch(id, actor).await?;
            if let ClaimResult::Claimed(bead) = &result {
                self.remember_claim(&bead.id).await?;
            }
            return Ok(result);
        }
        let shown = self.show(id).await?;
        if shown.status != BeadStatus::Open {
            return Ok(ClaimResult::NotClaimable {
                reason: format!("bead is {}, not open", shown.status),
            });
        }
        if let Some(claimed_by) = shown.assignee {
            return Ok(ClaimResult::RaceLost { claimed_by });
        }

        // bead-rs exposes its monotonic revision in raw `show` JSON. Read the
        // state and revision together, then guard the update with that revision.
        let show_values = HashMap::from([("id", id.to_string())]);
        let raw = self.run_operation("show", &show_values).await?;
        let value: serde_json::Value = serde_json::from_str(raw.trim())?;
        let value = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&value);
        if value.get("status").and_then(|v| v.as_str()) != Some("open") {
            return Ok(ClaimResult::NotClaimable {
                reason: "bead changed state before claim".to_string(),
            });
        }
        if let Some(claimed_by) = value.get("assignee").and_then(|v| v.as_str()) {
            if !claimed_by.is_empty() {
                return Ok(ClaimResult::RaceLost {
                    claimed_by: claimed_by.to_string(),
                });
            }
        }
        let revision = value
            .get("revision")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow::anyhow!("bead-rs show response omitted revision"))?;
        let args = vec![
            "update".to_string(),
            id.to_string(),
            "--status".to_string(),
            "in_progress".to_string(),
            "--assignee".to_string(),
            actor.to_string(),
            "--if-revision".to_string(),
            revision.to_string(),
        ];
        match self.run_argv("claim", &args, DEFAULT_TIMEOUT_SECS).await {
            Ok(_) => {
                let bead = self.show(id).await?;
                self.remember_claim(&bead.id).await?;
                Ok(ClaimResult::Claimed(bead))
            }
            Err(error) if error.to_string().contains("code 4") => {
                let latest = self.show(id).await?;
                match latest.assignee {
                    Some(claimed_by) => Ok(ClaimResult::RaceLost { claimed_by }),
                    None => Ok(ClaimResult::NotClaimable {
                        reason: "bead changed during claim".to_string(),
                    }),
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn claim_with_lease(
        &self,
        id: &BeadId,
        actor: &str,
        target_workspace_identity: &str,
        lease_ttl_secs: u64,
    ) -> Result<ClaimAttemptResult> {
        if !self.claim_capabilities.fully_fenced() || self.operation("claim_fenced").is_err() {
            let result = self.claim(id, actor).await?;
            let handle = if matches!(result, ClaimResult::Claimed(_)) {
                let status = self.claim_status(id).await?;
                (status.status == BeadStatus::InProgress
                    && status.assignee.as_deref() == Some(actor))
                .then(|| {
                    ClaimHandle::unprotected(
                        id.clone(),
                        target_workspace_identity.to_string(),
                        actor.to_string(),
                        status.revision,
                        status.claim_epoch,
                        self.claim_capabilities.clone(),
                    )
                })
            } else {
                None
            };
            return Ok(ClaimAttemptResult { result, handle });
        }

        let values = HashMap::from([
            ("id", id.to_string()),
            ("actor", actor.to_string()),
            ("lease_ttl", lease_ttl_secs.to_string()),
        ]);
        let output = match self.run_operation("claim_fenced", &values).await {
            Ok(output) => output,
            Err(error) if operation_failed_with(&error, "claim_fenced", 4) => {
                return Ok(ClaimAttemptResult {
                    result: ClaimResult::NotClaimable {
                        reason: "leased claim lost its compare-and-swap race".to_string(),
                    },
                    handle: None,
                });
            }
            Err(error) => return Err(error),
        };
        let response: serde_json::Value =
            serde_json::from_str(output.trim()).context("leased claim returned invalid JSON")?;
        if response.as_object().is_some_and(serde_json::Map::is_empty) {
            return Ok(ClaimAttemptResult {
                result: ClaimResult::NotClaimable {
                    reason: "no bead available for leased claim".to_string(),
                },
                handle: None,
            });
        }
        let parsed = parse_fenced_claim_response(&response)?;
        anyhow::ensure!(
            parsed.bead_id == *id && parsed.assignee == actor,
            "leased claim response did not match the requested bead and assignee"
        );
        let handle = ClaimHandle::fenced(
            parsed.bead_id.clone(),
            target_workspace_identity.to_string(),
            parsed.assignee,
            Some(parsed.revision),
            parsed.claim_epoch,
            parsed.fencing_token,
            parsed.lease_expires_at,
            self.claim_capabilities.clone(),
        );
        let bead = self.show(id).await?;
        Ok(ClaimAttemptResult {
            result: ClaimResult::Claimed(bead),
            handle: Some(handle),
        })
    }

    async fn claim_auto(&self, actor: &str) -> Result<ClaimResult> {
        self.claim_auto_inner(actor).await
    }

    async fn renew_claim(&self, handle: &ClaimHandle, lease_ttl_secs: u64) -> Result<ClaimRenewal> {
        if !handle.is_protected()
            || !self.claim_capabilities.fully_fenced()
            || self.operation("renew_claim_fenced").is_err()
        {
            return Ok(ClaimRenewal::Unsupported);
        }
        let Some(credential) = handle.fencing_credential() else {
            return Ok(ClaimRenewal::Unsupported);
        };
        let Some(revision) = handle.current_revision else {
            return Ok(ClaimRenewal::Unsupported);
        };
        let token = credential.expose();
        let values = HashMap::from([
            ("id", handle.bead_id.to_string()),
            ("actor", handle.assignee.clone()),
            ("lease_ttl", lease_ttl_secs.to_string()),
            ("if_revision", revision.to_string()),
        ]);
        let output = match self
            .run_operation_with_fencing_stdin("renew_claim_fenced", &values, token)
            .await
        {
            Ok(output) => output,
            Err(error) if operation_failed_with(&error, "renew_claim_fenced", 4) => {
                return Ok(ClaimRenewal::LostOwnership);
            }
            Err(error) => return Err(error),
        };
        let value: serde_json::Value =
            serde_json::from_str(output.trim()).context("lease renewal returned invalid JSON")?;
        let parsed = parse_fenced_claim_response(&value)?;
        let current_revision = value_at(
            &value,
            &[
                "current_revision",
                "revision",
                "/claim_handle/current_revision",
            ],
        )
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("lease renewal response omitted current revision"))?;
        if parsed.bead_id != handle.bead_id || parsed.assignee != handle.assignee {
            return Ok(ClaimRenewal::LostOwnership);
        }
        let renewed = handle.renewed(
            current_revision,
            parsed.claim_epoch,
            parsed.fencing_token,
            parsed.lease_expires_at,
        );
        if !renewed.accepts_renewal(handle, token) {
            return Ok(ClaimRenewal::LostOwnership);
        }
        Ok(ClaimRenewal::Renewed(renewed))
    }

    async fn release_claim(&self, handle: &ClaimHandle) -> Result<ClaimMutationResult> {
        if !handle.is_protected() {
            self.release(&handle.bead_id).await?;
            return Ok(ClaimMutationResult::Applied);
        }
        let Some(credential) = handle.fencing_credential() else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        let Some(revision) = handle.current_revision else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        if !self.claim_capabilities.fully_fenced() || self.operation("release_fenced").is_err() {
            return Ok(ClaimMutationResult::Unsupported);
        }
        let values = HashMap::from([
            ("id", handle.bead_id.to_string()),
            ("if_revision", revision.to_string()),
        ]);
        match self
            .run_operation_with_fencing_stdin("release_fenced", &values, credential.expose())
            .await
        {
            Ok(_) => Ok(ClaimMutationResult::Applied),
            Err(error) if operation_failed_with(&error, "release_fenced", 4) => {
                Ok(ClaimMutationResult::LostOwnership)
            }
            Err(error) => Err(error),
        }
    }

    async fn close_claim(&self, handle: &ClaimHandle, reason: &str) -> Result<ClaimMutationResult> {
        if !handle.is_protected() {
            self.close(&handle.bead_id, reason).await?;
            return Ok(ClaimMutationResult::Applied);
        }
        let Some(credential) = handle.fencing_credential() else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        let Some(revision) = handle.current_revision else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        if !self.claim_capabilities.fully_fenced() || self.operation("close_fenced").is_err() {
            return Ok(ClaimMutationResult::Unsupported);
        }
        let values = HashMap::from([
            ("id", handle.bead_id.to_string()),
            ("reason", reason.to_string()),
            ("if_revision", revision.to_string()),
        ]);
        match self
            .run_operation_with_fencing_stdin("close_fenced", &values, credential.expose())
            .await
        {
            Ok(_) => Ok(ClaimMutationResult::Applied),
            Err(error) if operation_failed_with(&error, "close_fenced", 4) => {
                Ok(ClaimMutationResult::LostOwnership)
            }
            Err(error) => Err(error),
        }
    }

    async fn update_claim(
        &self,
        handle: &ClaimHandle,
        fields: &serde_json::Value,
    ) -> Result<ClaimMutationResult> {
        if !handle.is_protected() {
            return Ok(ClaimMutationResult::Unsupported);
        }
        let Some(credential) = handle.fencing_credential() else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        let Some(revision) = handle.current_revision else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        let Some(status) = fields.get("status").and_then(serde_json::Value::as_str) else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        if !self.claim_capabilities.fully_fenced() || self.operation("update_fenced").is_err() {
            return Ok(ClaimMutationResult::Unsupported);
        }
        let values = HashMap::from([
            ("id", handle.bead_id.to_string()),
            ("status", status.to_string()),
            ("if_revision", revision.to_string()),
        ]);
        match self
            .run_operation_with_fencing_stdin("update_fenced", &values, credential.expose())
            .await
        {
            Ok(_) => Ok(ClaimMutationResult::Applied),
            Err(error) if operation_failed_with(&error, "update_fenced", 4) => {
                Ok(ClaimMutationResult::LostOwnership)
            }
            Err(error) => Err(error),
        }
    }

    async fn resolve_attempt_claim(
        &self,
        handle: &ClaimHandle,
        resolution: &super::AttemptResolution,
    ) -> Result<(ClaimMutationResult, Option<super::ResolveReceipt>)> {
        if !handle.is_protected() {
            return Ok((
                ClaimMutationResult::Applied,
                self.resolve_attempt(resolution).await?,
            ));
        }
        let Some(credential) = handle.fencing_credential() else {
            return Ok((ClaimMutationResult::Unsupported, None));
        };
        let Some(revision) = handle.current_revision else {
            return Ok((ClaimMutationResult::Unsupported, None));
        };
        if !self.claim_capabilities.fully_fenced() || self.operation("resolve_fenced").is_err() {
            return Ok((ClaimMutationResult::Unsupported, None));
        }
        let values = HashMap::from([
            ("id", resolution.bead_id.to_string()),
            ("attempt_id", resolution.attempt_id.clone()),
            ("outcome", resolution.outcome.clone()),
            ("resolve_action", "none".to_string()),
            ("actor", resolution.actor.clone()),
            (
                "resolve_reason",
                resolution.reason.clone().unwrap_or_default(),
            ),
            (
                "evidence_ref",
                resolution.evidence_ref.clone().unwrap_or_default(),
            ),
            ("if_revision", revision.to_string()),
        ]);
        let output = match self
            .run_operation_with_fencing_stdin("resolve_fenced", &values, credential.expose())
            .await
        {
            Ok(output) => output,
            Err(error) if operation_failed_with(&error, "resolve_fenced", 4) => {
                return Ok((ClaimMutationResult::LostOwnership, None));
            }
            Err(error) => return Err(error),
        };
        let value: serde_json::Value = serde_json::from_str(output.trim())
            .context("fenced resolve returned non-JSON output")?;
        let field = |name: &str| value.get(name).and_then(|v| v.as_str()).map(str::to_owned);
        Ok((
            ClaimMutationResult::Applied,
            Some(super::ResolveReceipt {
                receipt_id: field("receipt_id").unwrap_or_default(),
                resulting_state: field("resulting_state"),
                resulting_attempt_tier: value
                    .get("resulting_attempt_tier")
                    .and_then(serde_json::Value::as_u64)
                    .map(|tier| tier as u32),
                is_replay: value
                    .get("is_replay")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            }),
        ))
    }

    async fn resolve_lifecycle_claim(
        &self,
        handle: &ClaimHandle,
        resolution: &super::AttemptResolution,
        action: super::ResolutionAction,
    ) -> Result<(ClaimMutationResult, Option<super::ResolveReceipt>)> {
        if !self.atomic_resolution_supported || !self.attempt_outcome_supported {
            return Ok((ClaimMutationResult::Unsupported, None));
        }
        if resolution.bead_id != handle.bead_id || !handle.is_protected() {
            return Ok((ClaimMutationResult::Unsupported, None));
        }
        let (Some(credential), Some(revision)) =
            (handle.fencing_credential(), handle.current_revision)
        else {
            return Ok((ClaimMutationResult::Unsupported, None));
        };
        if !self.claim_capabilities.fully_fenced() || self.operation("resolve_fenced").is_err() {
            return Ok((ClaimMutationResult::Unsupported, None));
        }
        let values = HashMap::from([
            ("id", resolution.bead_id.to_string()),
            ("attempt_id", resolution.attempt_id.clone()),
            ("outcome", resolution.outcome.clone()),
            ("resolve_action", action.as_str().to_string()),
            ("actor", resolution.actor.clone()),
            (
                "resolve_reason",
                resolution.reason.clone().unwrap_or_default(),
            ),
            (
                "evidence_ref",
                resolution.evidence_ref.clone().unwrap_or_default(),
            ),
            ("if_revision", revision.to_string()),
        ]);
        let output = match self
            .run_operation_with_fencing_stdin("resolve_fenced", &values, credential.expose())
            .await
        {
            Ok(output) => output,
            Err(error) if operation_failed_with(&error, "resolve_fenced", 4) => {
                return Ok((ClaimMutationResult::LostOwnership, None));
            }
            Err(error) => return Err(error),
        };
        let value: serde_json::Value = serde_json::from_str(output.trim())
            .context("atomic resolution returned non-JSON output")?;
        let receipt_id = value
            .get("receipt_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .context("atomic resolution omitted receipt_id")?;
        let resulting_state = value
            .get("resulting_state")
            .and_then(serde_json::Value::as_str)
            .context("atomic resolution omitted resulting_state")?;
        let is_replay = value
            .get("is_replay")
            .and_then(serde_json::Value::as_bool)
            .context("atomic resolution omitted is_replay")?;
        Ok((
            ClaimMutationResult::Applied,
            Some(super::ResolveReceipt {
                receipt_id: receipt_id.to_string(),
                resulting_state: Some(resulting_state.to_string()),
                resulting_attempt_tier: value
                    .get("resulting_attempt_tier")
                    .and_then(serde_json::Value::as_u64)
                    .map(|tier| tier as u32),
                is_replay,
            }),
        ))
    }

    async fn resource_lock_claim(
        &self,
        handle: &ClaimHandle,
        resource_key: &str,
        acquire: bool,
    ) -> Result<ClaimMutationResult> {
        if !handle.is_protected() {
            return Ok(ClaimMutationResult::Unsupported);
        }
        let Some(credential) = handle.fencing_credential() else {
            return Ok(ClaimMutationResult::Unsupported);
        };
        if !self.claim_capabilities.fully_fenced()
            || self.operation("resource_lock_fenced").is_err()
        {
            return Ok(ClaimMutationResult::Unsupported);
        }
        let values = HashMap::from([
            ("id", handle.bead_id.to_string()),
            ("resource_key", resource_key.to_string()),
            (
                "resource_action",
                if acquire { "acquire" } else { "release" }.to_string(),
            ),
        ]);
        match self
            .run_operation_with_fencing_stdin("resource_lock_fenced", &values, credential.expose())
            .await
        {
            Ok(_) => Ok(ClaimMutationResult::Applied),
            Err(error) if operation_failed_with(&error, "resource_lock_fenced", 4) => {
                Ok(ClaimMutationResult::LostOwnership)
            }
            Err(error) => Err(error),
        }
    }

    async fn release(&self, id: &BeadId) -> Result<()> {
        self.mutate("release", &[("id", id.to_string())]).await
    }
    async fn release_recovery(
        &self,
        id: &BeadId,
        expected: &ClaimStatus,
    ) -> Result<RecoveryReleaseOutcome> {
        if self.backend.name != "bead-rs" {
            let current = self.claim_status(id).await?;
            if current != *expected {
                return Ok(RecoveryReleaseOutcome::Conflict);
            }
            self.release(id).await?;
            return Ok(RecoveryReleaseOutcome::Released);
        }

        let revision = expected.revision.ok_or_else(|| {
            anyhow::anyhow!("recovery release for {id} requires an observed revision")
        })?;
        let mut values = HashMap::from([
            ("id", id.to_string()),
            ("if_revision", revision.to_string()),
        ]);
        if let Some(claim_epoch) = expected.claim_epoch {
            values.insert("fencing_token", claim_epoch.to_string());
        }

        match self.run_operation("release", &values).await {
            Ok(_) => Ok(RecoveryReleaseOutcome::Released),
            Err(error) if operation_failed_with(&error, "release", 4) => {
                Ok(RecoveryReleaseOutcome::Conflict)
            }
            Err(error) => Err(error),
        }
    }
    async fn block(&self, id: &BeadId) -> Result<()> {
        self.mutate("block", &[("id", id.to_string())]).await
    }
    async fn clear_assignee(&self, id: &BeadId) -> Result<()> {
        self.mutate("clear_assignee", &[("id", id.to_string())])
            .await
    }
    async fn clear_manual_block(&self, id: &BeadId) -> Result<()> {
        self.mutate("clear_manual_block", &[("id", id.to_string())])
            .await
    }
    async fn patch_issue(&self, id: &BeadId, patch: &IssuePatch) -> Result<()> {
        if self.backend.name != "bead-rs" || !self.manifest_supported {
            bail!(
                "backend '{}' does not support atomic issue patching",
                self.backend.name
            );
        }
        let mut operations = Vec::new();
        for label in &patch.remove_labels {
            operations.push(serde_json::json!({
                "op": "label_remove", "id": id.as_ref(), "label": label,
            }));
        }
        for label in &patch.add_labels {
            operations.push(serde_json::json!({
                "op": "label_add", "id": id.as_ref(), "label": label,
            }));
        }
        if let Some(status) = patch.status {
            operations.push(serde_json::json!({
                "op": "update",
                "id": id.as_ref(),
                "status": match status {
                    IssuePatchStatus::ManualBlock => "blocked",
                    IssuePatchStatus::Open => "open",
                },
            }));
        }
        if operations.is_empty() {
            return Ok(());
        }
        let manifest = serde_json::json!({
            "manifest_version": 1,
            "operations": operations,
        });
        let mut input = tempfile::Builder::new()
            .prefix(".needle-issue-patch-")
            .suffix(".json")
            .tempfile_in(&self.workspace)
            .with_context(|| {
                format!(
                    "failed to create issue patch manifest in {}",
                    self.workspace.display()
                )
            })?;
        serde_json::to_writer(input.as_file_mut(), &manifest)
            .context("failed to serialize issue patch manifest")?;
        input.as_file_mut().write_all(b"\n")?;
        input.as_file().sync_all()?;
        let input_path = input
            .path()
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("issue patch manifest path is not valid UTF-8"))?
            .to_string();
        let stdout = self
            .run_operation("manifest", &HashMap::from([("input", input_path)]))
            .await
            .with_context(|| format!("atomic issue patch for {id} failed"))?;
        let report: serde_json::Value = serde_json::from_str(stdout.trim())
            .context("atomic issue patch returned invalid manifest JSON")?;
        if report
            .get("manifest_version")
            .and_then(serde_json::Value::as_u64)
            != Some(1)
            || report.get("committed").and_then(serde_json::Value::as_bool) != Some(true)
        {
            bail!("atomic issue patch did not confirm a committed v1 manifest");
        }
        Ok(())
    }
    async fn flush(&self) -> Result<()> {
        self.mutate("flush", &[]).await
    }
    async fn reopen(&self, id: &BeadId) -> Result<()> {
        self.mutate("reopen", &[("id", id.to_string())]).await
    }
    async fn close(&self, id: &BeadId, reason: &str) -> Result<()> {
        self.mutate(
            "close",
            &[("id", id.to_string()), ("reason", reason.to_string())],
        )
        .await
    }

    async fn update_description(&self, id: &BeadId, description: &str) -> Result<()> {
        self.mutate(
            "update",
            &[
                ("id", id.to_string()),
                ("description", description.to_string()),
            ],
        )
        .await
    }

    async fn append_notes(&self, id: &BeadId, note: &str) -> Result<()> {
        let existing = self.notes(id).await?.unwrap_or_default();
        if existing.lines().any(|line| line.trim() == note.trim()) {
            return Ok(());
        }
        let notes = if existing.trim().is_empty() {
            note.to_string()
        } else {
            format!("{existing}\n{note}")
        };
        let args = vec![
            "update".to_string(),
            id.to_string(),
            "--notes".to_string(),
            notes,
        ];
        self.run_argv("append_notes", &args, DEFAULT_TIMEOUT_SECS)
            .await
            .map(|_| ())
    }

    async fn labels(&self, id: &BeadId) -> Result<Vec<String>> {
        Ok(self.show(id).await?.labels)
    }
    async fn add_label(&self, id: &BeadId, label: &str) -> Result<()> {
        self.mutate(
            "label_add",
            &[("id", id.to_string()), ("label", label.to_string())],
        )
        .await
    }
    async fn remove_label(&self, id: &BeadId, label: &str) -> Result<()> {
        self.mutate(
            "label_remove",
            &[("id", id.to_string()), ("label", label.to_string())],
        )
        .await
    }

    async fn create_bead(&self, title: &str, body: &str, labels: &[&str]) -> Result<BeadId> {
        self.create_bead_at_priority(title, body, labels, 2, false)
            .await
    }

    async fn create_bead_with_priority(
        &self,
        title: &str,
        body: &str,
        labels: &[&str],
        priority: u8,
    ) -> Result<BeadId> {
        self.create_bead_at_priority(title, body, labels, priority, true)
            .await
    }

    async fn create_bead_with_unique_ref(
        &self,
        title: &str,
        body: &str,
        labels: &[&str],
        priority: u8,
        unique_ref: &str,
    ) -> Result<DedupCreate> {
        if self.backend.name != "bead-rs" {
            bail!(
                "backend '{}' does not support the bead-rs --unique-ref create contract",
                self.backend.name
            );
        }
        if priority > 4 {
            bail!("bead priority must be between 0 and 4, got {priority}");
        }
        if !unique_ref.contains(':') || unique_ref.trim() != unique_ref {
            bail!("unique-ref must use the NAMESPACE:KEY form");
        }

        let mut args = vec![
            "create".to_string(),
            "--title".to_string(),
            title.to_string(),
            "--description".to_string(),
            body.to_string(),
            "--priority".to_string(),
            priority.to_string(),
            "--unique-ref".to_string(),
            unique_ref.to_string(),
        ];
        for label in labels {
            args.push("--label".to_string());
            args.push((*label).to_string());
        }
        let output = self.run_argv("create", &args, DEFAULT_TIMEOUT_SECS).await?;
        let output = output.trim();
        if let Some(id) = output.strip_prefix("EXISTING_CLOSED ") {
            return Ok(DedupCreate::ExistedClosed(BeadId::from(id.trim())));
        }
        if let Some(id) = output.strip_prefix("EXISTING ") {
            return Ok(DedupCreate::Existed(BeadId::from(id.trim())));
        }

        let id_strategy = match self.strategy("create_id")? {
            ParsedStrategy::CreateId(strategy) => strategy,
            _ => bail!(
                "backend '{}' has invalid create_id strategy",
                self.backend.name
            ),
        };
        Ok(DedupCreate::Created(BeadId::from(
            execute_create_id_strategy(id_strategy, output)?,
        )))
    }

    async fn add_dependency(&self, blocker_id: &BeadId, blocked_id: &BeadId) -> Result<()> {
        self.mutate(
            "dep_add",
            &[
                ("blocker", blocker_id.to_string()),
                ("blocked", blocked_id.to_string()),
            ],
        )
        .await
    }

    async fn split_bead(
        &self,
        parent_id: &BeadId,
        children: &[NewChild<'_>],
    ) -> Result<Vec<BeadId>> {
        if matches!(
            self.strategy("split")?,
            ParsedStrategy::Split(super::SplitStrategy::TransactionalBatch)
        ) {
            if children.is_empty() {
                return Ok(Vec::new());
            }

            if self.backend.name == "bead-rs" {
                if !self.manifest_supported {
                    bail!(
                        "backend '{}' requires atomic split materialization, but the selected binary does not advertise the versioned manifest command; refusing to fall back to sequential create/dep operations",
                        self.backend.name
                    );
                }
                return self.split_bead_via_manifest(parent_id, children).await;
            }

            let mut operations = Vec::with_capacity(children.len() * 2);
            for child in children {
                operations.push(serde_json::json!({
                    "op": "create",
                    "title": child.title,
                    "description": child.body,
                    "labels": child.labels,
                }));
            }
            for index in 0..children.len() {
                operations.push(serde_json::json!({
                    "op": "dep_add_blocker",
                    "id": parent_id.as_ref(),
                    "blocker": format!("@{index}"),
                }));
            }
            let payload = serde_json::to_string(&operations)?;
            let args = vec!["batch".to_string(), "--json".to_string(), payload];
            let stdout = self.run_argv("split", &args, DEFAULT_TIMEOUT_SECS).await?;
            let ids = parse_batch_created_ids(&stdout);
            if ids.len() != children.len() {
                bail!(
                    "backend '{}' committed split for {} children but returned {} IDs",
                    self.backend.name,
                    children.len(),
                    ids.len()
                );
            }
            return Ok(ids);
        }

        let mut ids = Vec::with_capacity(children.len());
        for child in children {
            let id = self
                .create_bead(child.title, child.body, child.labels)
                .await?;
            self.add_dependency(&id, parent_id).await?;
            ids.push(id);
        }
        Ok(ids)
    }

    async fn remove_dependency(&self, blocked_id: &BeadId, blocker_id: &BeadId) -> Result<()> {
        self.mutate(
            "dep_remove",
            &[
                ("blocked", blocked_id.to_string()),
                ("blocker", blocker_id.to_string()),
            ],
        )
        .await
    }
    async fn doctor_repair(&self) -> Result<RepairReport> {
        let stdout = self.run_operation("doctor_repair", &HashMap::new()).await?;
        Ok(parse_doctor_output(&stdout))
    }
    async fn doctor_check(&self) -> Result<RepairReport> {
        let stdout = self.run_operation("doctor_check", &HashMap::new()).await?;
        Ok(parse_doctor_output(&stdout))
    }
    async fn full_rebuild(&self) -> Result<()> {
        let _sync_guard = self.prepare_checkpoint().await?;
        if !matches!(self.backend.name.as_str(), "bead-rs") {
            bail!(
                "descriptor-driven full rebuild is not enabled for backend '{}'",
                self.backend.name
            );
        }

        let checkpoint = self.workspace.join(".beads/checkpoint");
        if !checkpoint.exists() {
            bail!(
                "refusing to rebuild backend '{}' without checkpoint {}",
                self.backend.name,
                checkpoint.display()
            );
        }

        // Keep the complete SQLite file set recoverable until import and
        // doctor verification both succeed. A failed import must never turn a
        // repairable store into an empty or partially initialized one.
        let db_paths = [
            self.workspace.join(".beads/beads.db"),
            self.workspace.join(".beads/beads.db-wal"),
            self.workspace.join(".beads/beads.db-shm"),
        ];
        let backup_paths = db_paths
            .iter()
            .map(|path| {
                path.with_extension(format!(
                    "{}needle-rebuild-backup",
                    path.extension()
                        .and_then(|extension| extension.to_str())
                        .map(|extension| format!("{extension}."))
                        .unwrap_or_default()
                ))
            })
            .collect::<Vec<_>>();
        for backup in &backup_paths {
            if backup.exists() {
                bail!(
                    "refusing to overwrite prior rebuild backup {}",
                    backup.display()
                );
            }
        }
        for (path, backup) in db_paths.iter().zip(&backup_paths) {
            if path.exists() {
                if let Err(preserve_error) = tokio::fs::rename(path, backup).await {
                    for (original, preserved) in db_paths.iter().zip(&backup_paths) {
                        if preserved.exists() {
                            let _ = tokio::fs::rename(preserved, original).await;
                        }
                    }
                    return Err(preserve_error).with_context(|| {
                        format!(
                            "failed to preserve {} as {}; prior files were restored",
                            path.display(),
                            backup.display()
                        )
                    });
                }
            }
        }

        let rebuild = async {
            self.run_argv(
                "full_rebuild.init",
                &["init".to_string()],
                DEFAULT_TIMEOUT_SECS,
            )
            .await?;
            let checkpoint = checkpoint
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("checkpoint path is not valid UTF-8"))?;
            let args = vec![
                "sync".to_string(),
                "import-only".to_string(),
                "--input".to_string(),
                checkpoint.to_string(),
                "--restore-into-empty".to_string(),
                "--actor".to_string(),
                "needle".to_string(),
            ];
            self.run_argv("full_rebuild.import", &args, DEFAULT_TIMEOUT_SECS)
                .await?;
            let report = self.doctor_check().await?;
            if !report.warnings.is_empty() {
                bail!(
                    "database still has issues after rebuild: {:?}",
                    report.warnings
                );
            }
            Ok(())
        }
        .await;

        if let Err(rebuild_error) = rebuild {
            let mut rollback_errors = Vec::new();
            for path in &db_paths {
                if path.exists() {
                    if let Err(error) = tokio::fs::remove_file(path).await {
                        rollback_errors.push(format!(
                            "failed to remove incomplete rebuild {}: {error}",
                            path.display()
                        ));
                    }
                }
            }
            for (path, backup) in db_paths.iter().zip(&backup_paths) {
                if backup.exists() {
                    if let Err(error) = tokio::fs::rename(backup, path).await {
                        rollback_errors.push(format!(
                            "failed to restore {} from {}: {error}",
                            path.display(),
                            backup.display()
                        ));
                    }
                }
            }
            if !rollback_errors.is_empty() {
                bail!(
                    "rebuild failed ({rebuild_error:#}); rollback was incomplete: {}",
                    rollback_errors.join("; ")
                );
            }
            return Err(rebuild_error.context("rebuild failed; original database restored"));
        }

        for backup in &backup_paths {
            if backup.exists() {
                tokio::fs::remove_file(backup).await.with_context(|| {
                    format!(
                        "rebuild succeeded but failed to remove {}",
                        backup.display()
                    )
                })?;
            }
        }
        Ok(())
    }
    fn has_valid_store(&self) -> bool {
        self.workspace.join(".beads").is_dir()
    }
}

fn bf_update_batch_args(
    id: &BeadId,
    status: Option<&str>,
    assignee: Option<&str>,
) -> Result<Vec<String>> {
    let mut operation = serde_json::Map::new();
    operation.insert("op".to_string(), serde_json::json!("update"));
    operation.insert("id".to_string(), serde_json::json!(id.as_ref()));
    if let Some(status) = status {
        operation.insert("status".to_string(), serde_json::json!(status));
    }
    if let Some(assignee) = assignee {
        operation.insert("assignee".to_string(), serde_json::json!(assignee));
    }
    let payload = serde_json::to_string(&vec![serde_json::Value::Object(operation)])?;
    Ok(vec!["batch".to_string(), "--json".to_string(), payload])
}

impl CliBeadStore {
    /// Materialize a mitosis graph through bead-rs's R033 manifest contract.
    ///
    /// The create operations precede the dependency operations, but all of
    /// them execute inside one backend transaction. Local references keep
    /// the real child IDs out of the input while still making the result map
    /// deterministic and machine-readable.
    async fn split_bead_via_manifest(
        &self,
        parent_id: &BeadId,
        children: &[NewChild<'_>],
    ) -> Result<Vec<BeadId>> {
        let mut operations = Vec::with_capacity(children.len() * 2);
        for (index, child) in children.iter().enumerate() {
            let local_id = manifest_child_local_id(index);
            let unique_ref = manifest_child_unique_ref(parent_id, child, index);
            operations.push(serde_json::json!({
                "op": "create",
                "local_id": local_id,
                "title": child.title,
                "description": child.body,
                "labels": child.labels,
                "resource_keys": child.resource_keys,
                "unique_ref": unique_ref,
            }));
        }
        for index in 0..children.len() {
            operations.push(serde_json::json!({
                "op": "dep_add",
                "blocked": parent_id.as_ref(),
                "blocker": format!("${}", manifest_child_local_id(index)),
                "kind": "blocks",
            }));
        }
        let manifest = serde_json::json!({
            "manifest_version": 1,
            "operations": operations,
        });
        let mut input = tempfile::Builder::new()
            .prefix(".needle-mitosis-")
            .suffix(".json")
            .tempfile_in(&self.workspace)
            .with_context(|| {
                format!(
                    "failed to create an atomic split manifest in {}",
                    self.workspace.display()
                )
            })?;
        serde_json::to_writer(input.as_file_mut(), &manifest)
            .context("failed to serialize the atomic split manifest")?;
        input
            .as_file_mut()
            .write_all(b"\n")
            .context("failed to terminate the atomic split manifest")?;
        input
            .as_file()
            .sync_all()
            .context("failed to sync the atomic split manifest")?;
        let input_path = input
            .path()
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("atomic split manifest path is not valid UTF-8"))?
            .to_string();
        let stdout = self
            .run_operation("manifest", &HashMap::from([("input", input_path)]))
            .await
            .context("bead-rs atomic split manifest commit failed")?;
        parse_manifest_created_ids(&stdout, children.len())
    }

    async fn claim_via_batch(&self, id: &BeadId, actor: &str) -> Result<ClaimResult> {
        let shown = self.show(id).await?;
        if shown.status != BeadStatus::Open {
            return Ok(ClaimResult::NotClaimable {
                reason: format!("bead is {}, not open", shown.status),
            });
        }
        if let Some(claimed_by) = shown.assignee {
            return Ok(ClaimResult::RaceLost { claimed_by });
        }

        // bf 0.4.1 removed --assignee from `update`, but its transactional
        // batch update operation still accepts status and assignee together.
        self.run_bf_update_batch(id, Some("in_progress"), Some(actor))
            .await
            .with_context(|| format!("bf batch update {id} (claim) failed"))?;

        let claimed = self.show(id).await?;
        if claimed.assignee.as_deref() == Some(actor) {
            Ok(ClaimResult::Claimed(claimed))
        } else {
            Ok(ClaimResult::RaceLost {
                claimed_by: claimed.assignee.unwrap_or_else(|| "(unknown)".to_string()),
            })
        }
    }

    async fn run_bf_update_batch(
        &self,
        id: &BeadId,
        status: Option<&str>,
        assignee: Option<&str>,
    ) -> Result<()> {
        let args = bf_update_batch_args(id, status, assignee)?;
        self.run_argv("batch_update", &args, DEFAULT_TIMEOUT_SECS)
            .await?;
        Ok(())
    }

    /// Attempt public-CLI recovery, escalating from doctor repair to the
    /// backend-specific checkpoint rebuild path.
    pub async fn recover_db(&self) -> super::RecoveryOutcome {
        match self.doctor_repair().await {
            Ok(report) => super::RecoveryOutcome::Repaired(report),
            Err(repair_error) => match self.full_rebuild().await {
                Ok(()) => super::RecoveryOutcome::Rebuilt,
                Err(rebuild_error) => {
                    super::RecoveryOutcome::Failed(rebuild_error.context(format!(
                        "{} doctor repair failed before rebuild: {repair_error:#}",
                        self.backend.name
                    )))
                }
            },
        }
    }
}

fn manifest_child_local_id(index: usize) -> String {
    format!("needle_child_{index}")
}

fn manifest_child_unique_ref(parent_id: &BeadId, child: &NewChild<'_>, index: usize) -> String {
    let mut digest = Sha256::new();
    digest.update(parent_id.as_ref().as_bytes());
    digest.update([0]);
    digest.update(index.to_string().as_bytes());
    digest.update([0]);
    digest.update(child.title.as_bytes());
    digest.update([0]);
    digest.update(child.body.as_bytes());
    format!("needle-mitosis:{parent_id}-{:x}", digest.finalize())
}

fn parse_manifest_created_ids(output: &str, expected: usize) -> Result<Vec<BeadId>> {
    let report: serde_json::Value = serde_json::from_str(output.trim())
        .context("bead-rs manifest commit returned non-JSON output")?;
    if report
        .get("manifest_version")
        .and_then(|value| value.as_u64())
        != Some(1)
    {
        bail!("bead-rs manifest result omitted manifest_version=1");
    }
    if report.get("committed").and_then(|value| value.as_bool()) != Some(true) {
        bail!("bead-rs manifest result did not confirm committed=true");
    }
    let results = report
        .get("results")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("bead-rs manifest result omitted results"))?;
    let mut ids = Vec::with_capacity(expected);
    for result in results.iter().take(expected) {
        if result.get("op").and_then(|value| value.as_str()) != Some("create") {
            bail!("bead-rs manifest result did not return create entries first");
        }
        let id = result
            .get("issue_id")
            .and_then(|value| value.as_str())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("bead-rs manifest create result omitted issue_id"))?;
        ids.push(BeadId::from(id));
    }
    if ids.len() != expected {
        bail!(
            "bead-rs manifest committed {} child create results; expected {}",
            ids.len(),
            expected
        );
    }
    Ok(ids)
}

fn parse_batch_created_ids(output: &str) -> Vec<BeadId> {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("[op ")?;
            let (_, tail) = rest.split_once(']')?;
            let id = tail.trim().strip_prefix("ok:")?.trim();
            (!id.is_empty()).then(|| BeadId::from(id))
        })
        .collect()
}

fn parse_doctor_output(output: &str) -> RepairReport {
    let mut report = RepairReport::default();
    for line in output.lines() {
        if let Some(message) = line.strip_prefix("WARN ") {
            if !message.contains("sqlite3 not available") && !message.contains("recovery_artifacts")
            {
                report.warnings.push(message.to_string());
            }
        } else if let Some(message) = line.strip_prefix("FIXED ") {
            report.fixed.push(message.to_string());
        }
    }
    report
}

fn is_optional_placeholder(name: &str) -> bool {
    matches!(
        name,
        "model"
            | "harness"
            | "harness_version"
            | "limit"
            | "resolve_reason"
            | "evidence_ref"
            | "if_revision"
            | "fencing_token"
    )
}

/// Marker the bead-route router embeds in its own file header.
///
/// The router is installed as `~/.local/bin/bead` — first on PATH for workers
/// and agents on every fleet host — and forwards bead calls to a single
/// authority checkout. It recognizes router files (including copies of
/// itself) with this same marker and never executes them as backends.
///
/// Test helpers that run the bead CLI directly under an isolated HOME must
/// skip the facade too: the router resolves its real backend candidates under
/// `$HOME`, so under a test HOME none of them exist and every call fails with
/// `bead-route: no real bead binary found`.
pub const BEAD_ROUTE_ROUTER_MARKER: &str = "bead-route-router-marker";

/// True when `path` is the bead-route router facade rather than a real
/// bead-rs binary.
///
/// This mirrors the router's own file-recognition contract: the first 4096
/// bytes of the file begin with a `#!` shebang and contain
/// [`BEAD_ROUTE_ROUTER_MARKER`]. A file that cannot be read is reported as
/// not-a-router, so the caller's own spawn diagnostics stay authoritative.
pub fn is_bead_route_router(path: &Path) -> bool {
    use std::io::Read;

    let Ok(mut handle) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 4096];
    let Ok(read) = handle.read(&mut head) else {
        return false;
    };
    let head = &head[..read];
    head.starts_with(b"#!")
        && head
            .windows(BEAD_ROUTE_ROUTER_MARKER.len())
            .any(|window| window == BEAD_ROUTE_ROUTER_MARKER.as_bytes())
}

/// First candidate that exists as a file and is not the bead-route router.
///
/// [`is_bead_route_router`] only recognizes the router facade itself; a
/// different wrapper script (a queue fence, a pinning shim) still counts as
/// usable here because it runs under the caller's real environment. The
/// explicit `BEAD_RS_BIN` override is deliberately not routed through this
/// helper — an operator-set path is honored verbatim.
pub fn first_native_bead_binary<I>(candidates: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = PathBuf>,
{
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file() && !is_bead_route_router(candidate))
}

/// Discover a native bead-rs binary the way the store and gate test helpers
/// do: every `bead` on PATH in PATH order, then `$HOME/.cargo/bin/bead` as
/// the fallback for hosts that do not keep the cargo bin dir on PATH.
///
/// Returns `None` when only the router facade (see
/// [`is_bead_route_router`]) or nothing at all is found; callers decide
/// whether that is fatal or skippable.
pub fn discover_native_bead_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(found) = which::which_all("bead") {
        candidates.extend(found);
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".cargo/bin/bead"));
    }
    first_native_bead_binary(candidates)
}

#[cfg(test)]
mod bead_route_router_detection_tests {
    use super::{first_native_bead_binary, is_bead_route_router, BEAD_ROUTE_ROUTER_MARKER};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn fixture_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("router-detection fixture tempdir")
    }

    fn write_file(dir: &tempfile::TempDir, name: &str, body: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, body).expect("write router-detection fixture");
        path
    }

    fn router_body() -> Vec<u8> {
        let mut body = b"#!/usr/bin/env -S python3 -I\n".to_vec();
        body.extend_from_slice(
            format!(
                "# {BEAD_ROUTE_ROUTER_MARKER}: this file is the bead-route router, never a real bead binary.\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(
            b"\"\"\"bead-route: one authoritative live bead store per shared repo.\"\"\"\n",
        );
        body
    }

    #[test]
    fn router_facade_with_marker_and_shebang_is_detected() {
        let dir = fixture_dir();
        let path = write_file(&dir, "bead", &router_body());
        assert!(is_bead_route_router(&path));
    }

    #[test]
    fn marker_without_a_shebang_is_not_a_router() {
        let dir = fixture_dir();
        let path = write_file(
            &dir,
            "no-shebang",
            format!("# {BEAD_ROUTE_ROUTER_MARKER}: marker alone is not enough\n").as_bytes(),
        );
        assert!(!is_bead_route_router(&path));
    }

    #[test]
    fn shebang_without_the_marker_is_a_real_binary() {
        let dir = fixture_dir();
        let path = write_file(
            &dir,
            "wrapper",
            b"#!/bin/sh\nexec /usr/local/bin/bead-rs \"$@\"\n",
        );
        assert!(!is_bead_route_router(&path));
    }

    #[test]
    fn elf_header_without_the_marker_is_a_real_binary() {
        let dir = fixture_dir();
        let path = write_file(&dir, "bead-rs", b"\x7fELF\x02\x01\x01\x00truncated");
        assert!(!is_bead_route_router(&path));
    }

    #[test]
    fn marker_beyond_the_4096_byte_header_window_is_not_detected() {
        let dir = fixture_dir();
        let mut body = vec![0u8; 4096];
        body[0] = b'#';
        body[1] = b'!';
        body.extend_from_slice(BEAD_ROUTE_ROUTER_MARKER.as_bytes());
        let path = write_file(&dir, "late-marker", &body);
        assert!(!is_bead_route_router(&path));
    }

    #[test]
    fn unreadable_and_missing_paths_are_not_routers() {
        let dir = fixture_dir();
        let missing = dir.path().join("does-not-exist");
        assert!(!is_bead_route_router(&missing));
        // Reading a directory fails, so it cannot carry the router header.
        assert!(!is_bead_route_router(dir.path()));
    }

    #[test]
    fn first_native_bead_binary_skips_a_router_facade_for_a_later_candidate() {
        let dir = fixture_dir();
        let router = write_file(&dir, "bead", &router_body());
        let real = write_file(&dir, "cargo-bead", b"#!/bin/sh\nexec real \"$@\"\n");
        let picked = first_native_bead_binary([router.clone(), real.clone()])
            .expect("a non-router candidate is picked");
        assert_eq!(picked, real);
    }

    #[test]
    fn first_native_bead_binary_skips_candidates_that_are_not_files() {
        let dir = fixture_dir();
        let missing = dir.path().join("missing");
        let real = write_file(&dir, "bead", b"#!/bin/sh\nexec real \"$@\"\n");
        let picked =
            first_native_bead_binary([missing, real.clone()]).expect("file candidate is picked");
        assert_eq!(picked, real);
    }

    #[test]
    fn first_native_bead_binary_returns_none_without_usable_candidates() {
        let dir = fixture_dir();
        let router = write_file(&dir, "bead", &router_body());
        let only_router_dir = dir.path().join("only-router");
        fs::create_dir(&only_router_dir).expect("create directory candidate");
        assert!(first_native_bead_binary([router, only_router_dir]).is_none());
        assert!(first_native_bead_binary(Vec::<PathBuf>::new()).is_none());
    }
}

#[cfg(test)]
mod process_runner_tests {
    use super::{super::builtin_bead_backends, CliBeadStore, EXPLICIT_QUERY_LIMIT};
    use crate::bead_store::{BeadStore as _, ClaimMutationResult, Filters, RecoveryReleaseOutcome};
    use crate::claim::{ClaimCapabilities, ClaimHandle};
    use crate::process_runner::{FakeProcessRunner, ProcessOutput, ProcessRequest, ProcessRunner};
    use crate::types::{BeadId, BeadStatus, ClaimStatus};
    use anyhow::Result;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    async fn blocked_query_reads_bead_rs_manual_overlay() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        runner.push_output(ProcessOutput::success(
            b"[{\"id\":\"nd-1\",\"status\":\"in_progress\",\"manual_blocked\":true,\"assignee\":\"worker-a\"}]"
                .to_vec(),
        ));
        runner.push_output(ProcessOutput::success(
            b"[{\"id\":\"nd-1\",\"status\":\"open\",\"manual_blocked\":true,\"assignee\":null}]"
                .to_vec(),
        ));
        runner.push_output(ProcessOutput::success(
            b"[{\"id\":\"nd-1\",\"status\":\"open\",\"manual_blocked\":false,\"assignee\":null}]"
                .to_vec(),
        ));
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner);
        let id = BeadId::from("nd-1");
        assert!(store.is_blocked(&id).await.unwrap());
        assert!(store.is_blocked(&id).await.unwrap());
        assert!(!store.is_blocked(&id).await.unwrap());
    }

    #[tokio::test]
    async fn close_reason_reads_the_bead_rs_query_projection() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        runner.push_output(ProcessOutput::success(
            br#"[{"id":"nd-1","status":"closed","close_reason":"done\n```verified:\ncargo test --lib exit=0\n```"}]"#
                .to_vec(),
        ));
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone());

        assert!(
            store.exposes_close_reason(),
            "bead-rs exposes close reasons through its query projection"
        );
        let reason = store
            .close_reason(&BeadId::from("nd-1"))
            .await
            .unwrap()
            .expect("the closed bead carries a close reason");
        assert!(reason.contains("verified:"), "got: {reason}");

        let requests = runner.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].arguments()[0], "query");
        assert!(
            requests[0]
                .arguments()
                .iter()
                .any(|arg| arg == "--output-json"),
            "the query must ask for machine-readable output"
        );
    }

    #[tokio::test]
    async fn close_reason_absent_from_projection_reads_as_none() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends().into_iter().next().unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        runner.push_output(ProcessOutput::success(
            b"[{\"id\":\"nd-2\",\"status\":\"closed\"}]".to_vec(),
        ));
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner);

        let reason = store.close_reason(&BeadId::from("nd-2")).await.unwrap();
        assert_eq!(reason, None, "a bead closed without a reason reads as None");
    }

    #[tokio::test]
    async fn process_runner_fake_drives_bead_adapter_and_passes_explicit_ready_limit() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        runner.push_output(ProcessOutput::success(b"[]\n".to_vec()));
        let store = CliBeadStore::new(
            backend,
            binary.clone(),
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone());

        let output = store
            .run_argv_unchecked("ready", &["list".to_string(), "--json".to_string()], 30)
            .await
            .unwrap();

        assert_eq!(output, "[]\n");
        let requests = runner.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].program(), binary);
        assert_eq!(requests[0].arguments(), ["list", "--json"]);
        assert_eq!(requests[0].working_directory(), Some(directory.path()));

        runner.push_output(ProcessOutput::success(
            concat!(
                r#"{"id":"urgent-1","title":"urgent","priority":0,"status":"open","created_at":"2026-08-12T00:00:00Z"}"#,
                "\n",
                r#"{"id":"urgent-2","title":"urgent","priority":0,"status":"open","created_at":"2026-08-12T00:00:00Z"}"#,
                "\n",
                r#"{"id":"urgent-3","title":"urgent","priority":0,"status":"open","created_at":"2026-08-12T00:00:00Z"}"#,
                "\n",
                r#"{"id":"low-priority-tail","title":"low priority","priority":4,"status":"open","created_at":"2026-08-12T00:00:00Z"}"#,
                "\n"
            )
            .as_bytes()
            .to_vec(),
        ));

        let ready = store.ready(&Filters::default()).await.unwrap();
        assert!(
            ready
                .iter()
                .any(|bead| bead.id.as_ref() == "low-priority-tail"),
            "a busy ready store must not hide the low-priority tail"
        );

        let requests = runner.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].arguments(),
            ["list", "--ready", "--json", "--limit", EXPLICIT_QUERY_LIMIT]
        );
        // Direct engine calls also receive the safe positive ceiling, even
        // when callers omit it or pass the legacy zero value.
        runner.push_output(ProcessOutput::success(b"[]\n".to_vec()));
        runner.push_output(ProcessOutput::success(b"[]\n".to_vec()));
        store.run_operation("ready", &HashMap::new()).await.unwrap();
        store
            .run_operation("list_all", &HashMap::from([("limit", "0".to_string())]))
            .await
            .unwrap();

        let requests = runner.requests();
        assert_eq!(requests.len(), 4);
        for request in requests.iter().skip(2) {
            let arguments = request.arguments();
            let limit_index = arguments
                .iter()
                .position(|argument| argument == "--limit")
                .expect("query must carry an explicit --limit");
            assert_eq!(arguments[limit_index + 1], EXPLICIT_QUERY_LIMIT);
        }
    }

    /// The priority-sorted inventory a busy store answers with: the low
    /// tail sorts last, exactly where a small backend default cuts it off.
    const PRIORITY_SORTED_INVENTORY: &str = concat!(
        r#"{"id":"p0-urgent","title":"urgent","priority":0,"status":"open","created_at":"2026-08-12T00:00:00Z"}"#,
        "\n",
        r#"{"id":"p2-middle","title":"middle","priority":2,"status":"open","created_at":"2026-08-12T00:00:00Z"}"#,
        "\n",
        r#"{"id":"low-priority-tail","title":"low priority","priority":4,"status":"open","created_at":"2026-08-12T00:00:00Z"}"#,
        "\n"
    );

    /// A stand-in for the defective backends ADR-001 records: asked without
    /// an explicit limit it answers with its own small default and truncates
    /// the priority-sorted list; an explicit limit is honored as given.
    /// Unlike [`FakeProcessRunner`] it varies the response by the request, so
    /// a discovery that succeeds here succeeds *because* the store passed
    /// the ceiling.
    struct DefaultLimitTruncatingRunner {
        backend_default: usize,
        requests: Mutex<Vec<Vec<OsString>>>,
    }

    impl DefaultLimitTruncatingRunner {
        fn new(backend_default: usize) -> Arc<Self> {
            Arc::new(Self {
                backend_default,
                requests: Mutex::new(Vec::new()),
            })
        }

        fn request_arguments(&self, index: usize) -> Vec<OsString> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())[index]
                .clone()
        }
    }

    #[async_trait]
    impl ProcessRunner for DefaultLimitTruncatingRunner {
        async fn output(
            &self,
            request: ProcessRequest,
            _timeout: Duration,
        ) -> Result<ProcessOutput> {
            let arguments: Vec<OsString> = request.arguments().to_vec();
            let explicit_limit = arguments
                .iter()
                .position(|argument| argument == "--limit")
                .and_then(|index| arguments.get(index + 1))
                .and_then(|value| value.to_str())
                .and_then(|value| value.parse::<usize>().ok());
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(arguments);

            let lines: Vec<&str> = PRIORITY_SORTED_INVENTORY.lines().collect();
            let visible = explicit_limit
                .unwrap_or(self.backend_default)
                .min(lines.len());
            let answer = format!("{}\n", lines[..visible].join("\n"));
            Ok(ProcessOutput::success(answer.into_bytes()))
        }
    }

    /// ADR-001 axis 3, discoverability half: with a backend whose own default
    /// truncates the priority-sorted list, `ready()` still surfaces the
    /// low-priority tail — and only because the store put the explicit
    /// positive ceiling on the wire. The truncated control proves the runner
    /// really behaves like the defective backend, so the discovery above is
    /// attributable to the explicit limit rather than an unconditionally
    /// generous fixture.
    #[tokio::test]
    async fn ready_discovers_low_priority_tail_through_the_explicit_limit() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = DefaultLimitTruncatingRunner::new(2);
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone());

        // Control: the unbounded invocation shape from the 2026-07-11 incident
        // truncates at the backend default and hides the tail.
        let truncated = store
            .run_argv_unchecked(
                "ready",
                &[
                    "list".to_string(),
                    "--ready".to_string(),
                    "--json".to_string(),
                ],
                30,
            )
            .await
            .unwrap();
        assert!(
            !truncated.contains("low-priority-tail"),
            "control: the backend default must truncate the tail, got: {truncated}"
        );

        let ready = store.ready(&Filters::default()).await.unwrap();
        assert!(
            ready
                .iter()
                .any(|bead| bead.id.as_ref() == "low-priority-tail"),
            "the low-priority tail must stay discoverable through the store's explicit limit"
        );

        let wire_arguments = runner.request_arguments(1);
        assert_eq!(
            wire_arguments,
            ["list", "--ready", "--json", "--limit", EXPLICIT_QUERY_LIMIT]
        );
    }

    /// Explore's frontier and starvation checks use all four inventory
    /// operations. Keep the guarantee at the CLI boundary so a new caller
    /// cannot accidentally reintroduce the backend's truncating default (or
    /// the historical `--limit 0` empty-result behavior).
    #[tokio::test]
    async fn every_inventory_operation_forces_a_positive_limit_on_the_wire() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone());

        for operation in ["ready", "list_all", "list_in_progress", "manual_blocked"] {
            runner.push_output(ProcessOutput::success(b"[]\n".to_vec()));
            store
                .run_operation(operation, &HashMap::from([("limit", "0".to_string())]))
                .await
                .unwrap();
        }

        let requests = runner.requests();
        assert_eq!(requests.len(), 4);
        for request in requests {
            let arguments = request.arguments();
            let limit_index = arguments
                .iter()
                .position(|argument| argument == "--limit")
                .expect("every inventory operation must carry --limit");
            let limit = arguments
                .get(limit_index + 1)
                .and_then(|value| value.to_str())
                .and_then(|value| value.parse::<u64>().ok())
                .expect("inventory --limit must be a numeric value");
            assert!(limit > 0, "inventory --limit must be nonzero");
            assert_eq!(limit.to_string(), EXPLICIT_QUERY_LIMIT);
        }
        blocked_query_reads_bead_rs_manual_overlay().await;
    }

    #[tokio::test]
    async fn claimed_and_recovery_operations_use_only_their_own_fencing_tokens() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        runner.push_output(ProcessOutput::success(Vec::new()));
        runner.push_output(ProcessOutput::failure(
            Some(4),
            b"claim epoch changed".to_vec(),
        ));
        runner.push_output(ProcessOutput::success(Vec::new()));
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone());
        store
            .claim_tokens
            .lock()
            .unwrap()
            .insert("needle-fenced".to_string(), "7".to_string());
        store
            .claim_tokens
            .lock()
            .unwrap()
            .insert("needle-raced".to_string(), "99".to_string());

        // Claimant-owned mutations receive only the token this store acquired.
        let values = std::collections::HashMap::from([
            ("id", "needle-fenced".to_string()),
            ("reason", "verified".to_string()),
        ]);
        let values = store.values_with_claim_token(&values);
        assert_eq!(
            store.render_operation("close", &values).unwrap(),
            [
                "close",
                "needle-fenced",
                "--reason",
                "verified",
                "--fencing-token",
                "7",
            ]
        );

        // Recovery receives the exact guards observed by the recovery caller.
        let observed = ClaimStatus {
            status: BeadStatus::InProgress,
            assignee: Some("dead-worker".to_string()),
            revision: Some(42),
            claim_epoch: Some(7),
        };
        let outcome = store
            .release_recovery(&BeadId::from("needle-abandoned"), &observed)
            .await
            .unwrap();
        assert_eq!(outcome, RecoveryReleaseOutcome::Released);

        // A racing owner is reported as a conflict without a retry or token
        // adoption, even if this store happens to cache a different token.
        let raced = ClaimStatus {
            status: BeadStatus::InProgress,
            assignee: Some("old-worker".to_string()),
            revision: Some(12),
            claim_epoch: Some(7),
        };
        let outcome = store
            .release_recovery(&BeadId::from("needle-raced"), &raced)
            .await
            .unwrap();
        assert_eq!(outcome, RecoveryReleaseOutcome::Conflict);

        let requests = runner.requests();
        assert_eq!(requests.len(), 2, "a conflict must not be retried");
        assert_eq!(
            requests[0].arguments(),
            [
                "release",
                "needle-abandoned",
                "--if-revision",
                "42",
                "--fencing-token",
                "7"
            ]
        );
        assert_eq!(
            requests[1].arguments(),
            [
                "release",
                "needle-raced",
                "--if-revision",
                "12",
                "--fencing-token",
                "7"
            ],
            "recovery must use its observed token, not the owner-token cache"
        );

        let unfenced = ClaimStatus {
            status: BeadStatus::InProgress,
            assignee: Some("dead-worker".to_string()),
            revision: Some(42),
            claim_epoch: None,
        };
        let outcome = store
            .release_recovery(&BeadId::from("needle-unfenced"), &unfenced)
            .await
            .unwrap();
        assert_eq!(outcome, RecoveryReleaseOutcome::Released);
        let requests = runner.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].arguments(),
            ["release", "needle-unfenced", "--if-revision", "42"],
            "legacy recovery uses its observed revision without adopting a token"
        );
    }

    #[tokio::test]
    async fn stale_claim_handle_guards_every_claimant_mutation_without_retry() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        for _ in 0..5 {
            runner.push_output(ProcessOutput::failure(
                Some(4),
                b"claim ownership conflict".to_vec(),
            ));
        }
        let capabilities = ClaimCapabilities {
            fenced_claim: true,
            renewable_lease: true,
            guarded_mutations: true,
            credential_stdin: true,
        };
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone())
        .with_claim_capabilities(capabilities.clone());
        let handle = ClaimHandle::fenced(
            BeadId::from("needle-stale-owner"),
            "workspace-sha256".to_string(),
            "worker-a".to_string(),
            Some(11),
            Some(3),
            "stale-opaque-credential".to_string(),
            chrono::Utc::now() + chrono::Duration::seconds(60),
            capabilities,
        );

        assert_eq!(
            store.release_claim(&handle).await.unwrap(),
            ClaimMutationResult::LostOwnership
        );
        assert_eq!(
            store.close_claim(&handle, "done").await.unwrap(),
            ClaimMutationResult::LostOwnership
        );
        assert_eq!(
            store
                .update_claim(&handle, &serde_json::json!({"status":"open"}))
                .await
                .unwrap(),
            ClaimMutationResult::LostOwnership
        );
        let (mutation, receipt) = store
            .resolve_attempt_claim(
                &handle,
                &super::super::AttemptResolution {
                    bead_id: handle.bead_id.clone(),
                    attempt_id: "0192-attempt".to_string(),
                    outcome: "work_failure".to_string(),
                    actor: handle.assignee.clone(),
                    reason: None,
                    evidence_ref: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(mutation, ClaimMutationResult::LostOwnership);
        assert!(receipt.is_none());
        assert_eq!(
            store
                .resource_lock_claim(&handle, "resource-key", true)
                .await
                .unwrap(),
            ClaimMutationResult::LostOwnership
        );

        let requests = runner.requests();
        assert_eq!(requests.len(), 5, "a rejected stale token is never retried");
        for request in requests {
            assert!(request
                .arguments()
                .iter()
                .all(|argument| { argument.to_string_lossy() != "stale-opaque-credential" }));
            assert_eq!(
                request.standard_input(),
                Some(b"stale-opaque-credential\n".as_slice())
            );
        }
        advertised_atomic_resolve_uses_action_and_stdin_fence().await;
    }

    async fn advertised_atomic_resolve_uses_action_and_stdin_fence() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fixture-cli");
        std::fs::write(&binary, "fixture").unwrap();
        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(FakeProcessRunner::new());
        runner.push_output(ProcessOutput::success(
            r#"{"receipt_id":"receipt-1","resulting_state":"closed","is_replay":false}"#
                .as_bytes()
                .to_vec(),
        ));
        let capabilities = ClaimCapabilities {
            fenced_claim: true,
            renewable_lease: true,
            guarded_mutations: true,
            credential_stdin: true,
        };
        let store = CliBeadStore::new(
            backend,
            binary,
            directory.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone())
        .with_claim_capabilities(capabilities.clone())
        .with_attempt_outcome_support(true)
        .with_atomic_resolution_support(true);
        let handle = ClaimHandle::fenced(
            BeadId::from("needle-atomic"),
            "workspace-sha256".to_string(),
            "worker-a".to_string(),
            Some(11),
            Some(3),
            "opaque-secret".to_string(),
            chrono::Utc::now() + chrono::Duration::seconds(60),
            capabilities,
        );
        let resolution = super::super::AttemptResolution {
            bead_id: handle.bead_id.clone(),
            attempt_id: "attempt-1".to_string(),
            outcome: "verified_success".to_string(),
            actor: "worker-a".to_string(),
            reason: Some("verified".to_string()),
            evidence_ref: Some("commit:abc".to_string()),
        };
        let (mutation, receipt) = store
            .resolve_lifecycle_claim(&handle, &resolution, super::super::ResolutionAction::Close)
            .await
            .unwrap();
        assert_eq!(mutation, ClaimMutationResult::Applied);
        assert_eq!(receipt.unwrap().resulting_state.as_deref(), Some("closed"));
        let requests = runner.requests();
        assert_eq!(requests.len(), 1);
        let args = requests[0].arguments();
        assert!(args.windows(2).any(|pair| pair == ["--action", "close"]));
        assert!(args.windows(2).any(|pair| pair == ["--if-revision", "11"]));
        assert!(args
            .iter()
            .all(|argument| argument.to_string_lossy() != "opaque-secret"));
        assert_eq!(
            requests[0].standard_input(),
            Some(b"opaque-secret\n".as_slice())
        );
    }
}

fn placeholders(template: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut remainder = template;
    while let Some(open) = remainder.find('{') {
        let after_open = &remainder[open + 1..];
        let close = after_open
            .find('}')
            .ok_or_else(|| anyhow::anyhow!("malformed placeholder in {template:?}"))?;
        names.push(after_open[..close].to_string());
        remainder = &after_open[close + 1..];
    }
    if remainder.contains('}') {
        bail!("malformed placeholder in {template:?}");
    }
    Ok(names)
}

fn parse_beads(shape: ParseShape, output: &str) -> Result<Vec<Bead>> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    match shape {
        ParseShape::JsonArray => serde_json::from_str(output).context("invalid JSON array"),
        ParseShape::JsonObject => {
            if let Ok(bead) = serde_json::from_str::<Bead>(output) {
                return Ok(vec![bead]);
            }
            let beads: Vec<Bead> = serde_json::from_str(output).context("invalid JSON object")?;
            if beads.len() != 1 {
                bail!("expected one JSON object, found {}", beads.len());
            }
            Ok(beads)
        }
        ParseShape::JsonLines => {
            // bead-rs emits a JSON array (`[]`) for an empty result set but
            // newline-delimited objects otherwise. Accept both shapes: treating
            // `[]` as a parse error made Explore skip the whole workspace and
            // Pluck fail its ready query instead of reading "no beads".
            let mut beads = Vec::new();
            for line in output.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if line.starts_with('[') {
                    let batch: Vec<Bead> =
                        serde_json::from_str(line).context("invalid JSON array line")?;
                    beads.extend(batch);
                    continue;
                }
                beads.push(serde_json::from_str(line).context("invalid JSON line")?);
            }
            Ok(beads)
        }
        ParseShape::BareId | ParseShape::None => {
            bail!("parse shape {shape:?} cannot produce bead records")
        }
    }
}

#[derive(Deserialize)]
struct BeadWithClaimHistory {
    #[serde(flatten)]
    bead: Bead,
    #[serde(default, deserialize_with = "count_claim_events")]
    events: Option<u32>,
}

#[derive(Deserialize)]
struct EventTypeOnly {
    #[serde(rename = "type", alias = "event_type", default)]
    event_type: Option<String>,
}

fn count_claim_events<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ClaimEventVisitor;

    impl<'de> Visitor<'de> for ClaimEventVisitor {
        type Value = Option<u32>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an array of bead events")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut count = 0u32;
            while let Some(event) = sequence.next_element::<EventTypeOnly>()? {
                if matches!(
                    event.event_type.as_deref(),
                    Some("claimed") | Some("assignee_changed") | Some("claim")
                ) {
                    count = count.saturating_add(1);
                }
            }
            Ok(Some(count))
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(0))
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(0))
        }
    }

    deserializer.deserialize_any(ClaimEventVisitor)
}

fn parse_beads_with_claim_history(
    shape: ParseShape,
    output: &str,
) -> Result<Vec<(Bead, Option<u32>)>> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }

    let records = match shape {
        ParseShape::JsonArray => serde_json::from_str::<Vec<BeadWithClaimHistory>>(output)?,
        ParseShape::JsonObject => {
            if let Ok(record) = serde_json::from_str::<BeadWithClaimHistory>(output) {
                vec![record]
            } else {
                serde_json::from_str::<Vec<BeadWithClaimHistory>>(output)?
            }
        }
        ParseShape::JsonLines => {
            // Same dual shape as `parse_beads`: bead-rs emits `[]` when the
            // result set is empty and newline-delimited objects otherwise.
            let mut records = Vec::new();
            for line in output.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if line.starts_with('[') {
                    records.extend(serde_json::from_str::<Vec<BeadWithClaimHistory>>(line)?);
                    continue;
                }
                records.push(serde_json::from_str::<BeadWithClaimHistory>(line)?);
            }
            records
        }
        ParseShape::BareId | ParseShape::None => {
            bail!("parse shape {shape:?} cannot produce bead records")
        }
    };

    Ok(records
        .into_iter()
        .map(|record| (record.bead, record.events))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{
        parse_beads, parse_beads_with_claim_history, parse_fenced_claim_response, CliBeadStore,
        ParseShape, EXPLICIT_QUERY_LIMIT,
    };
    use std::collections::HashMap;

    #[test]
    fn claim_history_parser_counts_only_claim_mutations() {
        let json = r#"[
            {
                "id": "bf-test",
                "title": "history",
                "priority": 1,
                "status": "open",
                "created_at": "2026-08-13T00:00:00Z",
                "events": [
                    {"type": "created"},
                    {"type": "claimed"},
                    {"type": "assignee_changed"},
                    {"type": "commented"},
                    {"type": "claim"}
                ]
            }
        ]"#;

        let parsed = parse_beads_with_claim_history(ParseShape::JsonArray, json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0.id.as_ref(), "bf-test");
        assert_eq!(parsed[0].1, Some(3));
    }

    #[test]
    fn claim_history_parser_defaults_when_events_are_omitted() {
        let json = r#"{
            "id": "bf-test",
            "title": "history",
            "priority": 1,
            "status": "open",
            "created_at": "2026-08-13T00:00:00Z"
        }"#;

        let parsed = parse_beads_with_claim_history(ParseShape::JsonObject, json).unwrap();
        assert_eq!(parsed[0].1, None);
    }

    #[test]
    fn json_lines_parser_reads_empty_array_as_no_beads() {
        // bead-rs prints `[]` (a JSON array) when a query matches nothing, but
        // newline-delimited objects when it matches something. Treating `[]` as
        // a parse error made Explore skip the workspace and Pluck fail outright.
        let parsed = parse_beads(ParseShape::JsonLines, "[]").unwrap();
        assert!(parsed.is_empty());

        let parsed = parse_beads(ParseShape::JsonLines, "  []  \n").unwrap();
        assert!(parsed.is_empty());
    }

    #[test]
    fn json_lines_parser_still_reads_newline_delimited_objects() {
        let json = concat!(
            r#"{"id":"bf-one","title":"first","priority":1,"status":"open","created_at":"2026-08-13T00:00:00Z"}"#,
            "\n",
            r#"{"id":"bf-two","title":"second","priority":2,"status":"open","created_at":"2026-08-13T00:00:00Z"}"#,
            "\n"
        );

        let parsed = parse_beads(ParseShape::JsonLines, json).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id.as_ref(), "bf-one");
        assert_eq!(parsed[1].id.as_ref(), "bf-two");
    }

    #[test]
    fn json_lines_parser_reads_populated_array_line() {
        let json = r#"[{"id":"bf-one","title":"first","priority":1,"status":"open","created_at":"2026-08-13T00:00:00Z"}]"#;

        let parsed = parse_beads(ParseShape::JsonLines, json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id.as_ref(), "bf-one");
    }

    #[test]
    fn claim_history_parser_reads_empty_array_as_no_beads() {
        let parsed = parse_beads_with_claim_history(ParseShape::JsonLines, "[]").unwrap();
        assert!(parsed.is_empty());
    }

    /// The pre-ADR-022 quarantine marking — bare `deferred` beside a lapsed
    /// `quarantine-until` window — must not exclude at the store boundary,
    /// or a workspace no worker calls home starves behind one failed attempt
    /// forever (needle-28efee3b). A live window and an operator `deferred`
    /// still exclude.

    #[test]
    fn cli_store_ready_limit_is_rendered_as_flag_and_value() {
        use crate::bead_store::backend::builtin_bead_backends;

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        // Test with bead-rs
        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();

        let values = HashMap::from([("limit", EXPLICIT_QUERY_LIMIT.to_string())]);
        assert_eq!(
            store.render_operation("ready", &values).unwrap(),
            ["list", "--ready", "--json", "--limit", "999999"]
        );
    }

    // ─── Template rendering tests ────────────────────────────────────────────────

    #[test]
    fn render_operation_substitutes_single_placeholder() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();

        // Test single placeholder substitution
        let values = HashMap::from([("id", "bf-123".to_string())]);
        let result = store.render_operation("show", &values).unwrap();
        assert_eq!(result, vec!["show", "bf-123", "--json"]);

        // Structured data ops render the bead-rs 0.2.6 CLI shape (`--id`,
        // `--namespace`, `--schema-ref`, `--value`), not the retired `--key`.
        let values = HashMap::from([
            ("id", "needle-1".to_string()),
            ("key", "needle-attempts".to_string()),
            (
                "schema_ref",
                "urn:needle:schema:attempt-history:v1".to_string(),
            ),
            ("value", r#"{"attempts":[]}"#.to_string()),
        ]);
        let result = store.render_operation("data_set", &values).unwrap();
        assert_eq!(
            result,
            vec![
                "data",
                "set",
                "--id",
                "needle-1",
                "--namespace",
                "needle-attempts",
                "--schema-ref",
                "urn:needle:schema:attempt-history:v1",
                "--value",
                r#"{"attempts":[]}"#,
            ]
        );
        let values = HashMap::from([
            ("id", "needle-1".to_string()),
            ("key", "needle-attempts".to_string()),
        ]);
        let result = store.render_operation("data_get", &values).unwrap();
        assert_eq!(
            result,
            vec![
                "data",
                "get",
                "--id",
                "needle-1",
                "--namespace",
                "needle-attempts",
                "--json"
            ]
        );

        // `resolve` renders attempt-outcome-v1 with `--action none`; the
        // store carries no model/harness here and no reason or evidence was
        // given, so each optional flag disappears with its value.
        let values = HashMap::from([
            ("id", "needle-1".to_string()),
            ("attempt_id", "0192-attempt".to_string()),
            ("outcome", "work_failure".to_string()),
            ("resolve_action", "none".to_string()),
            ("actor", "needle-alpha".to_string()),
            ("resolve_reason", String::new()),
            ("evidence_ref", String::new()),
        ]);
        let result = store.render_operation("resolve", &values).unwrap();
        assert_eq!(
            result,
            vec![
                "resolve",
                "needle-1",
                "--attempt-id",
                "0192-attempt",
                "--outcome",
                "work_failure",
                "--action",
                "none",
                "--actor",
                "needle-alpha",
                "--format",
                "json"
            ]
        );
        let values = HashMap::from([
            ("id", "needle-1".to_string()),
            ("attempt_id", "0192-attempt".to_string()),
            ("outcome", "verified_success".to_string()),
            ("resolve_action", "none".to_string()),
            ("actor", "needle-alpha".to_string()),
            ("resolve_reason", String::new()),
            ("evidence_ref", "commit:abc123".to_string()),
        ]);
        let result = store.render_operation("resolve", &values).unwrap();
        assert!(result
            .windows(2)
            .any(|w| w == ["--evidence-ref", "commit:abc123"]));
        assert!(!result.contains(&"--reason".to_string()));
    }

    #[test]
    fn render_operation_substitutes_multiple_placeholders() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();

        // Test multiple placeholders in one argument
        let values = HashMap::from([
            ("blocked", "bf-parent".to_string()),
            ("blocker", "bf-child".to_string()),
        ]);
        let result = store.render_operation("dep_add", &values).unwrap();
        assert_eq!(
            result,
            vec!["dep", "add", "bf-parent", "bf-child", "--kind", "blocks"]
        );
    }

    #[test]
    fn render_operation_omits_optional_placeholder_when_empty() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();

        // Test that optional {limit} is omitted when not provided
        let values = HashMap::new();
        let result = store.render_operation("ready", &values).unwrap();
        // {limit} is optional and not provided, so --limit flag should be omitted entirely
        assert!(!result.contains(&"--limit".to_string()));
    }

    #[test]
    fn render_operation_errors_on_missing_required_placeholder() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();

        // Test that missing required placeholder errors
        let values = HashMap::new(); // Missing required {id}
        let result = store.render_operation("show", &values);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("requires placeholder"));
        assert!(err_msg.contains("{id}"));
    }

    #[test]
    fn render_operation_substitutes_implicit_values() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            Some("gpt-4".to_string()),
            Some("claude-code".to_string()),
            Some("1.0.0".to_string()),
        )
        .unwrap();

        // Test that implicit values are substituted when placeholders exist
        let values = HashMap::from([("actor", "worker-1".to_string())]);
        let result = store.render_operation("claim_auto", &values).unwrap();
        assert!(result.contains(&"worker-1".to_string()));
        // model/harness placeholders are not used in bead-rs claim_auto, so these should not appear
        assert!(!result.contains(&"gpt-4".to_string()));
        assert!(!result.contains(&"claude-code".to_string()));
    }

    #[test]
    fn render_operation_handles_special_characters_in_values() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();

        // Test special characters in placeholder values
        let title_with_special = "Fix: bug in 'feature' (urgent) #123";
        let body_with_special = "Description with \"quotes\" and \\backslashes\\";
        let values = HashMap::from([
            ("title", title_with_special.to_string()),
            ("body", body_with_special.to_string()),
            ("priority", "0".to_string()),
        ]);
        let result = store.render_operation("create", &values).unwrap();
        assert!(result.contains(&title_with_special.to_string()));
        assert!(result.contains(&body_with_special.to_string()));
        assert!(result
            .windows(2)
            .any(|arguments| arguments == ["--priority", "0"]));
    }

    #[test]
    fn render_operation_handles_empty_string_values() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            Some("gpt-4".to_string()),
            Some("claude-code".to_string()),
            Some("1.0.0".to_string()),
        )
        .unwrap();

        // Test empty string values for optional placeholders
        let values = HashMap::from([("actor", "worker-1".to_string()), ("limit", "".to_string())]);
        let result = store.render_operation("ready", &values).unwrap();
        // Empty limit should omit the --limit flag entirely
        assert!(!result.iter().any(|arg| arg == "--limit"));
        // But actor placeholder doesn't exist in ready operation
    }

    #[test]
    fn render_operation_preserves_static_arguments() {
        use crate::bead_store::backend::builtin_bead_backends;

        let bead_rs = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let fake_binary = temp_dir.path().join("fake-bead");
        std::fs::write(&fake_binary, "#!/bin/sh\necho bead 0.1.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_binary).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_binary, perms).unwrap();
        }

        let store = CliBeadStore::new(
            bead_rs,
            fake_binary,
            temp_dir.path().to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap();

        // Test that static arguments (no placeholders) are preserved
        let values = HashMap::from([("id", "bf-123".to_string())]);
        let result = store.render_operation("show", &values).unwrap();
        assert!(result.contains(&"--json".to_string()));
        assert!(result.contains(&"show".to_string()));
    }

    #[test]
    fn claim_status_parser_handles_bead_rs_response() {
        use crate::types::BeadStatus;

        // Test parsing a bead-rs response with revision
        let json = r#"{
            "id": "bead-test",
            "title": "Test Bead",
            "status": "open",
            "assignee": "worker-01",
            "revision": 42,
            "claim_epoch": 7,
            "created_at": "2026-08-28T00:00:00Z"
        }"#;

        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let status_str = value.get("status").and_then(|v| v.as_str()).unwrap();
        let status =
            serde_json::from_str::<BeadStatus>(&serde_json::to_string(status_str).unwrap())
                .unwrap();

        let assignee = value
            .get("assignee")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let revision = value.get("revision").and_then(|v| v.as_u64());
        let claim_epoch = value.get("claim_epoch").and_then(|v| v.as_u64());

        assert_eq!(status, BeadStatus::Open);
        assert_eq!(assignee, Some("worker-01".to_string()));
        assert_eq!(revision, Some(42));
        assert_eq!(claim_epoch, Some(7));
    }

    #[test]
    fn claim_status_parser_handles_unassigned_bead() {
        // Test parsing a bead with no assignee
        let json = r#"{
            "id": "bead-test",
            "title": "Test Bead",
            "status": "in_progress",
            "assignee": "",
            "revision": 15,
            "created_at": "2026-08-28T00:00:00Z"
        }"#;

        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let assignee = value
            .get("assignee")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        assert_eq!(assignee, None);
    }

    #[test]
    fn claim_status_parser_handles_missing_revision() {
        // Test that JSON responses without a revision field are handled correctly
        let json = r#"{
            "id": "test",
            "title": "Test Bead",
            "status": "open",
            "created_at": "2026-08-28T00:00:00Z"
        }"#;

        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let revision = value.get("revision").and_then(|v| v.as_u64());
        let claim_epoch = value.get("claim_epoch").and_then(|v| v.as_u64());

        assert_eq!(revision, None);
        assert_eq!(claim_epoch, None);
    }

    #[test]
    fn fenced_claim_parser_keeps_credential_in_the_ephemeral_handle() {
        let value = serde_json::json!({
            "bead_id": "needle-parser-test",
            "assignee": "worker-a",
            "revision": 12,
            "claim_epoch": 4,
            "lease": {
                "fencing_token": "opaque-test-credential",
                "expires_at": "2026-09-27T18:00:00Z"
            }
        });

        let parsed = parse_fenced_claim_response(&value).expect("parse fenced claim");
        assert_eq!(parsed.bead_id.as_ref(), "needle-parser-test");
        assert_eq!(parsed.assignee, "worker-a");
        assert_eq!(parsed.revision, 12);
        assert_eq!(parsed.claim_epoch, Some(4));
        assert_eq!(parsed.fencing_token, "opaque-test-credential");
        assert_eq!(
            parsed.lease_expires_at.to_rfc3339(),
            "2026-09-27T18:00:00+00:00"
        );
    }

    #[test]
    fn fenced_claim_parser_rejects_a_lease_without_its_claim_credential() {
        let value = serde_json::json!({
            "bead_id": "needle-parser-test",
            "assignee": "worker-a",
            "revision": 12,
            "lease": { "expires_at": "2026-09-27T18:00:00Z" }
        });

        let error = parse_fenced_claim_response(&value)
            .err()
            .expect("missing credential is rejected");
        assert!(format!("{error:#}").contains("fencing_token"));
    }
}

#[cfg(test)]
mod issue_patch_tests {
    use super::CliBeadStore;
    use crate::bead_store::{builtin_bead_backends, BeadStore, IssuePatch, IssuePatchStatus};
    use crate::process_runner::{ProcessOutput, ProcessRequest, ProcessRunner, TokioProcessRunner};
    use crate::types::BeadId;
    use anyhow::Result;
    use async_trait::async_trait;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct IsolatedHomeRunner {
        home: PathBuf,
        requests: Mutex<Vec<Vec<OsString>>>,
    }

    #[async_trait]
    impl ProcessRunner for IsolatedHomeRunner {
        async fn output(
            &self,
            request: ProcessRequest,
            timeout: Duration,
        ) -> Result<ProcessOutput> {
            self.requests
                .lock()
                .unwrap()
                .push(request.arguments().to_vec());
            TokioProcessRunner
                .output(request.env("HOME", &self.home), timeout)
                .await
        }
    }

    fn bead_binary() -> PathBuf {
        // Discovery must yield a real bead-rs binary, not the bead-route
        // router facade: this test runs the CLI with an isolated HOME, where
        // the router finds no backend. The explicit BEAD_RS_BIN override is
        // honored verbatim, exactly as before.
        std::env::var_os("BEAD_RS_BIN")
            .map(PathBuf::from)
            .or_else(super::discover_native_bead_binary)
            .filter(|path| path.is_file())
            .expect("a native bead-rs CLI is required for the store patch test")
    }

    async fn run_bead(binary: &Path, workspace: &Path, home: &Path, args: &[&str]) -> String {
        let output = TokioProcessRunner
            .output(
                ProcessRequest::new(binary)
                    .current_dir(workspace)
                    .env("HOME", home)
                    .args(args.iter().copied()),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert!(
            output.success,
            "bead {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn shown_issue(output: &str) -> serde_json::Value {
        let value: serde_json::Value = serde_json::from_str(output).unwrap();
        match value {
            serde_json::Value::Array(mut issues) => {
                assert_eq!(issues.len(), 1, "bead show must return one issue");
                issues.remove(0)
            }
            issue @ serde_json::Value::Object(_) => issue,
            other => panic!("unexpected bead show response: {other}"),
        }
    }

    #[tokio::test]
    async fn patch_preserves_unmentioned_issue_fields() {
        let test_root =
            PathBuf::from(std::env::var_os("HOME").expect("HOME is required")).join(".needle");
        std::fs::create_dir_all(&test_root).unwrap();
        let directory = tempfile::Builder::new()
            .prefix(".needle-issue-patch-test-")
            .tempdir_in(test_root)
            .unwrap();
        let workspace = directory.path();
        let home = workspace.join("home");
        std::fs::create_dir(&home).unwrap();
        let binary = bead_binary();
        macro_rules! run {
            ($args:expr) => {
                run_bead(&binary, workspace, &home, $args).await
            };
        }

        run!(&["init", "--prefix", "patch", "--skip-foreign-workspace"]);
        let issue_id = run!(&[
            "create",
            "--title",
            "Outcome issue",
            "--description",
            "Agent-owned body",
        ]);
        let blocker_id = run!(&["create", "--title", "Agent-created blocker"]);
        run!(&["label", "add", &issue_id, "--label", "quarantine-round:1"]);
        let patch = IssuePatch {
            status: Some(IssuePatchStatus::ManualBlock),
            remove_labels: vec!["quarantine-round:1".to_string()],
            add_labels: vec!["quarantined".to_string(), "quarantine-round:2".to_string()],
        };

        // These edits land after the outcome decided which fields to patch.
        run!(&["dep", "add", &issue_id, &blocker_id, "--kind", "blocks"]);
        run!(&["update", &issue_id, "--notes", "Agent note"]);
        run!(&["label", "add", &issue_id, "--label", "agent-added"]);

        let backend = builtin_bead_backends()
            .into_iter()
            .find(|backend| backend.name == "bead-rs")
            .unwrap();
        let runner = Arc::new(IsolatedHomeRunner {
            home: home.clone(),
            requests: Mutex::new(Vec::new()),
        });
        let store = CliBeadStore::new(
            backend,
            binary.clone(),
            workspace.to_path_buf(),
            None,
            None,
            None,
        )
        .unwrap()
        .with_process_runner(runner.clone());
        let id = BeadId::from(issue_id.as_str());
        store.patch_issue(&id, &patch).await.unwrap();

        let shown = shown_issue(&run!(&["show", &issue_id, "--json"]));
        assert_eq!(shown["title"], "Outcome issue");
        assert_eq!(shown["description"], "Agent-owned body");
        assert_eq!(shown["notes"], "Agent note");
        assert_eq!(shown["manual_blocked"], true);
        assert!(shown["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["blocker"] == blocker_id));
        let labels = shown["labels"].as_array().unwrap();
        for label in ["agent-added", "quarantined", "quarantine-round:2"] {
            assert!(labels.iter().any(|item| item == label), "missing {label}");
        }
        assert!(!labels.iter().any(|item| item == "quarantine-round:1"));

        // A failing status operation rolls back a label added earlier in the
        // same manifest transaction.
        run!(&["close", &blocker_id, "--reason", "fixture complete"]);
        let invalid = IssuePatch {
            status: Some(IssuePatchStatus::ManualBlock),
            add_labels: vec!["rolled-back".to_string()],
            ..IssuePatch::default()
        };
        assert!(store
            .patch_issue(&BeadId::from(blocker_id.as_str()), &invalid)
            .await
            .is_err());
        let closed = shown_issue(&run!(&["show", &blocker_id, "--json"]));
        assert!(!closed["labels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|label| label == "rolled-back"));

        store
            .patch_issue(
                &id,
                &IssuePatch {
                    status: Some(IssuePatchStatus::Open),
                    ..IssuePatch::default()
                },
            )
            .await
            .unwrap();
        let after = shown_issue(&run!(&["show", &issue_id, "--json"]));
        assert_eq!(after["manual_blocked"], false);
        assert_eq!(after["status"], "open");
        assert!(after["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["blocker"] == blocker_id));
        assert_eq!(after["notes"], shown["notes"]);
        assert_eq!(after["labels"], shown["labels"]);

        let requests = runner.requests.lock().unwrap();
        let commits = requests
            .iter()
            .filter(|args| args.first().is_some_and(|arg| arg == "manifest"))
            .count();
        assert_eq!(commits, 3, "each patch must use one manifest transaction");
    }
}
