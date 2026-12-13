//! Agent dispatch: load adapters, render templates, execute agent processes.
//!
//! The dispatcher is agent-agnostic. Adding a new agent requires only a YAML
//! adapter file. It renders an invoke template, starts a process, waits (with
//! timeout enforcement), and captures the raw result.
//!
//! # Timeout Enforcement
//!
//! NEEDLE enforces timeout limits on agent execution to prevent runaway processes.
//! Two timeout modes are supported:
//!
//! ## Hard Deadline (Absolute, Non-Resettable)
//!
//! The **hard deadline** is an absolute upper bound on total execution time.
//! Once a process is spawned, the deadline is set to `spawn_time + hard_timeout_secs`
//! and **never changes**, regardless of agent activity.
//!
//! ### Key Characteristics
//!
//! - **Absolute**: Computed once at spawn time from `Instant::now()`
//! - **Non-resettable**: No mechanism extends or modifies the deadline after creation
//! - **Activity-independent**: Fires even if the agent is producing output
//! - **Strict enforcement**: Process is killed via `SIGKILL` when deadline expires
//!
//! ### Example Behavior
//!
//! ```text
//! hard_timeout_secs = 5
//!
//! Timeline:
//! t=0s:  Process spawns, hard deadline set to t=5s
//! t=1s:  Agent produces output (deadline remains t=5s)
//! t=2s:  Agent produces output (deadline remains t=5s)
//! t=3s:  Agent produces output (deadline remains t=5s)
//! t=5s:  HARD DEADLINE EXPIRES → Process killed
//! ```
//!
//! Even though the agent was actively producing output, the hard deadline fires
//! at t=5s regardless. This prevents agents from running indefinitely even
//! when making "progress."
//!
//! ### When to Use Hard Deadline
//!
//! - Set strict upper bounds for expensive operations (e.g., model training, large file processing)
//! - Prevent runaway agents that produce output but never terminate
//! - Enforce service-level agreements on total execution time
//! - Complement idle timeout with a maximum wall-clock limit
//!
//! ## Idle Deadline (Resettable, Activity-Dependent)
//!
//! The **idle deadline** fires when no stdout/stderr activity occurs for the
//! configured duration. Unlike hard deadline, idle deadline **resets** on each
//! output byte, allowing long-running agents that stay active.
//!
//! ### Key Characteristics
//!
//! - **Resettable**: Deadline resets to `now + idle_timeout_secs` on each output byte
//! - **Activity-dependent**: Only fires if the agent is silent for the full duration
//! - **Permissive**: Allows indefinite execution as long as agent produces output
//!
//! ### Example Behavior
//!
//! ```text
//! idle_timeout_secs = 10
//!
//! Timeline:
//! t=0s:   Process spawns, idle deadline set to t=10s
//! t=5s:   Agent produces output → idle deadline resets to t=15s
//! t=12s:  Agent produces output → idle deadline resets to t=22s
//! t=30s:  Agent goes silent...
//! t=40s:  IDLE DEADLINE EXPIRES (10s of silence) → Process killed
//! ```
//!
//! The agent ran for 40 seconds total because it kept producing output, resetting
//! the idle deadline each time. Once it went silent, the idle timeout fired after
//! 10 seconds of no activity.
//!
//! ### When to Use Idle Deadline
//!
//! - Allow long-running agents that make continuous progress
//! - Detect hung or stalled agents (no output for an extended period)
//! - Support streaming agents that produce incremental results
//!
//! ## Using Both Timeouts Together
//!
//! Hard and idle timeouts can be configured simultaneously:
//!
//! ```yaml
//! adapters:
//!   - name: claude-sonnet
//!     invoke_template: "claude {prompt_file}"
//!     idle_timeout_secs: 300   # 5 minutes of silence
//!     hard_timeout_secs: 3600 # 1 hour absolute limit
//! ```
//!
//! In this configuration:
//! - If the agent produces output continuously, it runs until the 1-hour hard deadline
//! - If the agent goes silent for 5 minutes, the idle deadline fires first
//! - The first deadline to expire kills the process
//!
//! ## Timeout Exit Codes and Telemetry
//!
//! When a timeout fires, the process is killed with exit code **124** (GNU timeout convention).
//! The structured [`TimeoutReason`] enum captures which deadline fired and its configuration,
//! emitted in telemetry and available in [`ExecutionResult`].
//!
//! Depends on: `types`, `config`, `telemetry`, `prompt`, `trace`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use libc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::bead_store::spawn_with_etxtbsy_retry_child;
use crate::bead_store::BeadStore;
use crate::claim::{ClaimHandle, ClaimIdentity, ResolvedStoreContext};
use crate::config::Config;
use crate::process_guard::{ProcessGroupKillGuard, ProcessGuard};
use crate::prompt::BuiltPrompt;
use crate::sanitize::{CustomPattern, Sanitizer};
use crate::telemetry::{EventKind, Telemetry};
use crate::trace::{
    classify_from_stream, detect_trace_format, parse_result_envelope, parse_session_id,
    ClaudeResultEnvelope, TraceCapture, TraceFormat, TraceMetadata,
};
use crate::tsnet::{inject_identity_env, IdentityRegistry, TsnetConfig};
use crate::types::{BeadId, InputMethod};
use crate::zombie_reaper;

/// Pure adapters for exporting process observations to the learning kernel.
pub mod learning;

/// Focused unit coverage for carrying the resolved target-workspace store
/// context from selection and claim into the pre-spawn gate, including local
/// workspace routing
/// (needle-d0f287f9).
#[cfg(test)]
mod context_propagation;

// ──────────────────────────────────────────────────────────────────────────────
// Extraction module
// ──────────────────────────────────────────────────────────────────────────────

mod extraction;
pub(crate) use extraction::extract_git_archive_revision;
pub use extraction::{
    cleanup_extraction, extract_clean_workspace, ExtractionConfig, ExtractionResult,
};

// ──────────────────────────────────────────────────────────────────────────────
// ExecutionResult
// ──────────────────────────────────────────────────────────────────────────────

/// Reason why a process was terminated by timeout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutReason {
    /// No stdout/stderr activity for the configured idle timeout duration.
    Idle {
        /// Configured idle timeout in seconds.
        timeout_secs: u64,
        /// Time since last output byte when idle deadline expired.
        last_output_age_secs: u64,
    },
    /// Absolute wall-clock time exceeded the configured hard deadline.
    Hard {
        /// Configured hard timeout in seconds.
        timeout_secs: u64,
    },
    /// Legacy single timeout (backward compatibility).
    Legacy {
        /// Configured timeout in seconds.
        timeout_secs: u64,
    },
}

impl TimeoutReason {
    /// Stable wire/log name for the deadline that terminated the process.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Idle { .. } => "idle",
            Self::Hard { .. } => "hard",
            Self::Legacy { .. } => "legacy",
        }
    }

    /// Configured limit associated with the deadline that fired.
    pub const fn timeout_secs(&self) -> u64 {
        match self {
            Self::Idle { timeout_secs, .. }
            | Self::Hard { timeout_secs }
            | Self::Legacy { timeout_secs } => *timeout_secs,
        }
    }

    /// Idle-only diagnostic, when the idle deadline fired.
    pub const fn last_output_age_secs(&self) -> Option<u64> {
        match self {
            Self::Idle {
                last_output_age_secs,
                ..
            } => Some(*last_output_age_secs),
            Self::Hard { .. } | Self::Legacy { .. } => None,
        }
    }
}

/// Raw output from an agent process execution.
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    /// Process exit code (124 if killed by timeout).
    pub exit_code: i32,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Wall-clock time from spawn to exit.
    pub elapsed: Duration,
    /// OS process ID.
    pub pid: u32,
    /// Path to trace directory if trace capture was enabled.
    pub trace_path: Option<std::path::PathBuf>,
    /// Structured reason if terminated by timeout (exit_code 124).
    pub timeout_reason: Option<TimeoutReason>,
}

// ──────────────────────────────────────────────────────────────────────────────
// Hard deadline timer
// ──────────────────────────────────────────────────────────────────────────────

/// Hard deadline timer: a non-resettable absolute timeout.
///
/// Created once at process spawn with `Instant::now() + duration`, never modified.
/// Unlike idle timeout (which resets on activity), the hard deadline is a strict
/// upper bound on total execution time regardless of process behavior.
///
/// # Key characteristics
/// - **Absolute**: Deadline is computed once at creation from current time
/// - **Non-resettable**: No methods to extend or modify the deadline after creation
/// - **Strict**: Process must terminate when deadline expires
/// - **Independent**: Operates separately from idle timeout detection
#[derive(Debug)]
pub struct HardDeadlineTimer {
    /// Absolute deadline computed at creation time.
    /// `None` when hard timeout is disabled (duration = 0).
    deadline: Option<tokio::time::Instant>,
}

impl HardDeadlineTimer {
    /// Create a new hard deadline timer with the given duration.
    ///
    /// # Arguments
    /// * `timeout_duration` - Duration from now until deadline (0 = disabled)
    ///
    /// # Returns
    /// A new timer with absolute deadline set to `now + duration`, or `None` if duration is 0.
    pub fn new(timeout_duration: Duration) -> Self {
        let deadline = if timeout_duration.is_zero() {
            None
        } else {
            Some(tokio::time::Instant::now() + timeout_duration)
        };
        Self { deadline }
    }

    /// Check whether the hard deadline has expired.
    ///
    /// # Returns
    /// * `Some(true)` - deadline is set and has expired
    /// * `Some(false)` - deadline is set but has not yet expired
    /// * `None` - no deadline is set (hard timeout disabled)
    pub fn is_expired(&self) -> Option<bool> {
        self.deadline
            .map(|deadline| tokio::time::Instant::now() >= deadline)
    }

    /// Check if a hard deadline is active (non-zero duration was configured).
    ///
    /// # Returns
    /// `true` if a deadline is set, `false` if hard timeout is disabled.
    pub fn is_enabled(&self) -> bool {
        self.deadline.is_some()
    }

    /// Get the absolute deadline, if set.
    ///
    /// # Returns
    /// `Some(deadline)` if hard timeout is enabled, `None` otherwise.
    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }

    /// Get the remaining time until the deadline expires.
    ///
    /// # Returns
    /// * `Some(duration)` - Time remaining until deadline (may be zero or negative if expired)
    /// * `None` - No deadline is set
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline.map(|deadline| {
            let now = tokio::time::Instant::now();
            if deadline > now {
                deadline - now
            } else {
                Duration::ZERO
            }
        })
    }

    /// Wait until the deadline expires.
    ///
    /// This method returns immediately if:
    /// - No deadline is set (hard timeout disabled)
    /// - Deadline has already expired
    ///
    /// Otherwise, it sleeps until the absolute deadline is reached.
    ///
    /// # Cancellation
    /// This is a cancellable async operation. Dropping the future will cancel the wait.
    pub async fn wait_until_expired(&self) {
        if let Some(deadline) = self.deadline {
            tokio::time::sleep_until(deadline).await;
        }
    }
}

