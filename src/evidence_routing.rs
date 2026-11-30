//! Evidence-based adapter selection (plan section 4.4 step 4 / ledger N-T18).
//!
//! Static routing (`agent.routing.rules`) matches on a model name and never
//! learns. This module chooses among *already configured* candidate
//! adapters by what the attempt ledger says about them — verified successes
//! per known dollar spent — inside the L1 envelope of
//! plan section 5.7: it selects among approved variants, records the
//! exposure, and cannot create a new adapter or widen anything.
//!
//! Guardrails that keep this from being a random walk:
//!
//! - **Evidence floor.** An adapter with fewer than `min_attempts` ledger
//!   rows in the window cannot be chosen as best; static routing remains the
//!   default when nothing clears the floor.
//! - **Evidence floor.** The static result stands until a candidate has
//!   enough judged attempts and known spend to produce the configured metric.
//! - **Bounded exploration.** With probability `exploration_share` the
//!   runner-up is dispatched instead, so its evidence keeps accruing; the
//!   choice is recorded as explored.
//! - **Freeze.** A gate-degraded workspace or a degraded adapter (N-T21,
//!   N-T23) takes the static default: infrastructure noise must not move
//!   routing. Rows resolved in gate- or provider-degraded windows are
//!   excluded from learning windows by default (N-T21, N-T27).
//!
//! The evidence comes from `attempt.resolved` rows in the local telemetry
//! logs (bounded by file date, read once per `refresh_secs`), never from an
//! agent's own report.
//!
//! **Scope (N-T48, ADR-030 decision 4).** With `workspace_scope` on, the
//! bead's own workspace evidence decides first; below the floor the fleet's
//! evidence decides, and below that the static default, and the receipt
//! records which scope decided. A workspace where every candidate verifies
//! below `workspace_poor_threshold` is signalled
//! (`workspace.adapter_evidence_poor`), never routed on.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::EvidenceRoutingConfig;

/// What the ledger says about one adapter in the window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AdapterEvidence {
    pub adapter: String,
    /// Ledger rows (attempts).
    pub attempts: u64,
    /// Rows resolved `verified_success`.
    pub verified: u64,
    /// Rows resolved `infrastructure_failure` (excluded from the rate).
    pub infrastructure: u64,
    /// Rows resolved `decomposed` (excluded from the rate): a split is
    /// neither a win nor a loss for the adapter (ADR-030).
    #[serde(default)]
    pub decomposed: u64,
    /// Sum of `estimated_cost_usd` over rows that reported one.
    pub cost_usd: f64,
    /// Rows that reported a cost (denominator for cost per success).
    pub costed: u64,
}

impl AdapterEvidence {
    /// Attempts that were the adapter's to win: everything but
    /// infrastructure failures and decompositions.
    pub fn judged(&self) -> u64 {
        self.attempts
            .saturating_sub(self.infrastructure)
            .saturating_sub(self.decomposed)
    }

    /// Fold one `attempt.resolved` row's `data` into this evidence.
    ///
    /// The one reading of a ledger row for routing: [`evidence_from_logs`]
    /// and the worker's cached ledger snapshot both call it, so a new
    /// resolution class is classified in one place. A decomposed row still
    /// adds its cost — splitting is spend without a verified success.
    pub fn observe_row(&mut self, row: &serde_json::Value) {
        if !is_learning_evidence_row(row) {
            return;
        }
        self.attempts += 1;
        match row.get("outcome").and_then(|v| v.as_str()) {
            Some("verified_success") => self.verified += 1,
            Some("infrastructure_failure") => self.infrastructure += 1,
            Some(crate::attempt_accounting::DECOMPOSED) => self.decomposed += 1,
            _ => {}
        }
        let costed = row
            .get("costed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if let (true, Some(cost)) = (
            costed,
            row.get("estimated_cost_usd").and_then(|v| v.as_f64()),
        ) {
            self.cost_usd += cost;
            self.costed += 1;
        }
    }

    /// Verified successes over judged attempts.
    pub fn success_rate(&self) -> Option<f64> {
        let judged = self.judged();
        if judged == 0 {
            None
        } else {
            Some(self.verified as f64 / judged as f64)
        }
    }

    /// Reported cost per verified success, when both are known.
    pub fn cost_per_success(&self) -> Option<f64> {
        if self.verified == 0 || self.costed == 0 {
            None
        } else {
            Some(self.cost_usd / self.verified as f64)
        }
    }

    /// Verified successes per known dollar spent.
    pub fn verified_success_per_usd(&self) -> Option<f64> {
        (self.costed > 0 && self.cost_usd > 0.0).then(|| self.verified as f64 / self.cost_usd)
    }

    /// Approximate 95% Poisson confidence interval for verified successes per
    /// known dollar spent. Unknown cost is never treated as zero.
    pub fn metric_ci95(&self) -> Option<(f64, f64)> {
        (self.costed > 0 && self.cost_usd > 0.0)
            .then(|| poisson_rate_ci95(self.verified, self.cost_usd))
    }

    /// The fields a telemetry receipt carries for this evidence.
    pub fn receipt(&self) -> serde_json::Value {
        serde_json::json!({
            "adapter": self.adapter,
            "attempts": self.attempts,
            "judged": self.judged(),
            "verified": self.verified,
            "success_rate": self.success_rate(),
            "cost_per_success": self.cost_per_success(),
            "verified_success_per_usd": self.verified_success_per_usd(),
            "metric_ci95": self.metric_ci95().map(|(lower, upper)| serde_json::json!({
                "lower": lower,
                "upper": upper,
            })),
        })
    }
}

/// Byar approximation to the exact Garwood interval for a Poisson rate.
/// `exposure` is the known spend in USD and `count` is verified successes.
pub(crate) fn poisson_rate_ci95(count: u64, exposure: f64) -> (f64, f64) {
    const Z: f64 = 1.959_963_984_540_054;
    if count == 0 {
        return (0.0, -0.025_f64.ln() / exposure);
    }
    let k = count as f64;
    let lower = k
        * (1.0 - 1.0 / (9.0 * k) - Z / (3.0 * k.sqrt()))
            .max(0.0)
            .powi(3);
    let next = k + 1.0;
    let upper = next * (1.0 - 1.0 / (9.0 * next) + Z / (3.0 * next.sqrt())).powi(3);
    (lower / exposure, upper / exposure)
}

/// Whether an `attempt.resolved` data object may be used as learning evidence.
///
/// Missing and explicitly provisional flags are both non-authoritative. The
/// schema requires this field, so a malformed or legacy row must not silently
/// enter routing, canaries, or improvement decisions as confirmed evidence.
pub fn is_authoritative_attempt_row(row: &serde_json::Value) -> bool {
    row.get("provisional").and_then(serde_json::Value::as_bool) == Some(false)
}

/// Whether the row was resolved while its workspace or provider was degraded.
/// Both markers are optional on the wire, so a missing key remains an ordinary
/// row.
pub fn is_degraded_window_row(row: &serde_json::Value) -> bool {
    ["gate_degraded", "provider_degraded"]
        .iter()
        .any(|key| row.get(*key).and_then(serde_json::Value::as_bool) == Some(true))
}

/// Whether an `attempt.resolved` row may enter a learning evidence window.
pub fn is_learning_evidence_row(row: &serde_json::Value) -> bool {
    is_authoritative_attempt_row(row) && !is_degraded_window_row(row)
}

/// One routing decision, with everything needed to explain it.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub adapter: String,
    pub reason: String,
    pub explored: bool,
    /// Evidence for every candidate considered (for the telemetry receipt).
    pub considered: Vec<AdapterEvidence>,
}

