//! Production adapter executor for LOOM Weft turns.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::config::{Config, LoomServeStrand};
use crate::dispatch::{AgentAdapter, Dispatcher, ExecutionResult};
use crate::prompt::BuiltPrompt;
use crate::sanitize::Sanitizer;
use crate::telemetry::Telemetry;
use crate::types::BeadId;

use super::weft::{parse_adapter_output, WeftExecution, WeftTurnExecutor};
use super::weft_client::{LoomBrief, LoomClient, LoomError};
use super::weft_envelope::{
    harness_for_adapter, shape_invocation, shell_quote, translate, validate_loom_adapter,
    EnvelopeRequest, WeftHarness,
};

const MAX_FAILURE_DETAIL_BYTES: usize = 512;
const INVOCATION_FAILURE_WINDOW: Duration = Duration::from_secs(1);

pub struct MappedWeftExecutor {
    config: Config,
    telemetry: Telemetry,
}

impl MappedWeftExecutor {
    pub fn new(config: Config, telemetry: Telemetry) -> Self {
        Self { config, telemetry }
    }

    async fn run(
        &self,
        brief: LoomBrief,
        turn_id: String,
        client: Arc<LoomClient>,
    ) -> Result<WeftExecution, LoomError> {
        let strand = brief
            .turn
            .get("strand")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mapping = self.config.loom.serve_strands.get(strand).ok_or_else(|| {
            failure(
                "adapter_unavailable",
                "no adapter mapping exists for this strand",
                false,
            )
        })?;
        let timeout_secs = brief
            .limits
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                failure(
                    "invalid_limits",
                    "timeout_secs must be a positive integer",
                    false,
                )
            })?;
        let max_turns = brief
            .limits
            .get("max_turns")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                failure(
                    "invalid_limits",
                    "max_turns must be a non-negative integer",
                    false,
                )
            })?;

        let workspace = brief
            .workspace_root
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config.loom.workspace_root.clone());
        if !workspace.is_absolute() || !workspace.is_dir() {
            return Err(failure(
                "workspace_unavailable",
                "configured workspace root is unavailable",
                false,
            ));
        }

        let scratch = ScratchTurn::create(&self.config.loom.scratch_dir, &turn_id)?;
        let attachment_dir = scratch.path().to_path_buf();
        download_attachments(&brief, &client, &attachment_dir).await?;

        let dispatcher = Dispatcher::new(&self.config, self.telemetry.clone()).map_err(|_| {
            failure(
                "adapter_unavailable",
                "could not load configured adapters",
                false,
            )
        })?;
        let mut adapter = dispatcher
            .adapter(&mapping.adapter)
            .cloned()
            .ok_or_else(|| {
                failure(
                    "adapter_unavailable",
                    "mapped adapter definition was not found",
                    false,
                )
            })?;
        configure_adapter(
            &mut adapter,
            mapping,
            &brief,
            timeout_secs,
            max_turns,
            &scratch,
        )?;
        let harness = harness_for_adapter(&adapter).map_err(|_| {
            failure(
                "adapter_unavailable",
                "mapped adapter uses an unsupported harness",
                false,
            )
        })?;
        validate_loom_adapter(&adapter).map_err(|_| {
            failure(
                "billing_policy",
                "Claude turns must use claude-print for subscription billing",
                false,
            )
        })?;

        let envelope = parse_envelope(&brief.envelope)?;
        let translated = translate(harness, &envelope).map_err(|_| {
            failure(
                "capability_unsupported",
                "mapped harness cannot express the requested envelope",
                false,
            )
        })?;
        let settings_path = scratch.path().join("settings.json");
        if let Some(settings) = &translated.settings {
            write_private(
                &settings_path,
                &serde_json::to_vec(settings).map_err(|_| {
                    failure(
                        "adapter_configuration",
                        "could not serialize translated settings",
                        false,
                    )
                })?,
            )?;
        }
        adapter.invoke_template = shape_invocation(
            &adapter.invoke_template,
            &translated,
            max_turns,
            &settings_path,
        );
        adapter.invoke_template = replace_template_placeholder(
            &adapter.invoke_template,
            "{workspace}",
            &workspace.display().to_string(),
        );
        adapter.invoke_template = replace_template_placeholder(
            &adapter.invoke_template,
            "{model}",
            adapter.model.as_deref().unwrap_or_default(),
        );
        adapter.invoke_template =
            replace_template_placeholder(&adapter.invoke_template, "{bead_id}", &turn_id);
        adapter.invoke_template = adapter
            .invoke_template
            .replace("{prompt_file}", "'{prompt_file}'");
        adapter.environment.insert(
            "NEEDLE_WEFT_ATTACHMENT_DIR".into(),
            attachment_dir.display().to_string(),
        );
        adapter
            .environment
            .insert("NEEDLE_WEFT_TURN_ID".into(), turn_id.clone());

        // EC-16's worker half (§8.1, §Dependency Integration Contracts —
        // NEEDLE item 4): the brief's scope repo/docs paths are stat'ed
        // here, on the worker host — the only place they can be checked,
        // since LOOM renders the scope block from config alone. A path
        // absent here is named in the worker's own framing appended after
        // the verbatim prompt; it never fails the turn.
        let missing = missing_scope_paths(&brief.scope, |path| Path::new(path).exists());
        if !missing.is_empty() {
            tracing::info!(
                turn_id = %turn_id,
                count = missing.len(),
                "scope paths missing on this host; the framing notes them and the turn proceeds (EC-16)"
            );
        }
        let content = prompt_with_scope_framing(&brief.prompt_markdown, &missing, &host_hostname());

        let prompt = BuiltPrompt {
            hash: format!("weft-{turn_id}"),
            token_estimate: (content.len() / 4) as u64,
            content,
            template_name: "weft".into(),
            template_version: "1".into(),
        };
        let dispatch_id = BeadId::from(format!("weft-{turn_id}"));
        let started = Instant::now();
        let result = if harness == WeftHarness::Codex && max_turns > 0 {
            dispatcher
                .dispatch_unclaimed_analysis_with_turn_limit(
                    &dispatch_id,
                    &prompt,
                    &adapter,
                    &workspace,
                    max_turns,
                )
                .await
        } else {
            dispatcher
                .dispatch_unclaimed_analysis(&dispatch_id, &prompt, &adapter, &workspace)
                .await
        }
        .map_err(|error| {
            tracing::warn!(
                adapter = %adapter.name,
                error = %error,
                "mapped Weft adapter could not be spawned"
            );
            failure("adapter_spawn", "mapped adapter could not be spawned", true)
        })?;

        // A timeout is always transient, even when the adapter emitted a
        // partial transcript. A non-zero exit without a completion is a
        // deterministic invocation/argv failure when it happens immediately;
        // later non-zero exits are treated as retryable adapter failures.
        if result.timeout_reason.is_some() {
            return Err(execution_failure(&result));
        }

        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let (output, turns_used) = extract_output(harness, &result);
        let parsed = parse_adapter_output(&output, false);
        let Some(mut completion) = parsed.completion_body() else {
            if result.exit_code != 0 {
                return Err(execution_failure(&result));
            }
            return Err(failure_with_detail(
                "empty_reply",
                stderr_detail(&result.stderr, "the adapter produced no output"),
                false,
            ));
        };
        let adapter_result = json!({
            "name": adapter.name,
            "model": adapter.model,
            "duration_ms": duration_ms,
            "turns_used": turns_used,
        });
        let Some(completion_map) = completion.as_object_mut() else {
            return Err(failure(
                "adapter_output_invalid",
                "normalized completion was not an object",
                false,
            ));
        };
        completion_map.insert("adapter".into(), adapter_result.clone());
        let summary = completion
            .get("reply_markdown")
            .and_then(Value::as_str)
            .unwrap_or("Weft turn completed")
            .lines()
            .next()
            .unwrap_or("Weft turn completed")
            .to_string();
        Ok(WeftExecution {
            summary,
            telemetry: adapter_result,
            completion,
        })
    }
}