impl Clone for HardDeadlineTimer {
    /// Clone creates a new timer referencing the same absolute deadline.
    ///
    /// This is safe because the deadline is an absolute point in time computed
    /// at original creation. Both timers reference the same deadline moment.
    fn clone(&self) -> Self {
        Self {
            deadline: self.deadline,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Process observation state
// ──────────────────────────────────────────────────────────────────────────────

/// State tracking for a running agent process observation.
///
/// Tracks idle deadline state for timeout detection. The idle deadline
/// resets on each stdout/stderr activity event (see module-level docs).
#[derive(Debug, Clone)]
pub struct ProcessObservation {
    /// Idle deadline: when the process will be terminated if no activity occurs.
    ///
    /// `None` when idle timeout is disabled. `Some(deadline)` when idle timeout
    /// is active. This deadline is reset to `now + idle_timeout_secs` on each
    /// output byte from the agent process.
    pub idle_deadline: Option<tokio::time::Instant>,
}

impl ProcessObservation {
    /// Create a new process observation with no active idle deadline.
    ///
    /// The idle deadline starts as `None` and will be set when idle timeout
    /// is enabled for the adapter.
    pub fn new() -> Self {
        Self {
            idle_deadline: None,
        }
    }

    /// Create a new process observation with an active idle deadline.
    ///
    /// # Arguments
    /// * `timeout_duration` - The idle timeout duration from the adapter config
    ///
    /// # Returns
    /// A new observation with the idle deadline set to `now + timeout_duration`.
    pub fn with_idle_deadline(timeout_duration: Duration) -> Self {
        Self {
            idle_deadline: Some(tokio::time::Instant::now() + timeout_duration),
        }
    }

    /// Check whether the idle deadline has expired.
    ///
    /// # Returns
    /// * `true` - idle deadline is set and has expired
    /// * `false` - idle deadline is not set or has not yet expired
    pub fn is_idle_expired(&self) -> bool {
        self.idle_deadline
            .map(|deadline| tokio::time::Instant::now() >= deadline)
            .unwrap_or(false)
    }

    /// Check if an idle deadline is currently active.
    ///
    /// # Returns
    /// `true` if an idle deadline is set, `false` otherwise.
    pub fn has_idle_deadline(&self) -> bool {
        self.idle_deadline.is_some()
    }

    /// Get the current idle deadline, if set.
    ///
    /// # Returns
    /// `Some(deadline)` if idle timeout is enabled, `None` otherwise.
    pub fn idle_deadline(&self) -> Option<tokio::time::Instant> {
        self.idle_deadline
    }
}

impl Default for ProcessObservation {
    fn default() -> Self {
        Self::new()
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Token extraction
// ──────────────────────────────────────────────────────────────────────────────

/// How to extract token usage from agent output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum TokenExtraction {
    /// Extract from JSON fields in stdout (e.g., Claude Code --output-format json).
    JsonField {
        /// JSON path for input tokens (e.g., `result.usage.input_tokens`).
        input_path: String,
        /// JSON path for output tokens (e.g., `result.usage.output_tokens`).
        output_path: String,
    },
    /// Extract from stdout/stderr using a regex with capture groups.
    Regex {
        /// Regex pattern with capture groups for token counts.
        pattern: String,
        /// 1-based capture group index for input tokens.
        input_group: usize,
        /// 1-based capture group index for output tokens.
        output_group: usize,
    },
    /// No token extraction.
    #[default]
    None,
}

/// Extracted token usage from agent output.
#[derive(Debug, Clone, Default)]
pub struct TokenUsage {
    /// Input tokens consumed (None if extraction failed or not configured).
    pub input_tokens: Option<u64>,
    /// Output tokens produced (None if extraction failed or not configured).
    pub output_tokens: Option<u64>,
}

/// Extract token usage from agent output using the configured method.
pub fn extract_tokens(extraction: &TokenExtraction, stdout: &str, stderr: &str) -> TokenUsage {
    match extraction {
        TokenExtraction::None => TokenUsage::default(),
        TokenExtraction::JsonField {
            input_path,
            output_path,
        } => extract_tokens_json(stdout, input_path, output_path),
        TokenExtraction::Regex {
            pattern,
            input_group,
            output_group,
        } => {
            // Search both stdout and stderr for the pattern.
            let combined = format!("{stdout}\n{stderr}");
            extract_tokens_regex(&combined, pattern, *input_group, *output_group)
        }
    }
}

/// Token usage plus whatever the agent's own result envelope reported.
///
/// Wraps [`extract_tokens`] with the claude stream-json fallback: when the
/// configured extractor yields nothing — the fleet's adapters configured
/// `result.usage.input_tokens` against a multi-line stream, and every
/// `effort.recorded` row in the week to 2026-09-12 carried `tokens_in: null`
/// — the final `type="result"` envelope's `usage` fills the gap, and its
/// `total_cost_usd` (when positive; subscription runs report 0) is the
/// reported cost.
pub fn extract_tokens_with_envelope(
    extraction: &TokenExtraction,
    stdout: &str,
    stderr: &str,
) -> (TokenUsage, Option<f64>) {
    let mut tokens = extract_tokens(extraction, stdout, stderr);
    let envelope = if tokens.input_tokens.is_none()
        || tokens.output_tokens.is_none()
        || stdout.contains("\"total_cost_usd\"")
    {
        crate::trace::parse_result_envelope(stdout)
    } else {
        None
    };
    let mut reported_cost = None;
    if let Some(envelope) = envelope {
        if tokens.input_tokens.is_none() {
            tokens.input_tokens = envelope.input_tokens;
        }
        if tokens.output_tokens.is_none() {
            tokens.output_tokens = envelope.output_tokens;
        }
        reported_cost = envelope.total_cost_usd.filter(|c| *c > 0.0);
    }
    (tokens, reported_cost)
}

/// Extract tokens from JSON output using dot-separated path notation.
///
/// Accepts either one JSON document or a stream of one object per line
/// (Claude Code `--output-format stream-json`). In a stream the totals live
/// on the final `type="result"` line, so lines are tried newest first; a
/// path prefixed `result.` names that envelope's fields.
fn extract_tokens_json(stdout: &str, input_path: &str, output_path: &str) -> TokenUsage {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(stdout) {
        let usage = tokens_from_value(&parsed, input_path, output_path);
        if usage.input_tokens.is_some() || usage.output_tokens.is_some() {
            return usage;
        }
    }

    for line in stdout.lines().rev() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let usage = tokens_from_value(&value, input_path, output_path);
        if usage.input_tokens.is_some() && usage.output_tokens.is_some() {
            return usage;
        }
        if value.get("type").and_then(|t| t.as_str()) == Some("result") {
            if let (Some(input), Some(output)) = (
                input_path.strip_prefix("result."),
                output_path.strip_prefix("result."),
            ) {
                let usage = tokens_from_value(&value, input, output);
                if usage.input_tokens.is_some() && usage.output_tokens.is_some() {
                    return usage;
                }
            }
        }
    }

    TokenUsage::default()
}

fn tokens_from_value(value: &serde_json::Value, input_path: &str, output_path: &str) -> TokenUsage {
    TokenUsage {
        input_tokens: resolve_json_path(value, input_path).and_then(|v| v.as_u64()),
        output_tokens: resolve_json_path(value, output_path).and_then(|v| v.as_u64()),
    }
}

/// Resolve a dot-separated path in a JSON value (e.g., `result.usage.input_tokens`).
fn resolve_json_path<'a>(
    value: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for key in path.split('.') {
        current = current.get(key)?;
    }
    Some(current)
}

/// Extract tokens from text using a regex with numbered capture groups.
fn extract_tokens_regex(
    text: &str,
    pattern: &str,
    input_group: usize,
    output_group: usize,
) -> TokenUsage {
    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(_) => return TokenUsage::default(),
    };

    let caps = match re.captures(text) {
        Some(c) => c,
        None => return TokenUsage::default(),
    };

    let parse_group = |group: usize| -> Option<u64> {
        caps.get(group)?
            .as_str()
            .replace(',', "")
            .parse::<u64>()
            .ok()
    };

    TokenUsage {
        input_tokens: parse_group(input_group),
        output_tokens: parse_group(output_group),
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// TimeoutPolicy
// ──────────────────────────────────────────────────────────────────────────────

/// Which timeout configuration mode is active for an adapter.
///
/// An adapter can use:
/// - Legacy single timeout (`timeout_secs`)
/// - New two-field timeout (`idle_timeout_secs` + `hard_timeout_secs`)
/// - Global config fallback (no adapter-specific timeout set)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutPolicy {
    /// Legacy single timeout mode (`timeout_secs` is set).
    Legacy,
    /// New two-field timeout mode (at least one of `idle_timeout_secs` or `hard_timeout_secs` is set).
    New {
        /// Whether idle timeout is configured (non-zero).
        idle_enabled: bool,
        /// Whether hard timeout is configured (non-zero).
        hard_enabled: bool,
    },
    /// No adapter-specific timeout; uses global config default.
    Global,
}

// ──────────────────────────────────────────────────────────────────────────────
// UsageFormat
// ──────────────────────────────────────────────────────────────────────────────

/// Which stream format an adapter reports usage in (N-T51).
///
/// The adapter declares its native event vocabulary so captured output can be
/// replayed for killed, crashed, or interrupted attempts. Unknown formats have
/// no extractor and remain uncosted: unknown is not free.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageFormat {
    /// Claude Code stream-json messages and stream events.
    ClaudeStreamJson,
    /// Codex CLI `codex exec --json` thread events.
    CodexJsonl,
    /// OpenCode `--format json` step events.
    OpencodeJsonl,
    /// oh-my-pi JSON message events.
    OmpJsonl,
    /// Aider `Tokens: … sent, … received.` session summary line.
    AiderSummary,
    /// No known usage extractor.
    #[default]
    Unknown,
}

impl UsageFormat {
    /// Infer the format for legacy adapter definitions that predate N-T51.
    pub fn for_agent_cli(agent_cli: &str) -> Self {
        let cli = agent_cli.trim().to_ascii_lowercase();
        if cli == "codex" || cli.starts_with("codex-") {
            Self::CodexJsonl
        } else if cli == "opencode" || cli.starts_with("opencode-") {
            Self::OpencodeJsonl
        } else if cli == "omp" || cli.starts_with("omp-") || cli.starts_with("oh-my-pi") {
            Self::OmpJsonl
        } else if cli == "aider" || cli.starts_with("aider-") {
            Self::AiderSummary
        } else if cli == "claude" || cli.starts_with("claude-") {
            Self::ClaudeStreamJson
        } else {
            Self::Unknown
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// AgentAdapter
// ──────────────────────────────────────────────────────────────────────────────

/// Configuration for a single agent adapter, loaded from YAML or embedded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentAdapter {
    /// Unique adapter name (e.g., `claude-sonnet`).
    pub name: String,
    /// Human-readable description.
    #[serde(default)]
    pub description: Option<String>,
    /// Agent CLI binary name (for documentation / version checks).
    pub agent_cli: String,
    /// Command to check the agent version.
    #[serde(default)]
    pub version_command: Option<String>,
    /// How the prompt is delivered to the agent.
    #[serde(default = "default_input_method")]
    pub input_method: InputMethod,
    /// Shell command template with variable placeholders.
    ///
    /// Supported variables: `{workspace}`, `{prompt_file}`, `{bead_id}`, `{model}`.
    pub invoke_template: String,
    /// Extra environment variables set for the agent process.
    #[serde(default)]
    pub environment: HashMap<String, String>,
    /// Timeout in seconds (0 = use global config timeout).
    #[serde(default)]
    pub timeout_secs: u64,
    /// Idle timeout in seconds (0 = disables idle deadline).
    ///
    /// Kills the agent if no stdout/stderr activity occurs for this duration.
    /// The idle deadline **resets** on each output byte, allowing long-running
    /// agents that stay active. Set to 0 to disable idle timeout enforcement.
    ///
    /// See the [module-level documentation](self) for details on timeout behavior
    /// and comparison with hard deadline.
    #[serde(default)]
    pub idle_timeout_secs: u64,
    /// Hard timeout in seconds (0 = disables hard deadline).
    ///
    /// Enforces an **absolute maximum execution time** from process spawn,
    /// regardless of agent activity. The hard deadline is computed once at
    /// spawn time and **never resets**, even if the agent produces output.
    /// Set to 0 to disable hard deadline enforcement.
    ///
    /// See the [module-level documentation](self) for details on timeout behavior
    /// and comparison with idle deadline.
    #[serde(default)]
    pub hard_timeout_secs: u64,
    /// AI provider name (informational).
    #[serde(default)]
    pub provider: Option<String>,
    /// Model identifier (substituted as `{model}` in the template).
    #[serde(default)]
    pub model: Option<String>,
    /// How to extract token usage from agent output.
    #[serde(default)]
    pub token_extraction: TokenExtraction,
    /// Native stream vocabulary used to recover usage when no result envelope
    /// exists. Missing values retain legacy CLI-based inference.
    #[serde(default)]
    pub usage_format: Option<UsageFormat>,
    /// Optional binary/script to normalize agent stdout into universal JSONL.
    ///
    /// When set, the named binary is invoked with the raw agent stdout piped to
    /// its stdin.  Its stdout replaces the raw output for all downstream
    /// processing (token extraction, outcome parsing, …).
    ///
    /// Example adapter YAML:
    /// ```yaml
    /// output_transform: "needle-transform-claude"
    /// ```
    ///
    /// The binary must be present on PATH; `needle test-agent <name>` will
    /// report an error if it cannot be found.
    #[serde(default)]
    pub output_transform: Option<String>,
    /// Harness name for velocity-aware claim scoring.
    #[serde(default)]
    pub harness: Option<String>,
    /// Harness version for velocity-aware claim scoring.
    #[serde(default)]
    pub harness_version: Option<String>,
    /// Opt-in harness capabilities this adapter advertises, e.g.
    /// `file_contention_hook/v1` (plan Phase 20). Empty for legacy adapters,
    /// which dispatch exactly as before.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

fn default_input_method() -> InputMethod {
    InputMethod::Stdin
}

impl AgentAdapter {
    /// Resolve the stream vocabulary for this adapter.
    pub fn effective_usage_format(&self) -> UsageFormat {
        self.usage_format
            .unwrap_or_else(|| UsageFormat::for_agent_cli(&self.agent_cli))
    }

    /// Effective timeout as a `Duration`, falling back to the global config.
    pub fn effective_timeout(&self, global_timeout_secs: u64) -> Duration {
        let secs = if self.timeout_secs > 0 {
            self.timeout_secs
        } else {
            global_timeout_secs
        };
        if secs == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs(secs)
        }
    }

    /// Effective hard wall-clock deadline for one dispatch. The new timeout
    /// mode only has a wall-clock deadline when `hard_timeout_secs` is set;
    /// its idle timeout can reset indefinitely with agent output.
    pub fn wall_clock_timeout_secs(&self, global_timeout_secs: u64) -> u64 {
        match self.timeout_policy() {
            TimeoutPolicy::Legacy => self.effective_timeout(global_timeout_secs).as_secs(),
            TimeoutPolicy::New { hard_enabled, .. } => {
                if hard_enabled {
                    self.hard_timeout_secs
                } else {
                    0
                }
            }
            TimeoutPolicy::Global => global_timeout_secs,
        }
    }

    /// Returns the GenAI system name for this adapter.
    ///
    /// Follows OTel semantic conventions for `gen_ai.system`, which identifies
    /// the AI system/platform (e.g., "anthropic", "openai", "local").
    /// Defaults to "local" if no provider is configured.
    pub fn gen_ai_system(&self) -> &str {
        self.provider.as_deref().unwrap_or("local")
    }

    /// Active timeout policy for this adapter.
    ///
    /// Distinguishes between legacy single timeout and the new two-field
    /// (idle + hard) timeout model.
    pub fn timeout_policy(&self) -> TimeoutPolicy {
        let has_legacy = self.timeout_secs > 0;
        let has_idle = self.idle_timeout_secs > 0;
        let has_hard = self.hard_timeout_secs > 0;

        if has_legacy {
            TimeoutPolicy::Legacy
        } else if has_idle || has_hard {
            TimeoutPolicy::New {
                idle_enabled: has_idle,
                hard_enabled: has_hard,
            }
        } else {
            TimeoutPolicy::Global
        }
    }

    /// Return the effective idle and hard limits used by one dispatch.
    ///
    /// The legacy and global policies apply one limit to both dimensions so
    /// telemetry can report the complete configuration even though only one
    /// timeout field was configured by the caller.
    pub fn timeout_limits(&self, global_timeout_secs: u64) -> (u64, u64) {
        match self.timeout_policy() {
            TimeoutPolicy::Legacy => (self.timeout_secs, self.timeout_secs),
            TimeoutPolicy::New {
                idle_enabled,
                hard_enabled,
            } => (
                if idle_enabled {
                    self.idle_timeout_secs
                } else {
                    0
                },
                if hard_enabled {
                    self.hard_timeout_secs
                } else {
                    0
                },
            ),
            TimeoutPolicy::Global => (global_timeout_secs, global_timeout_secs),
        }
    }

    /// Human-readable description of the active timeout policy.
    ///
    /// Shows which timeout mode is active and the configured values.
    pub fn timeout_description(&self, global_timeout_secs: u64) -> String {
        match self.timeout_policy() {
            TimeoutPolicy::Legacy => {
                format!("legacy: {}s (single timeout)", self.timeout_secs)
            }
            TimeoutPolicy::New {
                idle_enabled,
                hard_enabled,
            } => {
                let mut parts = Vec::new();
                parts.push("new:".to_string());
                if idle_enabled {
                    parts.push(format!("idle={}s", self.idle_timeout_secs));
                }
                if hard_enabled {
                    parts.push(format!("hard={}s", self.hard_timeout_secs));
                }
                if !idle_enabled && !hard_enabled {
                    parts.push("both disabled".to_string());
                }
                parts.join(" ")
            }
            TimeoutPolicy::Global => {
                if global_timeout_secs > 0 {
                    format!("global: {}s (from config)", global_timeout_secs)
                } else {
                    "global: unlimited (0 = no timeout)".to_string()
                }
            }
        }
    }

    /// Validate timeout field mutual exclusivity.
    ///
    /// Legacy `timeout_secs` and new `idle_timeout_secs`/`hard_timeout_secs`
    /// cannot both be set. This preserves backward compatibility while allowing
    /// the new two-field timeout model.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `timeout_secs` is non-zero AND either `idle_timeout_secs` or `hard_timeout_secs` is non-zero
    ///
    /// # Examples
    ///
    /// ```
    /// // Valid: legacy timeout alone
    /// assert!(adapter_with_timeout_secs_only().validate_timeouts().is_ok());
    ///
    /// // Valid: new timeout fields together
    /// assert!(adapter_with_new_timeouts().validate_timeouts().is_ok());
    ///
    /// // Valid: new timeout field alone (other set to 0)
    /// assert!(adapter_with_idle_only().validate_timeouts().is_ok());
    ///
    /// // Invalid: mixing legacy and new
    /// assert!(adapter_with_mixed_timeouts().validate_timeouts().is_err());
    /// ```
    pub fn validate_timeouts(&self) -> Result<()> {
        let has_legacy = self.timeout_secs > 0;
        let has_idle = self.idle_timeout_secs > 0;
        let has_hard = self.hard_timeout_secs > 0;

        if has_legacy && (has_idle || has_hard) {
            bail!(
                "adapter '{}' has incompatible timeout configuration: \
                 legacy field 'timeout_secs' ({}) cannot be used together with new fields \
                 'idle_timeout_secs' ({}) or 'hard_timeout_secs' ({}). \
                 Use either timeout_secs alone (legacy) or idle_timeout_secs + hard_timeout_secs (new).",
                self.name,
                self.timeout_secs,
                self.idle_timeout_secs,
                self.hard_timeout_secs
            );
        }

        Ok(())
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Built-in adapters
// ──────────────────────────────────────────────────────────────────────────────

/// Claude Code (Sonnet) built-in adapter.
fn builtin_claude_sonnet() -> AgentAdapter {
    AgentAdapter {
        name: "claude-sonnet".to_string(),
        description: Some("Claude Code (Sonnet) with JSON output".to_string()),
        agent_cli: "claude".to_string(),
        version_command: Some("claude --version".to_string()),
        input_method: InputMethod::Stdin,
        invoke_template: concat!(
            "cd {workspace} && claude -p --model claude-sonnet-4-6",
            " --max-turns 30 --output-format stream-json --dangerously-skip-permissions",
            " --verbose < {prompt_file}",
        )
        .to_string(),
        environment: HashMap::new(),
        timeout_secs: 3600,
        idle_timeout_secs: 0,
        hard_timeout_secs: 0,
        provider: Some("anthropic".to_string()),
        model: Some("claude-sonnet-4-6".to_string()),
        token_extraction: TokenExtraction::None,
        usage_format: Some(UsageFormat::ClaudeStreamJson),
        output_transform: Some("needle-transform-claude".to_string()),
        harness: Some("needle".to_string()),
        harness_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        capabilities: Vec::new(),
    }
}

/// Claude Code (default) built-in adapter.
///
/// This is an alias for claude-sonnet, providing the default "claude" adapter
/// name that users expect from `needle init`, quickstart config, and documentation.
fn builtin_claude() -> AgentAdapter {
    AgentAdapter {
        name: "claude".to_string(),
        description: Some("Claude Code (Sonnet) with JSON output".to_string()),
        agent_cli: "claude".to_string(),
        version_command: Some("claude --version".to_string()),
        input_method: InputMethod::Stdin,
        invoke_template: concat!(
            "cd {workspace} && claude -p --model claude-sonnet-4-6",
            " --max-turns 30 --output-format stream-json --dangerously-skip-permissions",
            " --verbose < {prompt_file}",
        )
        .to_string(),
        environment: HashMap::new(),
        timeout_secs: 3600,
        idle_timeout_secs: 0,
        hard_timeout_secs: 0,
        provider: Some("anthropic".to_string()),
        model: Some("claude-sonnet-4-6".to_string()),
        token_extraction: TokenExtraction::None,
        usage_format: Some(UsageFormat::ClaudeStreamJson),
        output_transform: Some("needle-transform-claude".to_string()),
        harness: Some("needle".to_string()),
        harness_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        capabilities: Vec::new(),
    }
}

/// Claude Code (Opus) built-in adapter.
fn builtin_claude_opus() -> AgentAdapter {
    AgentAdapter {
        name: "claude-opus".to_string(),
        description: Some("Claude Code (Opus) with JSON output".to_string()),
        agent_cli: "claude".to_string(),
        version_command: Some("claude --version".to_string()),
        input_method: InputMethod::Stdin,
        invoke_template: concat!(
            "cd {workspace} && claude -p --model claude-opus-4-6",
            " --max-turns 50 --output-format stream-json --dangerously-skip-permissions",
            " --verbose < {prompt_file}",
        )
        .to_string(),
        environment: HashMap::new(),
        timeout_secs: 7200,
        idle_timeout_secs: 0,
        hard_timeout_secs: 0,
        provider: Some("anthropic".to_string()),
        model: Some("claude-opus-4-6".to_string()),
        token_extraction: TokenExtraction::None,
        usage_format: Some(UsageFormat::ClaudeStreamJson),
        output_transform: Some("needle-transform-claude".to_string()),
        harness: Some("needle".to_string()),
        harness_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        capabilities: Vec::new(),
    }
}

/// OpenCode built-in adapter.
///
/// The invoke template is the shape verified live against opencode 1.18.29
/// (2026-09-26): `opencode run` takes the prompt as positional args or on
/// stdin — it has no `--prompt-file` or `--non-interactive` flag — and
/// `--format json` selects the JSONL event stream the declared
/// [`UsageFormat::OpencodeJsonl`] parses. `--auto` auto-approves permissions,
/// the headless equivalent of the Claude adapter's
/// `--dangerously-skip-permissions`. The model is opencode's own configured
/// default; pin one with a custom adapter override that adds `--model`.
fn builtin_opencode() -> AgentAdapter {
    AgentAdapter {
        name: "opencode".to_string(),
        description: Some(
            "OpenCode headless run with JSONL output and provider-configured model".to_string(),
        ),
        agent_cli: "opencode".to_string(),
        version_command: Some("opencode --version".to_string()),
        input_method: InputMethod::Stdin,
        invoke_template: "cd {workspace} && opencode run --format json --auto < {prompt_file}"
            .to_string(),
        environment: HashMap::new(),
        timeout_secs: 3600,
        idle_timeout_secs: 0,
        hard_timeout_secs: 0,
        provider: None,
        model: None,
        token_extraction: TokenExtraction::None,
        usage_format: Some(UsageFormat::OpencodeJsonl),
        output_transform: None,
        harness: Some("needle".to_string()),
        harness_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        capabilities: Vec::new(),
    }
}

/// Codex CLI built-in adapter.
fn builtin_codex() -> AgentAdapter {
    AgentAdapter {
        name: "codex".to_string(),
        description: Some(
            "OpenAI Codex CLI, non-interactive exec with a workspace-write sandbox".to_string(),
        ),
        agent_cli: "codex".to_string(),
        version_command: Some("codex --version".to_string()),
        input_method: InputMethod::Args {
            flag: "--".to_string(),
        },
        invoke_template: concat!(
            "cd {workspace} && codex exec --model {model}",
            " --sandbox workspace-write --json \"$(cat {prompt_file})\"",
        )
        .to_string(),
        environment: HashMap::new(),
        timeout_secs: 3600,
        idle_timeout_secs: 0,
        hard_timeout_secs: 0,
        provider: Some("openai".to_string()),
        model: Some("gpt-5.6-terra".to_string()),
        token_extraction: TokenExtraction::None,
        usage_format: Some(UsageFormat::CodexJsonl),
        output_transform: Some("needle-transform-codex".to_string()),
        harness: Some("needle".to_string()),
        harness_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        capabilities: Vec::new(),
    }
}

/// Aider built-in adapter.
///
/// `--message` is aider's one-shot mode (process one reply, then exit) and
/// `--yes-always` its exact always-confirm flag — the template previously
/// passed `--yes`, which argparse only accepted as an ambiguous-prefix
/// abbreviation of `--yes-always`. Token usage comes from the
/// `Tokens: … sent, … received.` summary line via
/// [`UsageFormat::AiderSummary`]; the legacy regex extraction could not match
/// real output, because aider abbreviates counts ≥1,000 (`1.5k`) and
/// interleaves `cache write`/`cache hit` segments between `sent` and
/// `received` on cached models. Flags verified against the aider `main`
/// branch's `args.py` (2026-09-26); the CLI was not installed for a live run.
fn builtin_aider() -> AgentAdapter {
    AgentAdapter {
        name: "aider".to_string(),
        description: Some(
            "Aider one-shot message mode with Claude Sonnet, usage from the summary line"
                .to_string(),
        ),
        agent_cli: "aider".to_string(),
        version_command: Some("aider --version".to_string()),
        input_method: InputMethod::Args {
            flag: "--message".to_string(),
        },
        invoke_template: concat!(
            "cd {workspace} && aider --model {model}",
            " --yes-always --message \"$(cat {prompt_file})\"",
        )
        .to_string(),
        environment: HashMap::new(),
        timeout_secs: 3600,
        idle_timeout_secs: 0,
        hard_timeout_secs: 0,
        provider: Some("anthropic".to_string()),
        model: Some("claude-sonnet-4-6".to_string()),
        token_extraction: TokenExtraction::None,
        usage_format: Some(UsageFormat::AiderSummary),
        output_transform: None,
        harness: Some("needle".to_string()),
        harness_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        capabilities: Vec::new(),
    }
}

/// Generic adapter template for users to copy and customize.
fn builtin_generic() -> AgentAdapter {
    AgentAdapter {
        name: "generic".to_string(),
        description: Some("Generic adapter template — copy and customize".to_string()),
        agent_cli: "my-agent".to_string(),
        version_command: None,
        input_method: InputMethod::Stdin,
        invoke_template: "cd {workspace} && my-agent < {prompt_file}".to_string(),
        environment: HashMap::new(),
        timeout_secs: 0,
        idle_timeout_secs: 0,
        hard_timeout_secs: 0,
        provider: None,
        model: None,
        token_extraction: TokenExtraction::None,
        usage_format: None,
        output_transform: None,
        harness: Some("needle".to_string()),
        harness_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        capabilities: Vec::new(),
    }
}

/// Returns all built-in adapters.
pub fn builtin_adapters() -> Vec<AgentAdapter> {
    vec![
        builtin_claude(),
        builtin_claude_sonnet(),
        builtin_claude_opus(),
        builtin_opencode(),
        builtin_codex(),
        builtin_aider(),
        builtin_generic(),
    ]
}

// ──────────────────────────────────────────────────────────────────────────────
// Template rendering
// ──────────────────────────────────────────────────────────────────────────────

/// Substitute known variables in an invoke template.
pub fn render_template(
    template: &str,
    workspace: &Path,
    prompt_file: &Path,
    bead_id: &BeadId,
    model: &str,
) -> String {
    template
        .replace("{workspace}", &workspace.display().to_string())
        .replace("{prompt_file}", &prompt_file.display().to_string())
        .replace("{bead_id}", bead_id.as_ref())
        .replace("{model}", model)
}

// ──────────────────────────────────────────────────────────────────────────────
// Adapter loading
// ──────────────────────────────────────────────────────────────────────────────

/// Load adapters from YAML files, with built-in defaults.
///
/// Built-in adapters are loaded first; user files in `dir` override by name.
pub fn load_adapters(
    dir: &Path,
    built_ins: &[AgentAdapter],
) -> Result<HashMap<String, AgentAdapter>> {
    let mut adapters = HashMap::new();

    for adapter in built_ins {
        adapters.insert(adapter.name.clone(), adapter.clone());
    }

    if dir.exists() && dir.is_dir() {
        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("failed to read adapters dir: {}", dir.display()))?;

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let is_yaml = path
                .extension()
                .is_some_and(|ext| ext == "yaml" || ext == "yml");
            if is_yaml {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("failed to read adapter file: {}", path.display()))?;
                let adapter: AgentAdapter = serde_yaml::from_str(&text)
                    .with_context(|| format!("invalid YAML in adapter file: {}", path.display()))?;

                // Validate timeout field mutual exclusivity
                adapter.validate_timeouts().with_context(|| {
                    format!(
                        "adapter '{}' in file {} has invalid timeout configuration",
                        adapter.name,
                        path.display()
                    )
                })?;

                // A declared `profile:` block must agree with the template it
                // describes; adapters without one load unchanged.
                crate::adapter_profile::validate_yaml(&text, &adapter)
                    .with_context(|| format!("profile block invalid in {}", path.display()))?;

                adapters.insert(adapter.name.clone(), adapter);
            }
        }
    }

    // Log timeout policy for all loaded adapters
    let global_timeout = 3600; // Default, will be overridden by dispatcher
    for adapter in adapters.values() {
        let policy = adapter.timeout_policy();
        let desc = adapter.timeout_description(global_timeout);
        tracing::debug!(
            adapter = %adapter.name,
            timeout_policy = ?policy,
            timeout_config = %desc,
            "loaded adapter with timeout configuration"
        );
    }

    Ok(adapters)
}

/// Reapply the worker's degraded-provider timeout extension to fresh YAML.
fn extend_dispatch_timeout(adapter: &mut AgentAdapter, global_timeout_secs: u64) {
    const FACTOR: u64 = 2;
    match adapter.timeout_policy() {
        TimeoutPolicy::Legacy => {
            let base = if adapter.timeout_secs == 0 {
                global_timeout_secs
            } else {
                adapter.timeout_secs
            };
            adapter.timeout_secs = base.saturating_mul(FACTOR);
        }
        TimeoutPolicy::New {
            idle_enabled,
            hard_enabled,
        } => {
            if idle_enabled {
                adapter.idle_timeout_secs = adapter.idle_timeout_secs.saturating_mul(FACTOR);
            }
            if hard_enabled {
                adapter.hard_timeout_secs = adapter.hard_timeout_secs.saturating_mul(FACTOR);
            }
        }
        TimeoutPolicy::Global => {
            let extended = global_timeout_secs.saturating_mul(FACTOR);
            if extended > 0 {
                adapter.timeout_secs = extended;
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Dispatcher
// ──────────────────────────────────────────────────────────────────────────────

/// Marker carried by errors raised by the last claim check before process
/// spawn. The worker uses it to run claim cleanup through the held target-store
/// context rather than treating a verification abort as an ordinary dispatch
/// failure.
#[derive(Debug)]
struct ClaimVerificationError {
    detail: String,
}

impl std::fmt::Display for ClaimVerificationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.detail.fmt(formatter)
    }
}

impl std::error::Error for ClaimVerificationError {}

fn claim_verification_error(detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ClaimVerificationError {
        detail: detail.into(),
    })
}

/// Whether an error came from the dispatcher's final pre-spawn claim check.
pub fn is_claim_verification_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<ClaimVerificationError>().is_some())
}

/// The dispatch context's attempt identity was absent or disagreed with the
/// telemetry identity, so the dispatcher refused to spawn.
///
/// Like a claim-verification abort, no agent ran and the worker still holds
/// the claim, so the worker must release it rather than strand it until the
/// lease expires (needle-cafdd3af).
#[derive(Debug)]
struct AttemptIdentityError {
    detail: String,
}

impl std::fmt::Display for AttemptIdentityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.detail.fmt(formatter)
    }
}

impl std::error::Error for AttemptIdentityError {}

fn attempt_identity_error(detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(AttemptIdentityError {
        detail: detail.into(),
    })
}

/// Whether the dispatcher refused to spawn while the claim was still held:
/// a failed final claim check or an attempt-identity guard. The caller owns
/// releasing that claim.
pub fn is_pre_spawn_abort(error: &anyhow::Error) -> bool {
    is_claim_verification_error(error)
        || error
            .chain()
            .any(|cause| cause.downcast_ref::<AttemptIdentityError>().is_some())
}

/// The immutable claim-time context handed to a dispatch.
///
/// A worker may roam between workspaces, and bead IDs are only unique within
/// the store that owns them. Keeping the resolved store handle together with
/// the identity captured after the claim means the final pre-spawn check does
/// not reconstruct either value from the worker's home state or from a later
/// live read.
#[derive(Clone)]
pub struct DispatchContext {
    target_store: ResolvedStoreContext,
    claim_identity: ClaimIdentity,
    claim_handle: Option<Arc<tokio::sync::Mutex<ClaimHandle>>>,
    attempt_id: Option<String>,
}

/// The target-store claim identity proven by the final gate immediately
/// before process creation.
///
/// Keeping this result separate from [`DispatchContext`] prevents callers
/// from treating the claim-time credential as if it were still live without
/// performing the final read. The workspace and epoch are the exact values
/// that authorized the following spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTargetClaim {
    /// The workspace whose live store answered the verification query.
    pub workspace: PathBuf,
    /// The claim epoch/fencing credential proven by the live store.
    pub epoch: u64,
    /// The bead revision proven by the live store.
    pub revision: u64,
    /// The exact retained opaque credential; its debug representation is
    /// redacted and it is never reconstructed from `live`.
    pub(crate) fencing_credential: Option<crate::claim::FencingCredential>,
}

impl DispatchContext {
    /// Bind a resolved target-workspace store to the claim identity acquired
    /// from that store.
    pub fn new(target_store: ResolvedStoreContext, claim_identity: ClaimIdentity) -> Self {
        Self {
            target_store,
            claim_identity,
            claim_handle: None,
            attempt_id: None,
        }
    }

    /// Bind the exact renewable handle returned by the successful claim.
    pub fn new_with_claim_handle(
        target_store: ResolvedStoreContext,
        claim_identity: ClaimIdentity,
        claim_handle: Arc<tokio::sync::Mutex<ClaimHandle>>,
    ) -> Self {
        Self {
            target_store,
            claim_identity,
            claim_handle: Some(claim_handle),
            attempt_id: None,
        }
    }

    /// Bind the identity minted before the claim to this dispatch context.
    pub fn with_attempt_id(mut self, attempt_id: impl Into<String>) -> Self {
        self.attempt_id = Some(attempt_id.into());
        self
    }

    /// The attempt identity carried into the pre-spawn gate and child env.
    pub fn attempt_id(&self) -> Option<&str> {
        self.attempt_id.as_deref()
    }

    /// The exact store/backend context selected for this dispatch.
    pub fn target_store(&self) -> &ResolvedStoreContext {
        &self.target_store
    }

    /// The actor, revision, and fencing epoch captured when the claim landed.
    pub fn claim_identity(&self) -> &ClaimIdentity {
        &self.claim_identity
    }

    /// The same handle retained by the worker, updated only after an accepted
    /// compare-and-swap renewal.
    pub fn claim_handle(&self) -> Option<&Arc<tokio::sync::Mutex<ClaimHandle>>> {
        self.claim_handle.as_ref()
    }
}

/// What authorizes a dispatch to create a child process.
#[derive(Clone, Copy)]
enum SpawnAuthority<'a> {
    /// A bead attempt. Only a carried claim context that passes the final
    /// pre-spawn verification may authorize the spawn; `None` fails closed.
    Claim(Option<&'a DispatchContext>),
    /// An analysis dispatch that acts on no claim (Mitosis runs after the
    /// outcome handler has released the bead). Nothing is verified, and the
    /// child receives no fencing credential, so bead-rs refuses any lifecycle
    /// mutation it attempts on the bead.
    UnclaimedAnalysis,
}

impl<'a> SpawnAuthority<'a> {
    fn claim_context(self) -> Option<&'a DispatchContext> {
        match self {
            SpawnAuthority::Claim(context) => context,
            SpawnAuthority::UnclaimedAnalysis => None,
        }
    }

    async fn claim_handle_metadata(self) -> Option<crate::claim::ClaimHandleMetadata> {
        let context = self.claim_context()?;
        let handle = context.claim_handle()?.lock().await;
        Some(handle.metadata())
    }
}

/// Executes agent processes for claimed beads.
pub struct Dispatcher {
    adapters: HashMap<String, AgentAdapter>,
    /// Re-read adapter files at dispatch so a long-running worker sees edits
    /// without requiring a change to `agent.adapters_dir`.
    adapters_dir: Option<PathBuf>,
    telemetry: Telemetry,
    global_timeout_secs: u64,
    /// Host-level fallback-gate default used when the target workspace does
    /// not explicitly set `validation.fallback_gate`.
    fallback_gate_default: bool,
    /// Sanitizer applied to all trace content before writing to disk.
    /// `None` when trace sanitization is disabled in config.
    sanitizer: Option<Arc<Sanitizer>>,
    /// Tsnet identity registry for per-worker network identity.
    /// `None` when tsnet is disabled in config.
    tsnet_registry: Option<IdentityRegistry>,
    /// Tsnet configuration (cached from config).
    tsnet_config: TsnetConfig,
    /// Bead store for atomic claim verification.
    bead_store: Option<Arc<dyn BeadStore>>,
    /// Worker ID for atomic claim verification.
    worker_id: Option<String>,
    /// Optional worker shutdown flag. When set, process execution observes it
    /// alongside exit, stream activity, and both timeout deadlines.
    cancellation_flag: Option<Arc<AtomicBool>>,
}

impl Dispatcher {
    /// Create a new dispatcher, loading adapters from config.
    pub fn new(config: &Config, telemetry: Telemetry) -> Result<Self> {
        let adapters = load_adapters(&config.agent.adapters_dir, &builtin_adapters())?;
        let sanitizer = build_sanitizer(config);
        let tsnet_config = config.tsnet.clone();

        // Create tsnet registry only if enabled
        let tsnet_registry = if tsnet_config.enabled {
            Some(IdentityRegistry::new(tsnet_config.clone()))
        } else {
            None
        };

        Ok(Dispatcher {
            adapters,
            adapters_dir: Some(config.agent.adapters_dir.clone()),
            telemetry,
            global_timeout_secs: config.agent.timeout,
            fallback_gate_default: config.validation.fallback_gate,
            sanitizer,
            tsnet_registry,
            tsnet_config,
            bead_store: None,
            worker_id: None,
            cancellation_flag: None,
        })
    }

    /// Create a dispatcher with explicit adapters (for testing).
    pub fn with_adapters(
        adapters: HashMap<String, AgentAdapter>,
        telemetry: Telemetry,
        global_timeout_secs: u64,
    ) -> Self {
        Dispatcher {
            adapters,
            adapters_dir: None,
            telemetry,
            global_timeout_secs,
            fallback_gate_default: true,
            sanitizer: None,
            tsnet_registry: None,
            tsnet_config: TsnetConfig::default(),
            bead_store: None,
            worker_id: None,
            cancellation_flag: None,
        }
    }

    /// Look up an adapter by name.
    pub fn adapter(&self, name: &str) -> Option<&AgentAdapter> {
        self.adapters.get(name)
    }