/// Choose an adapter. `default` is the statically routed adapter; `roll` is a
/// uniform sample in `[0, 1)` supplied by the caller (tests pass a constant).
pub fn choose(
    default: &str,
    config: &EvidenceRoutingConfig,
    evidence: &HashMap<String, AdapterEvidence>,
    degraded_adapters: &HashSet<String>,
    frozen: Option<&str>,
    roll: f64,
) -> Choice {
    if !config.enabled {
        return Choice {
            adapter: default.to_string(),
            reason: "disabled".to_string(),
            explored: false,
            considered: Vec::new(),
        };
    }
    let candidates = candidate_names(default, config);
    let considered = considered_from(&candidates, evidence);

    if let Some(why) = frozen {
        return Choice {
            adapter: default.to_string(),
            reason: format!("frozen:{why}"),
            explored: false,
            considered,
        };
    }

    let eligible: Vec<&AdapterEvidence> = considered
        .iter()
        .filter(|e| !degraded_adapters.contains(&e.adapter))
        .collect();
    if eligible.is_empty() {
        return Choice {
            adapter: default.to_string(),
            reason: if degraded_adapters.contains(default) {
                "provider_degraded_no_fallback".to_string()
            } else {
                "no_eligible_candidate".to_string()
            },
            explored: false,
            considered,
        };
    }

    // Best by verified successes per known dollar among those clearing the
    // evidence floor. The confidence interval is part of each receipt; the
    // point estimate keeps ranking deterministic.
    let mut ranked: Vec<&AdapterEvidence> = eligible
        .iter()
        .copied()
        .filter(|e| e.judged() >= config.min_attempts && e.verified_success_per_usd().is_some())
        .collect();
    ranked.sort_by(|a, b| {
        let ra = a.verified_success_per_usd().unwrap_or(0.0);
        let rb = b.verified_success_per_usd().unwrap_or(0.0);
        rb.partial_cmp(&ra)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let sa = a.success_rate().unwrap_or(0.0);
                let sb = b.success_rate().unwrap_or(0.0);
                sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.adapter.cmp(&b.adapter))
    });

    // Bounded exploration dispatches the runner-up so its evidence keeps
    // accruing. It never samples an unranked adapter below the evidence floor.
    if config.exploration_share > 0.0 && roll < config.exploration_share {
        if let Some(pick) = ranked.get(1) {
            return Choice {
                adapter: pick.adapter.clone(),
                reason: format!("explore:{:.2}", config.exploration_share),
                explored: true,
                considered,
            };
        }
    }

    let Some(best) = ranked.first() else {
        // A degraded default must not be sent back into a known outage merely
        // because the healthy configured fallback has no history yet. The
        // evidence floor still protects ordinary defaults from a no-evidence
        // switch; this branch is the provider-health escape hatch.
        if degraded_adapters.contains(default) {
            if let Some(fallback) = eligible.first() {
                return Choice {
                    adapter: fallback.adapter.clone(),
                    reason: format!("provider_degraded_fallback:{default}"),
                    explored: false,
                    considered,
                };
            }
        }
        return Choice {
            adapter: default.to_string(),
            reason: format!("insufficient_evidence:min_attempts={}", config.min_attempts),
            explored: false,
            considered,
        };
    };
    if best.adapter == default {
        return Choice {
            adapter: default.to_string(),
            reason: "default_is_best".to_string(),
            explored: false,
            considered,
        };
    }
    // The floor protects the default too: an adapter with too few judged
    // attempts in the window has an unknown rate, not a rate of zero. Without
    // this, codex workers whose adapter had no ledger rows yet had 75 beads
    // routed onto GLM flash on 2026-09-13 "on evidence" — away from the
    // fleet's best-performing adapter (100 % verified on the beads it kept).
    let default_evidence = evidence.get(default);
    let default_judged = default_evidence.map(|e| e.judged()).unwrap_or(0);
    if !degraded_adapters.contains(default) && default_judged < config.min_attempts {
        return Choice {
            adapter: default.to_string(),
            reason: format!(
                "insufficient_evidence_for_default:{}<{}",
                default_judged, config.min_attempts
            ),
            explored: false,
            considered,
        };
    }
    let best_metric = best.verified_success_per_usd().unwrap_or(0.0);
    let default_metric = default_evidence
        .and_then(AdapterEvidence::verified_success_per_usd)
        .unwrap_or(0.0);
    if degraded_adapters.contains(default) || best.adapter != default {
        Choice {
            adapter: best.adapter.clone(),
            reason: format!(
                "evidence:{best_metric:.4}_vs_{default_metric:.4}_over_{}",
                best.judged()
            ),
            explored: false,
            considered,
        }
    } else {
        Choice {
            adapter: default.to_string(),
            reason: "default_is_best".to_string(),
            explored: false,
            considered,
        }
    }
}

/// Keep the static result when an evidence-selected adapter is not loaded by
/// this worker. This prevents stale configuration from widening the adapter
/// set at dispatch time.
pub fn available_choice(
    choice: &Choice,
    static_default: &str,
    loaded_adapters: &HashSet<String>,
) -> String {
    if choice.adapter == static_default || loaded_adapters.contains(&choice.adapter) {
        choice.adapter.clone()
    } else {
        static_default.to_string()
    }
}

/// The candidate list for one decision: the configured candidates, with the
/// statically routed default first when it is not already among them.
fn candidate_names(default: &str, config: &EvidenceRoutingConfig) -> Vec<String> {
    let mut candidates: Vec<String> = config.candidates.clone();
    if !candidates.iter().any(|c| c == default) {
        candidates.insert(0, default.to_string());
    }
    candidates
}

/// Every candidate's evidence, with an empty record for a candidate the
/// ledger has not seen (an unknown rate, never a rate of zero).
fn considered_from(
    candidates: &[String],
    evidence: &HashMap<String, AdapterEvidence>,
) -> Vec<AdapterEvidence> {
    candidates
        .iter()
        .map(|name| {
            evidence
                .get(name)
                .cloned()
                .unwrap_or_else(|| AdapterEvidence {
                    adapter: name.clone(),
                    ..AdapterEvidence::default()
                })
        })
        .collect()
}

/// Which evidence decided a routing choice (ADR-030 decision 4, N-T48).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionScope {
    /// The bead's workspace had enough evidence for the default and another
    /// candidate, and that evidence decided.
    Workspace,
    /// Fleet-wide evidence decided.
    Fleet,
    /// No scope had enough evidence, or routing was frozen: the static
    /// default stands.
    Static,
}

impl DecisionScope {
    /// Wire name used in receipts and reasons.
    pub fn as_str(self) -> &'static str {
        match self {
            DecisionScope::Workspace => "workspace",
            DecisionScope::Fleet => "fleet",
            DecisionScope::Static => "static",
        }
    }
}

/// Ledger evidence at both scopes: fleet-wide per adapter, and per
/// `(workspace, adapter)`. One [`Evidence::observe`] feeds both, so the
/// worker's cached snapshot and [`evidence_from_logs`] cannot disagree.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Evidence {
    /// Evidence per adapter across every workspace.
    pub fleet: HashMap<String, AdapterEvidence>,
    /// Evidence per `(workspace key, adapter)`; see [`workspace_key`].
    pub workspace: HashMap<(String, String), AdapterEvidence>,
    /// Evidence per `(workspace key, task class, adapter)`. The task class is
    /// the prompt template recorded on each attempt (for example, `pluck`).
    pub workspace_task_class: HashMap<(String, String, String), AdapterEvidence>,
}

impl Evidence {
    /// Evidence from a window of ledger rows (their `data` objects).
    pub fn from_rows(rows: &[serde_json::Value]) -> Self {
        let mut evidence = Self::default();
        for row in rows {
            evidence.observe(row);
        }
        evidence
    }