#[async_trait]
impl WeftTurnExecutor for MappedWeftExecutor {
    async fn execute(
        &self,
        brief: LoomBrief,
        turn_id: String,
        client: Arc<LoomClient>,
    ) -> Result<WeftExecution, LoomError> {
        self.run(brief, turn_id, client).await
    }
}

fn configure_adapter(
    adapter: &mut AgentAdapter,
    mapping: &LoomServeStrand,
    brief: &LoomBrief,
    timeout_secs: u64,
    max_turns: u64,
    scratch: &ScratchTurn,
) -> Result<(), LoomError> {
    adapter.model = mapping.model.clone().or_else(|| brief.model_hint.clone());
    adapter.timeout_secs = timeout_secs;
    adapter.idle_timeout_secs = 0;
    adapter.hard_timeout_secs = timeout_secs;
    // Ensure model prompts and adapter settings stay inside the private turn directory.
    adapter.environment.insert(
        "NEEDLE_WEFT_SCRATCH_DIR".into(),
        scratch.path().display().to_string(),
    );
    if max_turns == 0 {
        return Err(failure(
            "invalid_limits",
            "model turns require a positive max_turns limit",
            false,
        ));
    }
    Ok(())
}

/// Every stat'able path in the brief's scope — repos first, then docs, in
/// each list's order, duplicates collapsed (LOOM EC-16). The walk reads
/// the raw scope JSON leniently: clusters, namespaces, and urls carry no
/// local path and are ignored; an entry without a string `path` is
/// skipped rather than stat'ed as an empty string; a non-array member is
/// treated as absent. Nothing here can fail the turn — that is EC-16's
/// point — so the walk is infallible by construction.
fn scope_paths(scope: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    for member in ["repos", "docs"] {
        let Some(entries) = scope.get(member).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            if !paths.iter().any(|seen| seen == path) {
                paths.push(path.to_owned());
            }
        }
    }
    paths
}