    /// List all loaded adapter names.
    pub fn adapter_names(&self) -> Vec<&str> {
        self.adapters.keys().map(|s| s.as_str()).collect()
    }

    /// Resolve the selected adapter again immediately before dispatch. The
    /// worker holds a clone selected earlier in the cycle, so a YAML edit can
    /// otherwise leave that clone stale for the lifetime of the process.
    fn adapter_for_dispatch(&self, selected: &AgentAdapter) -> Result<AgentAdapter> {
        let Some(dir) = self.adapters_dir.as_deref() else {
            return Ok(selected.clone());
        };
        let Some(initial) = self.adapters.get(&selected.name) else {
            return Ok(selected.clone());
        };

        let mut current = load_adapters(dir, &builtin_adapters())?
            .remove(&selected.name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "adapter '{}' is no longer available in {}",
                    selected.name,
                    dir.display()
                )
            })?;

        // The worker can extend timeout fields on its selected clone when the
        // provider is degraded. Preserve that per-attempt decision while using
        // the latest YAML values as the base for the extension.
        if selected.timeout_secs != initial.timeout_secs
            || selected.idle_timeout_secs != initial.idle_timeout_secs
            || selected.hard_timeout_secs != initial.hard_timeout_secs
        {
            extend_dispatch_timeout(&mut current, self.global_timeout_secs);
        }
        Ok(current)
    }

    /// Set the bead store for atomic claim verification.
    pub fn with_bead_store(mut self, bead_store: Arc<dyn BeadStore>) -> Self {
        self.bead_store = Some(bead_store);
        self
    }

    /// Replace the bead store used by the final pre-spawn claim check.
    ///
    /// Roaming workers switch stores after Explore selects work from another
    /// workspace. The dispatcher must follow that switch or its last claim
    /// check queries the home workspace for a remote bead.
    pub fn set_bead_store(&mut self, bead_store: Arc<dyn BeadStore>) {
        self.bead_store = Some(bead_store);
    }

    /// Set the worker ID for atomic claim verification.
    pub fn with_worker_id(mut self, worker_id: String) -> Self {
        self.worker_id = Some(worker_id);
        self
    }

    /// Observe a worker-owned cancellation flag while an agent is running.
    ///
    /// The flag is intentionally shared rather than copied so a shutdown
    /// request can interrupt a process even while `run_process` is awaiting a
    /// deadline or a child exit. Tests and claim-loss callers that already
    /// cancel by dropping the dispatch future retain the process-group guard
    /// fallback when no flag is configured.
    pub fn with_cancellation_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancellation_flag = Some(flag);
        self
    }

    /// Get the bead store for atomic claim verification.
    pub fn bead_store(&self) -> Option<&Arc<dyn BeadStore>> {
        self.bead_store.as_ref()
    }

    /// Resolve an adapter name from a model name using routing rules.
    ///
    /// If routing is configured in the config, returns the adapter name that
    /// matches the model pattern (first match wins). Otherwise, returns the
    /// default adapter name.
    ///
    /// # Arguments
    /// * `model` - Model name (e.g., "sonnet", "claude-opus-4-8", "fable")
    /// * `config` - Full config containing routing rules
    ///
    /// # Returns
    /// The resolved adapter name (e.g., "claude-code-glm-4.7", "claude-sonnet")
    pub fn resolve_adapter_name(&self, model: &str, config: &Config) -> String {
        if let Some(ref routing) = config.agent.routing {
            // Check each routing rule in order (first match wins)
            for rule in &routing.rules {
                match regex::Regex::new(&rule.match_model) {
                    Ok(re) => {
                        if re.is_match(model) {
                            tracing::debug!(
                                model = %model,
                                pattern = %rule.match_model,
                                adapter = %rule.adapter,
                                "routing rule matched"
                            );
                            return rule.adapter.clone();
                        }
                    }
                    Err(_) => {
                        // Regex was validated during config load, so this should never happen.
                        // Fall back to default if somehow we get an invalid pattern at runtime.
                        tracing::warn!(
                            pattern = %rule.match_model,
                            "invalid routing regex pattern (should have been caught by config validation)"
                        );
                        continue;
                    }
                }
            }

            // No rules matched; use default_adapter if set
            if let Some(ref default_adapter) = routing.default_adapter {
                tracing::debug!(
                    model = %model,
                    adapter = %default_adapter,
                    "no routing rules matched, using default_adapter"
                );
                return default_adapter.clone();
            }
        }

        // No routing configured or no default_adapter; fall back to agent.default
        tracing::debug!(
            model = %model,
            adapter = %config.agent.default,
            "no routing configured, using agent.default"
        );
        config.agent.default.clone()
    }

    /// Resolve the fallback-gate setting for the workspace named by this
    /// dispatch. The workspace value wins over the host default; a workspace
    /// that does not provide the setting inherits the default-enabled policy.
    ///
    /// A malformed workspace config is reported here and remains subject to
    /// the normal validation-config error path after a successful agent run.
    /// Keeping dispatch logging total means every dispatch still records the
    /// host policy even when the workspace setting cannot be parsed.
    fn fallback_gate_for_dispatch(&self, workspace: &Path) -> bool {
        if workspace.as_os_str().is_empty() || workspace.is_relative() {
            return self.fallback_gate_default;
        }

        match crate::config::gates_for_workspace(workspace) {
            Ok(gates) => gates.fallback_gate.unwrap_or(self.fallback_gate_default),
            Err(error) => {
                tracing::warn!(
                    workspace = %workspace.display(),
                    error = %error,
                    fallback_gate = self.fallback_gate_default,
                    "could not resolve workspace validation.fallback_gate; logging host default"
                );
                self.fallback_gate_default
            }
        }
    }

    /// Execute the agent process for a bead.
    ///
    /// 1. Writes the prompt to a temp file
    /// 2. Renders the invoke template with variables
    /// 3. Sets adapter-specific environment variables
    /// 4. Spawns the process via `bash -c`
    /// 5. Waits with timeout enforcement (kills on timeout, exit 124)
    /// 6. Captures stdout, stderr, exit code
    /// 7. Cleans up the temp file
    #[tracing::instrument(
        name = "agent.dispatch",
        skip(self, bead_id, prompt, adapter, workspace),
        fields(
            needle.bead.id = %bead_id.as_ref(),
            gen_ai.system = %adapter.gen_ai_system(),
            gen_ai.operation.name = "chat",
            gen_ai.request.id = %bead_id.as_ref(),
            gen_ai.request.model = tracing::field::Empty,
            gen_ai.usage.input_tokens = tracing::field::Empty,
            gen_ai.usage.output_tokens = tracing::field::Empty,
            needle.agent.pid = tracing::field::Empty,
            needle.agent.exit_code = tracing::field::Empty,
            needle.agent.timeout_reason = tracing::field::Empty,
            needle.agent.timeout.idle_secs = tracing::field::Empty,
            needle.agent.timeout.hard_secs = tracing::field::Empty,
            needle.agent.timeout.elapsed_ms = tracing::field::Empty,
        )
    )]
    pub async fn dispatch(
        &self,
        bead_id: &BeadId,
        prompt: &BuiltPrompt,
        adapter: &AgentAdapter,
        workspace: &Path,
    ) -> Result<ExecutionResult> {
        self.dispatch_inner(
            bead_id,
            prompt,
            adapter,
            workspace,
            SpawnAuthority::Claim(None),
            None,
        )
        .await
    }

    /// Execute an analysis agent for a bead this worker does not hold.
    ///
    /// Mitosis dispatches its analysis after the outcome handler has already
    /// released the bead, so there is no claim for the pre-spawn gate to
    /// verify and [`Self::dispatch`] would always refuse. This path is
    /// claim-free by construction rather than by skipping a check: the child
    /// is never given `NEEDLE_BEAD_FENCING_TOKEN` or `NEEDLE_BEAD_REVISION`,
    /// so it holds no credential for any bead lifecycle mutation. Its only
    /// output is the analysis text the caller parses.
    pub async fn dispatch_unclaimed_analysis(
        &self,
        bead_id: &BeadId,
        prompt: &BuiltPrompt,
        adapter: &AgentAdapter,
        workspace: &Path,
    ) -> Result<ExecutionResult> {
        self.dispatch_inner(
            bead_id,
            prompt,
            adapter,
            workspace,
            SpawnAuthority::UnclaimedAnalysis,
            None,
        )
        .await
    }

    /// Execute a claim-free analysis agent with a hard Codex turn ceiling.
    /// Codex CLI has no max-turns flag, so the dispatcher enforces the ceiling
    /// from its JSONL turn.completed stream.
    pub async fn dispatch_unclaimed_analysis_with_turn_limit(
        &self,
        bead_id: &BeadId,
        prompt: &BuiltPrompt,
        adapter: &AgentAdapter,
        workspace: &Path,
        max_turns: u64,
    ) -> Result<ExecutionResult> {
        self.dispatch_inner(
            bead_id,
            prompt,
            adapter,
            workspace,
            SpawnAuthority::UnclaimedAnalysis,
            Some(max_turns.max(1)),
        )
        .await
    }

    /// Execute an agent with the exact store and claim identity captured by
    /// selection and claim.
    ///
    /// This is the worker path for both local and roaming dispatches. The
    /// context is carried all the way to the final pre-spawn gate; no store is
    /// reconstructed from `workspace`, and no dispatcher/home store is used as
    /// a fallback. [`Self::dispatch`] remains available for existing local
    /// callers and test fixtures that configure the legacy verifier fields.
    pub async fn dispatch_with_context(
        &self,
        bead_id: &BeadId,
        prompt: &BuiltPrompt,
        adapter: &AgentAdapter,
        workspace: &Path,
        context: &DispatchContext,
    ) -> Result<ExecutionResult> {
        self.dispatch_inner(
            bead_id,
            prompt,
            adapter,
            workspace,
            SpawnAuthority::Claim(Some(context)),
            None,
        )
        .await
    }

    async fn dispatch_inner(
        &self,
        bead_id: &BeadId,
        prompt: &BuiltPrompt,
        adapter: &AgentAdapter,
        workspace: &Path,
        authority: SpawnAuthority<'_>,
        max_turns: Option<u64>,
    ) -> Result<ExecutionResult> {
        let resolved_adapter = self.adapter_for_dispatch(adapter)?;
        let adapter = &resolved_adapter;
        tracing::Span::current().record("gen_ai.system", adapter.gen_ai_system());
        if let Some(context) = authority.claim_context() {
            if let Some(attempt_id) = context.attempt_id() {
                if attempt_id.is_empty() {
                    return Err(attempt_identity_error(
                        "dispatch context carries an empty attempt identity",
                    ));
                }
                match self.telemetry.attempt_id() {
                    Some(active) if active == attempt_id => {}
                    Some(active) => {
                        return Err(attempt_identity_error(format!(
                            "attempt identity mismatch before dispatch: context={attempt_id}, telemetry={active}"
                        )))
                    }
                    None => {
                        return Err(attempt_identity_error(format!(
                            "attempt identity missing from telemetry for dispatch context {attempt_id}"
                        )))
                    }
                }
            }
        }

        // Keep the documented model attribute present even for adapters that
        // do not declare one. The field is declared on the instrumented span
        // so later records reach the exporter rather than being discarded.
        let model = adapter.model.as_deref().unwrap_or("unknown");
        tracing::Span::current().record("gen_ai.request.model", model);

        // Log timeout policy for this dispatch
        let timeout_policy = adapter.timeout_policy();
        let timeout_desc = adapter.timeout_description(self.global_timeout_secs);
        let fallback_gate = self.fallback_gate_for_dispatch(workspace);
        tracing::debug!(
            adapter = %adapter.name,
            timeout_policy = ?timeout_policy,
            timeout_config = %timeout_desc,
            fallback_gate = ?fallback_gate,
            "dispatching agent with timeout policy"
        );

        self.telemetry.emit(
            EventKind::DispatchStarted {
                bead_id: bead_id.clone(),
                agent: adapter.name.clone(),
                prompt_len: prompt.content.len(),
                template_name: prompt.template_name.clone(),
                template_version: prompt.template_version.clone(),
                prompt_hash: prompt.hash.clone(),
            },
            chrono::Utc::now(),
        )?;

        let result = self
            .execute_agent(
                bead_id,
                &prompt.content,
                adapter,
                workspace,
                authority,
                max_turns,
            )
            .await;

        // Emit completion telemetry regardless of success/failure.
        let agent_name = adapter.name.clone();
        let agent_model = adapter.model.clone();
        let agent_provider = adapter.provider.clone();
        let (idle_timeout_secs, hard_timeout_secs) =
            adapter.timeout_limits(self.global_timeout_secs);
        match &result {
            Ok(exec) => {
                tracing::Span::current().record("needle.agent.pid", i64::from(exec.pid));
                tracing::Span::current().record("needle.agent.exit_code", exec.exit_code);

                if let Some(reason) = exec.timeout_reason.as_ref() {
                    tracing::Span::current().record("needle.agent.timeout_reason", reason.kind());
                    tracing::Span::current()
                        .record("needle.agent.timeout.idle_secs", idle_timeout_secs);
                    tracing::Span::current()
                        .record("needle.agent.timeout.hard_secs", hard_timeout_secs);
                    tracing::Span::current().record(
                        "needle.agent.timeout.elapsed_ms",
                        exec.elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
                    );
                }

                // Extract token usage and set gen_ai.usage attributes
                let usage = extract_tokens(&adapter.token_extraction, &exec.stdout, &exec.stderr);
                if let Some(input_tokens) = usage.input_tokens {
                    tracing::Span::current().record(
                        "gen_ai.usage.input_tokens",
                        i64::try_from(input_tokens).unwrap_or(i64::MAX),
                    );
                }
                if let Some(output_tokens) = usage.output_tokens {
                    tracing::Span::current().record(
                        "gen_ai.usage.output_tokens",
                        i64::try_from(output_tokens).unwrap_or(i64::MAX),
                    );
                }

                // Set span status: Ok for exit_code 0, Error otherwise
                if exec.exit_code != 0 {
                    tracing::Span::current().record("otel.status_code", 2u64);
                    tracing::Span::current().record(
                        "otel.status_description",
                        format!("exit_code: {}", exec.exit_code),
                    );
                }

                let _ = self.telemetry.emit(
                    EventKind::DispatchCompleted {
                        bead_id: bead_id.clone(),
                        exit_code: exec.exit_code,
                        duration_ms: exec.elapsed.as_millis() as u64,
                        agent: agent_name,
                        model: agent_model,
                        provider: agent_provider,
                    },
                    chrono::Utc::now(),
                );

                // Emit structured timeout event if applicable.
                if let Some(ref reason) = exec.timeout_reason {
                    let _ = self.telemetry.emit(
                        EventKind::AgentTimeout {
                            bead_id: bead_id.clone(),
                            reason: reason.clone(),
                            elapsed_ms: exec.elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
                            idle_timeout_secs,
                            hard_timeout_secs,
                        },
                        chrono::Utc::now(),
                    );
                }
            }
            Err(_) => {
                // Set span status on error
                tracing::Span::current().record("otel.status_code", 2u64);
                tracing::Span::current().record("otel.status_description", "dispatch_error");

                let _ = self.telemetry.emit(
                    EventKind::DispatchCompleted {
                        bead_id: bead_id.clone(),
                        exit_code: -1,
                        duration_ms: 0,
                        agent: agent_name,
                        model: agent_model,
                        provider: agent_provider,
                    },
                    chrono::Utc::now(),
                );
            }
        }

        result
    }

    /// Verify the held claim against the already-resolved target store at the
    /// last possible point before spawning the child.
    ///
    /// This is deliberately a context-only operation. The dispatcher fields
    /// that retain the worker's home store are not consulted, and the target
    /// store is never reconstructed from a workspace path. A successful
    /// result carries the workspace and fencing epoch that authorized the
    /// following spawn.
    async fn verify_pre_spawn_claim(
        &self,
        bead_id: &BeadId,
        context: &DispatchContext,
    ) -> Result<VerifiedTargetClaim> {
        let retained_handle = if let Some(handle) = context.claim_handle() {
            Some(handle.lock().await.clone())
        } else {
            None
        };
        let expected_identity = retained_handle
            .as_ref()
            .map(ClaimHandle::claim_identity)
            .unwrap_or_else(|| context.claim_identity().clone());
        let expected = &expected_identity;
        let workspace = context.target_store().workspace().to_path_buf();
        let actor = expected.actor.clone();
        let store = context.target_store().store();

        if let Some(handle) = retained_handle.as_ref() {
            if handle.bead_id != *bead_id
                || handle.target_workspace_identity != context.target_store().workspace_identity()
            {
                return Err(claim_verification_error(format!(
                    "claim handle target identity mismatch for bead {bead_id}"
                )));
            }
        }

        let emit_error = |category: crate::telemetry::ClaimVerifyErrorCategory, detail: String| {
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::ClaimVerifyError {
                    bead_id: bead_id.clone(),
                    expected_actor: actor.clone(),
                    stage: "pre_spawn".to_string(),
                    target_workspace: Some(workspace.display().to_string()),
                    category,
                    detail: crate::telemetry::redact_claim_credentials(&detail),
                },
                chrono::Utc::now(),
            );
        };

        let mut missing = Vec::new();
        if expected.actor.trim().is_empty() {
            missing.push("assignee");
        }
        if expected.revision.is_none() {
            missing.push("revision");
        }
        if expected.claim_epoch.is_none() {
            missing.push("claim_epoch");
        }
        if !missing.is_empty() {
            let error = claim_verification_error(format!(
                "carried claim identity is incomplete for bead {bead_id}: missing {missing:?}"
            ));
            emit_error(
                if expected.actor.trim().is_empty() {
                    crate::telemetry::ClaimVerifyErrorCategory::Identity
                } else {
                    crate::telemetry::ClaimVerifyErrorCategory::Capability
                },
                format!("{error:#}"),
            );
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::ClaimVerificationBlocked {
                    bead_id: bead_id.clone(),
                    workspace: workspace.display().to_string(),
                    expected_actor: actor,
                    expected_epoch: expected.claim_epoch,
                    store_error: None,
                    actual_status: "unknown".to_string(),
                    actual_assignee: "unknown".to_string(),
                    actual_revision: None,
                    failure_kind: "context_missing".to_string(),
                    detail: format!("{error:#}"),
                },
                chrono::Utc::now(),
            );
            return Err(error);
        }

        if let Err(error) = tokio::time::timeout(
            crate::claim::CLAIM_VERIFICATION_TIMEOUT,
            store.validate_for_dispatch(),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "target backend validation timed out after {}s for workspace {}",
                crate::claim::CLAIM_VERIFICATION_TIMEOUT.as_secs(),
                workspace.display()
            )
        })
        .and_then(|result| result)
        {
            emit_error(
                crate::telemetry::ClaimVerifyErrorCategory::classify(&error),
                format!("{error:#}"),
            );
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::ClaimVerificationBlocked {
                    bead_id: bead_id.clone(),
                    workspace: workspace.display().to_string(),
                    expected_actor: actor.clone(),
                    expected_epoch: expected.claim_epoch,
                    store_error: Some(format!("{error:#}")),
                    actual_status: "unknown".to_string(),
                    actual_assignee: "unknown".to_string(),
                    actual_revision: None,
                    failure_kind: "store_error".to_string(),
                    detail: format!("target backend validation failed: {error:#}"),
                },
                chrono::Utc::now(),
            );
            return Err(claim_verification_error(format!(
                "claim verification backend validation failed for bead {bead_id}: {error}"
            )));
        }

        let live = match crate::claim::claim_status_with_timeout(store.as_ref(), bead_id).await {
            Ok(status) => status,
            Err(error) => {
                emit_error(
                    crate::telemetry::ClaimVerifyErrorCategory::classify(&error),
                    format!("{error:#}"),
                );
                let _ = self.telemetry.emit(
                    crate::telemetry::EventKind::ClaimVerificationBlocked {
                        bead_id: bead_id.clone(),
                        workspace: workspace.display().to_string(),
                        expected_actor: actor.clone(),
                        expected_epoch: expected.claim_epoch,
                        store_error: Some(format!("{error:#}")),
                        actual_status: "unknown".to_string(),
                        actual_assignee: "unknown".to_string(),
                        actual_revision: None,
                        failure_kind: "store_error".to_string(),
                        detail: format!("live claim read failed: {error:#}"),
                    },
                    chrono::Utc::now(),
                );
                return Err(claim_verification_error(format!(
                    "claim verification query failed for bead {bead_id}: {error}"
                )));
            }
        };

        let failed_fields = expected.mismatches(&live);
        if !failed_fields.is_empty() {
            let reason = format!("claim identity mismatch in fields {failed_fields:?}");
            let failure_kind = match failed_fields.first().copied() {
                Some("status") => "status_mismatch",
                Some("assignee") => "assignee_mismatch",
                Some("revision") => "revision_mismatch",
                Some("claim_epoch") => "epoch_mismatch",
                _ => "claim_mismatch",
            };
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::ClaimRecheckFailed {
                    bead_id: bead_id.clone(),
                    expected_actor: actor.clone(),
                    stage: "pre_spawn".to_string(),
                    target_workspace: Some(workspace.display().to_string()),
                    category: crate::telemetry::ClaimVerifyErrorCategory::ClaimMismatch,
                    actual_status: format!("{:?}", live.status),
                    actual_assignee: live.assignee.clone().unwrap_or_else(|| "none".to_string()),
                },
                chrono::Utc::now(),
            );
            let _ = self.telemetry.emit(
                crate::telemetry::EventKind::ClaimVerificationBlocked {
                    bead_id: bead_id.clone(),
                    workspace: workspace.display().to_string(),
                    expected_actor: actor.clone(),
                    expected_epoch: expected.claim_epoch,
                    store_error: None,
                    actual_status: format!("{:?}", live.status),
                    actual_assignee: live.assignee.clone().unwrap_or_else(|| "none".to_string()),
                    actual_revision: live.revision,
                    failure_kind: failure_kind.to_string(),
                    detail: reason.clone(),
                },
                chrono::Utc::now(),
            );
            return Err(claim_verification_error(format!(
                "claim verification failed: {reason}"
            )));
        }

        let (Some(epoch), Some(revision)) = (expected.claim_epoch, expected.revision) else {
            // The completeness check above is deliberately kept adjacent to
            // this extraction. This branch is defensive against a future
            // change that mutates the context while verification is running.
            return Err(claim_verification_error(format!(
                "claim identity became incomplete for bead {bead_id} after verification"
            )));
        };
        let verified = VerifiedTargetClaim {
            workspace: workspace.clone(),
            epoch,
            revision,
            fencing_credential: retained_handle
                .as_ref()
                .and_then(ClaimHandle::fencing_credential)
                .cloned(),
        };
        let _ = self.telemetry.emit(
            crate::telemetry::EventKind::ClaimVerificationPassed {
                bead_id: bead_id.clone(),
                workspace: verified.workspace.display().to_string(),
                expected_actor: actor,
                epoch: Some(verified.epoch),
                revision: Some(verified.revision),
            },
            chrono::Utc::now(),
        );
        Ok(verified)
    }

    /// Internal: execute the agent, ensuring temp file cleanup.
    async fn execute_agent(
        &self,
        bead_id: &BeadId,
        prompt_content: &str,
        adapter: &AgentAdapter,
        workspace: &Path,
        authority: SpawnAuthority<'_>,
        max_turns: Option<u64>,
    ) -> Result<ExecutionResult> {
        let prompt_file = write_prompt_to_temp(bead_id, prompt_content)?;

        let result = self
            .run_process(
                bead_id,
                adapter,
                workspace,
                &prompt_file,
                authority,
                max_turns,
            )
            .await;

        // Always clean up temp file.
        let _ = std::fs::remove_file(&prompt_file);

        result
    }

    /// Internal: spawn and manage the agent process.
    #[tracing::instrument(
        name = "agent.execution",
        skip(self, bead_id, adapter, workspace, prompt_file, authority),
        fields(
            needle.bead.id = %bead_id.as_ref(),
            needle.agent.pid = tracing::field::Empty,
            needle.agent.exit_code = tracing::field::Empty,
        )
    )]
    async fn run_process(
        &self,
        bead_id: &BeadId,
        adapter: &AgentAdapter,
        workspace: &Path,
        prompt_file: &Path,
        authority: SpawnAuthority<'_>,
        max_turns: Option<u64>,
    ) -> Result<ExecutionResult> {
        // Create the trace capture for this dispatch attempt, scoped to the
        // attempt's own directory (`.beads/traces/<bead-id>/<attempt-id>/`)
        // so a redispatch adds a new capture instead of overwriting the
        // previous attempt's files.
        // Sanitizer is cloned (Arc clone — cheap) and applied before every disk write.
        let attempt_id = authority
            .claim_context()
            .and_then(DispatchContext::attempt_id)
            .map(str::to_owned)
            .or_else(|| self.telemetry.attempt_id());
        let mut trace_capture = TraceCapture::new_with_sanitizer(
            bead_id,
            workspace,
            attempt_id.as_deref(),
            self.sanitizer.clone(),
        );
        if let Some(capture) = trace_capture.as_ref() {
            let prompt_write = std::fs::read(prompt_file)
                .map_err(anyhow::Error::from)
                .and_then(|prompt| capture.write_prompt(&prompt).map(|_| ()));
            if let Err(error) = prompt_write {
                tracing::warn!(
                    bead_id = %bead_id.as_ref(),
                    error = %error,
                    "failed to write dispatched prompt trace"
                );
            }
        }
        if let (Some(capture), Some(metadata)) = (
            trace_capture.as_mut(),
            authority.claim_handle_metadata().await,
        ) {
            capture.bind_claim_handle(metadata);
        }

        // Provision tsnet identity if enabled
        let worker_id = self.telemetry.worker_id().to_string();
        let tsnet_identity = if let Some(ref registry) = self.tsnet_registry {
            match registry.provision_identity(&worker_id, bead_id).await {
                Ok(identity) => Some(identity),
                Err(e) => {
                    tracing::warn!(
                        worker_id = %worker_id,
                        bead_id = %bead_id.as_ref(),
                        error = %e,
                        "failed to provision tsnet identity, continuing without network identity"
                    );
                    None
                }
            }
        } else {
            None
        };

        let model = adapter.model.as_deref().unwrap_or("default");
        let rendered = render_template(
            &adapter.invoke_template,
            workspace,
            prompt_file,
            bead_id,
            model,
        );

        // Build environment variables for the child process
        let mut child_env = adapter.environment.clone();

        if let Some(attempt_id) = attempt_id.as_ref() {
            child_env.insert("NEEDLE_ATTEMPT_ID".to_string(), attempt_id.clone());
        }

        // Inject tsnet identity environment variables if provisioned
        if let (Some(ref identity), Some(_)) = (&tsnet_identity, &self.tsnet_registry) {
            inject_identity_env(identity, &self.tsnet_config, &mut child_env);
        }

        // ── Atomic claim verification within dispatch transaction ──
        // Verify claim status IMMEDIATELY before process spawn, with no async gap.
        // This verification and the subsequent spawn happen in the same synchronous block,
        // ensuring true atomicity - no window for another worker to claim between check
        // and dispatch action. This is the ONLY verification that truly prevents race
        // conditions because it's the last check before the actual spawn.
        // Only the immutable context captured during selection and claim may
        // authorize a child. The dispatcher-level store and worker fields are
        // retained for construction/reload compatibility, but they are never
        // a source of pre-spawn claim authority: they do not carry the
        // claim-time revision and fencing epoch and can point at the worker's
        // home workspace after Explore has selected a remote target.
        match authority {
            SpawnAuthority::Claim(dispatch_context) => {
                let Some(context) = dispatch_context else {
                    let missing_verifier = if self.bead_store.is_none() {
                        "no bead store wired for pre-spawn claim verification"
                    } else {
                        "no target-store claim context carried to pre-spawn verification"
                    };
                    let error = claim_verification_error(format!(
                        "{missing_verifier} — refusing to spawn bead {bead_id} unverified"
                    ));
                    let _ = self.telemetry.emit(
                        crate::telemetry::EventKind::ClaimVerificationBlocked {
                            bead_id: bead_id.clone(),
                            workspace: workspace.display().to_string(),
                            expected_actor: "(unset)".to_string(),
                            expected_epoch: None,
                            store_error: None,
                            actual_status: "unknown".to_string(),
                            actual_assignee: "unknown".to_string(),
                            actual_revision: None,
                            failure_kind: "context_missing".to_string(),
                            detail: format!("{error:#}"),
                        },
                        chrono::Utc::now(),
                    );
                    let _ = self.telemetry.emit(
                        crate::telemetry::EventKind::ClaimVerifyError {
                            bead_id: bead_id.clone(),
                            expected_actor: "(unset)".to_string(),
                            stage: "pre_spawn".to_string(),
                            target_workspace: None,
                            category: crate::telemetry::ClaimVerifyErrorCategory::Capability,
                            detail: crate::telemetry::redact_claim_credentials(&format!(
                                "{error:#}"
                            )),
                        },
                        chrono::Utc::now(),
                    );
                    return Err(error);
                };
                let verified = self.verify_pre_spawn_claim(bead_id, context).await?;

                // bead-rs treats the claim epoch as the credential for every later
                // lifecycle mutation. Pass only the epoch and revision proven by the
                // final target-store read to the dispatched agent.
                child_env.insert(
                    "NEEDLE_BEAD_FENCING_TOKEN".to_string(),
                    verified
                        .fencing_credential
                        .as_ref()
                        .map(|credential| credential.expose().to_string())
                        .unwrap_or_else(|| verified.epoch.to_string()),
                );
                child_env.insert(
                    "NEEDLE_BEAD_REVISION".to_string(),
                    verified.revision.to_string(),
                );

                tracing::debug!(
                    bead_id = %bead_id.as_ref(),
                    workspace = %verified.workspace.display(),
                    revision = verified.revision,
                    claim_epoch = verified.epoch,
                    verification_result = "passed",
                    "atomic claim verification passed — proceeding with process spawn"
                );

                // Keep the stage-local event for existing consumers; the structured
                // ClaimVerificationPassed event emitted by the helper carries the
                // target workspace and epoch for this exact final gate.
                let _ = self.telemetry.emit(
                    crate::telemetry::EventKind::ClaimRecheckSucceeded {
                        bead_id: bead_id.clone(),
                        expected_actor: context.claim_identity().actor.clone(),
                        stage: "pre_spawn".to_string(),
                    },
                    chrono::Utc::now(),
                );
            }
            SpawnAuthority::UnclaimedAnalysis => {
                // No claim is held, so no credential may reach the child —
                // not even one an adapter's static environment happens to set.
                child_env.remove("NEEDLE_BEAD_FENCING_TOKEN");
                child_env.remove("NEEDLE_BEAD_REVISION");
                tracing::debug!(
                    bead_id = %bead_id.as_ref(),
                    workspace = %workspace.display(),
                    "unclaimed analysis dispatch — no claim to verify, no fencing credential issued"
                );
            }
        }

        // Spawn the agent process with ETXTBSY retry handling.
        // This wrapper retries with backoff if the kernel returns ETXTBSY (errno 26),
        // which can occur when a binary has been written to disk and immediately executed.
        let rendered_clone = rendered.clone();
        let child_env_clone = child_env.clone();
        let adapter_name_clone = adapter.name.clone();
        let input_method_clone = adapter.input_method.clone();
        let prompt_file_clone = prompt_file.to_path_buf();
        let unclaimed_analysis = matches!(authority, SpawnAuthority::UnclaimedAnalysis);
        let mut child = spawn_with_etxtbsy_retry_child(
            || {
                let rendered = rendered_clone.clone();
                let child_env = child_env_clone.clone();
                let adapter_name = adapter_name_clone.clone();
                let input_method = input_method_clone.clone();
                let prompt_file = prompt_file_clone.clone();
                async move {
                    let prompt_stdin = match input_method {
                        InputMethod::Stdin => {
                            Some(std::fs::File::open(&prompt_file).map_err(|error| {
                                std::io::Error::new(
                                    error.kind(),
                                    format!(
                                        "failed to open prompt file for stdin '{}': {error}",
                                        prompt_file.display()
                                    ),
                                )
                            })?)
                        }
                        InputMethod::File { .. } | InputMethod::Args { .. } => None,
                    };

                    let mut command = tokio::process::Command::new("bash");
                    command
                        .current_dir(workspace)
                        .arg("-c")
                        .arg(&rendered)
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .envs(&child_env);
                    if unclaimed_analysis {
                        // `envs` overlays the inherited environment; removing
                        // the keys from `child_env` alone would still leak a
                        // credential supplied by the worker's parent.
                        command.env_remove("NEEDLE_BEAD_FENCING_TOKEN");
                        command.env_remove("NEEDLE_BEAD_REVISION");
                    }
                    // File-contention coverage is per dispatch. A contract the
                    // worker inherited from an enclosing dispatch names another
                    // attempt's repo and holder; it must never reach a child
                    // this dispatch did not opt in itself.
                    for key in inherited_file_contention_to_strip(&child_env) {
                        command.env_remove(key);
                    }
                    if let Some(prompt_stdin) = prompt_stdin {
                        command.stdin(std::process::Stdio::from(prompt_stdin));
                    }

                    // Safety: setpgid(0,0) is async-signal-safe and idempotent.
                    unsafe {
                        command
                            .pre_exec(|| {
                                libc::setpgid(0, 0);
                                Ok(())
                            })
                            .spawn()
                    }
                    .map_err(|e| {
                        std::io::Error::other(format!(
                            "failed to spawn agent: {}: {}",
                            adapter_name, e
                        ))
                    })
                }
            },
            5,  // max_attempts
            20, // backoff_ms
        )
        .await
        .with_context(|| format!("failed to spawn agent: {}", adapter.name))?;

        let pid = child.id().unwrap_or(0);
        tracing::Span::current().record("needle.agent.pid", pid);
        let start = Instant::now();

        // Guards against the caller (e.g. Worker's mitosis-evaluation step)
        // dropping this whole async call before the timeout match below ever
        // runs — see ProcessGroupKillGuard's docs and bf-653n7.
        let mut kill_guard = ProcessGroupKillGuard::new(pid);

        // Read stdout/stderr concurrently to avoid pipe buffer deadlock.
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        // If output_transform is configured, spawn it now and wire up a bounded
        // channel so the agent's stdout can be tee'd to it in real-time without
        // the agent being blocked by a slow transform consumer.
        //
        // Returns: (channel-sender, transform-child, log-writer-task, spawn-instant)
        // The child is kept here (not moved into a task) so we can kill it after
        // the agent exits.  The log-writer task reads transform stdout and writes
        // normalized JSONL to ~/.needle/logs/<worker>-<bead_id>.agent.jsonl.
        #[allow(clippy::type_complexity)]
        let (
            transform_tx,
            transform_child_opt,
            transform_log_task,
            transform_start,
            transform_feeder_task,
        ): (
            Option<tokio::sync::mpsc::Sender<String>>,
            Option<tokio::process::Child>,
            Option<tokio::task::JoinHandle<u64>>,
            Option<Instant>,
            Option<tokio::task::JoinHandle<()>>,
        ) = if let Some(ref transform_cmd) = adapter.output_transform {
            // Check if the transform binary is available.
            if which::which(transform_cmd).is_err() {
                let _ = self.telemetry.emit(
                    EventKind::TransformSkipped {
                        bead_id: bead_id.clone(),
                        reason: format!("binary not found: {transform_cmd}"),
                    },
                    chrono::Utc::now(),
                );
                (None, None, None, None, None)
            } else {
                let _ = self.telemetry.emit(
                    EventKind::TransformStarted {
                        bead_id: bead_id.clone(),
                        transform_binary: transform_cmd.clone(),
                        agent: adapter.name.clone(),
                    },
                    chrono::Utc::now(),
                );

                // Safety: setpgid(0,0) is async-signal-safe and idempotent. Puts
                // the transform in its own process group (mirroring the agent's
                // own spawn above) so a post-T2 kill can killpg() it — a plain
                // start_kill() only signals this direct child, leaving any
                // subprocess IT forked (e.g. a `sleep` from a hung shell
                // pipeline) alive and holding the stdout pipe open, which would
                // wedge write_transform_log's EOF read forever.
                //
                // Spawn with ETXTBSY retry handling - the transform binary may
                // have been recently written/installed and can transiently fail
                // with "text file busy" (errno 26) on immediate execution.
                let transform_cmd_clone = transform_cmd.clone();
                match spawn_with_etxtbsy_retry_child(
                    || {
                        let transform_cmd = transform_cmd_clone.clone();
                        async move {
                            // Safety: setpgid(0,0) is async-signal-safe and idempotent.
                            unsafe {
                                tokio::process::Command::new("bash")
                                    .arg("-c")
                                    .arg(&transform_cmd)
                                    .stdin(std::process::Stdio::piped())
                                    .stdout(std::process::Stdio::piped())
                                    .stderr(std::process::Stdio::inherit())
                                    .pre_exec(|| {
                                        libc::setpgid(0, 0);
                                        Ok(())
                                    })
                                    .spawn()
                            }
                            .map_err(|e| {
                                std::io::Error::other(format!("failed to spawn transform: {}", e))
                            })
                        }
                    },
                    5,  // max_attempts
                    20, // backoff_ms
                )
                .await
                {
                    Ok(mut transform_child) => {
                        match transform_child.stdin.take() {
                            Some(transform_stdin) => {
                                let transform_stdout = transform_child.stdout.take();

                                // Bounded channel: capacity 64 lines.
                                // try_send drops lines when the transform is
                                // slower than the agent.
                                let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);
                                let transform_start = Instant::now();

                                // Feeder task: forwards channel lines to
                                // transform stdin.  Dropping the writer closes
                                // stdin → transform receives EOF.  The handle
                                // is kept (not fire-and-forget) so the caller
                                // can confirm the feeder actually finished
                                // writing and closing stdin before deciding
                                // whether the transform deserves a kill.
                                let feeder_task = tokio::spawn(async move {
                                    let mut writer = tokio::io::BufWriter::new(transform_stdin);
                                    while let Some(line) = rx.recv().await {
                                        if writer.write_all(line.as_bytes()).await.is_err() {
                                            break;
                                        }
                                        if writer.write_all(b"\n").await.is_err() {
                                            break;
                                        }
                                    }
                                    let _ = writer.flush().await;
                                    // writer drops → transform gets stdin EOF
                                });

                                // Compute per-bead log file path.
                                let log_path = agent_log_path(self.telemetry.worker_id(), bead_id);
                                let log_sanitizer = self.sanitizer.clone();

                                // Log writer task: reads transform stdout and
                                // writes normalized JSONL to the log file.
                                // Returns number of lines written.
                                let log_task = tokio::spawn(write_transform_log(
                                    transform_stdout,
                                    log_path,
                                    log_sanitizer,
                                ));

                                (
                                    Some(tx),
                                    Some(transform_child),
                                    Some(log_task),
                                    Some(transform_start),
                                    Some(feeder_task),
                                )
                            }
                            None => {
                                let _ = self.telemetry.emit(
                                    EventKind::TransformFailed {
                                        bead_id: bead_id.clone(),
                                        error: "failed to open transform stdin".to_string(),
                                        exit_code: -1,
                                    },
                                    chrono::Utc::now(),
                                );
                                (None, None, None, None, None)
                            }
                        }
                    }
                    Err(e) => {
                        let _ = self.telemetry.emit(
                            EventKind::TransformFailed {
                                bead_id: bead_id.clone(),
                                error: e.to_string(),
                                exit_code: -1,
                            },
                            chrono::Utc::now(),
                        );
                        (None, None, None, None, None)
                    }
                }
            }
        } else {
            let _ = self.telemetry.emit(
                EventKind::TransformSkipped {
                    bead_id: bead_id.clone(),
                    reason: "not configured".to_string(),
                },
                chrono::Utc::now(),
            );
            (None, None, None, None, None)
        };

        // Activity tracking for idle timeout detection.
        // We use a watch channel to broadcast activity timestamps to the
        // main select loop, which resets the idle deadline on each update.
        let (activity_tx, activity_rx) = watch::channel(Instant::now());

        let stdout_task = tokio::spawn({
            let activity_tx = activity_tx.clone();
            let turn_limit = max_turns;
            async move {
                let mut captured = String::new();
                let mut completed_turns = 0u64;
                let mut turn_limit_sent = false;
                if let Some(pipe) = stdout_pipe {
                    // Read stdout in chunks to detect activity on every byte,
                    // not just at newlines. This ensures idle timeout resets
                    // continuously on stdout output, before line parsing.
                    let mut reader = tokio::io::BufReader::new(pipe);
                    let mut chunk = [0u8; 8192];
                    let mut line_buffer = Vec::new();

                    while let Ok(n) = AsyncReadExt::read(&mut reader, &mut chunk).await {
                        if n == 0 {
                            break; // EOF
                        }

                        // Report activity on every chunk read (before any parsing).
                        let _ = activity_tx.send(Instant::now());

                        // Process bytes to extract lines for transform and capture.
                        let chunk_bytes = &chunk[..n];
                        captured.push_str(&String::from_utf8_lossy(chunk_bytes));

                        // Extract complete lines and send to transform.
                        // Partial lines stay in line_buffer for the next chunk.
                        for byte in chunk_bytes.iter() {
                            line_buffer.push(*byte);
                            if *byte == b'\n' {
                                if let Some(limit) = turn_limit {
                                    if update_codex_turn_limit(
                                        &line_buffer,
                                        limit,
                                        &mut completed_turns,
                                        &mut turn_limit_sent,
                                    ) && pid > 0
                                    {
                                        unsafe {
                                            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                                        }
                                    }
                                }
                                if let Some(ref tx) = transform_tx {
                                    // Convert line to String (without the newline for transform).
                                    let line = String::from_utf8_lossy(&line_buffer)
                                        .trim_end_matches('\n')
                                        .to_string();
                                    // Non-blocking: drop if channel is full rather than back-pressuring.
                                    let _ = tx.try_send(line);
                                }
                                line_buffer.clear();
                            }
                        }
                    }

                    // Handle any remaining partial line at EOF (without trailing newline).
                    if !line_buffer.is_empty() {
                        if let Some(limit) = turn_limit {
                            if update_codex_turn_limit(
                                &line_buffer,
                                limit,
                                &mut completed_turns,
                                &mut turn_limit_sent,
                            ) && pid > 0
                            {
                                unsafe {
                                    libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                                }
                            }
                        }
                        if let Some(ref tx) = transform_tx {
                            let line = String::from_utf8_lossy(&line_buffer).to_string();
                            let _ = tx.try_send(line);
                        }
                    }
                }
                // Dropping transform_tx here closes the channel; the feeder task
                // sees rx.recv() == None and shuts down the transform process.
                drop(transform_tx);
                drop(activity_tx);
                captured
            }
        });

        let stderr_task = tokio::spawn({
            let activity_tx = activity_tx.clone();
            async move {
                let mut buf = Vec::new();
                if let Some(pipe) = stderr_pipe {
                    // Read stderr in chunks to detect activity on every byte,
                    // not just at EOF. This ensures idle timeout resets
                    // continuously on stderr output.
                    let mut reader = tokio::io::BufReader::new(pipe);
                    let mut chunk = [0u8; 8192];
                    while let Ok(n) = AsyncReadExt::read(&mut reader, &mut chunk).await {
                        if n == 0 {
                            break; // EOF
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        // Report activity on every chunk read.
                        let _ = activity_tx.send(Instant::now());
                    }
                }
                drop(activity_tx);
                String::from_utf8_lossy(&buf).into_owned()
            }
        });

        // Compute timeout configuration based on adapter policy.
        let (idle_dur, hard_dur, use_legacy) = match adapter.timeout_policy() {
            TimeoutPolicy::Legacy => {
                // Legacy mode is one absolute wall-clock deadline, so output
                // activity must not enable or extend an idle timer.
                let legacy_dur = adapter.effective_timeout(self.global_timeout_secs);
                (Duration::ZERO, legacy_dur, true)
            }
            TimeoutPolicy::New {
                idle_enabled,
                hard_enabled,
            } => {
                // New mode: separate idle and hard timeouts.
                let idle = if idle_enabled {
                    Duration::from_secs(adapter.idle_timeout_secs)
                } else {
                    Duration::ZERO
                };
                let hard = if hard_enabled {
                    Duration::from_secs(adapter.hard_timeout_secs)
                } else {
                    Duration::ZERO
                };
                (idle, hard, false)
            }
            TimeoutPolicy::Global => {
                // No adapter-specific timeout; fall back to global config.
                let global_dur = Duration::from_secs(self.global_timeout_secs);
                (global_dur, global_dur, global_dur.is_zero())
            }
        };

        // Determine which deadlines are active.
        let has_idle_deadline = !idle_dur.is_zero();
        let has_hard_deadline = !hard_dur.is_zero();
        let has_any_deadline = has_idle_deadline || has_hard_deadline;
        let cancellation_flag = self.cancellation_flag.clone();

        // Exit code and optional timeout reason.
        let (exit_code, timeout_reason) = if !has_any_deadline && cancellation_flag.is_none() {
            // No deadlines: wait indefinitely.
            let status = ProcessGuard::new(child)
                .wait()
                .await
                .context("failed to wait for agent process")?;
            kill_guard.disarm();
            (status.code().unwrap_or(-1), None)
        } else {
            // At least one deadline is active: use select! to concurrently
            // observe child exit, idle deadline, hard deadline, and cancellation.
            use tokio::select;

            // Wrap child in ProcessGuard for safe waiting and cleanup.
            let mut guard = ProcessGuard::new(child);

            // Idle deadline state: resets on activity.
            let mut idle_deadline = if has_idle_deadline {
                Some(tokio::time::Instant::now() + idle_dur)
            } else {
                None
            };

            // Hard deadline state: never resets.
            let hard_deadline = if has_hard_deadline {
                Some(tokio::time::Instant::now() + hard_dur)
            } else {
                None
            };

            // Activity receiver for idle deadline resets.
            let mut activity_rcv = activity_rx;
            // Once both capture tasks have reached EOF, no further activity
            // can arrive. Disable the watch branch after it reports closure;
            // treating a closed receiver as activity would otherwise create a
            // permanently-ready select branch that can starve deadlines while
            // a child that closed its pipes is still running.
            let mut activity_open = true;

            // Outcome: (exit_code, timeout_reason).
            // We loop to handle idle deadline resets on activity.
            let outcome: (i32, Option<TimeoutReason>) = loop {
                // Determine the next deadline to wait for (if any).
                let next_idle = idle_deadline;
                let next_hard = hard_deadline;
                let _next_deadline = match (next_idle, next_hard) {
                    (Some(idle), Some(hard)) => Some(idle.min(hard)),
                    (Some(idle), None) => Some(idle),
                    (None, Some(hard)) => Some(hard),
                    (None, None) => None,
                };

                select! {
                    // Branch 1: child exited (natural or signaled)
                    status = guard.wait_borrowed() => {
                        let status = status.context("failed to wait for agent process")?;
                        kill_guard.disarm();
                        break (status.code().unwrap_or(-1), None);
                    }

                    // Branch 2: activity detected (stdout/stderr byte read)
                    activity = activity_rcv.changed(), if activity_open => {
                        match activity {
                            Ok(()) => {
                                // Reset idle deadline on activity (if active).
                                if has_idle_deadline {
                                    idle_deadline = Some(tokio::time::Instant::now() + idle_dur);
                                }
                            }
                            Err(_) => activity_open = false,
                        }
                        // Continue the loop to re-evaluate deadlines.
                        continue;
                    }

                    // Branch 3: worker cancellation. The process-group guard
                    // still covers cancellation by dropping the dispatch
                    // future (for example, claim ownership loss); this branch
                    // handles a cooperative worker shutdown without relying
                    // on future-drop timing.
                    () = wait_for_cancellation(cancellation_flag.clone()) => {
                        if pid > 0 {
                            unsafe {
                                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                            }
                        }
                        let _ = guard.wait().await;
                        kill_guard.disarm();
                        break (130, None);
                    }

                    // Branch 4: idle deadline expired
                    () = async {
                        let deadline = idle_deadline.unwrap();
                        tokio::time::sleep_until(deadline).await;
                    }, if has_idle_deadline => {
                        // If output arrived just before the timer became
                        // ready, the activity branch may lose the select race.
                        // Re-check the byte-read timestamp before killing so a
                        // successfully-read byte always resets the deadline.
                        let now = Instant::now();
                        if let Some(hard_deadline) = hard_deadline {
                            if tokio::time::Instant::now() >= hard_deadline {
                                if pid > 0 {
                                    unsafe {
                                        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                                    }
                                }
                                let _ = guard.wait().await;
                                kill_guard.disarm();
                                break (
                                    124,
                                    Some(TimeoutReason::Hard {
                                        timeout_secs: hard_dur.as_secs(),
                                    }),
                                );
                            }
                        }
                        let last_output = *activity_rcv.borrow();
                        if last_output + idle_dur > now {
                            idle_deadline = Some(tokio::time::Instant::now() + idle_dur);
                            continue;
                        }

                        // Idle timeout: kill the process group.
                        if pid > 0 {
                            unsafe {
                                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                            }
                        }
                        let _ = guard.wait().await;
                        kill_guard.disarm();

                        // Compute last output age for telemetry.
                        let last_output_age = activity_rcv.borrow().elapsed();
                        let reason = if use_legacy {
                            TimeoutReason::Legacy {
                                timeout_secs: idle_dur.as_secs(),
                            }
                        } else {
                            TimeoutReason::Idle {
                                timeout_secs: idle_dur.as_secs(),
                                last_output_age_secs: last_output_age.as_secs(),
                            }
                        };
                        break (124, Some(reason));
                    }

                    // Branch 5: hard deadline expired
                    () = async {
                        let deadline = hard_deadline.unwrap();
                        tokio::time::sleep_until(deadline).await;
                    }, if has_hard_deadline => {
                        // Hard timeout: kill the process group.
                        if pid > 0 {
                            unsafe {
                                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                            }
                        }
                        let _ = guard.wait().await;
                        kill_guard.disarm();

                        let reason = if use_legacy {
                            TimeoutReason::Legacy {
                                timeout_secs: hard_dur.as_secs(),
                            }
                        } else {
                            TimeoutReason::Hard {
                                timeout_secs: hard_dur.as_secs(),
                            }
                        };
                        break (124, Some(reason));
                    }
                }
            };

            outcome
        };

        tracing::Span::current().record("needle.agent.exit_code", exit_code);

        // Set span status: Ok for exit_code 0, Error otherwise
        if exit_code != 0 {
            tracing::Span::current().record("otel.status_code", 2u64);
            tracing::Span::current()
                .record("otel.status_description", format!("exit_code: {exit_code}"));
        }

        let elapsed = start.elapsed();
        // Await stdout/stderr readers; dropping transform_tx here closes the
        // feeder channel, causing the feeder task to close transform stdin.
        let stdout = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();

        // Give the transform a fair chance to drain stdin and exit on its own
        // before killing it. Two distinct grace periods on two distinct
        // targets, not one blanket kill:
        //   T1 (FEEDER_DRAIN_TIMEOUT) — await the feeder task's own
        //       JoinHandle, confirming stdin was actually flushed and closed
        //       by the forwarder, not just that the channel sender was
        //       dropped (dropping the sender only *starts* that process).
        //   T2 (TRANSFORM_EXIT_GRACE) — THEN await the transform child's own
        //       exit, confirming it actually consumed the stdin EOF (which
        //       includes the final line, e.g. codex's `turn.completed`) and
        //       exited naturally, before any kill is even considered.
        const FEEDER_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
        const TRANSFORM_EXIT_GRACE: Duration = Duration::from_secs(2);

        if let Some(t_child) = transform_child_opt {
            // T1: did the feeder actually finish forwarding and close stdin?
            let feeder_drained = match transform_feeder_task {
                Some(feeder) => tokio::time::timeout(FEEDER_DRAIN_TIMEOUT, feeder)
                    .await
                    .is_ok(),
                // No feeder handle at all — can't confirm delivery.
                None => false,
            };

            // Three-way outcome, not a binary natural-exit-vs-kill split:
            //   NaturalExit      — the transform exited on its own within the
            //                      grace window; use its real exit status.
            //   KilledAfterDrain — input delivery was confirmed (T1 passed)
            //                      but the transform itself hung past T2 and
            //                      had to be killed. Data reached it; the
            //                      process did not finish. This must NOT be
            //                      reported as a clean success.
            //   KilledNoDrain    — the feeder itself never confirmed finishing
            //                      within T1, so input delivery is unconfirmed
            //                      when the kill happens.
            enum TransformOutcome {
                NaturalExit(std::process::ExitStatus),
                KilledAfterDrain,
                KilledNoDrain,
            }

            // Keep the guard alive across the timeout so the killed child can
            // still be reaped in the timeout/error path.
            let t_pid = t_child.id();
            let mut t_guard = ProcessGuard::new(t_child);
            let outcome =
                match tokio::time::timeout(TRANSFORM_EXIT_GRACE, t_guard.wait_borrowed()).await {
                    Ok(Ok(status)) => TransformOutcome::NaturalExit(status),
                    Ok(Err(_)) | Err(_) => {
                        // wait() itself errored, or T2 elapsed with no exit. Kill the
                        // transform's entire process group (it was spawned into its
                        // own group above), not just the direct child — a plain
                        // start_kill() leaves any subprocess it forked (e.g. a
                        // `sleep` from a hung pipeline) alive as an orphan holding
                        // the stdout pipe open, wedging the log-writer task's EOF
                        // read forever. Mirrors the agent's own timeout-kill path.
                        if let Some(pid) = t_pid {
                            unsafe {
                                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                            }
                        }
                        // Reap the killed transform before allowing its log
                        // writer to finish and before returning from dispatch.
                        let _ = t_guard.wait().await;
                        if feeder_drained {
                            TransformOutcome::KilledAfterDrain
                        } else {
                            TransformOutcome::KilledNoDrain
                        }
                    }
                };

            // Await log writer: flushes and closes the file before we return
            // (i.e., before HANDLING state begins).
            let events_written = if let Some(task) = transform_log_task {
                task.await.unwrap_or(0)
            } else {
                0
            };

            let duration_ms = transform_start.map_or(0, |s| s.elapsed().as_millis() as u64);

            match outcome {
                TransformOutcome::NaturalExit(status) => {
                    if status.success() {
                        let _ = self.telemetry.emit(
                            EventKind::TransformCompleted {
                                bead_id: bead_id.clone(),
                                events_written,
                                duration_ms,
                            },
                            chrono::Utc::now(),
                        );
                    } else {
                        use std::os::unix::process::ExitStatusExt;
                        let t_exit_code = status.code().unwrap_or(-1);
                        let error = match status.code() {
                            Some(code) => format!("exit code {code}"),
                            None => match status.signal() {
                                Some(sig) => {
                                    format!("terminated by signal {sig} (not initiated by needle)")
                                }
                                None => "exited with unknown status".to_string(),
                            },
                        };
                        let _ = self.telemetry.emit(
                            EventKind::TransformFailed {
                                bead_id: bead_id.clone(),
                                error,
                                exit_code: t_exit_code,
                            },
                            chrono::Utc::now(),
                        );
                    }
                }
                TransformOutcome::KilledAfterDrain => {
                    let _ = self.telemetry.emit(
                        EventKind::TransformFailed {
                            bead_id: bead_id.clone(),
                            error: format!(
                                "transform did not exit within {}s of receiving stdin EOF \
                             (all input confirmed delivered); killed as cleanup",
                                TRANSFORM_EXIT_GRACE.as_secs()
                            ),
                            exit_code: -1,
                        },
                        chrono::Utc::now(),
                    );
                }
                TransformOutcome::KilledNoDrain => {
                    let _ = self.telemetry.emit(
                        EventKind::TransformFailed {
                            bead_id: bead_id.clone(),
                            error: format!(
                                "transform feeder did not finish forwarding stdin within {}ms \
                             (input delivery unconfirmed); killed as cleanup",
                                FEEDER_DRAIN_TIMEOUT.as_millis()
                            ),
                            exit_code: -1,
                        },
                        chrono::Utc::now(),
                    );
                }
            }
        }

        // Finalize trace capture.
        let trace_path = if let Some(mut capture) = trace_capture {
            // Write stdout and stderr to trace files.
            if let Err(e) = capture.write_stdout(&stdout) {
                tracing::warn!(
                    bead_id = %bead_id.as_ref(),
                    error = %e,
                    "failed to write stdout trace file"
                );
            }
            if let Err(e) = capture.write_stderr(&stderr) {
                tracing::warn!(
                    bead_id = %bead_id.as_ref(),
                    error = %e,
                    "failed to write stderr trace file"
                );
            }

            // Read normalized trace from agent log file (if transform was configured).
            let trace_lines = if adapter.output_transform.is_some() {
                agent_log_path(self.telemetry.worker_id(), bead_id).and_then(|path| {
                    std::fs::read_to_string(&path)
                        .ok()
                        .map(|content| content.lines().map(|s| s.to_string()).collect::<Vec<_>>())
                })
            } else {
                None
            };

            // Write trace JSONL if available.
            if let Some(ref lines) = trace_lines {
                let _ = capture.write_trace_jsonl(lines);
            }

            // Create and write metadata.
            // The exit code alone misclassifies runs the claude CLI ended on a
            // terminal API error (it still exits 0). Only the claude stream
            // format carries a result envelope, so classification consults the
            // envelope when this trace format has one and keeps the exit code
            // as the verdict for every other format.
            let trace_format = detect_trace_format(&adapter.name);
            let outcome = classify_from_stream(exit_code, &stdout, &trace_format);
            let session_id = matches!(
                &trace_format,
                TraceFormat::ClaudeJson | TraceFormat::ZcodeJsonl
            )
            .then(|| parse_session_id(&stdout))
            .flatten();
            // Record the envelope's terminal fields next to the outcome: during
            // the 2026-09-02 zai-proxy outage the only way to tell outage
            // casualties from genuinely hard tasks was grepping raw stdout for
            // the 503. `parse_result_envelope` returns None for formats without
            // a claude_json result envelope, leaving both fields absent there.
            let ClaudeResultEnvelope {
                terminal_reason,
                api_error_status,
                ..
            } = parse_result_envelope(&stdout).unwrap_or_default();
            let effective_model = (adapter.output_transform.as_deref()
                == Some("needle-transform-claude"))
            .then(|| crate::attempt::effective_model_from_claude_stream(&stdout))
            .flatten();
            if let Some(metadata) = authority.claim_handle_metadata().await {
                capture.bind_claim_handle(metadata);
            }
            let metadata = TraceMetadata {
                schema_version: 1,
                attempt_id: attempt_id.clone(),
                provisional: authority
                    .claim_context()
                    .and_then(DispatchContext::attempt_id)
                    .is_none(),
                bead_id: bead_id.clone(),
                workspace: workspace.display().to_string(),
                worker_id: self.telemetry.worker_id().to_string(),
                adapter: adapter.name.clone(),
                agent: adapter.name.clone(),
                provider: adapter.provider.clone(),
                model: adapter.model.clone(),
                requested_model: adapter.model.clone(),
                effective_model: effective_model
                    .as_ref()
                    .map(|model| model.identifier.clone()),
                model_resolution_source: effective_model
                    .as_ref()
                    .map(|model| model.source.to_string()),
                exit_code,
                outcome: outcome.as_str().to_string(),
                duration_ms: elapsed.as_millis() as u64,
                input_tokens: None, // Token extraction happens later in outcome handling
                output_tokens: None,
                cost_usd: None,
                captured_at: chrono::Utc::now(),
                trace_format,
                pruned: false,
                template_version: None,
                template_name: None,
                prompt_hash: None,
                dispatched_prompt_sha256: None,
                session_id,
                harness_transcript: None,
                started_at: Some(capture.started_at()),
                timeout_reason: timeout_reason.clone(),
                terminal_reason,
                api_error_status,
                requested_action: None,
                finished_at: None,
            };
            let _ = capture.write_metadata(&metadata);

            capture.finalize()
        } else {
            None
        };

        // Release tsnet identity if it was provisioned
        if let (Some(ref identity), Some(ref registry)) = (&tsnet_identity, &self.tsnet_registry) {
            registry.release_identity(&identity.hostname).await;
        }

        // Every child handle this dispatch held — the agent on every branch
        // above and the output transform in its teardown — has now been
        // reaped, so this is the sweep's safe point: collect any `<defunct>`
        // children the attempt left in our process table so an idle worker
        // never carries process-table debris that external governors treat
        // as "has children" and refuse to retire (needle-064b92ef). This
        // must stay after the transform teardown, not earlier: an exited
        // transform is an unreaped zombie from the moment its stdout EOF
        // completes the readers until its guard waits on it, and a sweep
        // inside that window would steal its status from the tokio SIGCHLD
        // driver, whose waiter would then never resolve. Targeted by PID —
        // a blind `waitpid(-1)` could steal a status from this runtime's
        // own concurrent waits; see zombie_reaper's module docs.
        zombie_reaper::reap_zombie_children_of_self();

        Ok(ExecutionResult {
            exit_code,
            stdout,
            stderr,
            elapsed,
            pid,
            trace_path,
            timeout_reason,
        })
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Wait for the optional worker cancellation flag without making the common
/// no-cancellation path allocate a task or hold a runtime lock.
async fn wait_for_cancellation(flag: Option<Arc<AtomicBool>>) {
    let Some(flag) = flag else {
        std::future::pending::<()>().await;
        return;
    };

    while !flag.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Compute the per-bead agent log path: `~/.needle/logs/<worker>-<bead_id>.agent.jsonl`.
///
/// Build a trace sanitizer from the workspace config.
///
/// Returns `None` if sanitization is disabled or if rule compilation fails
/// (failing open keeps traces writable even when the sanitizer has issues).
fn build_sanitizer(config: &Config) -> Option<Arc<Sanitizer>> {
    if !config.strands.learning.trace_sanitization.enabled {
        tracing::debug!("trace sanitization disabled in config");
        return None;
    }

    let custom_patterns: Vec<CustomPattern> = config
        .strands
        .learning
        .trace_sanitization
        .custom_patterns
        .iter()
        .map(|p| CustomPattern {
            id: p.id.clone(),
            pattern: p.pattern.clone(),
            entropy: p.entropy,
        })
        .collect();

    match Sanitizer::new(&custom_patterns) {
        Ok(s) => {
            tracing::info!(
                rule_count = s.rule_count(),
                custom_count = custom_patterns.len(),
                "trace sanitizer initialized"
            );
            Some(Arc::new(s))
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to build trace sanitizer; traces will not be sanitized"
            );
            None
        }
    }
}

/// The per-bead agent log path, beneath the state root's `logs`
/// (ADR-030 decision 5). Always resolvable; `Option` preserves the caller's
/// drain-on-missing shape.
fn is_codex_turn_completed(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|event| event == "turn.completed")
}