    /// Fold one `attempt.resolved` row into both scopes. A row without an
    /// adapter is skipped; a row without a usable workspace counts only
    /// fleet-wide. Provisional or degraded-window rows are skipped entirely:
    /// they remain visible in stats, but cannot make an authoritative routing
    /// choice.
    pub fn observe(&mut self, row: &serde_json::Value) {
        if !is_learning_evidence_row(row) {
            return;
        }
        let Some(adapter) = row
            .get("adapter")
            .and_then(|v| v.as_str())
            .filter(|a| !a.is_empty())
        else {
            return;
        };
        let fresh = || AdapterEvidence {
            adapter: adapter.to_string(),
            ..AdapterEvidence::default()
        };
        self.fleet
            .entry(adapter.to_string())
            .or_insert_with(fresh)
            .observe_row(row);
        if let Some(workspace) = row
            .get("workspace")
            .and_then(|v| v.as_str())
            .and_then(workspace_key)
        {
            self.workspace
                .entry((workspace.clone(), adapter.to_string()))
                .or_insert_with(fresh)
                .observe_row(row);
            if let Some(task_class) = row
                .get("task_class")
                .or_else(|| row.get("prompt_template"))
                .and_then(|v| v.as_str())
                .filter(|class| !class.is_empty())
            {
                self.workspace_task_class
                    .entry((workspace, task_class.to_string(), adapter.to_string()))
                    .or_insert_with(fresh)
                    .observe_row(row);
            }
        }
    }

    /// One workspace's evidence, keyed by adapter.
    pub fn in_workspace(&self, workspace: &str) -> HashMap<String, AdapterEvidence> {
        let Some(key) = workspace_key(workspace) else {
            return HashMap::new();
        };
        self.workspace
            .iter()
            .filter(|((ws, _), _)| *ws == key)
            .map(|((_, adapter), evidence)| (adapter.clone(), evidence.clone()))
            .collect()
    }

    /// Evidence for one exact `(workspace, task class)` pair, keyed by
    /// adapter. Other workspaces and task classes cannot affect this result.
    pub fn for_task_class(
        &self,
        workspace: &str,
        task_class: &str,
    ) -> HashMap<String, AdapterEvidence> {
        let Some(workspace) = workspace_key(workspace) else {
            return HashMap::new();
        };
        self.workspace_task_class
            .iter()
            .filter(|((ws, class, _), _)| ws == &workspace && class == task_class)
            .map(|((_, _, adapter), evidence)| (adapter.clone(), evidence.clone()))
            .collect()
    }

    /// Every workspace with evidence, sorted.
    pub fn workspaces(&self) -> Vec<String> {
        let keys: std::collections::BTreeSet<&String> =
            self.workspace.keys().map(|(ws, _)| ws).collect();
        keys.into_iter().cloned().collect()
    }
}

/// The key a workspace path is grouped under: the path without trailing
/// slashes. Unset (`""`) and relative-root (`"."`) workspaces carry no
/// workspace evidence.
pub fn workspace_key(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    (!trimmed.is_empty() && trimmed != ".").then(|| trimmed.to_string())
}

/// Return the highest explicitly tiered candidate after the last two
/// authoritative attempts for this bead both ended by timeout or max turns.
/// Input rows should be in chronological order; timestamps provide a stable
/// ordering when callers read multiple ledger files.
pub fn retry_bias_adapter(
    rows: &[LedgerRow],
    bead_id: &str,
    candidates: &[String],
    adapter_tiers: &std::collections::BTreeMap<String, u32>,
) -> Option<String> {
    let mut attempts: Vec<&LedgerRow> = rows
        .iter()
        .filter(|row| {
            row.data.get("bead_id").and_then(|v| v.as_str()) == Some(bead_id)
                && is_learning_evidence_row(&row.data)
        })
        .collect();
    attempts.sort_by_key(|row| row.timestamp);
    let last_two = attempts.get(attempts.len().saturating_sub(2)..)?;
    if last_two.len() != 2
        || !last_two.iter().all(|row| {
            let reason = row
                .data
                .get("terminal_reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let timeout = row.data.get("outcome").and_then(|v| v.as_str()) == Some("indeterminate")
                && reason.contains("timeout");
            let max_turns = reason.contains("max_turns") || reason.contains("error_max_turns");
            timeout || max_turns
        })
    {
        return None;
    }
    candidates
        .iter()
        .filter_map(|name| adapter_tiers.get(name).map(|tier| (tier, name)))
        .max_by(|(tier_a, name_a), (tier_b, name_b)| {
            tier_a.cmp(tier_b).then_with(|| name_b.cmp(name_a))
        })
        .map(|(_, name)| name.clone())
}

/// Apply the bounded retry-tier preference unless workspace health froze
/// adapter selection. A degraded provider is also ineligible for this
/// escalation (N-T27).
pub fn apply_retry_tier_bias(
    choice: &mut Choice,
    frozen: Option<&str>,
    preferred: Option<&str>,
    adapter_tiers: &std::collections::BTreeMap<String, u32>,
    loaded_adapters: &HashSet<String>,
    degraded_adapters: &HashSet<String>,
) -> bool {
    if frozen.is_some() {
        return false;
    }
    let Some(preferred) = preferred else {
        return false;
    };
    let current_tier = adapter_tiers.get(&choice.adapter).copied().unwrap_or(0);
    let preferred_tier = adapter_tiers.get(preferred).copied().unwrap_or(0);
    if preferred_tier <= current_tier
        || !loaded_adapters.contains(preferred)
        || degraded_adapters.contains(preferred)
    {
        return false;
    }

    choice.reason = format!("retry_tier_bias:{preferred_tier}");
    choice.adapter = preferred.to_string();
    choice.explored = false;
    true
}

/// A routing choice together with the scope that decided it.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopedChoice {
    /// The choice; its `considered` is the deciding scope's evidence.
    pub choice: Choice,
    /// Which evidence decided.
    pub scope: DecisionScope,
    /// The workspace key the choice was made for, when one was known.
    pub workspace: Option<String>,
    /// Every candidate's evidence in that workspace (empty when workspace
    /// scope is off or no workspace was known).
    pub considered_workspace: Vec<AdapterEvidence>,
    /// Every candidate's fleet-wide evidence.
    pub considered_fleet: Vec<AdapterEvidence>,
}

/// Whether every considered candidate has enough evidence and every one
/// verifies below the poor-workspace threshold (never, when it is 0).
fn is_poor(considered: &[AdapterEvidence], config: &EvidenceRoutingConfig) -> bool {
    config.workspace_poor_threshold > 0.0
        && !considered.is_empty()
        && considered.iter().all(|e| {
            e.judged() >= config.min_attempts
                && e.success_rate().unwrap_or(0.0) < config.workspace_poor_threshold
        })
}

/// Reasons [`choose`] gives when the static default stands for lack of
/// evidence or because routing is frozen.
fn is_static_fallback(reason: &str) -> bool {
    reason.starts_with("frozen:")
        || reason.starts_with("insufficient_evidence")
        || reason.starts_with("provider_degraded_fallback:")
        || reason == "provider_degraded_no_fallback"
        || reason == "no_eligible_candidate"
}

/// The configuration a fleet-scope decision sees: workspace-only candidates
/// are not selectable there, so they are neither ranked nor explored
/// fleet-wide (N-T61). The statically routed default always stays, since it
/// is what a fleet-scope decision falls back to.
fn fleet_scope_config(config: &EvidenceRoutingConfig) -> EvidenceRoutingConfig {
    EvidenceRoutingConfig {
        candidates: config
            .candidates
            .iter()
            .filter(|name| !config.workspace_only_candidates.contains(name))
            .cloned()
            .collect(),
        ..config.clone()
    }
}