/// EC-16's stat: which of [`scope_paths`] are absent on this host. The
/// existence probe is a parameter so the decision is pinned without
/// touching the filesystem; the serving path passes
/// [`std::path::Path::exists`]. Nothing here can fail the turn — that is
/// EC-16's point — so the answer is a list, not a result.
fn missing_scope_paths(scope: &Value, exists: impl Fn(&str) -> bool) -> Vec<String> {
    scope_paths(scope)
        .into_iter()
        .filter(|path| !exists(path))
        .collect()
}

/// The worker's own framing (§Dependency Integration Contracts — NEEDLE,
/// item 4) for the paths [`missing_scope_paths`] found: one line per path
/// carrying the EC-16 marker, under a heading that says what the marker
/// means for the run — a note to work around, never a failure. Empty when
/// nothing is missing, so the common brief rides verbatim. The text
/// matches LOOM's reference worker byte for byte: the two implementations
/// are the same contract.
fn scope_framing(missing: &[String], hostname: &str) -> String {
    if missing.is_empty() {
        return String::new();
    }
    let mut framing = String::from(
        "## Worker host scope check\n\
         The worker stat'ed the brief's scope paths on this host before \
         running the adapter. A missing path is noted here, never failed — \
         the turn proceeds with what exists:\n",
    );
    for path in missing {
        framing.push_str(&format!("- `{path}` (missing on {hostname})\n"));
    }
    framing
}

/// The prompt the adapter runs: the brief's `prompt_markdown` verbatim
/// when nothing is missing; verbatim plus the framing after one blank
/// line when paths are missing. The framing is EC-16's only effect — the
/// turn proceeds either way.
fn prompt_with_scope_framing(prompt_markdown: &str, missing: &[String], hostname: &str) -> String {
    let framing = scope_framing(missing, hostname);
    let mut prompt = prompt_markdown.to_owned();
    if !framing.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&framing);
    }
    prompt
}

/// The worker host's hostname — the EC-16 marker's `<host>`. The
/// configured worker name is deliberately not used: it names the worker
/// to LOOM and must not masquerade as the host in the framing.
fn host_hostname() -> String {
    let name = gethostname::gethostname()
        .to_string_lossy()
        .trim()
        .to_owned();
    if name.is_empty() {
        "unknown-host".to_owned()
    } else {
        name
    }
}

fn replace_template_placeholder(template: &str, placeholder: &str, value: &str) -> String {
    let quoted = shell_quote(value);
    template
        .replace(&format!("'{placeholder}'"), &quoted)
        .replace(&format!("\\\"{placeholder}\\\""), &quoted)
        .replace(placeholder, &quoted)
}

fn parse_envelope(value: &Value) -> Result<EnvelopeRequest, LoomError> {
    fn strings(value: Option<&Value>) -> Result<Vec<String>, LoomError> {
        let Some(value) = value.filter(|value| !value.is_null()) else {
            return Ok(Vec::new());
        };
        let Some(values) = value.as_array() else {
            return Err(failure(
                "invalid_envelope",
                "envelope fields must be arrays of strings",
                false,
            ));
        };
        values
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    failure(
                        "invalid_envelope",
                        "envelope fields must be arrays of strings",
                        false,
                    )
                })
            })
            .collect()
    }
    Ok(EnvelopeRequest {
        capabilities: strings(value.get("capabilities"))?,
        deny_paths: strings(value.get("deny_paths"))?,
    })
}