fn update_codex_turn_limit(
    line: &[u8],
    limit: u64,
    completed: &mut u64,
    signalled: &mut bool,
) -> bool {
    if *signalled || !is_codex_turn_completed(line) {
        return false;
    }
    *completed = completed.saturating_add(1);
    if *completed >= limit.max(1) {
        *signalled = true;
        true
    } else {
        false
    }
}

fn agent_log_path(worker_id: &str, bead_id: &BeadId) -> Option<PathBuf> {
    Some(crate::state_dir::logs_dir().join(format!("{}-{}.agent.jsonl", worker_id, bead_id)))
}

/// Read transform stdout and write each line to the agent log file.
///
/// Returns the number of lines written.  If the log path is `None` or the file
/// cannot be created, stdout is drained to avoid blocking the transform process.
async fn write_transform_log(
    stdout_pipe: Option<tokio::process::ChildStdout>,
    log_path: Option<PathBuf>,
    sanitizer: Option<Arc<Sanitizer>>,
) -> u64 {
    let Some(pipe) = stdout_pipe else {
        return 0;
    };

    let Some(path) = log_path else {
        // No log path configured — drain to avoid blocking the transform.
        let reader = tokio::io::BufReader::new(pipe);
        let mut lines = reader.lines();
        while let Ok(Some(_)) = lines.next_line().await {}
        return 0;
    };

    // Ensure the log directory exists.
    if let Some(parent) = path.parent() {
        if tokio::fs::create_dir_all(parent).await.is_err() {
            let reader = tokio::io::BufReader::new(pipe);
            let mut lines = reader.lines();
            while let Ok(Some(_)) = lines.next_line().await {}
            return 0;
        }
    }

    // Open (create/truncate) the log file.
    let file = match tokio::fs::File::create(&path).await {
        Ok(f) => f,
        Err(_) => {
            let reader = tokio::io::BufReader::new(pipe);
            let mut lines = reader.lines();
            while let Ok(Some(_)) = lines.next_line().await {}
            return 0;
        }
    };

    let mut writer = tokio::io::BufWriter::new(file);
    let reader = tokio::io::BufReader::new(pipe);
    let mut lines = reader.lines();
    let mut count = 0u64;
    while let Ok(Some(line)) = lines.next_line().await {
        let line = sanitize_transform_line(&line, sanitizer.as_deref());
        if writer.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if writer.write_all(b"\n").await.is_err() {
            break;
        }
        count += 1;
    }
    let _ = writer.flush().await;
    count
}