/// The workspace-only candidate a fleet-scope decision had to pass over: the
/// best one that clears the evidence floor and beats the chosen adapter by
/// `min_improvement` (N-T61). The receipt names it, so the withholding is
/// visible rather than silent.
fn withheld_candidate(
    config: &EvidenceRoutingConfig,
    evidence: &HashMap<String, AdapterEvidence>,
    chosen: &str,
    degraded_adapters: &HashSet<String>,
) -> Option<String> {
    let chosen_rate = evidence
        .get(chosen)
        .and_then(|e| e.success_rate())
        .unwrap_or(0.0);
    let mut best: Option<(&String, f64)> = None;
    for name in &config.workspace_only_candidates {
        if degraded_adapters.contains(name) || name == chosen {
            continue;
        }
        let Some(candidate) = evidence.get(name) else {
            continue;
        };
        if candidate.judged() < config.min_attempts {
            continue;
        }
        let rate = candidate.success_rate().unwrap_or(0.0);
        if rate < chosen_rate + config.min_improvement {
            continue;
        }
        if best.map(|(_, best_rate)| rate > best_rate).unwrap_or(true) {
            best = Some((name, rate));
        }
    }
    best.map(|(name, _)| name.clone())
}

/// Choose an adapter from the narrowest evidence that can decide (N-T48,
/// ADR-030 decision 4).
///
/// With `workspace_scope` on and a known workspace, that workspace's
/// evidence decides when the static default and at least one other eligible
/// candidate each have `min_attempts` judged attempts there and the
/// workspace is not poor. Otherwise fleet evidence decides exactly as
/// [`choose`] always has. A choice that stayed on the default for lack of
/// evidence, or because routing is frozen, records
/// [`DecisionScope::Static`]. With workspace scope off, the choice and its
/// reason are exactly [`choose`] over fleet evidence.
pub fn choose_scoped(
    default: &str,
    config: &EvidenceRoutingConfig,
    evidence: &Evidence,
    workspace: Option<&str>,
    degraded_adapters: &HashSet<String>,
    frozen: Option<&str>,
    roll: f64,
) -> ScopedChoice {
    let candidates = candidate_names(default, config);
    let workspace = workspace.and_then(workspace_key);
    let workspace_evidence = match (&workspace, config.workspace_scope) {
        (Some(key), true) => evidence.in_workspace(key),
        _ => HashMap::new(),
    };
    let considered_workspace = if config.workspace_scope && workspace.is_some() {
        considered_from(&candidates, &workspace_evidence)
    } else {
        Vec::new()
    };
    let considered_fleet = considered_from(&candidates, &evidence.fleet);

    let floor = config.min_attempts;
    let default_judged_here = workspace_evidence
        .get(default)
        .map(|e| e.judged())
        .unwrap_or(0);
    let workspace_decides = frozen.is_none()
        && !considered_workspace.is_empty()
        && !is_poor(&considered_workspace, config)
        && default_judged_here >= floor
        && considered_workspace.iter().any(|e| {
            e.adapter != default && !degraded_adapters.contains(&e.adapter) && e.judged() >= floor
        });

    let (mut choice, deciding) = if workspace_decides {
        (
            choose(
                default,
                config,
                &workspace_evidence,
                degraded_adapters,
                frozen,
                roll,
            ),
            DecisionScope::Workspace,
        )
    } else {
        // N-T61: a workspace-only candidate is not selectable here, and the
        // receipt says so when it would otherwise have won.
        let fleet_config = fleet_scope_config(config);
        let mut fleet_choice = choose(
            default,
            &fleet_config,
            &evidence.fleet,
            degraded_adapters,
            frozen,
            roll,
        );
        if let Some(withheld) = withheld_candidate(
            config,
            &evidence.fleet,
            &fleet_choice.adapter,
            degraded_adapters,
        ) {
            fleet_choice.reason = format!("{}+withheld:{withheld}", fleet_choice.reason);
        }
        (fleet_choice, DecisionScope::Fleet)
    };
    let scope = if is_static_fallback(&choice.reason) {
        DecisionScope::Static
    } else {
        deciding
    };
    if config.workspace_scope {
        choice.reason = format!("{}:{}", scope.as_str(), choice.reason);
    }
    ScopedChoice {
        choice,
        scope,
        workspace,
        considered_workspace,
        considered_fleet,
    }
}

/// A workspace where every candidate has enough evidence and every one
/// verifies below `workspace_poor_threshold`.
#[derive(Debug, Clone, PartialEq)]
pub struct PoorWorkspace {
    pub workspace: String,
    pub candidates: Vec<AdapterEvidence>,
}

/// Every poor workspace in the evidence, sorted by workspace. Empty unless
/// `workspace_scope` is on with a positive threshold and candidates. A
/// candidate with no evidence in a workspace makes it unknown, not poor.
pub fn poor_workspaces(evidence: &Evidence, config: &EvidenceRoutingConfig) -> Vec<PoorWorkspace> {
    if !config.workspace_scope
        || config.workspace_poor_threshold <= 0.0
        || config.candidates.is_empty()
    {
        return Vec::new();
    }
    evidence
        .workspaces()
        .into_iter()
        .filter_map(|workspace| {
            let candidates =
                considered_from(&config.candidates, &evidence.in_workspace(&workspace));
            is_poor(&candidates, config).then_some(PoorWorkspace {
                workspace,
                candidates,
            })
        })
        .collect()
}

/// Directory holding poor-workspace receipts:
/// the state root's `state/evidence_routing`
/// (`~/.needle/state/evidence_routing` by default; ADR-030 decision 5).
pub fn default_state_dir() -> std::path::PathBuf {
    crate::state_dir::evidence_routing_dir()
}

/// Record a poor workspace for the window containing `now`, returning
/// `Ok(true)` only for the first record in that window. The receipt is
/// created exclusively, so every worker that notices the same workspace in
/// the same window emits the signal once between them.
pub fn record_poor_workspace(
    state_dir: &Path,
    poor: &PoorWorkspace,
    window_days: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    use std::io::Write as _;

    let window_secs = 86_400 * i64::from(window_days.max(1));
    let window = now.timestamp().div_euclid(window_secs);
    let slug: String = poor
        .workspace
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = state_dir.join(format!("{slug}--window-{window}.poor.json"));
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("failed to create {}", state_dir.display()))?;
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("failed to create {}", path.display())),
    };
    let receipt = serde_json::json!({
        "schema_version": 1,
        "workspace": poor.workspace,
        "window_days": window_days,
        "recorded_at": now.to_rfc3339(),
        "candidates": poor.candidates.iter().map(AdapterEvidence::receipt).collect::<Vec<_>>(),
    });
    file.write_all(serde_json::to_string_pretty(&receipt)?.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(true)
}

/// Aggregate `attempt.resolved` rows from the telemetry log directory for
/// the last `window_days`, keyed by adapter: the fleet scope of
/// [`Evidence`].
///
/// Reads only files whose date suffix falls in the window and only lines
/// that mention the event, so a 100 GB log directory costs seconds, not
/// minutes. Test and transform logs are skipped.
pub fn evidence_from_logs(log_dir: &Path, window_days: u32) -> HashMap<String, AdapterEvidence> {
    Evidence::from_rows(&ledger_rows(log_dir, window_days)).fleet
}

/// One `attempt.resolved` row with the envelope timestamp that ordered it.
///
/// `timestamp` is `None` when the envelope carried none or it did not parse.
/// Such a row is still a real attempt, so it is kept rather than dropped — a
/// consumer that needs ordering places it last instead of losing the attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    pub timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub data: serde_json::Value,
}

/// The `data` objects of every `attempt.resolved` row in the window.
pub fn ledger_rows(log_dir: &Path, window_days: u32) -> Vec<serde_json::Value> {
    timestamped_ledger_rows(log_dir, window_days)
        .into_iter()
        .map(|row| row.data)
        .collect()
}

/// The `YYYY-MM-DD` day a telemetry log name carries, when it is date-shaped.
///
/// Covers both sink shapes — `<worker>-<session>-YYYY-MM-DD.jsonl` and the
/// size-rotated `<worker>-<session>-YYYY-MM-DD-NNN.jsonl` (three-digit
/// sequence suffix, `telemetry/file_sink.rs`) — by dropping the optional
/// `-NNN` suffix and requiring the strict `####-##-##` shape on the last
/// ten characters. `None` means the name carries no filename day, so the
/// reader bounds the file by line timestamps instead.
fn ledger_file_day(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".jsonl")?;
    // Drop the optional three-digit size-rotation suffix.
    let stem = match stem.rsplit_once('-') {
        Some((head, seq)) if seq.len() == 3 && seq.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => stem,
    };
    let day = stem.get(stem.len().checked_sub(10)?..)?;
    let bytes = day.as_bytes();
    let shaped = bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..].iter().all(u8::is_ascii_digit);
    shaped.then_some(day)
}