async fn download_attachments(
    brief: &LoomBrief,
    client: &Arc<LoomClient>,
    directory: &Path,
) -> Result<(), LoomError> {
    for attachment in &brief.attachments {
        let id = attachment
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| failure("attachment_invalid", "attachment id is missing", false))?
            .to_owned();
        let filename = attachment
            .get("filename")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                failure(
                    "attachment_invalid",
                    "attachment filename is missing",
                    false,
                )
            })?;
        let declared_size = attachment
            .get("bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                failure(
                    "attachment_invalid",
                    "attachment byte size is missing",
                    false,
                )
            })?;
        if declared_size > 50 * 1024 * 1024 {
            return Err(failure(
                "attachment_too_large",
                "attachment exceeds the worker's 50 MiB safety limit",
                false,
            ));
        }
        let name = Path::new(filename)
            .file_name()
            .and_then(|part| part.to_str())
            .filter(|part| {
                !part.is_empty()
                    && *part != "."
                    && *part != ".."
                    && !part.contains('/')
                    && !part.contains('\\')
            })
            .ok_or_else(|| failure("attachment_invalid", "attachment filename is unsafe", false))?
            .to_owned();
        let client = Arc::clone(client);
        let target = directory.join(name);
        tokio::task::spawn_blocking(move || {
            let bytes = match client.download_attachment(&id, declared_size) {
                Ok(bytes) => bytes,
                Err(LoomError::LeaseLost) => return Err(LoomError::LeaseLost),
                Err(LoomError::AttachmentTooLarge { .. }) => {
                    return Err(failure(
                        "attachment_too_large",
                        "attachment exceeded its declared byte limit",
                        false,
                    ));
                }
                Err(LoomError::Unauthorized) => return Err(LoomError::Unauthorized),
                Err(_) => {
                    return Err(failure(
                        "attachment_download_failed",
                        "attachment download failed after its retry schedule",
                        true,
                    ));
                }
            };
            write_private(&target, &bytes)
        })
        .await
        .map_err(|_| {
            failure(
                "attachment_download_failed",
                "attachment worker task stopped unexpectedly",
                true,
            )
        })??;
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), LoomError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| {
            failure(
                "scratch_write_failed",
                "could not create a private turn file",
                false,
            )
        })?;
    file.write_all(bytes).map_err(|_| {
        failure(
            "scratch_write_failed",
            "could not write a private turn file",
            false,
        )
    })
}

fn extract_output(harness: WeftHarness, result: &ExecutionResult) -> (String, u64) {
    let mut output = String::new();
    let mut turns = 0u64;
    for line in result.stdout.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            if harness == WeftHarness::ClaudePrint && !line.trim().is_empty() {
                output.push_str(line);
                output.push('\n');
            }
            continue;
        };
        match harness {
            WeftHarness::ClaudePrint => {
                if value.get("type").and_then(Value::as_str) == Some("result") {
                    if let Some(text) = value.get("result").and_then(Value::as_str) {
                        output.push_str(text);
                    }
                    turns = turns.saturating_add(1);
                }
            }
            WeftHarness::Codex => match value.get("type").and_then(Value::as_str) {
                Some("turn.completed") => turns = turns.saturating_add(1),
                Some("item.completed") => {
                    let item = value.get("item").unwrap_or(&Value::Null);
                    if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            output.push_str(text);
                        }
                    }
                }
                _ => {}
            },
        }
    }
    (output, turns)
}

fn failure(code: &'static str, detail: &'static str, retryable: bool) -> LoomError {
    LoomError::TurnFailure {
        code,
        detail,
        retryable,
    }
}

fn failure_with_detail(code: &'static str, detail: String, retryable: bool) -> LoomError {
    LoomError::TurnFailureDetail {
        code,
        detail,
        retryable,
    }
}