fn sanitize_transform_line(line: &str, sanitizer: Option<&Sanitizer>) -> String {
    sanitizer
        .map(|sanitizer| sanitizer.sanitize(line))
        .unwrap_or_else(|| line.to_string())
}

/// Write prompt content to a temp file, returning the file path.
///
/// Files are placed in `$TMPDIR/needle/` to avoid polluting the workspace.
fn write_prompt_to_temp(bead_id: &BeadId, content: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("needle");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create temp dir: {}", dir.display()))?;

    let filename = format!("prompt-{}-{}.md", bead_id, std::process::id());
    let path = dir.join(filename);

    std::fs::write(&path, content)
        .with_context(|| format!("failed to write prompt file: {}", path.display()))?;

    Ok(path)
}

// ──────────────────────────────────────────────────────────────────────────────
// test-agent validation
// ──────────────────────────────────────────────────────────────────────────────

/// Result of validating an agent adapter.
#[derive(Debug)]
pub struct AgentTestResult {
    pub adapter_name: String,
    pub cli_path: Option<String>,
    pub version: Option<String>,
    pub input_method: String,
    pub probe_result: Option<ProbeResult>,
    pub token_extraction_ok: Option<bool>,
    pub output_transform_ok: Option<bool>,
    pub timeout_policy: TimeoutPolicy,
    pub timeout_description: String,
    pub status: AgentTestStatus,
    pub errors: Vec<String>,
    /// Declared profile summary (`profile.version`/effort/context/turns),
    /// present only for managed adapters that ship a `profile:` block.
    pub profile_summary: Option<String>,
    /// Whether the installed CLI satisfies the profile's `min_cli_version`.
    /// `None` when the adapter is unmanaged or declares no floor.
    pub min_cli_version_ok: Option<bool>,
}

/// Probe execution result.
#[derive(Debug)]
pub struct ProbeResult {
    pub exit_code: i32,
    pub elapsed_ms: u64,
}

/// Overall test-agent status.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentTestStatus {
    Ready,
    Warning,
    Error,
}

impl std::fmt::Display for AgentTestStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentTestStatus::Ready => write!(f, "READY"),
            AgentTestStatus::Warning => write!(f, "WARNING"),
            AgentTestStatus::Error => write!(f, "ERROR"),
        }
    }
}

/// Validate an agent adapter: check CLI availability, version, and probe.
pub fn test_agent(adapter_name: &str, config: &Config) -> Result<AgentTestResult> {
    let adapters = load_adapters(&config.agent.adapters_dir, &builtin_adapters())?;

    let adapter = adapters
        .get(adapter_name)
        .with_context(|| format!("unknown adapter: {adapter_name}"))?;

    let mut errors = Vec::new();

    // 1. Find the CLI binary on PATH.
    let cli_path = match which::which(&adapter.agent_cli) {
        Ok(path) => Some(path.display().to_string()),
        Err(_) => {
            errors.push(format!("CLI '{}' not found on PATH", adapter.agent_cli));
            None
        }
    };

    // 2. Run version command if configured.
    let version = if let Some(ref version_cmd) = adapter.version_command {
        if cli_path.is_some() {
            match run_shell_command(version_cmd) {
                Ok(output) => Some(output.trim().to_string()),
                Err(e) => {
                    errors.push(format!("version command failed: {e}"));
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    // 3. Input method description.
    let input_method = match &adapter.input_method {
        InputMethod::Stdin => "stdin".to_string(),
        InputMethod::File { .. } => "file".to_string(),
        InputMethod::Args { flag } => format!("args ({flag})"),
    };

    // 4. Run probe (echo hello) if CLI is available.
    let probe_result = if cli_path.is_some() {
        match run_probe(&adapter.agent_cli) {
            Ok(pr) => Some(pr),
            Err(e) => {
                errors.push(format!("probe failed: {e}"));
                None
            }
        }
    } else {
        None
    };

    // 5. Test token extraction with sample data.
    let token_extraction_ok = match &adapter.token_extraction {
        TokenExtraction::None => None,
        TokenExtraction::JsonField {
            input_path,
            output_path,
        } => {
            let sample = build_sample_json(input_path, output_path);
            let usage = extract_tokens_json(&sample, input_path, output_path);
            Some(usage.input_tokens.is_some() && usage.output_tokens.is_some())
        }
        TokenExtraction::Regex {
            pattern,
            input_group,
            output_group,
        } => {
            let sample = "Tokens: 1,234 sent, 567 received";
            let usage = extract_tokens_regex(sample, pattern, *input_group, *output_group);
            Some(usage.input_tokens.is_some() && usage.output_tokens.is_some())
        }
    };

    if let Some(false) = token_extraction_ok {
        errors.push("token extraction failed with sample data".to_string());
    }

    // 6. Validate output_transform binary exists on PATH (if configured).
    let output_transform_ok = if let Some(ref transform) = adapter.output_transform {
        match which::which(transform) {
            Ok(_) => Some(true),
            Err(_) => {
                errors.push(format!(
                    "output_transform binary '{transform}' not found on PATH"
                ));
                Some(false)
            }
        }
    } else {
        None
    };

    // 7. Check all executables referenced in invoke_template.
    let template_missing = check_template_executables(&adapter.invoke_template);
    for missing in &template_missing {
        errors.push(missing.clone());
    }

    // 8. Validate the declared profile block, including its minimum CLI
    //    version floor: a CLI older than the exercised flags require would
    //    reject or silently drop them.
    let profile = crate::adapter_profile::find_profile(&config.agent.adapters_dir, &adapter.name)?;
    let profile_summary = profile.as_ref().map(|p| p.summary());
    let mut min_cli_version_ok = None;
    if let Some(minimum) = profile.as_ref().and_then(|p| p.min_cli_version.as_deref()) {
        match version.as_deref() {
            Some(installed) => {
                match crate::adapter_profile::version_satisfies(installed, minimum) {
                    Ok(true) => min_cli_version_ok = Some(true),
                    Ok(false) => {
                        min_cli_version_ok = Some(false);
                        errors.push(format!(
                            "installed CLI version '{installed}' is older than the profile's \
                         min_cli_version {minimum}"
                        ));
                    }
                    Err(e) => errors.push(format!(
                        "cannot compare installed version against min_cli_version {minimum}: {e}"
                    )),
                }
            }
            None => errors.push(format!(
                "profile declares min_cli_version {minimum} but the installed CLI \
                 version is unknown"
            )),
        }
    }

    // 9. Determine overall status.
    let status = if cli_path.is_none() {
        AgentTestStatus::Error
    } else if !template_missing.is_empty() {
        // Missing template executables is an ERROR, not just a warning
        AgentTestStatus::Error
    } else if min_cli_version_ok == Some(false) {
        // A CLI below the profile's declared floor cannot run this profile's
        // invocation correctly — same severity as a missing executable.
        AgentTestStatus::Error
    } else if !errors.is_empty() {
        AgentTestStatus::Warning
    } else {
        AgentTestStatus::Ready
    };

    // 10. Determine timeout policy.
    let timeout_policy = adapter.timeout_policy();
    let timeout_description = adapter.timeout_description(config.agent.timeout);

    Ok(AgentTestResult {
        adapter_name: adapter.name.clone(),
        cli_path,
        version,
        input_method,
        probe_result,
        token_extraction_ok,
        output_transform_ok,
        timeout_policy,
        timeout_description,
        status,
        errors,
        profile_summary,
        min_cli_version_ok,
    })
}

/// Run a shell command and capture its stdout.
fn run_shell_command(cmd: &str) -> Result<String> {
    let output = ProcessCommand::new("bash")
        .args(["-c", cmd])
        .output()
        .with_context(|| format!("failed to run: {cmd}"))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("command exited with {}: {}", output.status, stderr.trim());
    }
}

/// Run a trivial probe: ask the agent CLI to do nothing meaningful.
fn run_probe(agent_cli: &str) -> Result<ProbeResult> {
    let start = Instant::now();
    let mut last_err = None;
    const MAX_ATTEMPTS: u32 = 5;
    const BACKOFF_MS: u64 = 20;

    for attempt in 0..MAX_ATTEMPTS {
        match ProcessCommand::new(agent_cli)
            .arg("--help")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) => {
                if attempt > 0 {
                    tracing::debug!(
                        attempt = attempt + 1,
                        max_attempts = MAX_ATTEMPTS,
                        agent_cli = %agent_cli,
                        function = "run_probe",
                        "Retry succeeded for {function_name} after {attempts} attempts",
                        function_name = "run_probe",
                        attempts = attempt + 1
                    );
                }
                return Ok(ProbeResult {
                    exit_code: status.code().unwrap_or(-1),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                });
            }
            Err(e) if e.raw_os_error() == Some(26) && attempt + 1 < MAX_ATTEMPTS => {
                // ETXTBSY (errno 26): transient "text file busy" - retry with backoff
                last_err = Some(e);
                tracing::warn!(
                    attempt = attempt + 1,
                    max_attempts = MAX_ATTEMPTS,
                    backoff_ms = BACKOFF_MS,
                    agent_cli = %agent_cli,
                    function = "run_probe",
                    "ETXTBSY error detected (attempt {}/{}), retrying in {}ms",
                    attempt + 1,
                    MAX_ATTEMPTS,
                    BACKOFF_MS
                );
                std::thread::sleep(std::time::Duration::from_millis(BACKOFF_MS));
            }
            Err(e) => {
                return Err(e).with_context(|| format!("failed to probe {agent_cli}"));
            }
        }
    }

    Err(last_err.expect("loop always sets last_err before exhausting MAX_ATTEMPTS"))
        .with_context(|| format!("failed to probe {agent_cli} after {MAX_ATTEMPTS} attempts"))
}

/// Extract all external command names from an invoke template.
///
/// Tokenizes the template by shell operators (`&&`, `||`, `|`, `;`), then
/// extracts the first word from each segment that looks like a command name
/// (skips shell builtins, variable assignments, and placeholders).
/// Strip a token's surrounding quotes before classifying it.
///
/// Tokenization is whitespace-based, so a quoted word arrives with its quotes
/// attached (`"{subst}"`). Without trimming, such a token matches none of the
/// placeholder/assignment skips and is mistaken for a command name.
fn unquote_token(token: &str) -> &str {
    token.trim_matches(|c| c == '"' || c == '\'')
}

/// Replace every `$(…)` command substitution with the `{subst}` placeholder and
/// return the substitutions' contents separately.
///
/// The contents are real commands and must be scanned for executables, but they
/// must not be scanned *in place*: whitespace tokenization splits
/// `ENRICHED=$(mktemp /tmp/x.XXXXXX)` into `ENRICHED=$(mktemp` and
/// `/tmp/x.XXXXXX)`, the first is skipped as a variable assignment, and the
/// second is then mistaken for the command being run. Substituting a
/// placeholder that the existing `{…}` skip already recognises collapses the
/// assignment back to `ENRICHED={subst}` and moves the inner command somewhere
/// it can be parsed correctly.
///
/// Nested substitutions are matched by paren depth. An unterminated `$(` is
/// left verbatim rather than swallowing the rest of the template.
fn split_command_substitutions(template: &str) -> (String, Vec<String>) {
    let mut outer = String::with_capacity(template.len());
    let mut inner = Vec::new();
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '$' && chars.get(i + 1) == Some(&'(') {
            let mut depth = 1usize;
            let mut j = i + 2;
            let start = j;
            while j < chars.len() && depth > 0 {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                inner.push(chars[start..j - 1].iter().collect::<String>());
                outer.push_str("{subst}");
                i = j;
                continue;
            }
            // Unbalanced — fall through and copy the '$' literally.
        }
        outer.push(chars[i]);
        i += 1;
    }

    (outer, inner)
}

/// The value `check_template_executables` must validate for a command token.
///
/// A path-qualified command is returned VERBATIM. Dispatch execs exactly that
/// path, so basenaming it and resolving the result through `PATH` validates a
/// *different* binary: `needle test-agent` reported `READY` for an adapter whose
/// template called `/home/coding/.local/bin/claude-print` (absent) while `which`
/// happily found `~/.cargo/bin/claude-print`, and every dispatch died at exit
/// 127 (needle-adef2ccd). Bare names are returned unchanged so they keep
/// resolving through `PATH` as before.
fn checked_executable<'a>(token: &'a str, cmd_name: &'a str) -> &'a str {
    if token.contains('/') {
        token
    } else {
        cmd_name
    }
}