/// Every `attempt.resolved` row in the window, with its envelope timestamp.
///
/// The sibling of [`ledger_rows`], and the one that does the work: both share
/// this single file-window walk, so the date-suffix bound, the skipped log
/// kinds and the cutoff comparison cannot drift apart between the routing
/// reader and a consumer that also needs to order rows in time.
pub fn timestamped_ledger_rows(log_dir: &Path, window_days: u32) -> Vec<LedgerRow> {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(i64::from(window_days));
    let cutoff_day = cutoff.format("%Y-%m-%d").to_string();
    let cutoff_ts = cutoff.to_rfc3339();
    let mut rows = Vec::new();
    let Ok(entries) = std::fs::read_dir(log_dir) else {
        return rows;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".jsonl")
            || name.ends_with(".agent.jsonl")
            || name.contains("test")
            || name.starts_with("background-update")
        {
            continue;
        }
        // `<worker>-<session>-YYYY-MM-DD[-NNN].jsonl`: the filename day bounds
        // the file. A name with no date-shaped day is bounded by the line
        // timestamps below instead.
        if ledger_file_day(name).is_some_and(|day| day < cutoff_day.as_str()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            if !line.contains("\"attempt.resolved\"") {
                continue;
            }
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if event.get("event_type").and_then(|v| v.as_str()) != Some("attempt.resolved") {
                continue;
            }
            let stamp = event.get("timestamp").and_then(|v| v.as_str());
            if stamp.is_some_and(|ts| ts < cutoff_ts.as_str()) {
                continue;
            }
            let timestamp = stamp
                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                .map(|ts| ts.with_timezone(&chrono::Utc));
            if let Some(data) = event.get("data").cloned() {
                // ADR-030 decision 5 (N-T52): rows written by tests before
                // state directories were overridden stay in the files until
                // they age out, but no consumer reads them.
                let worker = data.get("worker").and_then(|v| v.as_str()).unwrap_or("");
                let workspace = data.get("workspace").and_then(|v| v.as_str()).unwrap_or("");
                if crate::state_dir::is_fixture_row(worker, workspace) {
                    continue;
                }
                rows.push(LedgerRow { timestamp, data });
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(adapter: &str, attempts: u64, verified: u64, cost: f64) -> AdapterEvidence {
        AdapterEvidence {
            adapter: adapter.into(),
            attempts,
            verified,
            infrastructure: 0,
            decomposed: 0,
            cost_usd: cost,
            costed: attempts,
        }
    }

    fn cfg() -> EvidenceRoutingConfig {
        EvidenceRoutingConfig {
            enabled: true,
            candidates: vec!["a".into(), "b".into()],
            min_attempts: 20,
            exploration_share: 0.1,
            metric: crate::config::EvidenceRoutingMetric::VerifiedSuccessPerUsd,
            adapter_tiers: std::collections::BTreeMap::new(),
            min_improvement: 0.05,
            window_days: 7,
            refresh_secs: 600,
            workspace_scope: false,
            workspace_poor_threshold: 0.0,
            workspace_only_candidates: Vec::new(),
        }
    }

    #[test]
    fn nt18_evidence_routing_off_returns_static_choice_without_receipts() {
        let defaults = EvidenceRoutingConfig::default();
        assert!(!defaults.enabled);
        assert_eq!(defaults.min_attempts, 20);
        assert_eq!(defaults.exploration_share, 0.10);
        assert_eq!(defaults.window_days, 14);
        assert_eq!(defaults.metric.as_str(), "verified_success_per_usd");
        let parsed: EvidenceRoutingConfig =
            serde_yaml::from_str("metric: verified_success_per_usd").unwrap();
        assert_eq!(parsed.metric, defaults.metric);

        let mut off = cfg();
        off.enabled = false;
        let evidence = map(vec![ev("b", 100, 100, 1.0)]);
        let choice = choose("a", &off, &evidence, &HashSet::new(), None, 0.01);
        assert_eq!(choice.adapter, "a");
        assert_eq!(choice.reason, "disabled");
        assert!(!choice.explored);
        assert!(choice.considered.is_empty());
    }

    #[test]
    fn nt18_retry_bias_requires_two_timeouts_and_uses_explicit_tiers() {
        let row = |outcome: &str, reason: &str, timestamp: &str| LedgerRow {
            timestamp: Some(
                chrono::DateTime::parse_from_rfc3339(timestamp)
                    .unwrap()
                    .to_utc(),
            ),
            data: serde_json::json!({
                "bead_id": "nd-1",
                "provisional": false,
                "outcome": outcome,
                "terminal_reason": reason,
            }),
        };
        let rows = vec![
            row("indeterminate", "timeout", "2026-09-01T00:00:00Z"),
            row("work_failure", "exit_code:1", "2026-09-01T00:01:00Z"),
        ];
        let candidates = vec!["standard".into(), "high".into()];
        let tiers = [("standard".into(), 1), ("high".into(), 2)]
            .into_iter()
            .collect();
        assert_eq!(retry_bias_adapter(&rows, "nd-1", &candidates, &tiers), None);

        let rows = vec![
            row("indeterminate", "timeout", "2026-09-01T00:00:00Z"),
            row("work_failure", "error_max_turns", "2026-09-01T00:01:00Z"),
        ];
        assert_eq!(
            retry_bias_adapter(&rows, "nd-1", &candidates, &tiers).as_deref(),
            Some("high")
        );
    }

    #[test]
    fn nt18_missing_loaded_adapter_falls_back_to_static_choice() {
        let choice = Choice {
            adapter: "removed".into(),
            reason: "evidence".into(),
            explored: false,
            considered: Vec::new(),
        };
        let loaded = ["static".to_string()].into_iter().collect();
        assert_eq!(available_choice(&choice, "static", &loaded), "static");
    }

    #[test]
    fn nt18_replay_fixture_changes_selection_only_after_candidates_clear_floor() {
        let fixture = include_str!("../tests/fixtures/nt18-evidence-routing.jsonl");
        let events: Vec<serde_json::Value> = fixture
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let rows: Vec<serde_json::Value> =
            events.iter().map(|event| event["data"].clone()).collect();
        let mut config = cfg();
        config.candidates = vec!["a".into(), "b".into()];
        config.min_attempts = 2;
        config.exploration_share = 0.0;
        config.min_improvement = 0.0;

        let below_floor = Evidence::from_rows(&rows[..3]);
        let low = choose(
            "a",
            &config,
            &below_floor.for_task_class("/repo/", "pluck"),
            &HashSet::new(),
            None,
            0.5,
        );
        assert_eq!(low.adapter, "a");

        let evidence = Evidence::from_rows(&rows);
        let context = evidence.for_task_class("/repo", "pluck");
        let high = choose("a", &config, &context, &HashSet::new(), None, 0.5);
        assert_eq!(high.adapter, "b");
        assert!(high
            .considered
            .iter()
            .all(|candidate| candidate.adapter != "c"));
        let b = context.get("b").expect("configured candidate evidence");
        assert_eq!(b.verified_success_per_usd(), Some(4.0));
        let (lower, upper) = b.metric_ci95().expect("costed metric interval");
        assert!(lower < 4.0 && upper > 4.0);
        assert!(evidence.for_task_class("/other", "pluck").is_empty());
        let mend = evidence.for_task_class("/repo", "mend");
        assert_eq!(mend.len(), 1);
        assert!(mend.contains_key("a"), "mend evidence stays task-scoped");
    }

    fn map(items: Vec<AdapterEvidence>) -> HashMap<String, AdapterEvidence> {
        items.into_iter().map(|e| (e.adapter.clone(), e)).collect()
    }

    #[test]
    fn insufficient_evidence_keeps_the_static_default() {
        let evidence = map(vec![ev("a", 5, 5, 1.0), ev("b", 3, 0, 1.0)]);
        let c = choose("a", &cfg(), &evidence, &HashSet::new(), None, 0.5);
        assert_eq!(c.adapter, "a");
        assert!(c.reason.starts_with("insufficient_evidence"));
        assert!(!c.explored);
        assert_eq!(c.considered.len(), 2);

        // The floor protects the default too: no ledger rows (or too few)
        // means an unknown rate, not zero, so a candidate with evidence must
        // not pull work away from it. On 2026-09-13 this moved 75 codex
        // beads onto GLM flash before the guard existed.
        let evidence = map(vec![ev("b", 40, 30, 30.0)]);
        let c = choose("codex", &cfg(), &evidence, &HashSet::new(), None, 0.5);
        assert_eq!(c.adapter, "codex");
        assert!(
            c.reason
                .starts_with("insufficient_evidence_for_default:0<20"),
            "{}",
            c.reason
        );
        let thin = map(vec![ev("codex", 5, 5, 0.0), ev("b", 40, 30, 30.0)]);
        let c = choose("codex", &cfg(), &thin, &HashSet::new(), None, 0.5);
        assert_eq!(c.adapter, "codex");
        // A degraded default still yields to an eligible candidate.
        let degraded: HashSet<String> = ["codex".to_string()].into_iter().collect();
        let c = choose("codex", &cfg(), &evidence, &degraded, None, 0.5);
        assert_eq!(c.adapter, "b");
    }

    #[test]
    fn higher_verified_success_per_usd_candidate_wins() {
        let evidence = map(vec![ev("a", 40, 20, 40.0), ev("b", 40, 32, 30.0)]);
        let c = choose("a", &cfg(), &evidence, &HashSet::new(), None, 0.5);
        assert_eq!(c.adapter, "b");
        assert!(c.reason.starts_with("evidence:"), "{}", c.reason);

        // Even a modest success-rate lead wins when the configured metric is
        // higher; min_improvement is not a second routing gate.
        let marginal = map(vec![ev("a", 40, 20, 40.0), ev("b", 40, 21, 30.0)]);
        let c = choose("a", &cfg(), &marginal, &HashSet::new(), None, 0.5);
        assert_eq!(c.adapter, "b");

        let unknown_spend = map(vec![ev("a", 40, 20, 0.0), ev("b", 40, 40, 0.0)]);
        let c = choose("a", &cfg(), &unknown_spend, &HashSet::new(), None, 0.5);
        assert_eq!(c.adapter, "a", "unknown spend has no rankable metric");
    }

    #[test]
    fn degraded_and_frozen_never_move_routing_toward_noise() {
        let evidence = map(vec![ev("a", 40, 20, 40.0), ev("b", 40, 32, 30.0)]);
        let degraded: HashSet<String> = ["b".to_string()].into_iter().collect();
        let c = choose("a", &cfg(), &evidence, &degraded, None, 0.5);
        assert_eq!(c.adapter, "a");
        let c = choose(
            "a",
            &cfg(),
            &evidence,
            &HashSet::new(),
            Some("workspace_degraded"),
            0.5,
        );
        assert_eq!(c.adapter, "a");
        assert_eq!(c.reason, "frozen:workspace_degraded");
        // A degraded default yields to any eligible candidate with evidence.
        let degraded: HashSet<String> = ["a".to_string()].into_iter().collect();
        let c = choose("a", &cfg(), &evidence, &degraded, None, 0.5);
        assert_eq!(c.adapter, "b");
    }

    #[test]
    fn nt27_degraded_default_uses_configured_fallback_without_history() {
        let mut config = cfg();
        config.min_attempts = 20;
        let evidence = HashMap::new();
        let degraded: HashSet<String> = ["a".to_string()].into_iter().collect();
        let choice = choose("a", &config, &evidence, &degraded, None, 0.5);
        assert_eq!(choice.adapter, "b");
        assert_eq!(choice.reason, "provider_degraded_fallback:a");
    }

    #[test]
    fn workspace_freeze_also_blocks_retry_tier_override() {
        let tiers = std::collections::BTreeMap::from([("a".into(), 0), ("b".into(), 2)]);
        let loaded: HashSet<String> = ["a".to_string(), "b".to_string()].into_iter().collect();
        let no_provider_degradation = HashSet::new();
        let mut frozen = choose(
            "a",
            &cfg(),
            &HashMap::new(),
            &no_provider_degradation,
            Some("workspace_degraded"),
            0.5,
        );
        assert!(!apply_retry_tier_bias(
            &mut frozen,
            Some("workspace_degraded"),
            Some("b"),
            &tiers,
            &loaded,
            &no_provider_degradation,
        ));
        assert_eq!(frozen.adapter, "a");

        let mut healthy = choose(
            "a",
            &cfg(),
            &HashMap::new(),
            &no_provider_degradation,
            None,
            0.5,
        );
        assert!(apply_retry_tier_bias(
            &mut healthy,
            None,
            Some("b"),
            &tiers,
            &loaded,
            &no_provider_degradation,
        ));
        assert_eq!(healthy.adapter, "b");
    }

    #[test]
    fn degraded_attempt_rows_are_not_learning_evidence() {
        let degraded = serde_json::json!({"provisional": false, "gate_degraded": true});
        let restored = serde_json::json!({"provisional": false});
        assert!(!is_learning_evidence_row(&degraded));
        assert!(is_learning_evidence_row(&restored));
    }

    #[test]
    fn exploration_is_bounded_by_the_share() {
        let evidence = map(vec![ev("a", 40, 30, 40.0), ev("b", 40, 10, 30.0)]);
        let c = choose("a", &cfg(), &evidence, &HashSet::new(), None, 0.05);
        assert!(c.explored);
        assert_eq!(c.adapter, "b");
        let c = choose("a", &cfg(), &evidence, &HashSet::new(), None, 0.5);
        assert!(!c.explored);
        assert_eq!(c.adapter, "a");
    }

    #[test]
    fn nt46_splits_are_attempts_but_never_verified_or_judged() {
        let dir = tempfile::tempdir().unwrap();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let split = serde_json::json!({
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "event_type": "attempt.resolved",
            "worker_id": "w",
            "data": {"adapter": "a", "outcome": "decomposed", "estimated_cost_usd": 0.5, "provisional": false}
        })
        .to_string();
        std::fs::write(
            dir.path().join(format!("w-abcd1234-{today}.jsonl")),
            vec![split; 10].join("\n"),
        )
        .unwrap();
        let evidence = evidence_from_logs(dir.path(), 7);
        let a = evidence.get("a").expect("adapter a");
        assert_eq!((a.attempts, a.verified, a.judged()), (10, 0, 0));
        assert_eq!(a.decomposed, 10);
        assert_eq!(a.success_rate(), None, "splits are no evidence either way");
        assert_eq!(a.costed, 10, "a split is still spend");
    }

    #[test]
    fn infrastructure_failures_do_not_count_against_an_adapter() {
        let e = AdapterEvidence {
            adapter: "a".into(),
            attempts: 30,
            verified: 15,
            infrastructure: 10,
            decomposed: 0,
            cost_usd: 0.0,
            costed: 0,
        };
        assert_eq!(e.judged(), 20);
        assert_eq!(e.success_rate(), Some(0.75));
        assert_eq!(e.cost_per_success(), None);
    }

    #[test]
    fn provisional_and_unmarked_rows_are_not_adapter_evidence() {
        let evidence = Evidence::from_rows(&[
            serde_json::json!({
                "adapter": "adapter-a",
                "workspace": "/srv/project",
                "outcome": "verified_success",
                "provisional": true,
            }),
            serde_json::json!({
                "adapter": "adapter-b",
                "workspace": "/srv/project",
                "outcome": "verified_success",
            }),
        ]);

        assert!(evidence.fleet.is_empty());
        assert!(evidence.workspace.is_empty());
    }

    #[test]
    fn nt27_provider_degraded_replay_excludes_outage_attempts_and_restores_history() {
        let mut rows = Vec::new();
        for index in 0..10 {
            rows.push(serde_json::json!({
                "adapter": "glm-4.7",
                "workspace": "/srv/project",
                "outcome": if index < 5 { "verified_success" } else { "work_failure" },
                "estimated_cost_usd": 1.0,
                "costed": true,
                "provisional": false,
            }));
        }
        for _ in 0..8 {
            rows.push(serde_json::json!({
                "adapter": "glm-4.7",
                "workspace": "/srv/project",
                "outcome": "work_failure",
                "estimated_cost_usd": 1.0,
                "costed": true,
                "provider_degraded": true,
                "provisional": false,
            }));
        }

        let during_outage = Evidence::from_rows(&rows);
        let glm = during_outage
            .fleet
            .get("glm-4.7")
            .expect("pre-outage evidence remains");
        assert_eq!(glm.attempts, 10);
        assert_eq!(glm.verified, 5);
        assert_eq!(glm.success_rate(), Some(0.5));
        assert!(!is_degraded_window_row(&rows[0]));
        assert!(is_degraded_window_row(&rows[10]));

        rows.push(serde_json::json!({
            "adapter": "glm-4.7",
            "workspace": "/srv/project",
            "outcome": "verified_success",
            "estimated_cost_usd": 1.0,
            "costed": true,
            "provisional": false,
        }));
        let restored = Evidence::from_rows(&rows);
        let glm = restored.fleet.get("glm-4.7").expect("restored evidence");
        assert_eq!(glm.attempts, 11);
        assert_eq!(glm.verified, 6);
        assert_eq!(glm.success_rate(), Some(6.0 / 11.0));
    }

    #[test]
    fn evidence_from_logs_reads_only_windowed_ledger_rows() {
        let dir = tempfile::tempdir().unwrap();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let row = |adapter: &str, outcome: &str| {
            serde_json::json!({
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "event_type": "attempt.resolved",
                "worker_id": "w",
                "data": {"adapter": adapter, "outcome": outcome, "estimated_cost_usd": 0.5, "provisional": false}
            })
            .to_string()
        };
        std::fs::write(
            dir.path().join(format!("w-abcd1234-{today}.jsonl")),
            format!(
                "{}\n{}\n{{\"event_type\":\"heartbeat.emitted\"}}\n",
                row("a", "verified_success"),
                row("a", "infrastructure_failure")
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("w-abcd1234-2020-01-01.jsonl"),
            row("a", "verified_success"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(format!("test-worker-{today}.jsonl")),
            row("a", "verified_success"),
        )
        .unwrap();
        let evidence = evidence_from_logs(dir.path(), 7);
        let a = evidence.get("a").expect("adapter a");
        assert_eq!(a.attempts, 2);
        assert_eq!(a.verified, 1);
        assert_eq!(a.infrastructure, 1);
        assert_eq!(a.costed, 2);
    }

    /// An `attempt.resolved` ledger line with an explicit envelope timestamp.
    fn ledger_line_at(ts: &str, adapter: &str, outcome: &str) -> String {
        serde_json::json!({
            "timestamp": ts,
            "event_type": "attempt.resolved",
            "worker_id": "w",
            "data": {"adapter": adapter, "outcome": outcome, "estimated_cost_usd": 0.5, "provisional": false}
        })
        .to_string()
    }

    fn ledger_line_now(adapter: &str, outcome: &str) -> String {
        ledger_line_at(&chrono::Utc::now().to_rfc3339(), adapter, outcome)
    }

    #[test]
    fn timestamped_ledger_rows_reads_rotated_files_inside_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        // The size-rotating sink names overflow files
        // `<worker>-<session>-<date>-<seq:03>.jsonl` (telemetry/file_sink.rs).
        std::fs::write(
            dir.path().join(format!("w-abcd1234-{today}-001.jsonl")),
            ledger_line_now("a", "verified_success"),
        )
        .unwrap();
        let rows = timestamped_ledger_rows(dir.path(), 7);
        assert_eq!(rows.len(), 1, "a rotated file today is inside the window");
        assert_eq!(
            rows[0].data.get("adapter").and_then(|v| v.as_str()),
            Some("a"),
        );
    }

    #[test]
    fn timestamped_ledger_rows_skips_rotated_files_older_than_the_window() {
        let dir = tempfile::tempdir().unwrap();
        // Fresh line timestamps do not rescue an old filename day: the
        // filename bounds the file for rotated names like any other.
        std::fs::write(
            dir.path().join("w-abcd1234-2020-01-01-001.jsonl"),
            ledger_line_now("a", "verified_success"),
        )
        .unwrap();
        assert!(
            timestamped_ledger_rows(dir.path(), 7).is_empty(),
            "an old rotated file is outside the window",
        );
    }

    #[test]
    fn timestamped_ledger_rows_trims_a_name_without_a_filename_day_by_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        // No date-shaped segment in the name: the file is read and bounded
        // by line timestamps, not skipped or trusted wholesale.
        std::fs::write(
            dir.path().join("plain.jsonl"),
            format!(
                "{}\n{}\n",
                ledger_line_at("2020-01-01T00:00:00Z", "a", "verified_success"),
                ledger_line_now("a", "work_failure"),
            ),
        )
        .unwrap();
        let rows = timestamped_ledger_rows(dir.path(), 7);
        assert_eq!(rows.len(), 1, "only the fresh line survives the trim");
        assert_eq!(
            rows[0].data.get("outcome").and_then(|v| v.as_str()),
            Some("work_failure"),
        );
    }

    // ── N-T48: workspace-scoped evidence ──

    /// Ledger rows shaped like the 2026-09-12..14 evidence behind N-T48
    /// (codex 33/34 and flash 9/24 in reddit-media-player; flash 11/15 and
    /// glm 4/48 in pdftract), plus a thin workspace and a poor one. Every
    /// row reports the same known spend, so the N-T18 metric
    /// (`verified_success_per_usd`) ranks exactly as the incident's success
    /// rates did — without a costed spend no candidate has a rankable
    /// metric and every choice here would fall back to static.
    fn replay_rows() -> Vec<serde_json::Value> {
        let mut rows = Vec::new();
        let mut push = |workspace: &str, adapter: &str, verified: u64, attempts: u64| {
            for i in 0..attempts {
                rows.push(serde_json::json!({
                    "workspace": workspace,
                    "adapter": adapter,
                    "provisional": false,
                    "outcome": if i < verified { "verified_success" } else { "work_failure" },
                    "costed": true,
                    "estimated_cost_usd": 1.0,
                }));
            }
        };
        push("/home/coding/reddit-media-player", "codex", 33, 34);
        push("/home/coding/reddit-media-player", "flash", 9, 24);
        push("/home/coding/pdftract", "flash", 11, 15);
        push("/home/coding/pdftract", "glm", 4, 48);
        // A trailing slash is the same workspace.
        push("/home/coding/LOOM/", "flash", 3, 4);
        push("/home/coding/LOOM", "glm", 2, 5);
        push("/home/coding/NEEDLE", "flash", 0, 22);
        push("/home/coding/NEEDLE", "glm", 1, 12);
        rows
    }

    fn scoped_cfg() -> EvidenceRoutingConfig {
        EvidenceRoutingConfig {
            candidates: vec!["flash".into(), "glm".into(), "codex".into()],
            min_attempts: 10,
            exploration_share: 0.0,
            workspace_scope: true,
            workspace_poor_threshold: 0.2,
            ..cfg()
        }
    }

    #[test]
    fn nt48_workspace_evidence_routes_each_workspace_to_its_own_best_adapter() {
        let evidence = Evidence::from_rows(&replay_rows());
        let none = HashSet::new();

        let rmp = choose_scoped(
            "flash",
            &scoped_cfg(),
            &evidence,
            Some("/home/coding/reddit-media-player"),
            &none,
            None,
            0.5,
        );
        assert_eq!(rmp.choice.adapter, "codex");
        assert_eq!(rmp.scope, DecisionScope::Workspace);
        assert!(
            rmp.choice.reason.starts_with("workspace:evidence:"),
            "{}",
            rmp.choice.reason
        );
        assert_eq!(
            rmp.workspace.as_deref(),
            Some("/home/coding/reddit-media-player")
        );

        let pdftract = choose_scoped(
            "glm",
            &scoped_cfg(),
            &evidence,
            Some("/home/coding/pdftract/"),
            &none,
            None,
            0.5,
        );
        assert_eq!(pdftract.choice.adapter, "flash");
        assert_eq!(pdftract.scope, DecisionScope::Workspace);

        // Below the floor in this workspace: fleet evidence decides, and says so.
        let loom = choose_scoped(
            "flash",
            &scoped_cfg(),
            &evidence,
            Some("/home/coding/LOOM"),
            &none,
            None,
            0.5,
        );
        assert_eq!(loom.scope, DecisionScope::Fleet);
        assert!(
            loom.choice.reason.starts_with("fleet:"),
            "{}",
            loom.choice.reason
        );
        let loom_flash = loom
            .considered_workspace
            .iter()
            .find(|e| e.adapter == "flash")
            .map(|e| e.attempts);
        assert_eq!(
            loom_flash,
            Some(4),
            "trailing-slash rows join the workspace"
        );
        assert_eq!(loom.considered_fleet.len(), 3);
    }

    fn workspace_only_cfg() -> EvidenceRoutingConfig {
        EvidenceRoutingConfig {
            workspace_only_candidates: vec!["codex".into()],
            ..scoped_cfg()
        }
    }

    #[test]
    fn nt61_a_workspace_only_candidate_is_withheld_from_fleet_scope() {
        let evidence = Evidence::from_rows(&replay_rows());
        let none = HashSet::new();
        // LOOM is below the workspace floor, so fleet evidence decides — and
        // fleet-wide codex verifies best (33/34). It must not be chosen.
        let loom = choose_scoped(
            "flash",
            &workspace_only_cfg(),
            &evidence,
            Some("/home/coding/LOOM"),
            &none,
            None,
            0.5,
        );
        assert_eq!(loom.scope, DecisionScope::Fleet);
        assert_eq!(loom.choice.adapter, "flash");
        assert!(
            loom.choice.reason.ends_with("+withheld:codex"),
            "{}",
            loom.choice.reason
        );
        // Without the restriction the same evidence does move to codex.
        let unrestricted = choose_scoped(
            "flash",
            &scoped_cfg(),
            &evidence,
            Some("/home/coding/LOOM"),
            &none,
            None,
            0.5,
        );
        assert_eq!(unrestricted.choice.adapter, "codex");
    }

    #[test]
    fn nt61_a_workspace_only_candidate_still_wins_on_its_own_workspace_evidence() {
        let evidence = Evidence::from_rows(&replay_rows());
        let rmp = choose_scoped(
            "flash",
            &workspace_only_cfg(),
            &evidence,
            Some("/home/coding/reddit-media-player"),
            &HashSet::new(),
            None,
            0.5,
        );
        assert_eq!(rmp.choice.adapter, "codex");
        assert_eq!(rmp.scope, DecisionScope::Workspace);
    }

    #[test]
    fn nt61_exploration_never_picks_a_workspace_only_candidate() {
        let evidence = Evidence::from_rows(&replay_rows());
        let config = EvidenceRoutingConfig {
            exploration_share: 0.9,
            ..workspace_only_cfg()
        };
        let none = HashSet::new();
        for roll in [0.0, 0.1, 0.3, 0.5, 0.8] {
            let explored = choose_scoped(
                "flash",
                &config,
                &evidence,
                Some("/home/coding/LOOM"),
                &none,
                None,
                roll,
            );
            assert_ne!(
                explored.choice.adapter, "codex",
                "roll {roll} explored onto a workspace-only candidate: {}",
                explored.choice.reason
            );
        }
    }

    #[test]
    fn nt48_a_poor_workspace_is_signalled_once_per_window_and_never_routed_on() {
        let evidence = Evidence::from_rows(&replay_rows());
        let config = EvidenceRoutingConfig {
            candidates: vec!["flash".into(), "glm".into()],
            ..scoped_cfg()
        };
        let poor = poor_workspaces(&evidence, &config);
        let names: Vec<&str> = poor.iter().map(|p| p.workspace.as_str()).collect();
        assert_eq!(names, vec!["/home/coding/NEEDLE"]);

        // No routing change in the poor workspace: fleet evidence decides.
        let needle = choose_scoped(
            "flash",
            &config,
            &evidence,
            Some("/home/coding/NEEDLE"),
            &HashSet::new(),
            None,
            0.5,
        );
        assert_ne!(needle.scope, DecisionScope::Workspace);
        assert_eq!(needle.choice.adapter, "flash");

        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        assert!(record_poor_workspace(dir.path(), &poor[0], 7, now).unwrap());
        assert!(
            !record_poor_workspace(dir.path(), &poor[0], 7, now).unwrap(),
            "once per window"
        );
        let next_window = now + chrono::Duration::days(7);
        assert!(
            record_poor_workspace(dir.path(), &poor[0], 7, next_window).unwrap(),
            "a new window signals again"
        );

        let off = EvidenceRoutingConfig {
            workspace_poor_threshold: 0.0,
            ..config
        };
        assert!(poor_workspaces(&evidence, &off).is_empty());
    }

    #[test]
    fn nt48_with_workspace_scope_off_the_choice_is_the_fleet_choice_unchanged() {
        let evidence = Evidence::from_rows(&replay_rows());
        let off = EvidenceRoutingConfig {
            workspace_scope: false,
            ..scoped_cfg()
        };
        let none = HashSet::new();
        let scoped = choose_scoped(
            "flash",
            &off,
            &evidence,
            Some("/home/coding/reddit-media-player"),
            &none,
            None,
            0.5,
        );
        let plain = choose("flash", &off, &evidence.fleet, &none, None, 0.5);
        assert_eq!(scoped.choice, plain);
        assert!(scoped.considered_workspace.is_empty());
    }

    #[test]
    fn nt48_freezing_degraded_providers_and_the_default_floor_behave_as_before() {
        let evidence = Evidence::from_rows(&replay_rows());
        let config = scoped_cfg();
        let none = HashSet::new();
        let rmp = Some("/home/coding/reddit-media-player");

        let frozen = choose_scoped(
            "flash",
            &config,
            &evidence,
            rmp,
            &none,
            Some("workspace_degraded"),
            0.5,
        );
        assert_eq!(frozen.choice.adapter, "flash");
        assert_eq!(frozen.scope, DecisionScope::Static);
        assert_eq!(frozen.choice.reason, "static:frozen:workspace_degraded");

        // A degraded provider is never chosen at either scope.
        let degraded: HashSet<String> = ["codex".to_string()].into_iter().collect();
        let c = choose_scoped("flash", &config, &evidence, rmp, &degraded, None, 0.5);
        assert_eq!(c.choice.adapter, "flash");

        // A default with no evidence anywhere keeps its unknown rate.
        let c = choose_scoped("opus", &config, &evidence, rmp, &none, None, 0.5);
        assert_eq!(c.choice.adapter, "opus");
        assert_eq!(c.scope, DecisionScope::Static);
        assert!(
            c.choice
                .reason
                .starts_with("static:insufficient_evidence_for_default"),
            "{}",
            c.choice.reason
        );
    }
}