/// Classify a completed adapter process that could not produce a completion.
///
/// Spawn failures and timeouts are transient. An immediate non-zero exit is
/// normally a deterministic CLI/argv usage failure (for example, an adapter
/// rejecting a flag), so it is not retried. A slower non-zero exit may reflect
/// a transient provider or process failure and remains retryable.
fn execution_failure(result: &ExecutionResult) -> LoomError {
    let detail = stderr_detail(&result.stderr, "mapped adapter execution failed");
    if result.timeout_reason.is_some() {
        return failure_with_detail("adapter_timeout", detail, true);
    }

    let immediate = result.elapsed <= INVOCATION_FAILURE_WINDOW;
    failure_with_detail(
        if immediate {
            "adapter_invocation"
        } else {
            "adapter_failed"
        },
        detail,
        !immediate,
    )
}

/// Keep LOOM error details useful without allowing adapter output to leak
/// secrets or prompt text. Only the first stderr line is ever considered.
fn stderr_detail(stderr: &str, fallback: &str) -> String {
    let first_line = stderr.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return fallback.to_owned();
    }

    static SANITIZER: OnceLock<Option<Sanitizer>> = OnceLock::new();
    let sanitized = match SANITIZER.get_or_init(|| Sanitizer::new(&[]).ok()) {
        Some(sanitizer) => sanitizer.sanitize(first_line),
        None => return "(withheld: redaction unavailable)".to_owned(),
    };
    cap_detail(&sanitized)
}

fn cap_detail(detail: &str) -> String {
    let mut end = detail.len().min(MAX_FAILURE_DETAIL_BYTES);
    while end > 0 && !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail[..end].to_owned()
}

struct ScratchTurn {
    path: PathBuf,
}