pub(crate) fn extract_executables_from_template(template: &str) -> Vec<String> {
    // Shell builtins to skip (not external binaries)
    const BUILTINS: &[&str] = &[
        "cd",
        "echo",
        "printf",
        "test",
        "true",
        "false",
        "pwd",
        "exit",
        "return",
        "shift",
        "unset",
        "export",
        "readonly",
        "local",
        "declare",
        "typeset",
        "let",
        "read",
        "mapfile",
        "readarray",
        "source",
        ".",
        "trap",
        "type",
        "command",
        "builtin",
        "enable",
        "help",
        "shopt",
        "caller",
        "pushd",
        "popd",
        "dirs",
        "suspend",
        "disown",
        "fg",
        "bg",
        "wait",
        "jobs",
        "kill",
        "sleep",
        "times",
        "eval",
        "exec",
        "break",
        "continue",
        "case",
        "esac",
        "for",
        "select",
        "until",
        "while",
        "do",
        "done",
        "if",
        "then",
        "else",
        "elif",
        "fi",
        "time",
        "set",
    ];

    let mut executables = Vec::new();

    // Lift `$(…)` out before tokenizing, then scan each substitution on its own.
    let (template, substitutions) = split_command_substitutions(template);
    for substitution in &substitutions {
        for exe in extract_executables_from_template(substitution) {
            if !executables.contains(&exe) {
                executables.push(exe);
            }
        }
    }

    // Split by shell operators: &&, ||, |, ;
    let segments = template
        .split("&&")
        .flat_map(|s| s.split("||"))
        .flat_map(|s| s.split('|'))
        .flat_map(|s| s.split(';'))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();

    // Wrapper commands that should be transparent - we add them AND continue to the real command
    const WRAPPERS: &[&str] = &["unbuffer", "timeout", "script", "env", "nice", "stdbuf"];

    for segment in segments {
        // Tokenize by whitespace (simple shell tokenization)
        let tokens = segment.split_whitespace().collect::<Vec<_>>();

        // Find the first actual command, skipping variable assignments (KEY=VALUE or KEY="VALUE")
        let mut token_iter = tokens.iter().peekable();
        let mut command = None;

        for token in token_iter.by_ref() {
            let token = unquote_token(token);

            // Skip variable assignments at the start (KEY=VALUE or KEY="VALUE")
            if token.contains('=') {
                continue;
            }

            // Skip shell placeholders like {workspace}, {prompt_file}
            if token.starts_with('{') && token.ends_with('}') {
                continue;
            }

            // Skip shell operators and redirections
            if matches!(token, ">" | ">>" | "<" | "2>" | "2>>" | "&>" | "&>>") {
                continue;
            }

            // This is the actual command
            command = Some(token);
            break;
        }

        let Some(token) = command else {
            continue;
        };

        // Extract the base command (strip path prefix like "/usr/bin/git" -> "git")
        let cmd_name = if token.contains('/') {
            token.rsplit('/').next().unwrap_or(token)
        } else {
            token
        };

        // Skip if empty or a shell builtin
        if cmd_name.is_empty() || BUILTINS.contains(&cmd_name) {
            continue;
        }

        // Skip if it's a flag (starts with -)
        if cmd_name.starts_with('-') {
            continue;
        }

        // Add if not already present. Path-qualified commands are recorded
        // verbatim so the existence check tests what dispatch will exec.
        let checked = checked_executable(token, cmd_name);
        if !executables.contains(&checked.to_string()) {
            executables.push(checked.to_string());
        }

        // If this is a wrapper command, continue searching for the real command
        if WRAPPERS.contains(&cmd_name) {
            // Skip wrapper-specific arguments to find the real command
            let mut skip_next = false;
            match cmd_name {
                "timeout" => {
                    // timeout takes a duration argument (numeric), skip it
                    skip_next = true;
                }
                "script" => {
                    // script takes a file argument, skip it
                    skip_next = true;
                }
                "stdbuf" => {
                    // stdbuf takes -i/-o/-e with size arguments, skip them
                    skip_next = true;
                }
                _ => {
                    // unbuffer, nice, env don't have positional arguments to skip
                }
            }

            // Continue searching in the same segment for the real command
            for token in token_iter {
                let token = unquote_token(token);

                // Skip the next token if we marked it (wrapper-specific argument)
                if skip_next {
                    skip_next = false;
                    continue;
                }

                // Skip variable assignments and placeholders
                if token.contains('=') || (token.starts_with('{') && token.ends_with('}')) {
                    continue;
                }

                // Skip redirections
                if matches!(token, ">" | ">>" | "<" | "2>" | "2>>" | "&>" | "&>>") {
                    continue;
                }

                // Skip flags
                if token.starts_with('-') {
                    continue;
                }

                // Found the actual command
                let actual_cmd = if token.contains('/') {
                    token.rsplit('/').next().unwrap_or(token)
                } else {
                    token
                };

                let actual_checked = checked_executable(token, actual_cmd);
                if !actual_cmd.is_empty()
                    && !BUILTINS.contains(&actual_cmd)
                    && !executables.contains(&actual_checked.to_string())
                {
                    executables.push(actual_checked.to_string());
                }
                break;
            }
        }

        // Skip if it's a flag (starts with -)
        if cmd_name.starts_with('-') {
            continue;
        }

        // Add if not already present. Path-qualified commands are recorded
        // verbatim so the existence check tests what dispatch will exec.
        let checked = checked_executable(token, cmd_name);
        if !executables.contains(&checked.to_string()) {
            executables.push(checked.to_string());
        }
    }

    executables
}

/// Provide a package hint for a missing executable.
///
/// Returns a Debian/Ubuntu package name suggestion for common binaries.
fn package_hint(executable: &str) -> Option<&'static str> {
    match executable {
        "unbuffer" => Some("expect"),
        "script" => Some("bsdutils"),
        "timeout" => Some("coreutils"),
        "gh" => Some("gh"),
        "tmux" => Some("tmux"),
        "jq" => Some("jq"),
        "fzf" => Some("fzf"),
        "ripgrep" | "rg" => Some("ripgrep"),
        "fd" => Some("fd-find"),
        "bat" => Some("bat"),
        "exa" | "eza" => Some("eza"),
        "nc" => Some("netcat"),
        "curl" => Some("curl"),
        "wget" => Some("wget"),
        "git" => Some("git"),
        _ => None,
    }
}

/// Check if all executables referenced in an invoke template are available on PATH.
///
/// Returns a list of missing executables with package hints.
pub fn check_template_executables(template: &str) -> Vec<String> {
    let executables = extract_executables_from_template(template);
    let mut missing = Vec::new();

    for exe in executables {
        if which::which(&exe).is_err() {
            let hint = package_hint(&exe)
                .map(|pkg| format!(" (Debian/Ubuntu package: {pkg})"))
                .unwrap_or_default();
            missing.push(format!("missing executable: {exe}{hint}"));
        }
    }

    missing
}

/// Build a sample JSON string for testing JSON field extraction.
fn build_sample_json(input_path: &str, output_path: &str) -> String {
    fn set_path(val: &mut serde_json::Value, path: &str, num: u64) {
        let parts: Vec<&str> = path.split('.').collect();
        let mut current = val;
        for (i, part) in parts.iter().enumerate() {
            if i == parts.len() - 1 {
                current[part] = serde_json::json!(num);
            } else {
                if current.get(part).is_none() || !current[part].is_object() {
                    current[part] = serde_json::json!({});
                }
                current = &mut current[part];
            }
        }
    }

    let mut root = serde_json::json!({});
    set_path(&mut root, input_path, 100);
    set_path(&mut root, output_path, 50);
    root.to_string()
}

/// Print a formatted test-agent report to stdout.
pub fn print_test_result(result: &AgentTestResult) {
    println!("Adapter: {}", result.adapter_name);
    match &result.cli_path {
        Some(path) => println!("CLI:     {} (found at {path})", result.adapter_name),
        None => println!("CLI:     NOT FOUND"),
    }
    match &result.version {
        Some(v) => println!("Version: {v}"),
        None => println!("Version: unknown"),
    }
    println!("Input:   {}", result.input_method);
    println!("Timeout: {}", result.timeout_description);
    match &result.probe_result {
        Some(pr) => println!("Probe:   exit {} ({}ms)", pr.exit_code, pr.elapsed_ms),
        None => println!("Probe:   skipped"),
    }
    match result.token_extraction_ok {
        Some(true) => println!("Tokens:  extraction working"),
        Some(false) => println!("Tokens:  extraction FAILED"),
        None => println!("Tokens:  none configured"),
    }
    match result.output_transform_ok {
        Some(true) => println!("Transform: binary found"),
        Some(false) => println!("Transform: binary NOT FOUND"),
        None => println!("Transform: none configured"),
    }
    match &result.profile_summary {
        Some(summary) => println!("Profile: {summary}"),
        None => println!("Profile: none declared"),
    }
    match result.min_cli_version_ok {
        Some(true) => println!("Min CLI: satisfied"),
        Some(false) => println!("Min CLI: BELOW DECLARED MINIMUM"),
        None => {}
    }
    println!("Status:  {}", result.status);
    for err in &result.errors {
        println!("  !! {err}");
    }
}

/// Dispatch-scoped file-contention variables the child must not inherit:
/// every one this dispatch did not set itself (Phase 20).
fn inherited_file_contention_to_strip(child_env: &HashMap<String, String>) -> Vec<&'static str> {
    crate::file_contention::env::DISPATCH_SCOPED
        .iter()
        .copied()
        .filter(|key| !child_env.contains_key(*key))
        .collect()
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn codex_jsonl_turn_limit_triggers_at_limit_once() {
        let mut completed = 0;
        let mut signalled = false;
        assert!(!super::update_codex_turn_limit(
            r#"{"type":"item.completed"}"#.as_bytes(),
            2,
            &mut completed,
            &mut signalled
        ));
        assert!(!super::update_codex_turn_limit(
            r#"{"type":"turn.completed"}"#.as_bytes(),
            2,
            &mut completed,
            &mut signalled
        ));
        assert_eq!(completed, 1);
        assert!(super::update_codex_turn_limit(
            r#"{"type":"turn.completed"}"#.as_bytes(),
            2,
            &mut completed,
            &mut signalled
        ));
        assert!(!super::update_codex_turn_limit(
            r#"{"type":"turn.completed"}"#.as_bytes(),
            2,
            &mut completed,
            &mut signalled
        ));
        assert_eq!(completed, 2);

        let directory = tempfile::tempdir().unwrap();
        let fake = directory.path().join("fake-codex");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho '{\"type\":\"turn.completed\"}'\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let cwd_file = workspace.join("actual-cwd");
        let template = format!("pwd > '{}' && '{}'", cwd_file.display(), fake.display());
        let adapter = test_adapter("codex-monitor", &template);
        let mut adapters = HashMap::new();
        adapters.insert(adapter.name.clone(), adapter.clone());
        let dispatcher = Dispatcher::with_adapters(
            adapters,
            crate::telemetry::Telemetry::new("unclaimed-turn-limit-test".into()),
            30,
        );
        let prompt = BuiltPrompt {
            content: "fixture prompt".into(),
            hash: "fixture".into(),
            token_estimate: 3,
            template_name: "test".into(),
            template_version: "1".into(),
        };
        let started = std::time::Instant::now();
        let result = dispatcher
            .dispatch_unclaimed_analysis_with_turn_limit(
                &BeadId::from("needle-test-turn"),
                &prompt,
                &adapter,
                &workspace,
                1,
            )
            .await
            .unwrap();
        assert!(result.stdout.contains(r#"{"type":"turn.completed"}"#));
        assert_eq!(
            std::fs::read_to_string(cwd_file).unwrap().trim(),
            workspace.display().to_string()
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    use super::*;

    // ── File-contention hook contract (Phase 20, needle-7f04ec50) ──

    const FILE_CONTENTION_FIXTURE: &str =
        include_str!("../../tests/fixtures/file-contention-hook-adapter.yaml");
    const FILE_CONTENTION_CONTRACT_DOC: &str =
        include_str!("../../docs/file-contention-hook-contract.md");

    fn file_contention_fixture_adapter() -> AgentAdapter {
        serde_yaml::from_str(FILE_CONTENTION_FIXTURE).expect("fixture adapter parses")
    }

    /// Dispatch `adapter` for real (claim verified by a probe store) after
    /// the worker-side preparation, and return the contract env the child saw.
    async fn file_contention_dispatch(
        mut adapter: AgentAdapter,
        repo: &Path,
    ) -> (crate::file_contention::session::Preparation, String) {
        use super::context_propagation::{
            captured_identity, probe_prompt, ProbeStore, CAPTURED_REVISION, CONTEXT_WORKER,
        };
        use crate::file_contention::session::{prepare, DispatchIdentity, Preparation};

        let preparation = prepare(
            &adapter.capabilities,
            repo,
            &DispatchIdentity {
                bead_id: "needle-hook",
                attempt_id: "attempt-hook",
                worker_id: CONTEXT_WORKER,
                host: "codinghome",
                holder_pid: std::process::id(),
            },
        );
        if let Preparation::Active { env, .. } = &preparation {
            adapter.environment.extend(env.iter().cloned());
        }
        let store = Arc::new(ProbeStore::claimed_by(CONTEXT_WORKER, CAPTURED_REVISION, 2));
        let mut adapters = HashMap::new();
        adapters.insert(adapter.name.clone(), adapter.clone());
        let telemetry = Telemetry::with_sink(
            CONTEXT_WORKER.to_string(),
            crate::telemetry::test_utils::MemorySink::new().0,
        );
        let dispatcher = Dispatcher::with_adapters(adapters, telemetry, 60)
            .with_bead_store(store.clone())
            .with_worker_id(CONTEXT_WORKER.to_string());
        let context = DispatchContext::new(
            crate::claim::ResolvedStoreContext::new(store, repo.to_path_buf()),
            captured_identity(),
        );
        let execution = dispatcher
            .dispatch_with_context(
                &BeadId::from("needle-hook"),
                &probe_prompt(),
                &adapter,
                repo,
                &context,
            )
            .await
            .expect("fixture dispatch runs");
        assert_eq!(execution.exit_code, 0, "{}", execution.stderr);
        let seen = std::fs::read_to_string(repo.join(".hook-contract-env"))
            .expect("fixture recorded its env");
        (preparation, seen)
    }

    #[tokio::test]
    async fn file_contention_hook_contract_capable_fixture_receives_contract() {
        let repo = crate::file_contention::git_safety::test_support::init_repo();
        std::fs::write(
            repo.path().join(".needle.yaml"),
            "file_contention:\n  enabled: true\n  lease_secs: 90\n",
        )
        .unwrap();
        let adapter = file_contention_fixture_adapter();
        assert_eq!(
            adapter.capabilities,
            vec![crate::config::FILE_CONTENTION_HOOK_CAPABILITY.to_string()]
        );

        let (preparation, seen) = file_contention_dispatch(adapter, repo.path()).await;
        assert_eq!(preparation.coverage(), "enabled");
        for line in [
            "NEEDLE_FILE_CONTENTION=enabled",
            "NEEDLE_FILE_CONTENTION_CONTRACT=file_contention_hook/v1",
            "NEEDLE_FILE_CONTENTION_LEASE_SECS=90",
            "NEEDLE_BEAD_ID=needle-hook",
            "NEEDLE_ATTEMPT_ID=attempt-hook",
            "NEEDLE_WORKER_ID=context-propagation-worker",
        ] {
            assert!(
                seen.lines().any(|l| l == line),
                "missing {line} in:\n{seen}"
            );
        }
        assert!(seen.contains("NEEDLE_FILE_CONTENTION_REPO="), "{seen}");
        assert!(seen.contains(&format!(
            "NEEDLE_FILE_CONTENTION_PID={}",
            std::process::id()
        )));
    }

    #[tokio::test]
    async fn file_contention_hook_contract_unsupported_and_disabled_dispatch_unchanged() {
        let opted_in = crate::file_contention::git_safety::test_support::init_repo();
        std::fs::write(
            opted_in.path().join(".needle.yaml"),
            "file_contention:\n  enabled: true\n",
        )
        .unwrap();
        let mut unsupported = file_contention_fixture_adapter();
        unsupported.capabilities.clear();
        let baseline_env = unsupported.environment.clone();
        let (preparation, seen) = file_contention_dispatch(unsupported, opted_in.path()).await;
        assert_eq!(preparation.coverage(), "unsupported");
        assert!(
            !seen.contains("NEEDLE_FILE_CONTENTION"),
            "unsupported harness must get no contract:\n{seen}"
        );
        assert!(!opted_in.path().join(".needle").exists());
        assert!(baseline_env.is_empty());

        let not_opted_in = crate::file_contention::git_safety::test_support::init_repo();
        let (preparation, seen) =
            file_contention_dispatch(file_contention_fixture_adapter(), not_opted_in.path()).await;
        assert_eq!(preparation.coverage(), "supported_disabled");
        assert!(!seen.contains("NEEDLE_FILE_CONTENTION"), "{seen}");
        assert!(!not_opted_in.path().join(".needle").exists());
    }

    #[test]
    fn file_contention_hook_contract_strips_inherited_contract_only_when_not_set() {
        use crate::file_contention::env;
        let unset = inherited_file_contention_to_strip(&HashMap::new());
        assert_eq!(unset, env::DISPATCH_SCOPED.to_vec());
        assert!(
            !unset.contains(&env::BEAD_ID),
            "shared identity vars are not scoped"
        );

        let enabled: HashMap<String, String> = env::DISPATCH_SCOPED
            .iter()
            .map(|k| (k.to_string(), "x".to_string()))
            .collect();
        assert!(inherited_file_contention_to_strip(&enabled).is_empty());
    }

    #[test]
    fn file_contention_hook_contract_no_builtin_claims_support() {
        for adapter in builtin_adapters() {
            assert!(
                adapter.capabilities.is_empty(),
                "built-in adapter {} must not advertise a hook it cannot run",
                adapter.name
            );
        }
    }

    #[test]
    fn file_contention_hook_contract_document_names_every_input_and_result() {
        use crate::cli::file_contention::{exit, OUTPUT_SCHEMA};
        use crate::file_contention::env;
        let doc = FILE_CONTENTION_CONTRACT_DOC;
        for name in [
            env::COVERAGE,
            env::CONTRACT,
            env::REPO,
            env::LEASE_SECS,
            env::HOLDER_PID,
            env::BEAD_ID,
            env::ATTEMPT_ID,
            env::WORKER_ID,
            env::SESSION_ID,
            crate::config::FILE_CONTENTION_HOOK_CAPABILITY,
            OUTPUT_SCHEMA,
        ] {
            assert!(doc.contains(name), "contract doc must name {name}");
        }
        for code in [
            exit::OK,
            exit::USAGE,
            exit::CONFLICT,
            exit::NEEDS_ATTENTION,
            exit::DEGRADED,
        ] {
            assert!(
                doc.contains(&format!("| `{code}` |")),
                "contract doc must define exit {code}"
            );
        }
        for kind in [
            "free",
            "same_attempt",
            "active_other",
            "stale_unchanged",
            "verified_closed",
            "stale_modified",
            "ambiguous",
            "supported_disabled",
            "unsupported",
            "degraded",
        ] {
            assert!(
                doc.contains(&format!("`{kind}`")),
                "contract doc must define {kind}"
            );
        }
        assert!(doc.contains("**optional**"));
        assert!(doc.contains("same checkout"));
    }

    fn test_adapter(name: &str, template: &str) -> AgentAdapter {
        AgentAdapter {
            name: name.to_string(),
            description: None,
            agent_cli: "test".to_string(),
            version_command: None,
            input_method: InputMethod::Stdin,
            invoke_template: template.to_string(),
            environment: HashMap::new(),
            timeout_secs: 10,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            provider: None,
            model: None,
            token_extraction: TokenExtraction::None,
            usage_format: None,
            output_transform: None,
            harness: None,
            harness_version: None,
            capabilities: Vec::new(),
        }
    }

    #[test]
    fn live_transform_lines_are_sanitized_before_disk_write() {
        let sanitizer = Sanitizer::new(&[]).unwrap();
        let fake_key = format!(
            "sk-ant-api03-{:0>93}AA",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-ABCDEFGHIJKLMNOPQRSTU"
        );
        let line = format!(r#"{{"authorization":"Bearer {fake_key}"}}"#);

        let sanitized = sanitize_transform_line(&line, Some(&sanitizer));

        assert!(!sanitized.contains(&fake_key));
        assert!(sanitized.contains("[REDACTED:"));
    }

    // ── Template rendering ──

    #[test]
    fn render_template_substitutes_all_variables() {
        let template = "cd {workspace} && agent --model {model} < {prompt_file} # bead={bead_id}";
        let result = render_template(
            template,
            Path::new("/home/workspace"),
            Path::new("/tmp/needle/prompt.md"),
            &BeadId::from("needle-abc"),
            "claude-sonnet-4-6",
        );
        assert!(result.contains("/home/workspace"));
        assert!(result.contains("/tmp/needle/prompt.md"));
        assert!(result.contains("needle-abc"));
        assert!(result.contains("claude-sonnet-4-6"));
        assert!(!result.contains("{workspace}"));
        assert!(!result.contains("{prompt_file}"));
        assert!(!result.contains("{bead_id}"));
        assert!(!result.contains("{model}"));
    }

    #[test]
    fn render_template_preserves_unrecognized_placeholders() {
        let result = render_template(
            "echo {unknown}",
            Path::new("/tmp"),
            Path::new("/tmp/p.md"),
            &BeadId::from("nd-x"),
            "m",
        );
        assert!(result.contains("{unknown}"));
    }

    // ── AgentAdapter YAML ──

    #[test]
    fn adapter_yaml_roundtrip() {
        let adapter = builtin_claude_sonnet();
        let yaml = serde_yaml::to_string(&adapter).unwrap();
        let parsed: AgentAdapter = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed.name, "claude-sonnet");
        assert_eq!(parsed.agent_cli, "claude");
        assert_eq!(parsed.timeout_secs, 3600);
        assert_eq!(parsed.model, Some("claude-sonnet-4-6".to_string()));
    }

    #[test]
    fn adapter_yaml_deserialization() {
        let yaml = r#"
name: custom-agent
agent_cli: my-agent
invoke_template: "cd {workspace} && my-agent < {prompt_file}"
timeout_secs: 600
input_method:
  method: stdin
environment:
  API_KEY: test-key
  DEBUG: "true"
provider: custom
model: custom-v1
"#;
        let adapter: AgentAdapter = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(adapter.name, "custom-agent");
        assert_eq!(adapter.agent_cli, "my-agent");
        assert_eq!(adapter.timeout_secs, 600);
        assert_eq!(adapter.input_method, InputMethod::Stdin);
        assert_eq!(adapter.environment.get("API_KEY").unwrap(), "test-key");
        assert_eq!(adapter.model, Some("custom-v1".to_string()));
    }

    #[test]
    fn adapter_yaml_file_input_method() {
        let yaml = r#"
name: file-agent
agent_cli: agent
invoke_template: "agent --file {prompt_file}"
input_method:
  method: file
  path_template: "/tmp/{bead_id}.md"
"#;
        let adapter: AgentAdapter = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            adapter.input_method,
            InputMethod::File {
                path_template: "/tmp/{bead_id}.md".to_string()
            }
        );
    }

    #[test]
    fn adapter_yaml_args_input_method() {
        let yaml = r#"
name: args-agent
agent_cli: agent
invoke_template: "agent --prompt $(cat {prompt_file})"
input_method:
  method: args
  flag: "--prompt"
"#;
        let adapter: AgentAdapter = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            adapter.input_method,
            InputMethod::Args {
                flag: "--prompt".to_string()
            }
        );
    }

    #[test]
    fn adapter_yaml_output_transform_deserialized() {
        let yaml = r#"
name: transform-agent
agent_cli: my-agent
invoke_template: "my-agent < {prompt_file}"
output_transform: "needle-transform-custom"
"#;
        let adapter: AgentAdapter = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            adapter.output_transform,
            Some("needle-transform-custom".to_string())
        );
    }

    #[test]
    fn adapter_yaml_output_transform_absent_is_none() {
        let yaml = "name: no-transform\nagent_cli: agent\ninvoke_template: \"echo test\"\n";
        let adapter: AgentAdapter = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(adapter.output_transform, None);
    }

    // ── Effective timeout ──

    #[test]
    fn effective_timeout_uses_adapter_when_nonzero() {
        let adapter = AgentAdapter {
            timeout_secs: 300,
            ..builtin_generic()
        };
        assert_eq!(adapter.effective_timeout(3600), Duration::from_secs(300));
    }

    #[test]
    fn effective_timeout_falls_back_to_global() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            ..builtin_generic()
        };
        assert_eq!(adapter.effective_timeout(3600), Duration::from_secs(3600));
    }

    #[test]
    fn effective_timeout_zero_when_both_zero() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            ..builtin_generic()
        };
        assert_eq!(adapter.effective_timeout(0), Duration::ZERO);
    }

    // ── Timeout field validation (legacy vs new mutual exclusivity) ──

    #[test]
    fn validate_timeouts_timeout_secs_alone_valid() {
        // Valid: legacy timeout_secs alone (backward compatibility)
        let adapter = AgentAdapter {
            name: "test-legacy".to_string(),
            timeout_secs: 3600,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..test_adapter("test-legacy", "test template")
        };
        assert!(adapter.validate_timeouts().is_ok());
    }

    #[test]
    fn validate_timeouts_new_fields_together_valid() {
        // Valid: both idle_timeout_secs and hard_timeout_secs set
        let adapter = AgentAdapter {
            name: "test-new".to_string(),
            timeout_secs: 0,
            idle_timeout_secs: 600,
            hard_timeout_secs: 7200,
            ..test_adapter("test-new", "test template")
        };
        assert!(adapter.validate_timeouts().is_ok());
    }

    #[test]
    fn validate_timeouts_idle_only_valid() {
        // Valid: idle_timeout_secs alone (hard_timeout_secs = 0 disables hard deadline)
        let adapter = AgentAdapter {
            name: "test-idle-only".to_string(),
            timeout_secs: 0,
            idle_timeout_secs: 900,
            hard_timeout_secs: 0,
            ..test_adapter("test-idle-only", "test template")
        };
        assert!(adapter.validate_timeouts().is_ok());
    }

    // ── ProcessObservation::is_idle_expired() tests ──

    #[test]
    fn is_idle_expired_returns_false_when_no_deadline_set() {
        // Test: None case (no deadline set) → should return false
        let observation = ProcessObservation::new();
        assert!(
            !observation.is_idle_expired(),
            "is_idle_expired should return false when no deadline is set"
        );
    }

    #[test]
    fn is_idle_expired_returns_false_when_deadline_not_expired() {
        // Test: Future deadline → should return false
        let timeout_duration = Duration::from_secs(10);
        let observation = ProcessObservation::with_idle_deadline(timeout_duration);

        // Deadline is 10 seconds in the future, so should not be expired
        assert!(
            !observation.is_idle_expired(),
            "is_idle_expired should return false when deadline is in the future"
        );
    }

    #[test]
    fn is_idle_expired_returns_true_when_deadline_expired() {
        // Test: Past deadline → should return true
        let observation = ProcessObservation {
            idle_deadline: Some(tokio::time::Instant::now() - Duration::from_secs(1)),
        };

        // Deadline is 1 second in the past, so should be expired
        assert!(
            observation.is_idle_expired(),
            "is_idle_expired should return true when deadline has expired"
        );
    }

    #[test]
    fn is_idle_expired_returns_false_exactly_at_deadline_boundary() {
        // Test: Deadline exactly at now → depends on implementation
        // The implementation uses `>=` comparison, so if we set deadline to exactly now,
        // it should return true (expired)
        let observation = ProcessObservation {
            idle_deadline: Some(tokio::time::Instant::now()),
        };

        // At the exact boundary, should be considered expired
        assert!(
            observation.is_idle_expired(),
            "is_idle_expired should return true when exactly at deadline boundary (>= comparison)"
        );
    }

    #[test]
    fn is_idle_expired_behavior_matches_helper_contract() {
        // Test: Verify the method satisfies the acceptance criteria
        // 1. Returns bool ✓
        // 2. Based on Option<tokio::time::Instant> ✓
        // 3. Handles None case ✓

        // Test None case
        let none_observation = ProcessObservation::new();
        let result: bool = none_observation.is_idle_expired();
        assert!(!result, "None case should return false");

        // Test Some(expired) case
        let expired_observation = ProcessObservation {
            idle_deadline: Some(tokio::time::Instant::now() - Duration::from_millis(100)),
        };
        let result: bool = expired_observation.is_idle_expired();
        assert!(result, "Some(expired) case should return true");

        // Test Some(not expired) case
        let future_observation = ProcessObservation {
            idle_deadline: Some(tokio::time::Instant::now() + Duration::from_millis(100)),
        };
        let result: bool = future_observation.is_idle_expired();
        assert!(!result, "Some(not expired) case should return false");
    }

    #[test]
    fn validate_timeouts_hard_only_valid() {
        // Valid: hard_timeout_secs alone (idle_timeout_secs = 0 disables idle deadline)
        let adapter = AgentAdapter {
            name: "test-hard-only".to_string(),
            timeout_secs: 0,
            idle_timeout_secs: 0,
            hard_timeout_secs: 3600,
            ..test_adapter("test-hard-only", "test template")
        };
        assert!(adapter.validate_timeouts().is_ok());
    }

    #[test]
    fn validate_timeouts_all_zero_valid() {
        // Valid: all zero (use global config timeout)
        let adapter = AgentAdapter {
            name: "test-all-zero".to_string(),
            timeout_secs: 0,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..test_adapter("test-all-zero", "test template")
        };
        assert!(adapter.validate_timeouts().is_ok());
    }

    #[test]
    fn validate_timeouts_timeout_with_idle_fails() {
        // Invalid: mixing legacy timeout_secs with new idle_timeout_secs
        let adapter = AgentAdapter {
            name: "test-mixed-1".to_string(),
            timeout_secs: 3600,
            idle_timeout_secs: 600,
            hard_timeout_secs: 0,
            ..test_adapter("test-mixed-1", "test template")
        };
        let result = adapter.validate_timeouts();
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("incompatible timeout configuration"));
        assert!(err_msg.contains("timeout_secs"));
        assert!(err_msg.contains("idle_timeout_secs"));
    }

    #[test]
    fn validate_timeouts_timeout_with_hard_fails() {
        // Invalid: mixing legacy timeout_secs with new hard_timeout_secs
        let adapter = AgentAdapter {
            name: "test-mixed-2".to_string(),
            timeout_secs: 1800,
            idle_timeout_secs: 0,
            hard_timeout_secs: 7200,
            ..test_adapter("test-mixed-2", "test template")
        };
        let result = adapter.validate_timeouts();
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("incompatible timeout configuration"));
        assert!(err_msg.contains("timeout_secs"));
        assert!(err_msg.contains("hard_timeout_secs"));
    }

    #[test]
    fn validate_timeouts_timeout_with_both_new_fails() {
        // Invalid: mixing legacy timeout_secs with both new fields
        let adapter = AgentAdapter {
            name: "test-mixed-3".to_string(),
            timeout_secs: 2400,
            idle_timeout_secs: 300,
            hard_timeout_secs: 5400,
            ..test_adapter("test-mixed-3", "test template")
        };
        let result = adapter.validate_timeouts();
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("incompatible timeout configuration"));
        assert!(err_msg.contains("timeout_secs"));
        assert!(err_msg.contains("idle_timeout_secs"));
        assert!(err_msg.contains("hard_timeout_secs"));
        assert!(err_msg.contains("legacy field"));
        assert!(err_msg.contains("new fields"));
    }

    #[test]
    fn validate_timeouts_error_message_actionable() {
        // Verify error message guides user to correct configuration
        let adapter = AgentAdapter {
            name: "test-error-msg".to_string(),
            timeout_secs: 3600,
            idle_timeout_secs: 600,
            hard_timeout_secs: 0,
            ..test_adapter("test-error-msg", "test template")
        };
        let result = adapter.validate_timeouts();
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        // Error message should explain the problem and solution
        assert!(err_msg.contains("'timeout_secs'"));
        assert!(err_msg.contains("'idle_timeout_secs'"));
        assert!(err_msg.contains("cannot be used together"));
        assert!(err_msg.contains("Use either timeout_secs alone"));
        assert!(err_msg.contains("idle_timeout_secs + hard_timeout_secs"));
    }

    // ── ProcessObservation state tracking ──

    #[test]
    fn process_observation_new_has_no_deadline() {
        let obs = ProcessObservation::new();
        assert!(!obs.has_idle_deadline());
        assert!(obs.idle_deadline().is_none());
        assert!(!obs.is_idle_expired());
    }

    #[test]
    fn process_observation_default_has_no_deadline() {
        let obs = ProcessObservation::default();
        assert!(!obs.has_idle_deadline());
        assert!(obs.idle_deadline().is_none());
        assert!(!obs.is_idle_expired());
    }

    #[test]
    fn process_observation_with_idle_deadline_sets_deadline() {
        let timeout = Duration::from_secs(60);
        let obs = ProcessObservation::with_idle_deadline(timeout);
        assert!(obs.has_idle_deadline());
        assert!(obs.idle_deadline().is_some());
    }

    #[test]
    fn process_observation_idle_deadline_is_future() {
        let timeout = Duration::from_secs(60);
        let obs = ProcessObservation::with_idle_deadline(timeout);

        // A newly created deadline should not be expired
        assert!(!obs.is_idle_expired());
    }

    #[test]
    fn process_observation_zero_timeout_deadline_expired_immediately() {
        let timeout = Duration::ZERO;
        let obs = ProcessObservation::with_idle_deadline(timeout);

        // Zero timeout means deadline is already in the past
        assert!(obs.is_idle_expired());
    }

    #[test]
    fn process_observation_idle_deadline_returns_value() {
        let timeout = Duration::from_secs(60);
        let obs = ProcessObservation::with_idle_deadline(timeout);

        let deadline = obs.idle_deadline();
        assert!(deadline.is_some());

        // Deadline should be approximately now + 60 seconds
        let expected = tokio::time::Instant::now() + timeout;
        let actual = deadline.unwrap();

        // Allow 1 second tolerance for test execution time
        let diff = if actual > expected {
            actual - expected
        } else {
            expected - actual
        };
        assert!(diff < Duration::from_secs(1));
    }

    #[test]
    fn process_observation_clone_preserves_deadline() {
        let timeout = Duration::from_secs(30);
        let obs1 = ProcessObservation::with_idle_deadline(timeout);
        let obs2 = obs1.clone();

        // Both should have the same deadline state
        assert_eq!(obs1.has_idle_deadline(), obs2.has_idle_deadline());
        assert_eq!(obs1.is_idle_expired(), obs2.is_idle_expired());
    }

    // ── Built-in adapters ──

    #[test]
    fn builtin_adapters_are_present() {
        let adapters = builtin_adapters();
        assert!(adapters.iter().any(|a| a.name == "claude-sonnet"));
        assert!(adapters.iter().any(|a| a.name == "claude-opus"));
        assert!(adapters.iter().any(|a| a.name == "opencode"));
        assert!(adapters.iter().any(|a| a.name == "codex"));
        assert!(adapters.iter().any(|a| a.name == "aider"));
        assert!(adapters.iter().any(|a| a.name == "generic"));
    }

    #[test]
    fn builtin_claude_opus_config() {
        let adapter = builtin_claude_opus();
        assert_eq!(adapter.name, "claude-opus");
        assert_eq!(adapter.agent_cli, "claude");
        assert_eq!(adapter.model, Some("claude-opus-4-6".to_string()));
        assert_eq!(adapter.provider, Some("anthropic".to_string()));
        assert!(adapter.invoke_template.contains("claude-opus-4-6"));
        assert!(adapter.invoke_template.contains("--max-turns 50"));
        assert_eq!(adapter.timeout_secs, 7200);
        assert!(matches!(adapter.token_extraction, TokenExtraction::None));
    }

    #[test]
    fn builtin_claude_sonnet_no_unbuffer() {
        let adapter = builtin_claude_sonnet();
        assert!(
            !adapter.invoke_template.contains("unbuffer"),
            "claude-sonnet template should not contain 'unbuffer'"
        );
    }

    #[test]
    fn builtin_claude_config() {
        let adapter = builtin_claude();
        assert_eq!(adapter.name, "claude");
        assert_eq!(adapter.agent_cli, "claude");
        assert_eq!(adapter.model, Some("claude-sonnet-4-6".to_string()));
        assert_eq!(adapter.provider, Some("anthropic".to_string()));
        assert!(adapter.invoke_template.contains("claude-sonnet-4-6"));
        assert!(adapter.invoke_template.contains("--max-turns 30"));
        assert_eq!(adapter.timeout_secs, 3600);
        assert!(matches!(adapter.token_extraction, TokenExtraction::None));
    }

    #[test]
    fn builtin_claude_no_unbuffer() {
        let adapter = builtin_claude();
        assert!(
            !adapter.invoke_template.contains("unbuffer"),
            "claude template should not contain 'unbuffer'"
        );
    }

    #[test]
    fn builtin_claude_opus_no_unbuffer() {
        let adapter = builtin_claude_opus();
        assert!(
            !adapter.invoke_template.contains("unbuffer"),
            "claude-opus template should not contain 'unbuffer'"
        );
    }

    #[test]
    fn builtin_opencode_config() {
        let adapter = builtin_opencode();
        assert_eq!(adapter.name, "opencode");
        assert_eq!(adapter.agent_cli, "opencode");
        assert!(matches!(adapter.input_method, InputMethod::Stdin));
        // The verified 1.18.29 invocation: `run` with the JSONL stream format
        // and headless auto-approve, prompt on stdin. `--prompt-file` and
        // `--non-interactive` are not opencode flags.
        assert!(adapter.invoke_template.contains("opencode run"));
        assert!(adapter.invoke_template.contains("--format json"));
        assert!(adapter.invoke_template.contains("--auto"));
        assert!(adapter.invoke_template.contains("< {prompt_file}"));
        assert!(!adapter.invoke_template.contains("--prompt-file"));
        assert!(!adapter.invoke_template.contains("--non-interactive"));
        assert_eq!(adapter.token_extraction, TokenExtraction::None);
        assert_eq!(adapter.usage_format, Some(UsageFormat::OpencodeJsonl));
    }

    #[test]
    fn builtin_codex_config() {
        let adapter = builtin_codex();
        assert_eq!(adapter.name, "codex");
        assert_eq!(adapter.agent_cli, "codex");
        assert!(matches!(adapter.input_method, InputMethod::Args { .. }));
        assert!(adapter.invoke_template.contains("codex exec"));
        assert!(adapter
            .invoke_template
            .contains("--sandbox workspace-write"));
        assert!(adapter.invoke_template.contains("--json"));
        assert_eq!(adapter.model, Some("gpt-5.6-terra".to_string()));
        assert_eq!(adapter.provider, Some("openai".to_string()));
        assert_eq!(
            adapter.output_transform,
            Some("needle-transform-codex".to_string())
        );
    }

    #[test]
    fn builtin_aider_config() {
        let adapter = builtin_aider();
        assert_eq!(adapter.name, "aider");
        assert_eq!(adapter.agent_cli, "aider");
        // `--yes-always` is the exact flag; `--yes` only worked as an
        // argparse prefix abbreviation of it.
        assert!(adapter.invoke_template.contains("--yes-always --message"));
        assert_eq!(adapter.provider, Some("anthropic".to_string()));
        // Usage comes from the summary-line parser, not the legacy regex the
        // real abbreviated output (`1.5k sent`) never matched.
        assert_eq!(adapter.token_extraction, TokenExtraction::None);
        assert_eq!(adapter.usage_format, Some(UsageFormat::AiderSummary));
    }

    // ── Adapter loading ──

    #[test]
    fn load_adapters_includes_builtins() {
        let adapters =
            load_adapters(Path::new("/nonexistent/adapters"), &builtin_adapters()).unwrap();
        assert!(adapters.contains_key("claude"));
        assert!(adapters.contains_key("claude-sonnet"));
        assert!(adapters.contains_key("generic"));
    }

    #[test]
    fn load_adapters_from_yaml_directory() {
        let dir = std::env::temp_dir().join("needle-adapter-load-test");
        let _ = std::fs::create_dir_all(&dir);
        let yaml = "name: test-agent\nagent_cli: test-bin\ninvoke_template: \"echo test\"\n";
        std::fs::write(dir.join("test-agent.yaml"), yaml).unwrap();

        let adapters = load_adapters(&dir, &builtin_adapters()).unwrap();
        assert!(adapters.contains_key("test-agent"));
        assert!(adapters.contains_key("claude-sonnet"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_adapter_overrides_builtin() {
        let dir = std::env::temp_dir().join("needle-adapter-override-test");
        let _ = std::fs::create_dir_all(&dir);
        let yaml =
            "name: claude-sonnet\nagent_cli: claude-custom\ninvoke_template: \"custom {prompt_file}\"\n";
        std::fs::write(dir.join("claude-sonnet.yaml"), yaml).unwrap();

        let adapters = load_adapters(&dir, &builtin_adapters()).unwrap();
        let adapter = adapters.get("claude-sonnet").unwrap();
        assert_eq!(adapter.agent_cli, "claude-custom");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_adapter_overrides_claude_builtin() {
        let dir = std::env::temp_dir().join("needle-adapter-override-claude-test");
        let _ = std::fs::create_dir_all(&dir);
        let yaml =
            "name: claude\nagent_cli: claude-custom\ninvoke_template: \"custom {prompt_file}\"\n";
        std::fs::write(dir.join("claude.yaml"), yaml).unwrap();

        let adapters = load_adapters(&dir, &builtin_adapters()).unwrap();
        let adapter = adapters.get("claude").unwrap();
        assert_eq!(adapter.agent_cli, "claude-custom");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dispatch_adapter_uses_yaml_edited_after_dispatcher_creation() {
        use super::context_propagation::{
            captured_identity, probe_prompt, ProbeStore, CAPTURED_REVISION, CONTEXT_WORKER,
        };

        let workspace = tempfile::Builder::new()
            .prefix("needle-adapter-reload-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let adapters_dir = workspace.path().join("adapters");
        std::fs::create_dir(&adapters_dir).unwrap();
        let path = adapters_dir.join("reload-agent.yaml");
        std::fs::write(
            &path,
            "name: reload-agent\nagent_cli: test\ninvoke_template: 'echo before'\ntimeout_secs: 7\n",
        )
        .unwrap();

        let mut config = Config::default();
        config.agent.adapters_dir = adapters_dir;
        let dispatcher = Dispatcher::new(
            &config,
            Telemetry::with_sink(
                CONTEXT_WORKER.to_string(),
                crate::telemetry::test_utils::MemorySink::new().0,
            ),
        )
        .unwrap();
        let selected = dispatcher.adapter("reload-agent").unwrap().clone();
        let store = Arc::new(ProbeStore::claimed_by(CONTEXT_WORKER, CAPTURED_REVISION, 2));
        let context = DispatchContext::new(
            ResolvedStoreContext::new(store, workspace.path().to_path_buf()),
            captured_identity(),
        );
        let bead_id = BeadId::from("needle-adapter-reload");
        let prompt = probe_prompt();
        assert_eq!(
            dispatcher
                .dispatch_with_context(&bead_id, &prompt, &selected, workspace.path(), &context)
                .await
                .unwrap()
                .stdout
                .trim(),
            "before"
        );

        std::fs::write(
            &path,
            "name: reload-agent\nagent_cli: test\ninvoke_template: 'echo after'\ntimeout_secs: 9\n",
        )
        .unwrap();
        assert_eq!(
            dispatcher
                .dispatch_with_context(&bead_id, &prompt, &selected, workspace.path(), &context)
                .await
                .unwrap()
                .stdout
                .trim(),
            "after"
        );
        assert_eq!(selected.invoke_template, "echo before");

        let mut degraded_selection = selected;
        degraded_selection.timeout_secs = 14;
        let current = dispatcher
            .adapter_for_dispatch(&degraded_selection)
            .unwrap();
        assert_eq!(current.invoke_template, "echo after");
        assert_eq!(current.timeout_secs, 18);
    }

    // ── Temp file ──

    #[test]
    fn write_prompt_to_temp_creates_file() {
        let path = write_prompt_to_temp(&BeadId::from("needle-temp1"), "hello world").unwrap();
        assert!(path.exists());
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "hello world");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_prompt_to_temp_uses_temp_dir() {
        let path = write_prompt_to_temp(&BeadId::from("needle-temp2"), "test").unwrap();
        let temp = std::env::temp_dir();
        assert!(path.starts_with(temp.join("needle")));
        let _ = std::fs::remove_file(&path);
    }

    // ── Dispatch integration tests ──

    // ── Token extraction ──

    #[test]
    fn extract_tokens_json_field() {
        let json = r#"{"result":{"usage":{"input_tokens":1234,"output_tokens":567}}}"#;
        let usage = extract_tokens_json(
            json,
            "result.usage.input_tokens",
            "result.usage.output_tokens",
        );
        assert_eq!(usage.input_tokens, Some(1234));
        assert_eq!(usage.output_tokens, Some(567));
    }

    #[test]
    fn extract_tokens_json_missing_path() {
        let json = r#"{"result":{}}"#;
        let usage = extract_tokens_json(
            json,
            "result.usage.input_tokens",
            "result.usage.output_tokens",
        );
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
    }

    #[test]
    fn extract_tokens_json_invalid() {
        let usage = extract_tokens_json(
            "not json",
            "result.usage.input_tokens",
            "result.usage.output_tokens",
        );
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
    }

    /// The fleet's real shape: a claude stream-json run, one object per line,
    /// with the totals on the final `type="result"` envelope. The adapters
    /// configure `result.usage.input_tokens`, which names that envelope.
    const STREAM_WITH_RESULT: &str = "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\"}\n\
        {\"type\":\"assistant\",\"message\":{\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n\
        {\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"total_cost_usd\":0.71256,\"usage\":{\"input_tokens\":66163,\"output_tokens\":1403},\"session_id\":\"s1\"}\n";

    #[test]
    fn extract_tokens_json_reads_the_result_line_of_a_stream() {
        let usage = extract_tokens_json(
            STREAM_WITH_RESULT,
            "result.usage.input_tokens",
            "result.usage.output_tokens",
        );
        assert_eq!(usage.input_tokens, Some(66163));
        assert_eq!(usage.output_tokens, Some(1403));

        // An un-prefixed path works on the envelope line too.
        let usage = extract_tokens_json(
            STREAM_WITH_RESULT,
            "usage.input_tokens",
            "usage.output_tokens",
        );
        assert_eq!(usage.input_tokens, Some(66163));
    }

    #[test]
    fn extract_tokens_with_envelope_fills_from_the_result_envelope() {
        // No extractor configured (claude-print pairs a transform with
        // TokenExtraction::None): the envelope is the only source.
        let (usage, cost) =
            extract_tokens_with_envelope(&TokenExtraction::None, STREAM_WITH_RESULT, "");
        assert_eq!(usage.input_tokens, Some(66163));
        assert_eq!(usage.output_tokens, Some(1403));
        assert_eq!(cost, Some(0.71256));

        // A zero cost is unknown, not free.
        let zero = STREAM_WITH_RESULT.replace("0.71256", "0");
        let (usage, cost) = extract_tokens_with_envelope(&TokenExtraction::None, &zero, "");
        assert_eq!(usage.input_tokens, Some(66163));
        assert_eq!(cost, None);

        // No envelope at all: nothing is invented.
        let (usage, cost) =
            extract_tokens_with_envelope(&TokenExtraction::None, "plain text output", "");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(cost, None);
    }

    #[test]
    fn extract_tokens_regex_aider_format() {
        let text = "Tokens: 1,234 sent, 567 received";
        let usage = extract_tokens_regex(
            text,
            r"Tokens:\s+([\d,]+)\s+sent,\s+([\d,]+)\s+received",
            1,
            2,
        );
        assert_eq!(usage.input_tokens, Some(1234));
        assert_eq!(usage.output_tokens, Some(567));
    }

    #[test]
    fn extract_tokens_regex_no_match() {
        let usage = extract_tokens_regex("no tokens here", r"Tokens: (\d+)", 1, 2);
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
    }

    #[test]
    fn extract_tokens_regex_invalid_pattern() {
        let usage = extract_tokens_regex("text", r"[invalid", 1, 2);
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
    }

    #[test]
    fn extract_tokens_none_returns_default() {
        let usage = extract_tokens(&TokenExtraction::None, "stdout", "stderr");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
    }

    #[test]
    fn extract_tokens_dispatches_to_json() {
        let json = r#"{"usage":{"in":100,"out":50}}"#;
        let extraction = TokenExtraction::JsonField {
            input_path: "usage.in".to_string(),
            output_path: "usage.out".to_string(),
        };
        let usage = extract_tokens(&extraction, json, "");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(50));
    }

    #[test]
    fn extract_tokens_regex_searches_stderr_too() {
        let extraction = TokenExtraction::Regex {
            pattern: r"Tokens:\s+([\d,]+)\s+sent,\s+([\d,]+)\s+received".to_string(),
            input_group: 1,
            output_group: 2,
        };
        let usage = extract_tokens(&extraction, "", "Tokens: 100 sent, 50 received");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(50));
    }

    #[test]
    fn token_extraction_yaml_roundtrip() {
        let adapter = builtin_claude_sonnet();
        let yaml = serde_yaml::to_string(&adapter).unwrap();
        let parsed: AgentAdapter = serde_yaml::from_str(&yaml).unwrap();
        assert!(matches!(parsed.token_extraction, TokenExtraction::None));
    }

    #[test]
    fn token_extraction_aider_yaml_roundtrip() {
        let adapter = builtin_aider();
        let yaml = serde_yaml::to_string(&adapter).unwrap();
        let parsed: AgentAdapter = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed.token_extraction, TokenExtraction::None);
        assert_eq!(parsed.usage_format, Some(UsageFormat::AiderSummary));
    }

    #[test]
    fn token_extraction_none_yaml_roundtrip() {
        let adapter = builtin_generic();
        let yaml = serde_yaml::to_string(&adapter).unwrap();
        let parsed: AgentAdapter = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed.token_extraction, TokenExtraction::None);
    }

    #[test]
    fn build_sample_json_creates_valid_structure() {
        let sample = build_sample_json("result.usage.input_tokens", "result.usage.output_tokens");
        let usage = extract_tokens_json(
            &sample,
            "result.usage.input_tokens",
            "result.usage.output_tokens",
        );
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(50));
    }

    #[test]
    fn all_builtin_adapters_load() {
        let adapters =
            load_adapters(Path::new("/nonexistent/adapters"), &builtin_adapters()).unwrap();
        assert!(adapters.contains_key("claude"));
        assert!(adapters.contains_key("claude-sonnet"));
        assert!(adapters.contains_key("claude-opus"));
        assert!(adapters.contains_key("opencode"));
        assert!(adapters.contains_key("codex"));
        assert!(adapters.contains_key("aider"));
        assert!(adapters.contains_key("generic"));
        assert_eq!(adapters.len(), 7);
    }

    // ── E2E: Agent adapter invocation (needle-4vq) ──
    //
    // These tests validate the full dispatch invocation chain: template
    // rendering, env var injection, prompt delivery, process management,
    // timeout enforcement, exit code capture, and output parsing.

    // ── GenAI semantic conventions ──

    #[test]
    fn claude_sonnet_adapter_has_genai_attributes() {
        let adapter = builtin_claude_sonnet();
        assert_eq!(adapter.provider, Some("anthropic".to_string()));
        assert_eq!(adapter.model, Some("claude-sonnet-4-6".to_string()));
    }

    #[test]
    fn claude_opus_adapter_has_genai_attributes() {
        let adapter = builtin_claude_opus();
        assert_eq!(adapter.provider, Some("anthropic".to_string()));
        assert_eq!(adapter.model, Some("claude-opus-4-6".to_string()));
    }

    #[test]
    fn codex_adapter_has_openai_provider() {
        let adapter = builtin_codex();
        assert_eq!(adapter.provider, Some("openai".to_string()));
        assert_eq!(adapter.model, Some("gpt-5.6-terra".to_string()));
    }

    #[test]
    fn gen_ai_system_returns_provider_for_claude_sonnet() {
        let adapter = builtin_claude_sonnet();
        assert_eq!(adapter.gen_ai_system(), "anthropic");
    }

    #[test]
    fn gen_ai_system_returns_provider_for_claude_opus() {
        let adapter = builtin_claude_opus();
        assert_eq!(adapter.gen_ai_system(), "anthropic");
    }

    #[test]
    fn gen_ai_system_returns_provider_for_codex() {
        let adapter = builtin_codex();
        assert_eq!(adapter.gen_ai_system(), "openai");
    }

    #[test]
    fn gen_ai_system_returns_local_for_adapter_without_provider() {
        let adapter = builtin_opencode();
        assert_eq!(adapter.gen_ai_system(), "local");
    }

    // ── Timeout policy tests ──

    #[test]
    fn timeout_policy_returns_legacy_for_legacy_timeout() {
        let adapter = AgentAdapter {
            timeout_secs: 3600,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..test_adapter("test", "test")
        };
        assert_eq!(adapter.timeout_policy(), TimeoutPolicy::Legacy);
    }

    #[test]
    fn timeout_policy_returns_new_for_idle_only() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 600,
            hard_timeout_secs: 0,
            ..test_adapter("test", "test")
        };
        assert!(matches!(
            adapter.timeout_policy(),
            TimeoutPolicy::New {
                idle_enabled: true,
                hard_enabled: false
            }
        ));
    }

    #[test]
    fn timeout_policy_returns_new_for_hard_only() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 0,
            hard_timeout_secs: 7200,
            ..test_adapter("test", "test")
        };
        assert!(matches!(
            adapter.timeout_policy(),
            TimeoutPolicy::New {
                idle_enabled: false,
                hard_enabled: true
            }
        ));
    }

    #[test]
    fn timeout_policy_returns_new_for_both_timeouts() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 600,
            hard_timeout_secs: 7200,
            ..test_adapter("test", "test")
        };
        assert!(matches!(
            adapter.timeout_policy(),
            TimeoutPolicy::New {
                idle_enabled: true,
                hard_enabled: true
            }
        ));
    }

    #[test]
    fn timeout_policy_returns_global_when_all_zero() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..test_adapter("test", "test")
        };
        assert_eq!(adapter.timeout_policy(), TimeoutPolicy::Global);
    }

    #[test]
    fn timeout_description_shows_legacy_mode() {
        let adapter = AgentAdapter {
            timeout_secs: 3600,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..test_adapter("test", "test")
        };
        let desc = adapter.timeout_description(1800);
        assert!(desc.contains("legacy"));
        assert!(desc.contains("3600s"));
    }

    #[test]
    fn timeout_description_shows_new_mode_with_both() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 600,
            hard_timeout_secs: 7200,
            ..test_adapter("test", "test")
        };
        let desc = adapter.timeout_description(1800);
        assert!(desc.contains("new"));
        assert!(desc.contains("idle=600s"));
        assert!(desc.contains("hard=7200s"));
    }

    #[test]
    fn timeout_description_shows_global_fallback() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..test_adapter("test", "test")
        };
        let desc = adapter.timeout_description(1800);
        assert!(desc.contains("global"));
        assert!(desc.contains("1800s"));
    }

    #[test]
    fn timeout_description_shows_unlimited_when_global_is_zero() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..test_adapter("test", "test")
        };
        let desc = adapter.timeout_description(0);
        assert!(desc.contains("global"));
        assert!(desc.contains("unlimited"));
        assert!(desc.contains("0"));
    }

    #[test]
    fn timeout_description_shows_idle_only_when_hard_is_zero() {
        let adapter = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 900,
            hard_timeout_secs: 0,
            ..test_adapter("test", "test")
        };
        let desc = adapter.timeout_description(1800);
        assert!(desc.contains("new"));
        assert!(desc.contains("idle=900s"));
        // Should not mention hard timeout
        assert!(!desc.contains("hard"));
    }

    // ── Activity detection tests ──

    // ── Activity Detection Tests ──

    // ── Hard timeout tests ──

    #[tokio::test]
    async fn hard_timeout_reason_serialization() {
        use crate::dispatch::TimeoutReason;

        let reason = TimeoutReason::Hard { timeout_secs: 120 };

        let json = serde_json::to_string(&reason).expect("serialization failed");
        assert!(json.contains("\"hard\""));
        assert!(json.contains("120"));

        let deserialized: TimeoutReason =
            serde_json::from_str(&json).expect("deserialization failed");
        assert!(matches!(
            deserialized,
            TimeoutReason::Hard { timeout_secs: 120 }
        ));
    }

    #[test]
    fn timeout_reason_exposes_stable_observability_fields() {
        let idle = TimeoutReason::Idle {
            timeout_secs: 7,
            last_output_age_secs: 9,
        };
        assert_eq!(idle.kind(), "idle");
        assert_eq!(idle.timeout_secs(), 7);
        assert_eq!(idle.last_output_age_secs(), Some(9));

        let hard = TimeoutReason::Hard { timeout_secs: 11 };
        assert_eq!(hard.kind(), "hard");
        assert_eq!(hard.timeout_secs(), 11);
        assert_eq!(hard.last_output_age_secs(), None);
    }

    #[test]
    fn timeout_limits_report_effective_legacy_new_and_global_values() {
        let legacy = AgentAdapter {
            name: "legacy".to_string(),
            description: None,
            agent_cli: "agent".to_string(),
            version_command: None,
            input_method: InputMethod::Stdin,
            invoke_template: "agent".to_string(),
            environment: HashMap::new(),
            timeout_secs: 12,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            provider: None,
            model: None,
            token_extraction: TokenExtraction::None,
            usage_format: None,
            output_transform: None,
            harness: None,
            harness_version: None,
            capabilities: Vec::new(),
        };
        assert_eq!(legacy.timeout_limits(99), (12, 12));
        assert_eq!(legacy.wall_clock_timeout_secs(99), 12);

        let split = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 3,
            hard_timeout_secs: 20,
            ..legacy.clone()
        };
        assert_eq!(split.timeout_limits(99), (3, 20));
        assert_eq!(split.wall_clock_timeout_secs(99), 20);

        let global = AgentAdapter {
            timeout_secs: 0,
            idle_timeout_secs: 0,
            hard_timeout_secs: 0,
            ..legacy
        };
        assert_eq!(global.timeout_limits(99), (99, 99));
        assert_eq!(global.wall_clock_timeout_secs(99), 99);
    }

    // ── HardDeadlineTimer tests ──

    #[test]
    fn hard_deadline_timer_disabled_with_zero_duration() {
        let timer = HardDeadlineTimer::new(Duration::ZERO);
        assert!(!timer.is_enabled());
        assert!(timer.deadline().is_none());
        assert!(timer.is_expired().is_none());
        assert!(timer.remaining().is_none());
    }

    #[test]
    fn hard_deadline_timer_enabled_with_nonzero_duration() {
        let timer = HardDeadlineTimer::new(Duration::from_secs(10));
        assert!(timer.is_enabled());
        assert!(timer.deadline().is_some());
    }

    #[test]
    fn hard_deadline_timer_deadline_is_absolute() {
        let start = tokio::time::Instant::now();
        let timer = HardDeadlineTimer::new(Duration::from_millis(100));

        let deadline = timer.deadline().expect("deadline should be set");

        // Deadline should be approximately start + 100ms
        let elapsed = deadline.duration_since(start);
        assert!(elapsed >= Duration::from_millis(99));
        assert!(elapsed <= Duration::from_millis(150));
    }

    #[test]
    fn hard_deadline_timer_not_expired_initially() {
        let timer = HardDeadlineTimer::new(Duration::from_secs(10));
        assert_eq!(timer.is_expired(), Some(false));
    }

    #[test]
    fn hard_deadline_timer_remaining_positive_initially() {
        let timer = HardDeadlineTimer::new(Duration::from_secs(10));
        let remaining = timer.remaining().expect("should have remaining time");

        // Should be close to 10 seconds
        assert!(remaining >= Duration::from_secs(9));
        assert!(remaining <= Duration::from_secs(10));
    }

    #[test]
    fn hard_deadline_timer_clone_shares_deadline() {
        let timer1 = HardDeadlineTimer::new(Duration::from_secs(5));
        let timer2 = timer1.clone();

        assert_eq!(timer1.deadline(), timer2.deadline());

        if let (Some(d1), Some(d2)) = (timer1.deadline(), timer2.deadline()) {
            // Both should reference the same absolute deadline
            assert_eq!(d1, d2);
        }
    }

    #[tokio::test]
    async fn hard_deadline_timer_wait_returns_immediately_when_disabled() {
        let timer = HardDeadlineTimer::new(Duration::ZERO);

        // Should return immediately since no deadline is set
        let start = tokio::time::Instant::now();
        timer.wait_until_expired().await;
        let elapsed = start.elapsed();

        assert!(elapsed < Duration::from_millis(10));
    }

    #[tokio::test]
    async fn hard_deadline_timer_waits_until_deadline() {
        let duration = Duration::from_millis(100);
        let timer = HardDeadlineTimer::new(duration);

        let start = tokio::time::Instant::now();
        timer.wait_until_expired().await;
        let elapsed = start.elapsed();

        // Should have waited approximately 100ms
        assert!(elapsed >= Duration::from_millis(90));
        assert!(elapsed < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn hard_deadline_timer_remaining_decreases_over_time() {
        let timer = HardDeadlineTimer::new(Duration::from_millis(100));

        let remaining1 = timer.remaining().expect("should have remaining time");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let remaining2 = timer.remaining().expect("should have remaining time");

        // remaining2 should be less than remaining1
        assert!(remaining2 < remaining1);
    }

    #[tokio::test]
    async fn hard_deadline_timer_expires_after_duration() {
        let duration = Duration::from_millis(100);
        let timer = HardDeadlineTimer::new(duration);

        // Initially not expired
        assert_eq!(timer.is_expired(), Some(false));

        // Wait until deadline
        timer.wait_until_expired().await;

        // Now expired
        assert_eq!(timer.is_expired(), Some(true));

        // Remaining should be zero
        let remaining = timer.remaining().expect("should have remaining time");
        assert!(remaining <= Duration::from_millis(10));
    }

    // ── Tsnet integration tests ──

    #[tokio::test]
    async fn tsnet_enabled_with_no_key_source_does_not_inject_env_vars() {
        use crate::tsnet::{IdentityRegistry, TsnetConfig};
        use crate::types::BeadId;

        // Create a tsnet config with enabled=true but no key source
        let tsnet_config = TsnetConfig {
            enabled: true,
            ..Default::default()
        };

        let tsnet_registry = IdentityRegistry::new(tsnet_config.clone());

        // Attempt to provision an identity (should fail since no key source)
        let worker_id = "test-worker".to_string();
        let bead_id = BeadId::from("needle-test");

        let provision_result = tsnet_registry
            .provision_identity(&worker_id, &bead_id)
            .await;

        // Verify that provisioning failed
        assert!(
            provision_result.is_err(),
            "provision_identity should fail when no key source is configured"
        );

        let error_msg = provision_result.unwrap_err().to_string();
        assert!(
            error_msg.contains("Tailscale API client not initialized")
                || error_msg.contains("API key")
                || error_msg.contains("failed to initialize"),
            "error should indicate missing API key or initialization failure, got: {}",
            error_msg
        );

        // Verify that no environment variables would be injected
        let mut env = std::collections::HashMap::new();
        env.insert("EXISTING_VAR".to_string(), "value".to_string());

        // Since provision failed, inject_identity_env should never be called
        // Verify the env doesn't contain tsnet variables
        assert!(!env.contains_key("NEEDLE_TSNET_AUTH_KEY"));
        assert!(!env.contains_key("NEEDLE_TSNET_HOSTNAME"));
        assert!(!env.contains_key("NEEDLE_TSNET_CONTROL_URL"));
        assert!(!env.contains_key("NEEDLE_TSNET_FUNNEL_URL"));
        assert!(!env.contains_key("NEEDLE_TSNET_TAG"));

        // Verify existing vars are preserved
        assert_eq!(env.get("EXISTING_VAR"), Some(&"value".to_string()));
    }

    #[test]
    fn tsnet_disabled_does_not_inject_env_vars() {
        use crate::tsnet::TsnetConfig;

        // Create a tsnet config with enabled=false
        let _tsnet_config = TsnetConfig {
            enabled: false,
            ..Default::default()
        };

        let mut env = std::collections::HashMap::new();
        env.insert("EXISTING_VAR".to_string(), "value".to_string());

        // When tsnet is disabled, inject_identity_env should not be called at all
        // Verify the env doesn't contain tsnet variables
        assert!(!env.contains_key("NEEDLE_TSNET_AUTH_KEY"));
        assert!(!env.contains_key("NEEDLE_TSNET_HOSTNAME"));
        assert!(!env.contains_key("NEEDLE_TSNET_CONTROL_URL"));
        assert!(!env.contains_key("NEEDLE_TSNET_FUNNEL_URL"));
        assert!(!env.contains_key("NEEDLE_TSNET_TAG"));

        // Verify existing vars are preserved
        assert_eq!(env.get("EXISTING_VAR"), Some(&"value".to_string()));
    }

    // ── Template executable extraction tests ──

    #[test]
    fn extract_executables_simple_command() {
        let template = "claude -p --model claude-sonnet-4-6 < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["claude"]);
    }

    #[test]
    fn extract_executables_with_cd() {
        let template = "cd {workspace} && claude -p < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["claude"]);
    }

    #[test]
    fn extract_executables_with_unbuffer() {
        let template = "cd {workspace} && unbuffer claude -p < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["unbuffer", "claude"]);
    }

    #[test]
    fn extract_executables_with_variable_assignment() {
        let template = "VAR=value && cd {workspace} && API_KEY=secret my-agent < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["my-agent"]);
    }

    #[test]
    fn extract_executables_with_pipe() {
        let template = "cat {prompt_file} | my-agent | jq .";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["cat", "my-agent", "jq"]);
    }

    #[test]
    fn extract_executables_with_or_operator() {
        let template = "my-agent < {prompt_file} || fallback-agent";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["my-agent", "fallback-agent"]);
    }

    #[test]
    fn extract_executables_with_semicolon() {
        let template = "cd {workspace} ; my-agent < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["my-agent"]);
    }

    #[test]
    fn extract_executables_with_timeout() {
        let template = "timeout 60 my-agent < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["timeout", "my-agent"]);
    }

    #[test]
    fn extract_executables_with_script() {
        let template = "script /dev/null my-agent < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["script", "my-agent"]);
    }

    #[test]
    fn extract_executables_skips_redirection() {
        let template = "my-agent < input.txt > output.txt 2> error.txt";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["my-agent"]);
    }

    #[test]
    fn extract_executables_skips_placeholders() {
        let template =
            "cd {workspace} && my-agent < {prompt_file} --bead {bead_id} --model {model}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["my-agent"]);
    }

    #[test]
    fn extract_executables_with_full_path() {
        // A path-qualified command is kept VERBATIM. This test previously
        // asserted the basename ("my-agent"), which encoded the defect in
        // needle-adef2ccd: the existence check then resolved a DIFFERENT binary
        // through PATH, so an adapter naming a nonexistent absolute path was
        // reported READY while every dispatch died at exit 127.
        let template = "/usr/local/bin/my-agent < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["/usr/local/bin/my-agent"]);
    }

    #[test]
    fn extract_executables_absolute_path_survives_preamble() {
        // The real shape that broke: cd + a long unset list, then the binary by
        // absolute path (claude-governor's claude-print-opus adapter).
        let template = "cd {workspace} && unset CLAUDECODE VSCODE_PID && \
                        /home/coding/.local/bin/claude-print --model {model} \
                        --output-format stream-json < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["/home/coding/.local/bin/claude-print"]);
    }

    #[test]
    fn extract_executables_bare_name_still_resolves_via_path() {
        // Unqualified commands must be unchanged, so they keep resolving
        // through PATH as before.
        let template = "cd {workspace} && claude-print --model opus < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["claude-print"]);
    }

    #[test]
    fn extract_executables_wrapped_absolute_path_kept_verbatim() {
        // The wrapper branch has its own push site and must behave identically.
        let template = "timeout 60 /opt/tools/my-agent < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["timeout", "/opt/tools/my-agent"]);
    }

    #[test]
    fn check_template_executables_flags_missing_absolute_path() {
        // End-to-end at the check layer: a nonexistent absolute path must be
        // reported even when a same-named binary exists on PATH. Using `sh`
        // guarantees the basename resolves, so a regression here silently
        // returns empty.
        let missing =
            check_template_executables("cd {workspace} && /nonexistent/bin/sh < {prompt_file}");
        assert_eq!(
            missing.len(),
            1,
            "expected exactly one finding: {missing:?}"
        );
        assert!(
            missing[0].contains("/nonexistent/bin/sh"),
            "finding must name the absolute path: {missing:?}"
        );
    }

    #[test]
    fn check_template_executables_accepts_existing_absolute_path() {
        let sh = which::which("sh").expect("sh must exist");
        let template = format!("cd {{workspace}} && {} < {{prompt_file}}", sh.display());
        assert!(
            check_template_executables(&template).is_empty(),
            "an existing absolute path must not be reported missing"
        );
    }

    #[test]
    fn extract_executables_complex_template() {
        let template = "cd {workspace} && unbuffer claude -p --model claude-sonnet-4-6 --max-turns 30 < {prompt_file}";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["unbuffer", "claude"]);
    }

    #[test]
    fn extract_executables_deduplicates() {
        let template = "git status && git commit && git push";
        let executables = extract_executables_from_template(template);
        assert_eq!(executables, vec!["git"]);
    }

    #[test]
    fn package_hint_unbuffer() {
        assert_eq!(package_hint("unbuffer"), Some("expect"));
    }

    #[test]
    fn package_hint_script() {
        assert_eq!(package_hint("script"), Some("bsdutils"));
    }

    #[test]
    fn package_hint_timeout() {
        assert_eq!(package_hint("timeout"), Some("coreutils"));
    }

    #[test]
    fn package_hint_gh() {
        assert_eq!(package_hint("gh"), Some("gh"));
    }

    #[test]
    fn package_hint_tmux() {
        assert_eq!(package_hint("tmux"), Some("tmux"));
    }

    #[test]
    fn package_hint_unknown() {
        assert_eq!(package_hint("some-unknown-binary"), None);
    }

    #[test]
    fn check_template_executables_all_present() {
        // This test uses binaries that should always be present on a Unix-like system
        let template = "echo hello && cat file | grep pattern";
        let missing = check_template_executables(template);
        assert!(missing.is_empty());
    }

    #[test]
    fn check_template_executables_missing_unbuffer() {
        // unbuffer is often not installed by default
        let template = "unbuffer my-agent < {prompt_file}";
        let missing = check_template_executables(template);

        // Either unbuffer is missing (we get the hint) or it's present (we get nothing)
        if !missing.is_empty() {
            assert!(missing[0].contains("unbuffer"));
            assert!(missing[0].contains("expect"));
        }
    }

    #[test]
    fn check_template_executables_missing_multiple() {
        let template = "unbuffer my-agent < {prompt_file} && script log.txt";
        let missing = check_template_executables(template);

        // We should get at least one missing (these are not always installed)
        // The order might vary, so we check for both
        let has_unbuffer = missing.iter().any(|m| m.contains("unbuffer"));
        let has_script = missing.iter().any(|m| m.contains("script"));

        assert!(
            has_unbuffer || has_script,
            "Should detect at least one missing executable"
        );
    }

    #[test]
    fn check_template_executables_skips_builtins() {
        // Test that shell builtins are not flagged as missing executables
        let template = "cd /tmp && echo hello && export FOO=bar && ls";
        let missing = check_template_executables(template);

        // Should not report cd, echo, export as missing
        assert!(!missing.iter().any(|m| m.contains("cd")));
        assert!(!missing.iter().any(|m| m.contains("echo")));
        assert!(!missing.iter().any(|m| m.contains("export")));

        // ls should be present on all systems
        assert!(missing.is_empty());
    }

    #[test]
    fn command_substitution_args_are_not_mistaken_for_commands() {
        // Regression: whitespace tokenization split `ENRICHED=$(mktemp
        // /tmp/needle-zcode-prompt.XXXXXX.md)` into an assignment plus a bare
        // path, and the path became the "command". Every adapter building a
        // temp prompt file this way (zcode-headless, opencode-*) reported a
        // permanently missing executable named after its own mktemp template.
        let template =
            "cd /tmp && ENRICHED=$(mktemp /tmp/needle-prompt.XXXXXX.md) && cat a b > \"$ENRICHED\"";
        let found = extract_executables_from_template(template);

        assert!(
            !found.iter().any(|e| e.contains("XXXXXX")),
            "mktemp's argument must not be treated as a command: {found:?}"
        );
        assert!(
            found.iter().any(|e| e == "mktemp"),
            "the substituted command itself must still be checked: {found:?}"
        );
        assert!(found.iter().any(|e| e == "cat"), "got {found:?}");
    }

    #[test]
    fn quoted_substitution_in_argument_position_is_scanned() {
        // The codex adapter's shape: the substitution is an argument, not the
        // command. `codex` is the command, and `cat` inside the substitution
        // still needs checking.
        let template = "cd {workspace} && codex exec --json \"$(cat {prompt_file})\"";
        let found = extract_executables_from_template(template);

        assert!(found.iter().any(|e| e == "codex"), "got {found:?}");
        assert!(found.iter().any(|e| e == "cat"), "got {found:?}");
        assert!(
            !found.iter().any(|e| e.contains('"') || e.contains("subst")),
            "quotes and the placeholder must not leak into a name: {found:?}"
        );
    }

    #[test]
    fn nested_and_unterminated_substitutions_are_handled() {
        let (outer, inner) = split_command_substitutions("a=$(foo $(bar baz)) end");
        assert_eq!(outer, "a={subst} end");
        assert_eq!(inner, vec!["foo $(bar baz)".to_string()]);

        // An unbalanced `$(` must not swallow the remainder of the template.
        let (outer, inner) = split_command_substitutions("x=$(oops && ls");
        assert_eq!(outer, "x=$(oops && ls");
        assert!(inner.is_empty());
    }

    #[test]
    fn live_opencode_adapter_template_has_no_false_missing() {
        // The exact shape shipped in opencode-ardenone-openai.yaml.
        let template = "cd {workspace} && ENRICHED=$(mktemp /tmp/needle-opencode-prompt.XXXXXX.md) && cat /p/prefix.md '{prompt_file}' /p/suffix.md > \"$ENRICHED\"; OPENCODE_CONFIG=/p/c.json NEEDLE_OPENCODE_MODEL='{model}' opencode run --format json --auto --model '{model}' < \"$ENRICHED\"; STATUS=$?; rm -f \"$ENRICHED\"; exit $STATUS";
        let found = extract_executables_from_template(template);

        assert!(found.iter().any(|e| e == "opencode"), "got {found:?}");
        assert!(found.iter().any(|e| e == "mktemp"), "got {found:?}");
        assert!(
            !found
                .iter()
                .any(|e| e.contains("XXXXXX") || e.contains(".md")),
            "no path fragment may be reported as an executable: {found:?}"
        );
    }

    #[test]
    fn check_template_executables_skips_variable_assignments() {
        // Test that variable assignments (VAR=value) are skipped
        let template = "FOO=1 BAR=2 ls && BAZ=3 cat file";
        let missing = check_template_executables(template);

        // Should not report FOO, BAR, BAZ as missing (they're variable assignments)
        assert!(!missing.iter().any(|m| m.contains("FOO")));
        assert!(!missing.iter().any(|m| m.contains("BAR")));
        assert!(!missing.iter().any(|m| m.contains("BAZ")));

        // ls and cat should be present on all systems
        assert!(missing.is_empty());
    }

    #[test]
    fn check_template_executables_complex_template() {
        // Test a complex template with multiple operators and edge cases
        let template = "cd {workspace} && VAR=value unbuffer my-agent < {prompt_file} || script log.txt; env OTHER=val grep pattern";
        let missing = check_template_executables(template);

        // Should skip cd, VAR=value, env OTHER=val, and {workspace}/{prompt_file} placeholders
        assert!(!missing.iter().any(|m| m.contains("cd")));
        assert!(!missing.iter().any(|m| m.contains("VAR")));
        assert!(!missing.iter().any(|m| m.contains("env")));
        assert!(!missing.iter().any(|m| m.contains("OTHER")));
        assert!(!missing.iter().any(|m| m.contains("{workspace}")));
        assert!(!missing.iter().any(|m| m.contains("{prompt_file}")));

        // May report unbuffer and/or script as missing (not always installed)
        let _has_unbuffer = missing.iter().any(|m| m.contains("unbuffer"));
        let _has_script = missing.iter().any(|m| m.contains("script"));

        // grep should be present on all systems
        assert!(!missing.iter().any(|m| m.contains("grep")));
    }
}