impl ScratchTurn {
    fn create(root: &Path, turn_id: &str) -> Result<Self, LoomError> {
        if turn_id.is_empty()
            || !turn_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(failure(
                "scratch_path_invalid",
                "turn id is unsafe for scratch storage",
                false,
            ));
        }
        fs::create_dir_all(root)
            .map_err(|_| failure("scratch_unavailable", "scratch root is unavailable", false))?;
        let path = root.join(turn_id);
        fs::DirBuilder::new()
            .recursive(false)
            .mode(0o700)
            .create(&path)
            .map_err(|_| {
                failure(
                    "scratch_unavailable",
                    "turn scratch directory already exists or cannot be created",
                    false,
                )
            })?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchTurn {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            tracing::warn!(error = %error, "failed to remove Weft turn scratch directory");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn turn_scratch_rejects_path_escape_and_is_removed_on_drop() {
        let root = tempfile::tempdir().unwrap();
        assert!(matches!(
            ScratchTurn::create(root.path(), "../outside"),
            Err(LoomError::TurnFailure {
                code: "scratch_path_invalid",
                ..
            })
        ));
        let path;
        {
            let scratch = ScratchTurn::create(root.path(), "turn-safe_123").unwrap();
            path = scratch.path().to_path_buf();
            write_private(&path.join("attachment.bin"), b"fixture").unwrap();
            assert_eq!(
                fs::metadata(path.join("attachment.bin"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(!path.exists());
    }

    fn execution_result(exit_code: i32, stderr: &str, elapsed: Duration) -> ExecutionResult {
        ExecutionResult {
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_string(),
            elapsed,
            pid: 1,
            trace_path: None,
            timeout_reason: None,
        }
    }

    #[test]
    fn immediate_nonzero_exit_is_a_nonretryable_invocation_failure() {
        let result = execution_result(
            2,
            "error: unexpected argument --settings\nprompt must not appear",
            Duration::from_millis(3),
        );
        let error = execution_failure(&result);
        assert!(matches!(
            error,
            LoomError::TurnFailureDetail {
                code: "adapter_invocation",
                retryable: false,
                detail,
            } if detail == "error: unexpected argument --settings"
        ));
    }

    #[test]
    fn timeout_is_retryable_and_uses_the_first_stderr_line() {
        let mut result =
            execution_result(124, "provider stalled\nsecond line", Duration::from_secs(2));
        result.timeout_reason = Some(crate::dispatch::TimeoutReason::Hard { timeout_secs: 1 });
        let error = execution_failure(&result);
        assert!(matches!(
            error,
            LoomError::TurnFailureDetail {
                code: "adapter_timeout",
                retryable: true,
                detail,
            } if detail == "provider stalled"
        ));
    }

    /// A scope block with one missing repo and one missing doc, over an
    /// injected existence probe: both stat, repos before docs, a path
    /// listed twice collapses to one line, and an entry without a path is
    /// skipped rather than stat'ed as an empty string.
    #[test]
    fn missing_scope_paths_probes_repos_and_docs() {
        let scope = json!({
            "repos": [
                {"path": "/repos/here"},
                {"path": "/repos/gone"},
                {"path": "/repos/gone"},
                {"context": "no path stat's nothing"}
            ],
            "docs": [{"path": "/docs/gone"}]
        });
        let missing = missing_scope_paths(&scope, |path| path == "/repos/here");
        assert_eq!(
            missing,
            vec!["/repos/gone".to_owned(), "/docs/gone".to_owned()],
            "repos then docs, duplicates collapsed, pathless entries skipped"
        );
    }

    /// Clusters and namespaces carry no local path; a scope member that is
    /// not an array, an array holding a null entry, and a non-string path
    /// are all tolerated — the walk can never fail the turn.
    #[test]
    fn the_scope_walk_ignores_pathless_members_and_malformed_entries() {
        let scope = json!({
            "clusters": [{"name": "iad-ci", "endpoint": "http://traefik-iad-ci:8001"}],
            "namespaces": [],
            "docs": "not-an-array",
            "repos": [{"path": 7}, null, {"path": "/repos/real"}]
        });
        assert_eq!(
            missing_scope_paths(&scope, |_| false),
            vec!["/repos/real".to_owned()],
            "clusters, namespaces, malformed members, and non-string paths are ignored"
        );
        assert!(missing_scope_paths(&Value::Null, |_| false).is_empty());
    }

    /// The framing carries the EC-16 marker verbatim per missing path and
    /// says what the marker means; nothing missing frames nothing, so the
    /// common brief rides verbatim.
    #[test]
    fn scope_framing_lists_each_missing_path_with_the_host_marker() {
        assert_eq!(
            scope_framing(&[], "lab"),
            String::new(),
            "nothing missing is no framing at all"
        );
        let framing = scope_framing(
            &["/repos/gone".to_owned(), "/docs/gone".to_owned()],
            "lab-box",
        );
        assert!(
            framing.contains("- `/repos/gone` (missing on lab-box)\n"),
            "the repo line carries the marker verbatim: {framing}"
        );
        assert!(
            framing.contains("- `/docs/gone` (missing on lab-box)\n"),
            "the docs line carries the marker verbatim: {framing}"
        );
        assert!(
            framing.starts_with("## Worker host scope check\n"),
            "the framing is headed as the worker's own, not service scope text: {framing}"
        );
    }

    /// The adapter's prompt: the brief's markdown verbatim when nothing
    /// is missing; verbatim plus the framing after one blank line when
    /// paths are missing. The framing is EC-16's only effect — the turn
    /// proceeds either way.
    #[test]
    fn the_adapter_prompt_appends_the_framing_only_for_missing_paths() {
        assert_eq!(
            prompt_with_scope_framing("the prompt", &[], "lab"),
            "the prompt",
            "nothing missing leaves the prompt verbatim"
        );
        let missing = vec!["/repos/gone".to_owned()];
        assert_eq!(
            prompt_with_scope_framing("the prompt", &missing, "lab"),
            format!("the prompt\n\n{}", scope_framing(&missing, "lab")),
            "the framing rides after a blank line, whole"
        );
    }

    /// The real probe the serving path passes: an existing directory is
    /// never reported missing, a path that was never created is — the
    /// stat is a plain existence check, and a missing path yields a
    /// framing line, not an error.
    #[test]
    fn the_real_stat_reports_only_absent_paths() {
        let root = tempfile::tempdir().unwrap();
        let existing = root.path().join("repo");
        std::fs::create_dir(&existing).unwrap();
        let absent = root.path().join("never-created");
        let scope = json!({
            "repos": [
                {"path": existing.display().to_string()},
                {"path": absent.display().to_string()}
            ]
        });
        let missing = missing_scope_paths(&scope, |path| std::path::Path::new(path).exists());
        assert_eq!(missing, vec![absent.display().to_string()]);
        let framing = scope_framing(&missing, "codinghome");
        assert!(framing.contains(&format!(
            "- `{}` (missing on codinghome)\n",
            absent.display()
        )));
    }

    /// The host marker must always name something: an empty or blank
    /// hostname degrades to a placeholder rather than an empty marker.
    #[test]
    fn host_hostname_names_a_host() {
        let host = host_hostname();
        assert!(!host.trim().is_empty());
        assert_eq!(host, host.trim());
    }
}
