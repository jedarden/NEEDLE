//! Template versioning and A/B variant statistics.
//!
//! Reads `agent.dispatched` and `outcome.classified` telemetry events from
//! JSONL log files and aggregates per-variant outcome counts and durations.
//! Once enough beads have been dispatched (default: 50 per variant), a
//! `VariantComparison` can be produced for the `needle stats` command.
//!
//! Leaf module — depends only on `types`.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

// ──────────────────────────────────────────────────────────────────────────────
// Per-variant aggregates
// ──────────────────────────────────────────────────────────────────────────────

/// Aggregate statistics for one template variant.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct VariantStats {
    /// Variant version tag (e.g., `"pluck-default"`, `"pluck-v2"`).
    pub version: String,
    /// Total number of dispatches observed for this variant.
    pub dispatches: u64,
    /// Number of beads that completed with `"Success"` outcome.
    pub successes: u64,
    /// Number of beads that completed with `"Failure"` outcome.
    pub failures: u64,
    /// Number of beads that completed with `"Timeout"` outcome.
    pub timeouts: u64,
    /// Sum of dispatch durations in milliseconds (from `agent.completed`).
    pub total_duration_ms: u64,
}

impl VariantStats {
    /// Success rate as a fraction in `[0.0, 1.0]`.  Returns `None` if no
    /// dispatches have been recorded.
    pub fn success_rate(&self) -> Option<f64> {
        if self.dispatches == 0 {
            None
        } else {
            Some(self.successes as f64 / self.dispatches as f64)
        }
    }

    /// Average dispatch duration in milliseconds.  Returns `None` if no
    /// durations have been recorded.
    pub fn avg_duration_ms(&self) -> Option<f64> {
        if self.dispatches == 0 {
            None
        } else {
            Some(self.total_duration_ms as f64 / self.dispatches as f64)
        }
    }

    /// Whether this variant has accumulated enough dispatches to be
    /// considered statistically meaningful.
    pub fn has_sufficient_data(&self, min_dispatches: u64) -> bool {
        self.dispatches >= min_dispatches
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Comparison report
// ──────────────────────────────────────────────────────────────────────────────

/// Comparison of all variants for a single template name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantComparison {
    /// Template name (e.g., `"pluck"`).
    pub template_name: String,
    /// Minimum dispatch count required before a variant is included.
    pub min_dispatches: u64,
    /// Stats for each variant, keyed by version tag.
    pub variants: BTreeMap<String, VariantStats>,
}

impl VariantComparison {
    /// Returns variants that have at least `min_dispatches` observations.
    pub fn ready_variants(&self) -> Vec<&VariantStats> {
        self.variants
            .values()
            .filter(|v| v.has_sufficient_data(self.min_dispatches))
            .collect()
    }

    /// Returns the variant with the highest success rate among ready variants,
    /// or `None` if no variants are ready.
    pub fn best_variant(&self) -> Option<&VariantStats> {
        self.ready_variants().into_iter().max_by(|a, b| {
            a.success_rate()
                .unwrap_or(0.0)
                .partial_cmp(&b.success_rate().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Aggregator
// ──────────────────────────────────────────────────────────────────────────────

/// Composite key for N-T18 adapter evidence reports.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RoutingEvidenceKey {
    pub workspace: String,
    /// Attempt `prompt_template`, which records the task/strand class.
    pub task_class: String,
    pub adapter: String,
}

/// Per-workspace, per-task-class, per-adapter attempt evidence.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutingEvidenceStats {
    /// All ledger rows in the group, including provisional rows.
    pub attempts: u64,
    /// Rows retained for visibility but excluded from authoritative metrics.
    pub provisional: u64,
    pub verified_successes: u64,
    pub cost_usd: f64,
    pub costed: u64,
}

impl RoutingEvidenceStats {
    /// Verified successes per known USD spent.
    pub fn verified_success_per_usd(&self) -> Option<f64> {
        (self.costed > 0 && self.cost_usd > 0.0)
            .then(|| self.verified_successes as f64 / self.cost_usd)
    }

    /// Approximate 95% Poisson confidence interval for the metric.
    pub fn metric_ci95(&self) -> Option<(f64, f64)> {
        (self.costed > 0 && self.cost_usd > 0.0).then(|| {
            crate::evidence_routing::poisson_rate_ci95(self.verified_successes, self.cost_usd)
        })
    }
}

/// Aggregates template variant statistics from JSONL telemetry log files.
///
/// # Usage
///
/// ```no_run
/// use needle::stats::StatsAggregator;
///
/// let mut agg = StatsAggregator::new(50);
/// agg.load_logs(std::path::Path::new("~/.needle/logs")).unwrap();
/// for (template, cmp) in agg.comparisons() {
///     println!("{template}: {:?}", cmp.best_variant());
/// }
/// ```
pub struct StatsAggregator {
    /// Minimum dispatches per variant before comparisons are produced.
    min_dispatches: u64,
    /// Per-template, per-version stats.
    ///
    /// Outer key: template name (e.g., `"pluck"`).
    /// Inner key: version tag (e.g., `"pluck-v2"`).
    stats: BTreeMap<String, BTreeMap<String, VariantStats>>,
    /// Pending dispatch events waiting for an outcome, keyed by bead_id.
    ///
    /// Maps bead_id → (template_name, template_version).
    pending: BTreeMap<String, (String, String)>,
    /// Pending dispatch durations waiting for an `agent.completed` event,
    /// keyed by bead_id.
    pending_dispatch_start: BTreeMap<String, (String, String)>,
    /// N-T18 report rows keyed by the complete routing context.
    routing_evidence: BTreeMap<RoutingEvidenceKey, RoutingEvidenceStats>,
}

impl StatsAggregator {
    /// Create a new aggregator.
    ///
    /// `min_dispatches` — minimum observations per variant before a variant
    /// is included in comparisons (default: 50).
    pub fn new(min_dispatches: u64) -> Self {
        StatsAggregator {
            min_dispatches,
            stats: BTreeMap::new(),
            pending: BTreeMap::new(),
            pending_dispatch_start: BTreeMap::new(),
            routing_evidence: BTreeMap::new(),
        }
    }

    /// Load and process all `*.jsonl` files under `log_dir`.
    ///
    /// Files are sorted by name (which sorts chronologically for date-prefixed
    /// log files) so events are processed in order.
    pub fn load_logs(&mut self, log_dir: &Path) -> Result<()> {
        let mut paths: Vec<_> = std::fs::read_dir(log_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        paths.sort();

        for path in paths {
            self.load_file(&path)?;
        }
        Ok(())
    }

    /// Load and process a single JSONL file.
    ///
    /// Lines are streamed rather than read whole, so file size does not
    /// bound peak memory.
    pub fn load_file(&mut self, path: &Path) -> Result<()> {
        let file = std::fs::File::open(path)?;
        for line in std::io::BufReader::new(file).lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(line) {
                self.process_event(&event);
            }
        }
        Ok(())
    }

    /// Process a single telemetry event JSON value.
    fn process_event(&mut self, event: &serde_json::Value) {
        let event_type = event.get("event_type").and_then(|v| v.as_str());
        let data = match event.get("data") {
            Some(d) => d,
            None => return,
        };

        if event_type == Some("attempt.resolved") {
            let workspace = data
                .get("workspace")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .trim_end_matches('/')
                .to_string();
            let task_class = data
                .get("task_class")
                .or_else(|| data.get("prompt_template"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let adapter = data
                .get("adapter")
                .and_then(|v| v.as_str())
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let key = RoutingEvidenceKey {
                workspace,
                task_class,
                adapter,
            };
            let row = self.routing_evidence.entry(key).or_default();
            row.attempts += 1;
            if !crate::evidence_routing::is_authoritative_attempt_row(data) {
                row.provisional += 1;
            } else {
                if data.get("outcome").and_then(|v| v.as_str()) == Some("verified_success") {
                    row.verified_successes += 1;
                }
                let costed = data.get("costed").and_then(|v| v.as_bool()).unwrap_or(true);
                if let (true, Some(cost)) = (
                    costed,
                    data.get("estimated_cost_usd").and_then(|v| v.as_f64()),
                ) {
                    row.cost_usd += cost;
                    row.costed += 1;
                }
            }
            return;
        }

        match event_type {
            Some("agent.dispatched") => {
                let bead_id = data.get("bead_id").and_then(|v| v.as_str());
                let template_name = data.get("template_name").and_then(|v| v.as_str());
                let template_version = data.get("template_version").and_then(|v| v.as_str());

                if let (Some(bead_id), Some(name), Some(version)) =
                    (bead_id, template_name, template_version)
                {
                    // Record a dispatch for this variant.
                    let entry = self
                        .stats
                        .entry(name.to_string())
                        .or_default()
                        .entry(version.to_string())
                        .or_insert_with(|| VariantStats {
                            version: version.to_string(),
                            ..Default::default()
                        });
                    entry.dispatches += 1;

                    // Track pending for outcome correlation.
                    self.pending
                        .insert(bead_id.to_string(), (name.to_string(), version.to_string()));
                    self.pending_dispatch_start
                        .insert(bead_id.to_string(), (name.to_string(), version.to_string()));
                }
            }

            Some("agent.completed") => {
                let bead_id = data.get("bead_id").and_then(|v| v.as_str());
                let duration_ms = data.get("duration_ms").and_then(|v| v.as_u64());

                if let (Some(bead_id), Some(duration)) = (bead_id, duration_ms) {
                    if let Some((name, version)) = self.pending_dispatch_start.remove(bead_id) {
                        if let Some(entry) =
                            self.stats.get_mut(&name).and_then(|m| m.get_mut(&version))
                        {
                            entry.total_duration_ms += duration;
                        }
                    }
                }
            }

            Some("outcome.classified") => {
                let bead_id = data.get("bead_id").and_then(|v| v.as_str());
                let outcome = data.get("outcome").and_then(|v| v.as_str());

                if let (Some(bead_id), Some(outcome)) = (bead_id, outcome) {
                    if let Some((name, version)) = self.pending.remove(bead_id) {
                        if let Some(entry) =
                            self.stats.get_mut(&name).and_then(|m| m.get_mut(&version))
                        {
                            match outcome {
                                "Success" => entry.successes += 1,
                                "Failure" => entry.failures += 1,
                                "Timeout" => entry.timeouts += 1,
                                _ => {}
                            }
                        }
                    }
                }
            }

            _ => {}
        }
    }

    /// Produce a `VariantComparison` for every template that has been observed.
    pub fn comparisons(&self) -> BTreeMap<String, VariantComparison> {
        self.stats
            .iter()
            .map(|(template_name, by_version)| {
                let comparison = VariantComparison {
                    template_name: template_name.clone(),
                    min_dispatches: self.min_dispatches,
                    variants: by_version.clone(),
                };
                (template_name.clone(), comparison)
            })
            .collect()
    }

    /// Produce a comparison for a specific template name, or `None` if no
    /// events have been observed for that template.
    pub fn comparison_for(&self, template_name: &str) -> Option<VariantComparison> {
        self.stats
            .get(template_name)
            .map(|by_version| VariantComparison {
                template_name: template_name.to_string(),
                min_dispatches: self.min_dispatches,
                variants: by_version.clone(),
            })
    }

    /// Report ledger rows for each `(workspace, task class, adapter)` tuple.
    /// Provisional attempts remain visible in `attempts` and `provisional`,
    /// but do not contribute to metric or confidence interval.
    pub fn routing_evidence(&self) -> &BTreeMap<RoutingEvidenceKey, RoutingEvidenceStats> {
        &self.routing_evidence
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Percentile helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Calculate the median (50th percentile) from a slice of values.
///
/// The median is the value separating the higher half from the lower half of a data sample.
/// For an odd number of elements, it's the middle value. For an even number, it's the
/// average of the two middle values.
///
/// # Edge Cases
///
/// This function handles all edge cases gracefully:
///
/// - **Empty slice**: Returns `0` (no data available)
/// - **Single element**: Returns that element (the only value available)
/// - **Even number of elements**: Returns the average of the two middle values
///
/// # Examples
///
/// ## Basic usage
///
/// ```
/// use needle::stats::calculate_median;
///
/// let latencies = vec![10u128, 20, 30, 40, 50];
/// let median = calculate_median(&latencies);
/// assert_eq!(median, 30); // Middle value
/// ```
///
/// ## Even number of elements
///
/// ```
/// use needle::stats::calculate_median;
///
/// let latencies = vec![10u128, 20, 30, 40];
/// let median = calculate_median(&latencies);
/// assert_eq!(median, 25); // Average of 20 and 30
/// ```
pub fn calculate_median(latencies: &[u128]) -> u128 {
    if latencies.is_empty() {
        return 0;
    }

    let n = latencies.len();
    if n == 1 {
        return latencies[0];
    }

    let mut sorted = Vec::from(latencies);
    sorted.sort();

    let mid = n / 2;
    if n % 2 == 1 {
        // Odd number of elements: return middle value
        sorted[mid]
    } else {
        // Even number of elements: return average of two middle values
        (sorted[mid - 1] + sorted[mid]) / 2
    }
}

/// Calculate the 95th percentile from a slice of values.
///
/// The 95th percentile (p95) is the value below which 95% of observations
/// fall. It is commonly used to understand the "tail" of a distribution
/// — for example, in latency metrics, p95 tells you that 95% of requests
/// completed within this time, while the slowest 5% took longer.
///
/// # Edge Cases
///
/// This function handles all edge cases gracefully:
///
/// - **Empty slice**: Returns `0` (no data available)
/// - **Single element**: Returns that element (the only value available)
/// - **Two elements**: Uses linear interpolation to estimate p95 between the two values
/// - **Small samples (2-3 elements)**: Linear interpolation provides a reasonable estimate
///
/// All edge cases return sensible results without panicking.
///
/// # Algorithm
///
/// This function uses **linear interpolation**, which is the same method
/// used by Criterion.rs and is more accurate than the nearest-rank method:
///
/// 1. If the slice is empty, return 0 (no data case)
/// 2. If the slice has one element, return that element
/// 3. Sort the values in ascending order
/// 4. Calculate the rank: `rank = 0.95 * (n - 1)` where `n` is the number of elements
/// 5. Split the rank into integer and fractional parts
/// 6. Return the linear interpolation: `floor_value + (ceiling_value - floor_value) * fraction`
/// 7. Round to the nearest integer for the final result
///
/// This method was chosen because:
/// - **Accurate**: Uses linear interpolation like Criterion.rs for smooth percentile estimates
/// - **Standard**: Matches the behavior of common benchmarking libraries
/// - **Well-documented**: The algorithm is described in statistical literature
/// - **Deterministic**: Always produces the same result for the same input
/// - **Handles all sample sizes**: Works correctly from 0 to very large datasets
///
/// Note: This uses linear interpolation, not nearest-rank. For example, with 10 elements
/// `[10, 20, ..., 100]`, the 95th percentile is approximately `95.5` (rounded to `96`),
/// not the maximum value `100`.
///
/// # Examples
///
/// ## Basic usage with sorted data
///
/// ```
/// use needle::stats::calculate_p95;
///
/// let latencies = vec![10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100];
/// let p95 = calculate_p95(&latencies);
/// // rank = 0.95 * 9 = 8.55, floor_index = 8, fraction = 0.55
/// // floor_value = 90, ceiling_value = 100
/// // interpolated = 90 + 10 * 0.55 = 95.5 → 96
/// assert_eq!(p95, 96);
/// ```
///
/// ## Works with unsorted input (sorts internally)
///
/// ```
/// use needle::stats::calculate_p95;
///
/// let unsorted = vec![100u128, 10, 50, 30, 70, 40, 60, 20, 80, 90];
/// let p95 = calculate_p95(&unsorted);
/// assert_eq!(p95, 96); // Function sorts internally → same result
/// ```
///
/// ## Larger dataset
///
/// ```
/// use needle::stats::calculate_p95;
///
/// // 20 elements: rank = 0.95 * 19 = 18.05, floor_index = 18, fraction = 0.05
/// let data = vec![10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100,
///                  110, 120, 130, 140, 150, 160, 170, 180, 190, 200];
/// let p95 = calculate_p95(&data);
/// // floor_value = 190, ceiling_value = 200
/// // interpolated = 190 + 10 * 0.05 = 190.5 → 191
/// assert_eq!(p95, 191);
/// ```
///
/// ## Single element (degenerate case)
///
/// ```
/// use needle::stats::calculate_p95;
///
/// let single = vec![42u128];
/// let p95 = calculate_p95(&single);
/// assert_eq!(p95, 42); // Only value available
/// ```
///
/// ## Empty input
///
/// ```
/// use needle::stats::calculate_p95;
///
/// let empty: Vec<u128> = vec![];
/// let p95 = calculate_p95(&empty);
/// assert_eq!(p95, 0); // No data → returns 0
/// ```
///
/// ## Two elements (small sample)
///
/// ```
/// use needle::stats::calculate_p95;
///
/// let two = vec![10u128, 20];
/// let p95 = calculate_p95(&two);
/// // rank = 0.95 * 1 = 0.95, floor_index = 0, fraction = 0.95
/// // floor_value = 10, ceiling_value = 20
/// // interpolated = 10 + 10 * 0.95 = 19.5 → 20
/// assert_eq!(p95, 20); // Linear interpolation estimates p95
/// ```
///
/// ## Three elements (small sample)
///
/// ```
/// use needle::stats::calculate_p95;
///
/// let three = vec![10u128, 20, 30];
/// let p95 = calculate_p95(&three);
/// // rank = 0.95 * 2 = 1.9, floor_index = 1, fraction = 0.9
/// // floor_value = 20, ceiling_value = 30
/// // interpolated = 20 + 10 * 0.9 = 29.0 → 29
/// assert_eq!(p95, 29); // Linear interpolation estimates p95
/// ```
///
/// ## Real-world latency example
///
/// ```
/// use needle::stats::calculate_p95;
///
/// // Simulated latency data in milliseconds
/// let latencies = vec![
///     12, 15, 18, 20, 22, 25, 28, 30, 35, 40,
///     45, 50, 55, 60, 70, 80, 90, 100, 120, 150
/// ];
/// let p95 = calculate_p95(&latencies);
/// // rank = 0.95 * 19 = 18.05, floor_index = 18, fraction = 0.05
/// // floor_value = 120, ceiling_value = 150
/// // interpolated = 120 + 30 * 0.05 = 121.5 → 122
/// assert_eq!(p95, 122);
/// ```
///
/// # See Also
///
/// - [`docs/p95-calculation-algorithms.md`](../../docs/p95-calculation-algorithms.html) — Comprehensive survey of p95 algorithms and recommendations
pub fn calculate_p95(latencies: &[u128]) -> u128 {
    if latencies.is_empty() {
        return 0;
    }

    let n = latencies.len();
    if n == 1 {
        return latencies[0];
    }

    let mut sorted = Vec::from(latencies);
    sorted.sort();

    // Linear interpolation method (like Criterion.rs)
    // Formula: rank = (p / 100) * (n - 1)
    // For p95: rank = 0.95 * (n - 1)
    let rank = 0.95 * (n - 1) as f64;
    let floor_index = rank.floor() as usize;
    let fraction = rank - floor_index as f64;

    let floor_value = sorted[floor_index];
    let ceiling_value = sorted[floor_index + 1];

    // Linear interpolation: floor + (ceiling - floor) * fraction
    let interpolated = floor_value as f64 + (ceiling_value - floor_value) as f64 * fraction;

    // Round to nearest integer.
    // Add a small epsilon to handle floating point precision issues (e.g., 95.5 → 95.4999... → 95).
    // Standard rounding: 95.0-95.499... → 95, 95.5-96.499... → 96
    let epsilon = 1e-9;
    (interpolated + epsilon).round() as u128
}

/// Calculate the 99th percentile from a slice of values.
///
/// The 99th percentile (p99) is the value below which 99% of observations
/// fall. It is commonly used to understand the extreme tail of a distribution
/// — for example, in latency metrics, p99 tells you that 99% of requests
/// completed within this time, while the slowest 1% took longer.
///
/// # Edge Cases
///
/// This function handles all edge cases gracefully:
///
/// - **Empty slice**: Returns `0` (no data available)
/// - **Single element**: Returns that element (the only value available)
/// - **Two elements**: Uses linear interpolation to estimate p99 between the two values
/// - **Small samples (2-3 elements)**: Linear interpolation provides a reasonable estimate
///
/// All edge cases return sensible results without panicking.
///
/// # Algorithm
///
/// This function uses **linear interpolation**, which is the same method
/// used by Criterion.rs and is more accurate than the nearest-rank method:
///
/// 1. If the slice is empty, return 0 (no data case)
/// 2. If the slice has one element, return that element
/// 3. Sort the values in ascending order
/// 4. Calculate the rank: `rank = 0.99 * (n - 1)` where `n` is the number of elements
/// 5. Split the rank into integer and fractional parts
/// 6. Return the linear interpolation: `floor_value + (ceiling_value - floor_value) * fraction`
/// 7. Round to the nearest integer for the final result
///
/// This method was chosen because:
/// - **Accurate**: Uses linear interpolation like Criterion.rs for smooth percentile estimates
/// - **Standard**: Matches the behavior of common benchmarking libraries
/// - **Well-documented**: The algorithm is described in statistical literature
/// - **Deterministic**: Always produces the same result for the same input
/// - **Handles all sample sizes**: Works correctly from 0 to very large datasets
///
/// Note: This uses linear interpolation, not nearest-rank. For example, with 10 elements
/// `[10, 20, ..., 100]`, the 99th percentile is approximately `99.1` (rounded to `99`),
/// not the maximum value `100`.
///
/// # Examples
///
/// ## Basic usage with sorted data
///
/// ```
/// use needle::stats::calculate_p99;
///
/// let latencies = vec![10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100];
/// let p99 = calculate_p99(&latencies);
/// // rank = 0.99 * 9 = 8.91, floor_index = 8, fraction = 0.91
/// // floor_value = 90, ceiling_value = 100
/// // interpolated = 90 + 10 * 0.91 = 99.1 → 99
/// assert_eq!(p99, 99);
/// ```
///
/// ## Works with unsorted input (sorts internally)
///
/// ```
/// use needle::stats::calculate_p99;
///
/// let unsorted = vec![100u128, 10, 50, 30, 70, 40, 60, 20, 80, 90];
/// let p99 = calculate_p99(&unsorted);
/// assert_eq!(p99, 99); // Function sorts internally → same result
/// ```
///
/// ## Larger dataset
///
/// ```
/// use needle::stats::calculate_p99;
///
/// // 20 elements: rank = 0.99 * 19 = 18.81, floor_index = 18, fraction = 0.81
/// let data = vec![10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100,
///                  110, 120, 130, 140, 150, 160, 170, 180, 190, 200];
/// let p99 = calculate_p99(&data);
/// // floor_value = 190, ceiling_value = 200
/// // interpolated = 190 + 10 * 0.81 = 198.1 → 198
/// assert_eq!(p99, 198);
/// ```
///
/// ## Single element (degenerate case)
///
/// ```
/// use needle::stats::calculate_p99;
///
/// let single = vec![42u128];
/// let p99 = calculate_p99(&single);
/// assert_eq!(p99, 42); // Only value available
/// ```
///
/// ## Empty input
///
/// ```
/// use needle::stats::calculate_p99;
///
/// let empty: Vec<u128> = vec![];
/// let p99 = calculate_p99(&empty);
/// assert_eq!(p99, 0); // No data → returns 0
/// ```
///
/// ## Two elements (small sample)
///
/// ```
/// use needle::stats::calculate_p99;
///
/// let two = vec![10u128, 20];
/// let p99 = calculate_p99(&two);
/// // rank = 0.99 * 1 = 0.99, floor_index = 0, fraction = 0.99
/// // floor_value = 10, ceiling_value = 20
/// // interpolated = 10 + 10 * 0.99 = 19.9 → 20
/// assert_eq!(p99, 20); // Linear interpolation estimates p99
/// ```
///
/// ## Three elements (small sample)
///
/// ```
/// use needle::stats::calculate_p99;
///
/// let three = vec![10u128, 20, 30];
/// let p99 = calculate_p99(&three);
/// // rank = 0.99 * 2 = 1.98, floor_index = 1, fraction = 0.98
/// // floor_value = 20, ceiling_value = 30
/// // interpolated = 20 + 10 * 0.98 = 29.8 → 30
/// assert_eq!(p99, 30); // Linear interpolation estimates p99
/// ```
///
/// ## Real-world latency example
///
/// ```
/// use needle::stats::calculate_p99;
///
/// // Simulated latency data in milliseconds
/// let latencies = vec![
///     12, 15, 18, 20, 22, 25, 28, 30, 35, 40,
///     45, 50, 55, 60, 70, 80, 90, 100, 120, 150
/// ];
/// let p99 = calculate_p99(&latencies);
/// // rank = 0.99 * 19 = 18.81, floor_index = 18, fraction = 0.81
/// // floor_value = 120, ceiling_value = 150
/// // interpolated = 120 + 30 * 0.81 = 144.3 → 144
/// assert_eq!(p99, 144);
/// ```
///
/// # See Also
///
/// - [`calculate_p95`](fn@calculate_p95) — Calculate the 95th percentile
pub fn calculate_p99(latencies: &[u128]) -> u128 {
    if latencies.is_empty() {
        return 0;
    }

    let n = latencies.len();
    if n == 1 {
        return latencies[0];
    }

    let mut sorted = Vec::from(latencies);
    sorted.sort();

    // Linear interpolation method (like Criterion.rs)
    // Formula: rank = (p / 100) * (n - 1)
    // For p99: rank = 0.99 * (n - 1)
    let rank = 0.99 * (n - 1) as f64;
    let floor_index = rank.floor() as usize;
    let fraction = rank - floor_index as f64;

    let floor_value = sorted[floor_index];
    let ceiling_value = sorted[floor_index + 1];

    // Linear interpolation: floor + (ceiling - floor) * fraction
    let interpolated = floor_value as f64 + (ceiling_value - floor_value) as f64 * fraction;

    // Round to nearest integer.
    // Add a small epsilon to handle floating point precision issues (e.g., 99.5 → 99.4999... → 99).
    // Standard rounding: 99.0-99.499... → 99, 99.5-100.499... → 100
    let epsilon = 1e-9;
    (interpolated + epsilon).round() as u128
}

// ──────────────────────────────────────────────────────────────────────────────
// P95 aggregation utilities
// ──────────────────────────────────────────────────────────────────────────────

/// Collector for aggregating samples across multiple benchmark iterations.
///
/// This struct provides a statistically sound way to aggregate latency measurements
/// across multiple iterations and calculate a single p95 percentile.
///
/// # Statistical Approach
///
/// The correct way to aggregate percentiles across multiple iterations is to:
/// 1. **Pool all samples** from all iterations into a single dataset
/// 2. **Calculate one p95** on the pooled data
///
/// **Do NOT average p95 values** from individual iterations — this is statistically
/// invalid because percentiles are non-linear statistics. Averaging them produces
/// misleading results.
///
/// # Example
///
/// ```no_run
/// use needle::stats::P95Collector;
/// use std::time::Instant;
///
/// let mut collector = P95Collector::new();
///
/// // Run benchmark for 50 iterations
/// for _ in 0..50 {
///     let start = Instant::now();
///     // ... perform work ...
///     collector.record(start.elapsed().as_micros());
/// }
///
/// // Calculate p95 across all iterations
/// let p95_us = collector.p95();
/// println!("p95 latency: {} μs", p95_us);
/// ```
#[derive(Debug, Clone, Default)]
pub struct P95Collector {
    /// All recorded latency samples in microseconds.
    samples: Vec<u128>,
}

impl P95Collector {
    /// Create a new empty collector.
    pub fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }

    /// Create a new collector with pre-allocated capacity.
    ///
    /// Use this when you know how many samples you'll collect to avoid
    /// reallocations during benchmarking.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            samples: Vec::with_capacity(capacity),
        }
    }

    /// Record a single latency sample in microseconds.
    pub fn record(&mut self, latency_us: u128) {
        self.samples.push(latency_us);
    }

    /// Record multiple latency samples at once.
    pub fn record_all(&mut self, latencies: impl IntoIterator<Item = u128>) {
        self.samples.extend(latencies);
    }

    /// Calculate the p95 percentile across all recorded samples.
    ///
    /// Returns `0` if no samples have been recorded.
    pub fn p95(&self) -> u128 {
        calculate_p95(&self.samples)
    }

    /// Return the number of samples collected.
    pub fn count(&self) -> usize {
        self.samples.len()
    }

    /// Clear all recorded samples.
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Get a reference to the underlying samples.
    pub fn samples(&self) -> &[u128] {
        &self.samples
    }

    /// Calculate additional statistics on the collected samples.
    ///
    /// Returns `(min, max, avg)` in microseconds, or `None` if no samples.
    pub fn stats(&self) -> Option<(u128, u128, f64)> {
        if self.samples.is_empty() {
            return None;
        }
        let min = *self.samples.iter().min().unwrap();
        let max = *self.samples.iter().max().unwrap();
        let sum: u128 = self.samples.iter().sum();
        let avg = sum as f64 / self.samples.len() as f64;
        Some((min, max, avg))
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Stats engine — multi-dimensional outcome aggregation
// ──────────────────────────────────────────────────────────────────────────────

/// Grouping dimension for the `needle stats` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsDimension {
    /// Group by template version tag (e.g., `"pluck-v2"`).
    TemplateVersion,
    /// Group by template name / task type (e.g., `"pluck"`).
    TaskType,
    /// Group by worker identifier (e.g., `"needle-alpha"`).
    Worker,
    /// Group by the adapter that executed each attempt (e.g.
    /// `"claude-code-glm-4.7"`), read from `attempt.resolved` ledger rows.
    Adapter,
    /// Group by the semantic ledger outcome of each attempt (e.g.
    /// `"verified_success"`), read from `attempt.resolved` ledger rows.
    Outcome,
    /// Group by the provider-returned model that executed each attempt.
    Model,
    /// Group by the adapter alias requested for each attempt. For historical
    /// rows without `requested_model`, compatibility `model` is the requested
    /// identifier and is never treated as effective-model evidence.
    RequestedModel,
    /// Group by the workspace each attempt ran in (last path component),
    /// read from `attempt.resolved` ledger rows.
    Workspace,
}

impl StatsDimension {
    /// Whether this dimension aggregates `attempt.resolved` ledger rows
    /// (one attempt per row) rather than correlating per-bead dispatch events.
    pub fn is_attempt_dimension(self) -> bool {
        matches!(
            self,
            StatsDimension::Adapter
                | StatsDimension::Outcome
                | StatsDimension::Model
                | StatsDimension::RequestedModel
                | StatsDimension::Workspace
        )
    }
}

/// Aggregated statistics row for one value of a grouping dimension.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StatsRow {
    /// The dimension value (version, task type, worker id, adapter, or
    /// ledger outcome).
    pub key: String,
    /// Total number of beads dispatched in this group.
    ///
    /// For the `Adapter`, `Outcome`, `Model`, `RequestedModel`, and
    /// `Workspace` dimensions this counts attempts (one `attempt.resolved`
    /// row per attempt), not dispatches.
    pub beads: u64,
    /// Number of rows in this group without accepted attempt identity
    /// (`"provisional": true`, or a missing/invalid flag). Populated only by
    /// attempt dimensions. These rows are excluded from learning evidence and
    /// authoritative SLOs (plan section 4.4 step 1).
    pub provisional: u64,
    /// Number of beads that completed with `"Success"` outcome.
    pub pass: u64,
    /// Number of beads that completed with `"Failure"` outcome.
    pub fail: u64,
    /// Number of beads that completed with `"Timeout"` outcome.
    pub timeout: u64,
    /// Number of attempts that resolved as `infrastructure_failure` (provider
    /// or gate outage, not the bead's fault). Attempt dimensions only.
    #[serde(default)]
    pub infra: u64,
    /// Number of attempts that resolved as `decomposed`: the bead was split
    /// into children instead of delivered (ADR-030). They earn no verified
    /// credit and are no failure, so they leave `pass_rate()`'s denominator.
    /// Attempt dimensions only.
    #[serde(default)]
    pub decomposed: u64,
    /// Number of rows whose cost is known: attempts whose row is costed (or,
    /// for rows written before the flag existed, carries `estimated_cost_usd`)
    /// and effort events that report a cost. The denominator of
    /// `avg_cost_usd()`: an uncosted attempt's cost is unknown, never zero
    /// (ADR-030).
    #[serde(default)]
    pub costed: u64,
    /// Sum of (tokens_in + tokens_out) across all effort events in this group.
    pub total_tokens: u64,
    /// Sum of `estimated_cost_usd` across all effort events in this group.
    pub total_cost_usd: f64,
    /// Number of rows with token data: every effort event, and the attempt
    /// rows that reported tokens (denominator for `avg_tokens()`).
    pub effort_events: u64,
}

/// Archive handoff counters for the selected telemetry window.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveStats {
    /// Number of attempts successfully published to the local spool.
    pub spooled: u64,
    /// Number of attempts whose local archive handoff failed.
    pub archive_failed: u64,
    /// Sum of bundle bytes reported by successful spool events.
    pub bytes_spooled: u64,
}

/// Incremental accumulator behind [`compute_stats`],
/// [`compute_attempt_stats`], and [`compute_archive_stats`].
///
/// Feed events with [`Self::observe`] one at a time and take the results
/// with [`Self::into_parts`]. This is the streaming entry point for
/// time-bounded reads over large log roots: events are aggregated as they
/// stream past and never retained, so peak memory is the aggregation state
/// (one row per group, plus a `bead_id → group` map for the dispatch
/// dimensions) — not the window.
pub struct StatsAccumulator {
    dimension: StatsDimension,
    archive: ArchiveStats,
    // bead_id → dimension key (populated from agent.dispatched events)
    bead_key: std::collections::HashMap<String, String>,
    rows: BTreeMap<String, StatsRow>,
}

impl StatsAccumulator {
    /// Create an accumulator for `dimension`.
    pub fn new(dimension: StatsDimension) -> Self {
        StatsAccumulator {
            dimension,
            archive: ArchiveStats::default(),
            bead_key: std::collections::HashMap::new(),
            rows: BTreeMap::new(),
        }
    }

    /// Aggregate one telemetry event. Events that carry nothing for the
    /// dimension (or for the archive counters) are ignored.
    pub fn observe(&mut self, event: &crate::telemetry::TelemetryEvent) {
        match event.event_type.as_str() {
            "attempt.spooled" => {
                self.archive.spooled += 1;
                self.archive.bytes_spooled = self.archive.bytes_spooled.saturating_add(
                    event
                        .data
                        .get("bundle_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                );
            }
            "attempt.archive_failed" => self.archive.archive_failed += 1,
            "attempt.resolved" if self.dimension.is_attempt_dimension() => {
                self.observe_attempt_row(event);
            }
            "agent.dispatched" | "outcome.classified" | "effort.recorded"
                if !self.dimension.is_attempt_dimension() =>
            {
                self.observe_correlated(event);
            }
            _ => {}
        }
    }

    /// Aggregate one `attempt.resolved` ledger row under the dimension
    /// (port of the former `compute_attempt_stats` loop body).
    fn observe_attempt_row(&mut self, event: &crate::telemetry::TelemetryEvent) {
        // ADR-030 decision 5 (N-T52): rows written by tests before state
        // directories were overridden stay in the files until they age out,
        // but no consumer reads them.
        let worker = event
            .data
            .get("worker")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let workspace = event
            .data
            .get("workspace")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if crate::state_dir::is_fixture_row(worker, workspace) {
            return;
        }
        let key_field = match self.dimension {
            StatsDimension::Adapter => "adapter",
            StatsDimension::Outcome => "outcome",
            StatsDimension::Model => "effective_model",
            StatsDimension::RequestedModel => "requested_model",
            StatsDimension::Workspace => "workspace",
            // observe() only routes attempt rows to attempt dimensions.
            StatsDimension::TemplateVersion | StatsDimension::TaskType | StatsDimension::Worker => {
                return
            }
        };
        let raw_key = event
            .data
            .get(key_field)
            .or_else(|| {
                (self.dimension == StatsDimension::RequestedModel)
                    .then(|| event.data.get("model"))
                    .flatten()
            })
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        // A workspace is a path; its last component is the readable name.
        let key = if matches!(self.dimension, StatsDimension::Workspace) {
            raw_key
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(raw_key)
                .to_string()
        } else {
            raw_key.to_string()
        };

        let row = self.rows.entry(key.clone()).or_insert_with(|| StatsRow {
            key,
            ..Default::default()
        });
        row.beads += 1;
        if !crate::evidence_routing::is_authoritative_attempt_row(&event.data) {
            row.provisional += 1;
        }

        match event.data.get("outcome").and_then(|v| v.as_str()) {
            Some("verified_success") => row.pass += 1,
            Some("work_failure") => row.fail += 1,
            Some("indeterminate") => row.timeout += 1,
            Some("infrastructure_failure") => row.infra += 1,
            Some(crate::attempt_accounting::DECOMPOSED) => row.decomposed += 1,
            _ => {}
        }

        let tokens_in = event.data.get("tokens_in").and_then(|v| v.as_u64());
        let tokens_out = event.data.get("tokens_out").and_then(|v| v.as_u64());
        // Only rows that reported tokens average them in.
        if tokens_in.is_some() || tokens_out.is_some() {
            row.total_tokens += tokens_in.unwrap_or(0) + tokens_out.unwrap_or(0);
            row.effort_events += 1;
        }
        // `costed: false` is an unknown cost, never a free attempt (N-T47);
        // rows written before the flag existed are costed when they carry one.
        let costed = event
            .data
            .get("costed")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if let (true, Some(cost)) = (
            costed,
            event
                .data
                .get("estimated_cost_usd")
                .and_then(|v| v.as_f64()),
        ) {
            row.total_cost_usd += cost;
            row.costed += 1;
        }
    }

    /// Aggregate one `agent.dispatched` / `outcome.classified` /
    /// `effort.recorded` event under the bead-correlated dispatch dimensions
    /// (port of the former `compute_stats` loop body).
    fn observe_correlated(&mut self, event: &crate::telemetry::TelemetryEvent) {
        match event.event_type.as_str() {
            "agent.dispatched" => {
                let bead_id = match event.bead_id.as_ref() {
                    Some(b) => b.as_ref().to_string(),
                    None => return,
                };
                let key = match self.dimension {
                    StatsDimension::TemplateVersion => event
                        .data
                        .get("template_version")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string(),
                    StatsDimension::TaskType => event
                        .data
                        .get("template_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string(),
                    StatsDimension::Worker => event.worker_id.clone(),
                    // observe() never routes attempt dimensions here.
                    StatsDimension::Adapter
                    | StatsDimension::Outcome
                    | StatsDimension::Model
                    | StatsDimension::RequestedModel
                    | StatsDimension::Workspace => return,
                };
                self.bead_key.insert(bead_id, key.clone());
                let row = self.rows.entry(key.clone()).or_insert_with(|| StatsRow {
                    key: key.clone(),
                    ..Default::default()
                });
                row.beads += 1;
            }

            "outcome.classified" => {
                let bead_id = match event.bead_id.as_ref() {
                    Some(b) => b.as_ref().to_string(),
                    None => return,
                };
                if let Some(key) = self.bead_key.get(&bead_id) {
                    if let Some(row) = self.rows.get_mut(key) {
                        match event.data.get("outcome").and_then(|v| v.as_str()) {
                            Some("Success") => row.pass += 1,
                            Some("Failure") => row.fail += 1,
                            Some("Timeout") => row.timeout += 1,
                            _ => {}
                        }
                    }
                }
            }

            "effort.recorded" => {
                let bead_id = match event.bead_id.as_ref() {
                    Some(b) => b.as_ref().to_string(),
                    None => return,
                };
                if let Some(key) = self.bead_key.get(&bead_id) {
                    if let Some(row) = self.rows.get_mut(key) {
                        let tokens_in = event
                            .data
                            .get("tokens_in")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let tokens_out = event
                            .data
                            .get("tokens_out")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        row.total_tokens += tokens_in + tokens_out;
                        if let Some(cost) = event
                            .data
                            .get("estimated_cost_usd")
                            .and_then(|v| v.as_f64())
                        {
                            row.total_cost_usd += cost;
                            row.costed += 1;
                        }
                        row.effort_events += 1;
                    }
                }
            }

            _ => {}
        }
    }

    /// Take the aggregated rows and the archive counters.
    pub fn into_parts(self) -> (Vec<StatsRow>, ArchiveStats) {
        (self.rows.into_values().collect(), self.archive)
    }
}

/// Count archive handoffs without changing the grouping semantics of the
/// regular stats dimensions. These events are deliberately independent of
/// `attempt.resolved`: a failed handoff still needs to be visible.
pub fn compute_archive_stats(events: &[crate::telemetry::TelemetryEvent]) -> ArchiveStats {
    let mut acc = StatsAccumulator::new(StatsDimension::Outcome);
    for event in events {
        acc.observe(event);
    }
    acc.into_parts().1
}

impl StatsRow {
    /// Pass rate as a fraction in `[0.0, 1.0]`: verified successes over the
    /// attempts that could have earned one. Decomposed attempts are excluded
    /// (ADR-030), so splitting a bead never moves the rate. `None` when no
    /// such attempt exists.
    pub fn pass_rate(&self) -> Option<f64> {
        let judged = self.beads.saturating_sub(self.decomposed);
        if judged == 0 {
            None
        } else {
            Some(self.pass as f64 / judged as f64)
        }
    }

    /// Average total tokens (in + out) per effort event. `None` when no effort data.
    pub fn avg_tokens(&self) -> Option<f64> {
        if self.effort_events == 0 {
            None
        } else {
            Some(self.total_tokens as f64 / self.effort_events as f64)
        }
    }

    /// Average cost in USD over the rows whose cost is known. `None` when no
    /// row's cost is known: an uncosted attempt never averages in as zero.
    pub fn avg_cost_usd(&self) -> Option<f64> {
        if self.costed == 0 {
            None
        } else {
            Some(self.total_cost_usd / self.costed as f64)
        }
    }
}

/// Compute per-group statistics from a pre-filtered slice of telemetry events.
///
/// Correlates `agent.dispatched`, `outcome.classified`, and `effort.recorded`
/// events by `bead_id`, grouping each bead under the chosen `dimension`.
///
/// The `Adapter` and `Outcome` dimensions do not correlate per-bead events at
/// all: they aggregate the `attempt.resolved` ledger rows directly (plan
/// section 4.4 step 1), one attempt per row.
///
/// Pass the result of [`telemetry::read_logs`] (already time-filtered) here.
pub fn compute_stats(
    events: &[crate::telemetry::TelemetryEvent],
    dimension: StatsDimension,
) -> Vec<StatsRow> {
    if dimension.is_attempt_dimension() {
        return compute_attempt_stats(events, dimension);
    }

    let mut acc = StatsAccumulator::new(dimension);
    for event in events {
        acc.observe(event);
    }
    acc.into_parts().0
}

/// Aggregate the `attempt.resolved` ledger rows under the `Adapter` or
/// `Outcome` dimension (plan section 4.4 step 1, N-T16).
///
/// Each ledger row is one attempt, so a row's count is attempts rather than
/// dispatches correlated across event types. `pass`/`fail`/`timeout` count the
/// semantic ledger outcomes they correspond to, `infra` and `decomposed`
/// count theirs, and `cancelled`/`stale_ownership` are counted only in
/// `beads`. `pass_rate()` is verified success over every attempt except the
/// decomposed ones (ADR-030) — the number the routing and canary consumers in
/// plan section 4.4 read.
pub fn compute_attempt_stats(
    events: &[crate::telemetry::TelemetryEvent],
    dimension: StatsDimension,
) -> Vec<StatsRow> {
    let mut acc = StatsAccumulator::new(dimension);
    for event in events {
        acc.observe(event);
    }
    acc.into_parts().0
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_dispatch_event(bead_id: &str, template_name: &str, template_version: &str) -> String {
        serde_json::json!({
            "event_type": "agent.dispatched",
            "data": {
                "bead_id": bead_id,
                "agent": "claude-sonnet",
                "prompt_len": 1000,
                "template_name": template_name,
                "template_version": template_version,
                "prompt_hash": "sha256:abc123"
            }
        })
        .to_string()
    }

    fn make_completed_event(bead_id: &str, duration_ms: u64) -> String {
        serde_json::json!({
            "event_type": "agent.completed",
            "data": {
                "bead_id": bead_id,
                "exit_code": 0,
                "duration_ms": duration_ms
            }
        })
        .to_string()
    }

    fn make_outcome_event(bead_id: &str, outcome: &str) -> String {
        serde_json::json!({
            "event_type": "outcome.classified",
            "data": {
                "bead_id": bead_id,
                "outcome": outcome,
                "exit_code": 0
            }
        })
        .to_string()
    }

    #[test]
    fn variant_stats_success_rate_empty() {
        let stats = VariantStats::default();
        assert_eq!(stats.success_rate(), None);
        assert_eq!(stats.avg_duration_ms(), None);
    }

    #[test]
    fn variant_stats_success_rate_computed() {
        let stats = VariantStats {
            version: "pluck-default".to_string(),
            dispatches: 4,
            successes: 3,
            failures: 1,
            timeouts: 0,
            total_duration_ms: 8000,
        };
        assert!((stats.success_rate().unwrap() - 0.75).abs() < f64::EPSILON);
        assert!((stats.avg_duration_ms().unwrap() - 2000.0).abs() < f64::EPSILON);
    }

    #[test]
    fn variant_stats_sufficient_data() {
        let stats = VariantStats {
            version: "v1".to_string(),
            dispatches: 49,
            ..Default::default()
        };
        assert!(!stats.has_sufficient_data(50));

        let stats = VariantStats {
            dispatches: 50,
            ..Default::default()
        };
        assert!(stats.has_sufficient_data(50));
    }

    #[test]
    fn aggregator_counts_dispatches() {
        let mut agg = StatsAggregator::new(50);

        for i in 0..3 {
            agg.process_event(
                &serde_json::from_str(&make_dispatch_event(
                    &format!("nd-{i}"),
                    "pluck",
                    "pluck-default",
                ))
                .unwrap(),
            );
        }

        let cmp = agg.comparison_for("pluck").unwrap();
        let stats = cmp.variants.get("pluck-default").unwrap();
        assert_eq!(stats.dispatches, 3);
        assert_eq!(stats.successes, 0);
    }

    #[test]
    fn aggregator_correlates_outcomes() {
        let mut agg = StatsAggregator::new(50);

        agg.process_event(
            &serde_json::from_str(&make_dispatch_event("nd-1", "pluck", "pluck-default")).unwrap(),
        );
        agg.process_event(&serde_json::from_str(&make_completed_event("nd-1", 5000)).unwrap());
        agg.process_event(&serde_json::from_str(&make_outcome_event("nd-1", "Success")).unwrap());

        agg.process_event(
            &serde_json::from_str(&make_dispatch_event("nd-2", "pluck", "pluck-default")).unwrap(),
        );
        agg.process_event(&serde_json::from_str(&make_outcome_event("nd-2", "Failure")).unwrap());

        let cmp = agg.comparison_for("pluck").unwrap();
        let stats = cmp.variants.get("pluck-default").unwrap();
        assert_eq!(stats.dispatches, 2);
        assert_eq!(stats.successes, 1);
        assert_eq!(stats.failures, 1);
        assert_eq!(stats.total_duration_ms, 5000);
    }

    #[test]
    fn aggregator_tracks_multiple_variants() {
        let mut agg = StatsAggregator::new(1);

        agg.process_event(
            &serde_json::from_str(&make_dispatch_event("nd-a", "pluck", "pluck-default")).unwrap(),
        );
        agg.process_event(&serde_json::from_str(&make_outcome_event("nd-a", "Success")).unwrap());

        agg.process_event(
            &serde_json::from_str(&make_dispatch_event("nd-b", "pluck", "pluck-v2")).unwrap(),
        );
        agg.process_event(&serde_json::from_str(&make_outcome_event("nd-b", "Failure")).unwrap());

        let cmp = agg.comparison_for("pluck").unwrap();
        assert_eq!(cmp.variants.len(), 2);

        let best = cmp.best_variant().unwrap();
        assert_eq!(best.version, "pluck-default");
    }

    #[test]
    fn aggregator_load_from_file() {
        let dir = TempDir::new().unwrap();
        let log_path = dir.path().join("telemetry.jsonl");

        let lines = [
            make_dispatch_event("nd-1", "pluck", "pluck-default"),
            make_completed_event("nd-1", 3000),
            make_outcome_event("nd-1", "Success"),
        ];
        std::fs::write(&log_path, lines.join("\n")).unwrap();

        let mut agg = StatsAggregator::new(50);
        agg.load_file(&log_path).unwrap();

        let cmp = agg.comparison_for("pluck").unwrap();
        let stats = cmp.variants.get("pluck-default").unwrap();
        assert_eq!(stats.dispatches, 1);
        assert_eq!(stats.successes, 1);
        assert_eq!(stats.total_duration_ms, 3000);
    }

    #[test]
    fn aggregator_load_logs_scans_directory() {
        let dir = TempDir::new().unwrap();

        let lines_a = [
            make_dispatch_event("nd-1", "pluck", "pluck-default"),
            make_outcome_event("nd-1", "Success"),
        ];
        std::fs::write(dir.path().join("2026-01-01.jsonl"), lines_a.join("\n")).unwrap();

        let lines_b = [
            make_dispatch_event("nd-2", "pluck", "pluck-default"),
            make_outcome_event("nd-2", "Failure"),
        ];
        std::fs::write(dir.path().join("2026-01-02.jsonl"), lines_b.join("\n")).unwrap();

        // A non-jsonl file should be ignored.
        std::fs::write(dir.path().join("notes.txt"), "ignore me").unwrap();

        let mut agg = StatsAggregator::new(50);
        agg.load_logs(dir.path()).unwrap();

        let cmp = agg.comparison_for("pluck").unwrap();
        let stats = cmp.variants.get("pluck-default").unwrap();
        assert_eq!(stats.dispatches, 2);
        assert_eq!(stats.successes, 1);
        assert_eq!(stats.failures, 1);
    }

    #[test]
    fn comparison_ready_variants_threshold() {
        let mut variants = BTreeMap::new();
        variants.insert(
            "pluck-default".to_string(),
            VariantStats {
                version: "pluck-default".to_string(),
                dispatches: 30,
                ..Default::default()
            },
        );
        variants.insert(
            "pluck-v2".to_string(),
            VariantStats {
                version: "pluck-v2".to_string(),
                dispatches: 60,
                ..Default::default()
            },
        );

        let cmp = VariantComparison {
            template_name: "pluck".to_string(),
            min_dispatches: 50,
            variants,
        };

        let ready = cmp.ready_variants();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].version, "pluck-v2");
    }

    // ── compute_stats tests ──────────────────────────────────────────────────

    fn make_tel_event(
        event_type: &str,
        worker_id: &str,
        bead_id: Option<&str>,
        data: serde_json::Value,
    ) -> crate::telemetry::TelemetryEvent {
        crate::telemetry::TelemetryEvent {
            timestamp: chrono::Utc::now(),
            event_type: event_type.to_string(),
            worker_id: worker_id.to_string(),
            session_id: "test0000".to_string(),
            sequence: 0,
            bead_id: bead_id.map(crate::types::BeadId::from),
            workspace: None,
            data,
            duration_ms: None,
            trace_id: None,
            span_id: None,
            attempt_id: None,
        }
    }

    #[test]
    fn compute_stats_by_template_version() {
        let events = vec![
            make_tel_event(
                "agent.dispatched",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"template_name": "pluck", "template_version": "pluck-v1"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"outcome": "Success"}),
            ),
            make_tel_event(
                "effort.recorded",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"tokens_in": 100, "tokens_out": 50, "estimated_cost_usd": 0.01}),
            ),
            make_tel_event(
                "agent.dispatched",
                "needle-alpha",
                Some("nd-2"),
                serde_json::json!({"template_name": "pluck", "template_version": "pluck-v2"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-alpha",
                Some("nd-2"),
                serde_json::json!({"outcome": "Failure"}),
            ),
        ];

        let mut rows = compute_stats(&events, StatsDimension::TemplateVersion);
        rows.sort_by(|a, b| a.key.cmp(&b.key));

        assert_eq!(rows.len(), 2);

        let v1 = rows.iter().find(|r| r.key == "pluck-v1").unwrap();
        assert_eq!(v1.beads, 1);
        assert_eq!(v1.pass, 1);
        assert_eq!(v1.fail, 0);
        assert_eq!(v1.total_tokens, 150);
        assert!((v1.avg_cost_usd().unwrap() - 0.01).abs() < f64::EPSILON);

        let v2 = rows.iter().find(|r| r.key == "pluck-v2").unwrap();
        assert_eq!(v2.beads, 1);
        assert_eq!(v2.pass, 0);
        assert_eq!(v2.fail, 1);
        assert_eq!(v2.effort_events, 0);
    }

    #[test]
    fn compute_stats_by_task_type() {
        let events = vec![
            make_tel_event(
                "agent.dispatched",
                "needle-alpha",
                Some("nd-a"),
                serde_json::json!({"template_name": "pluck", "template_version": "pluck-v1"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-alpha",
                Some("nd-a"),
                serde_json::json!({"outcome": "Timeout"}),
            ),
            make_tel_event(
                "agent.dispatched",
                "needle-alpha",
                Some("nd-b"),
                serde_json::json!({"template_name": "strand", "template_version": "strand-v1"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-alpha",
                Some("nd-b"),
                serde_json::json!({"outcome": "Success"}),
            ),
        ];

        let rows = compute_stats(&events, StatsDimension::TaskType);
        let pluck = rows.iter().find(|r| r.key == "pluck").unwrap();
        assert_eq!(pluck.timeout, 1);
        assert_eq!(pluck.pass, 0);

        let strand = rows.iter().find(|r| r.key == "strand").unwrap();
        assert_eq!(strand.pass, 1);
    }

    #[test]
    fn compute_stats_by_worker() {
        let events = vec![
            make_tel_event(
                "agent.dispatched",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"template_name": "pluck", "template_version": "pluck-v1"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"outcome": "Success"}),
            ),
            make_tel_event(
                "agent.dispatched",
                "needle-bravo",
                Some("nd-2"),
                serde_json::json!({"template_name": "pluck", "template_version": "pluck-v1"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-bravo",
                Some("nd-2"),
                serde_json::json!({"outcome": "Success"}),
            ),
            make_tel_event(
                "agent.dispatched",
                "needle-bravo",
                Some("nd-3"),
                serde_json::json!({"template_name": "pluck", "template_version": "pluck-v1"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-bravo",
                Some("nd-3"),
                serde_json::json!({"outcome": "Failure"}),
            ),
        ];

        let rows = compute_stats(&events, StatsDimension::Worker);
        let alpha = rows.iter().find(|r| r.key == "needle-alpha").unwrap();
        assert_eq!(alpha.beads, 1);
        assert_eq!(alpha.pass, 1);
        assert_eq!(
            alpha.provisional, 0,
            "dispatch-correlated dimensions have no attempt rows to be provisional"
        );
        assert!((alpha.pass_rate().unwrap() - 1.0).abs() < f64::EPSILON);

        let bravo = rows.iter().find(|r| r.key == "needle-bravo").unwrap();
        assert_eq!(bravo.beads, 2);
        assert_eq!(bravo.pass, 1);
        assert_eq!(bravo.fail, 1);
        assert!((bravo.pass_rate().unwrap() - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn compute_archive_stats_counts_handoffs_and_bytes() {
        let events = vec![
            make_tel_event(
                "attempt.spooled",
                "needle-alpha",
                None,
                serde_json::json!({"bundle_bytes": 128}),
            ),
            make_tel_event(
                "attempt.spooled",
                "needle-alpha",
                None,
                serde_json::json!({"bundle_bytes": 256}),
            ),
            make_tel_event(
                "attempt.archive_failed",
                "needle-alpha",
                None,
                serde_json::json!({"error": "spool unavailable"}),
            ),
        ];

        assert_eq!(
            compute_archive_stats(&events),
            ArchiveStats {
                spooled: 2,
                archive_failed: 1,
                bytes_spooled: 384,
            }
        );
    }

    #[test]
    fn stats_accumulator_matches_slice_functions() {
        // Adapter rows (attempt ledger path).
        let attempts = vec![
            make_tel_event(
                "attempt.resolved",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({
                    "adapter": "claude", "outcome": "verified_success",
                    "tokens_in": 10, "tokens_out": 5, "costed": true,
                    "estimated_cost_usd": 0.02, "worker": "w", "workspace": "/ws"
                }),
            ),
            make_tel_event(
                "attempt.resolved",
                "needle-alpha",
                Some("nd-2"),
                serde_json::json!({
                    "adapter": "codex", "outcome": "work_failure",
                    "worker": "w", "workspace": "/ws"
                }),
            ),
        ];
        let mut acc = StatsAccumulator::new(StatsDimension::Adapter);
        for event in &attempts {
            acc.observe(event);
        }
        let (rows, archive) = acc.into_parts();
        assert_eq!(
            rows,
            compute_attempt_stats(&attempts, StatsDimension::Adapter)
        );
        assert_eq!(archive, ArchiveStats::default());
        assert_eq!(rows.iter().map(|r| r.beads).sum::<u64>(), 2);

        // Template rows (bead-correlated path).
        let dispatched = vec![
            make_tel_event(
                "agent.dispatched",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"template_name": "pluck", "template_version": "pluck-v1"}),
            ),
            make_tel_event(
                "outcome.classified",
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"outcome": "Success"}),
            ),
        ];
        let mut acc = StatsAccumulator::new(StatsDimension::TemplateVersion);
        for event in &dispatched {
            acc.observe(event);
        }
        let (rows, _) = acc.into_parts();
        assert_eq!(
            rows,
            compute_stats(&dispatched, StatsDimension::TemplateVersion)
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pass, 1);
    }

    #[test]
    fn stats_accumulator_streaming_batches_match_single_pass() {
        // One attempt-resolved row per file-batch, spread over two log files:
        // streaming file-by-file must aggregate exactly like one pass over
        // the concatenation (the per-day additivity the 30-day window check
        // relies on).
        let make_row = |bead: &str, adapter: &str, cost: f64| {
            make_tel_event(
                "attempt.resolved",
                "needle-alpha",
                Some(bead),
                serde_json::json!({
                    "adapter": adapter, "outcome": "verified_success",
                    "tokens_in": 100, "tokens_out": 50, "costed": true,
                    "estimated_cost_usd": cost, "worker": "w", "workspace": "/ws"
                }),
            )
        };
        let file_a = vec![
            make_row("nd-1", "claude", 0.01),
            make_row("nd-2", "codex", 0.02),
        ];
        let file_b = vec![
            make_row("nd-3", "claude", 0.04),
            make_row("nd-4", "claude", 0.08),
        ];

        let mut streamed = StatsAccumulator::new(StatsDimension::Adapter);
        for event in &file_a {
            streamed.observe(event);
        }
        for event in &file_b {
            streamed.observe(event);
        }
        let (streamed_rows, _) = streamed.into_parts();

        let mut single_pass = StatsAccumulator::new(StatsDimension::Adapter);
        for event in file_a.iter().chain(&file_b) {
            single_pass.observe(event);
        }
        let (single_rows, _) = single_pass.into_parts();

        assert_eq!(streamed_rows, single_rows);
        let claude = streamed_rows.iter().find(|r| r.key == "claude").unwrap();
        assert_eq!(claude.beads, 3);
        assert_eq!(claude.pass, 3);
        assert_eq!(claude.total_tokens, 450);
        assert!((claude.total_cost_usd - 0.13).abs() < 1e-9);
    }

    #[test]
    fn stats_accumulator_tracks_archive_counters() {
        let mut acc = StatsAccumulator::new(StatsDimension::Worker);
        acc.observe(&make_tel_event(
            "attempt.spooled",
            "needle-alpha",
            None,
            serde_json::json!({"bundle_bytes": 128}),
        ));
        acc.observe(&make_tel_event(
            "attempt.archive_failed",
            "needle-alpha",
            None,
            serde_json::json!({}),
        ));
        let (_, archive) = acc.into_parts();
        assert_eq!(
            archive,
            ArchiveStats {
                spooled: 1,
                archive_failed: 1,
                bytes_spooled: 128,
            }
        );
    }

    #[test]
    fn stats_row_defaults_give_none() {
        let row = StatsRow::default();
        assert!(row.pass_rate().is_none());
        assert!(row.avg_tokens().is_none());
        assert!(row.avg_cost_usd().is_none());
    }

    // ── attempt ledger dimensions (N-T16) ────────────────────────────────────────

    /// One `attempt.resolved` row per attempt: adapter, outcome, tokens, cost.
    fn attempt_row(
        adapter: &str,
        outcome: &str,
        tokens_in: Option<u64>,
        tokens_out: Option<u64>,
        cost: Option<f64>,
    ) -> crate::telemetry::TelemetryEvent {
        let mut data = serde_json::json!({
            "attempt_id": uuid::Uuid::now_v7().to_string(),
            "provisional": true,
            "bead_id": "nd-1",
            "workspace": "/ws",
            "worker": "needle-alpha",
            "adapter": adapter,
            "prompt_template": "pluck",
            "template_version": "pluck-default",
            "gate_results": [],
            "outcome": outcome,
            "requested_action": "Released",
            "commits": [],
            "duration_ms": 1000,
            "exit_code": 1,
        });
        if let Some(t) = tokens_in {
            data["tokens_in"] = serde_json::json!(t);
        }
        if let Some(t) = tokens_out {
            data["tokens_out"] = serde_json::json!(t);
        }
        if let Some(c) = cost {
            data["estimated_cost_usd"] = serde_json::json!(c);
        }
        make_tel_event("attempt.resolved", "needle-alpha", Some("nd-1"), data)
    }

    #[test]
    fn nt18_stats_aggregator_reports_scoped_metric_and_provisional_rows() {
        let mut aggregator = StatsAggregator::new(1);
        let event = |provisional: bool, outcome: &str, cost: f64| {
            serde_json::json!({
                "event_type": "attempt.resolved",
                "data": {
                    "provisional": provisional,
                    "workspace": "/repo/",
                    "prompt_template": "pluck",
                    "adapter": "adapter-a",
                    "outcome": outcome,
                    "costed": true,
                    "estimated_cost_usd": cost,
                }
            })
        };
        aggregator.process_event(&event(false, "verified_success", 0.5));
        aggregator.process_event(&event(true, "verified_success", 50.0));

        let key = RoutingEvidenceKey {
            workspace: "/repo".into(),
            task_class: "pluck".into(),
            adapter: "adapter-a".into(),
        };
        let row = &aggregator.routing_evidence()[&key];
        assert_eq!(
            (row.attempts, row.provisional, row.verified_successes),
            (2, 1, 1)
        );
        assert_eq!(row.cost_usd, 0.5, "provisional spend is not authoritative");
        assert_eq!(row.verified_success_per_usd(), Some(2.0));
        assert!(row.metric_ci95().is_some());
    }

    #[test]
    fn nt47_uncosted_attempts_are_unknown_cost_never_zero() {
        let mut uncosted = attempt_row("adapter-a", "indeterminate", None, None, None);
        uncosted.data["costed"] = serde_json::json!(false);
        let mut costed = attempt_row(
            "adapter-a",
            "verified_success",
            Some(1_000),
            Some(100),
            Some(2.0),
        );
        costed.data["costed"] = serde_json::json!(true);
        // Written before the flag existed: costed because it carries a cost.
        let legacy = attempt_row("adapter-a", "work_failure", Some(500), Some(50), Some(1.0));

        let rows = compute_attempt_stats(&[uncosted, costed, legacy], StatsDimension::Adapter);
        assert_eq!(rows[0].beads, 3);
        assert_eq!(rows[0].costed, 2);
        assert_eq!(
            rows[0].avg_cost_usd(),
            Some(1.5),
            "the uncosted attempt is not a $0 attempt"
        );
        assert_eq!(
            rows[0].avg_tokens(),
            Some(825.0),
            "only rows that reported tokens average them in"
        );
        let mut replay = attempt_row("adapter-glm", "verified_success", None, None, None);
        replay.data["model"] = serde_json::json!("glm-4.7");
        replay.data["requested_model"] = serde_json::json!("glm-4.7");
        replay.data["effective_model"] = serde_json::json!("glm-5.3-flash");
        replay.data["model_resolution_source"] = serde_json::json!("claude_message.model");

        let by_effective = compute_attempt_stats(&[replay.clone()], StatsDimension::Model);
        let by_requested = compute_attempt_stats(&[replay.clone()], StatsDimension::RequestedModel);
        assert_eq!(by_effective[0].key, "glm-5.3-flash");
        assert_eq!(by_requested[0].key, "glm-4.7");

        let mut historical = replay;
        historical
            .data
            .as_object_mut()
            .unwrap()
            .remove("effective_model");
        historical
            .data
            .as_object_mut()
            .unwrap()
            .remove("requested_model");
        let old_effective = compute_attempt_stats(&[historical.clone()], StatsDimension::Model);
        let old_requested = compute_attempt_stats(&[historical], StatsDimension::RequestedModel);
        assert_eq!(old_effective[0].key, "unknown");
        assert_eq!(old_requested[0].key, "glm-4.7");
    }

    #[test]
    fn nt46_ten_splits_show_as_decomposed_and_leave_verified_yield_unchanged() {
        let mut events = vec![
            attempt_row("adapter-a", "verified_success", None, None, None),
            attempt_row("adapter-a", "work_failure", None, None, None),
        ];
        let before = compute_attempt_stats(&events, StatsDimension::Adapter);
        events.extend((0..10).map(|_| attempt_row("adapter-a", "decomposed", None, None, None)));
        let after = compute_attempt_stats(&events, StatsDimension::Adapter);

        assert_eq!(after[0].beads, 12);
        assert_eq!(after[0].decomposed, 10);
        assert_eq!((after[0].pass, after[0].fail), (1, 1));
        assert_eq!(after[0].pass_rate(), before[0].pass_rate());
        assert_eq!(after[0].pass_rate(), Some(0.5));

        let by_outcome = compute_attempt_stats(&events, StatsDimension::Outcome);
        let decomposed = by_outcome
            .iter()
            .find(|r| r.key == "decomposed")
            .expect("decomposed gets its own line");
        assert_eq!(
            (decomposed.beads, decomposed.decomposed, decomposed.pass),
            (10, 10, 0)
        );
        assert_eq!(decomposed.pass_rate(), None);
    }

    #[test]
    fn compute_stats_by_adapter_aggregates_attempts() {
        let mut events = vec![
            attempt_row(
                "adapter-a",
                "verified_success",
                Some(100),
                Some(50),
                Some(0.01),
            ),
            attempt_row("adapter-a", "work_failure", Some(200), Some(10), Some(0.02)),
            attempt_row("adapter-b", "verified_success", None, None, None),
        ];
        let retried_attempt_id = events[0].data["attempt_id"].as_str().unwrap().to_string();
        // A first dispatch, retry, and completion for one ledger row must
        // not inflate the attempt dimension.
        for event_type in ["agent.dispatched", "agent.dispatched", "agent.completed"] {
            let mut event = make_tel_event(
                event_type,
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"adapter": "adapter-a"}),
            );
            event.attempt_id = Some(retried_attempt_id.clone());
            events.push(event);
        }

        let rows = compute_stats(&events, StatsDimension::Adapter);

        assert_eq!(rows.len(), 2, "only the ledger rows group");
        let a = rows.iter().find(|r| r.key == "adapter-a").unwrap();
        assert_eq!(a.beads, 2, "one attempt per ledger row");
        assert_eq!(a.provisional, 2, "every fixture row is provisional");
        assert_eq!(a.pass, 1);
        assert_eq!(a.fail, 1);
        assert_eq!(a.total_tokens, 360);
        assert_eq!(a.effort_events, 2);
        assert!((a.avg_cost_usd().unwrap() - 0.015).abs() < 1e-9);
        assert!((a.pass_rate().unwrap() - 0.5).abs() < f64::EPSILON);

        let b = rows.iter().find(|r| r.key == "adapter-b").unwrap();
        assert_eq!(b.beads, 1);
        assert_eq!(b.provisional, 1);
        assert_eq!(b.pass, 1);
        assert_eq!(b.pass_rate().unwrap(), 1.0);
    }

    #[test]
    fn compute_stats_by_outcome_counts_each_semantic_outcome() {
        let mut events = vec![
            attempt_row("adapter-a", "verified_success", Some(10), Some(5), None),
            attempt_row("adapter-a", "work_failure", None, None, None),
            attempt_row("adapter-b", "infrastructure_failure", None, None, None),
            attempt_row("adapter-b", "indeterminate", None, None, None),
            attempt_row("adapter-b", "cancelled", None, None, None),
        ];
        let retried_attempt_id = events[0].data["attempt_id"].as_str().unwrap().to_string();
        for event_type in ["agent.dispatched", "agent.dispatched", "agent.completed"] {
            let mut event = make_tel_event(
                event_type,
                "needle-alpha",
                Some("nd-1"),
                serde_json::json!({"outcome": "verified_success"}),
            );
            event.attempt_id = Some(retried_attempt_id.clone());
            events.push(event);
        }

        let rows = compute_stats(&events, StatsDimension::Outcome);

        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows.iter().map(|row| row.beads).sum::<u64>(),
            5,
            "counts come from five attempt.resolved rows, not their dispatch events"
        );
        assert_eq!(
            rows.iter().map(|row| row.provisional).sum::<u64>(),
            5,
            "provisional status follows the attempt.resolved rows"
        );
        let success = rows.iter().find(|r| r.key == "verified_success").unwrap();
        assert_eq!(success.beads, 1);
        assert_eq!(success.pass, 1);
        assert_eq!(success.total_tokens, 15);

        let work = rows.iter().find(|r| r.key == "work_failure").unwrap();
        assert_eq!(work.beads, 1);
        assert_eq!(work.fail, 1);

        let infra = rows
            .iter()
            .find(|r| r.key == "infrastructure_failure")
            .unwrap();
        // Counted as an attempt, but in none of pass/fail/timeout — so it
        // lowers every group's verified-success rate without reading as work.
        assert_eq!(infra.beads, 1);
        assert_eq!(infra.pass + infra.fail + infra.timeout, 0);

        assert!(rows.iter().any(|r| r.key == "indeterminate"));
        assert!(rows.iter().any(|r| r.key == "cancelled"));
    }

    #[test]
    fn attempt_dimensions_count_provisional_rows_per_group() {
        // A confirmed row — the flag present but false.
        let mut confirmed = attempt_row("adapter-a", "work_failure", Some(1), Some(2), None);
        if let Some(obj) = confirmed.data.as_object_mut() {
            obj.insert("provisional".to_string(), serde_json::json!(false));
        }
        // A row with the flag absent is counted as non-authoritative too.
        let mut unflagged = attempt_row("adapter-b", "verified_success", None, None, None);
        if let Some(obj) = unflagged.data.as_object_mut() {
            obj.remove("provisional");
        }

        let events = vec![
            attempt_row("adapter-a", "verified_success", None, None, None), // provisional
            confirmed,
            unflagged,
            attempt_row("adapter-b", "cancelled", None, None, None), // provisional
        ];

        let rows = compute_stats(&events, StatsDimension::Adapter);
        let a = rows.iter().find(|r| r.key == "adapter-a").unwrap();
        assert_eq!(a.beads, 2);
        assert_eq!(
            a.provisional, 1,
            "only the flagged row counts as provisional"
        );

        let b = rows.iter().find(|r| r.key == "adapter-b").unwrap();
        assert_eq!(b.beads, 2);
        assert_eq!(b.provisional, 2, "missing authority is not assumed");

        // Same rows under the Outcome dimension: the count follows the row,
        // so provisional and unmarked rows land in non-authoritative counts.
        let rows = compute_stats(&events, StatsDimension::Outcome);
        assert_eq!(rows.iter().map(|r| r.beads).sum::<u64>(), 4);
        let total_provisional: u64 = rows.iter().map(|r| r.provisional).sum();
        assert_eq!(total_provisional, 3);
    }

    #[test]
    fn attempt_dimensions_tolerate_missing_key_and_empty_input() {
        let mut unlabeled = attempt_row("adapter-a", "verified_success", None, None, None);
        if let Some(obj) = unlabeled.data.as_object_mut() {
            obj.remove("adapter");
        }

        let rows = compute_stats(
            &[
                unlabeled,
                make_tel_event("worker.started", "w", None, serde_json::json!({})),
            ],
            StatsDimension::Adapter,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "unknown");

        assert!(compute_stats(&[], StatsDimension::Outcome).is_empty());
    }

    // ── calculate_p95 tests ───────────────────────────────────────────────────────

    #[test]
    fn calculate_p95_empty() {
        let empty: Vec<u128> = vec![];
        assert_eq!(calculate_p95(&empty), 0);
    }

    #[test]
    fn calculate_p95_single_element() {
        let data = vec![42u128];
        assert_eq!(calculate_p95(&data), 42);
    }

    #[test]
    fn calculate_p95_sorted() {
        let data = vec![10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100];
        // Linear interpolation: rank = 0.95 * 9 = 8.55, floor=8, frac=0.55
        // 90 + (100-90) * 0.55 = 95.5 → 96
        assert_eq!(calculate_p95(&data), 96);
    }

    #[test]
    fn calculate_p95_unsorted() {
        let data = vec![100u128, 10, 50, 30, 70, 40, 60, 20, 80, 90];
        // Same as sorted test after internal sorting
        assert_eq!(calculate_p95(&data), 96);
    }

    #[test]
    fn calculate_p95_twenty_elements() {
        let data = vec![
            10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160, 170, 180,
            190, 200,
        ];
        // Linear interpolation: rank = 0.95 * 19 = 18.05, floor=18, frac=0.05
        // 190 + (200-190) * 0.05 = 190.5 → 191
        assert_eq!(calculate_p95(&data), 191);
    }

    // ── P95Collector tests ─────────────────────────────────────────────────────────

    #[test]
    fn p95_collector_empty() {
        let collector = P95Collector::new();
        assert_eq!(collector.p95(), 0);
        assert_eq!(collector.count(), 0);
        assert!(collector.stats().is_none());
    }

    #[test]
    fn p95_collector_single_sample() {
        let mut collector = P95Collector::new();
        collector.record(42);
        assert_eq!(collector.p95(), 42);
        assert_eq!(collector.count(), 1);
        let stats = collector.stats().unwrap();
        assert_eq!(stats.0, 42); // min
        assert_eq!(stats.1, 42); // max
        assert_eq!(stats.2, 42.0); // avg
    }

    #[test]
    fn p95_collector_multiple_samples() {
        let mut collector = P95Collector::new();
        for i in 1..=10 {
            collector.record(i * 10);
        }
        assert_eq!(collector.count(), 10);
        // Should match calculate_p95 on the same data
        let data: Vec<u128> = (1..=10).map(|i| i * 10).collect();
        assert_eq!(collector.p95(), calculate_p95(&data));
    }

    #[test]
    fn p95_collector_with_capacity() {
        let mut collector = P95Collector::with_capacity(100);
        assert_eq!(collector.count(), 0);
        // Should not reallocate
        for i in 0..100 {
            collector.record(i);
        }
        assert_eq!(collector.count(), 100);
    }

    #[test]
    fn p95_collector_record_all() {
        let mut collector = P95Collector::new();
        let samples = vec![10u128, 20, 30, 40, 50];
        collector.record_all(samples.iter().copied());
        assert_eq!(collector.count(), 5);
        assert_eq!(collector.p95(), calculate_p95(&samples));
    }

    #[test]
    fn p95_collector_stats() {
        let mut collector = P95Collector::new();
        collector.record(10);
        collector.record(20);
        collector.record(30);

        let stats = collector.stats().unwrap();
        assert_eq!(stats.0, 10); // min
        assert_eq!(stats.1, 30); // max
        assert_eq!(stats.2, 20.0); // avg = (10+20+30)/3
    }

    #[test]
    fn p95_collector_clear() {
        let mut collector = P95Collector::new();
        collector.record(100);
        collector.record(200);
        assert_eq!(collector.count(), 2);

        collector.clear();
        assert_eq!(collector.count(), 0);
        assert_eq!(collector.p95(), 0);
        assert!(collector.stats().is_none());
    }

    #[test]
    fn p95_collector_samples_ref() {
        let mut collector = P95Collector::new();
        collector.record(10);
        collector.record(20);
        collector.record(30);

        let samples = collector.samples();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples, &[10, 20, 30]);
    }

    // ── Median aggregation utilities ─────────────────────────────────────────────────────────

    /// Collector for aggregating samples across multiple benchmark iterations.
    ///
    /// This struct provides a statistically sound way to aggregate latency measurements
    /// across multiple iterations and calculate a single median value.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use needle::stats::MedianCollector;
    /// use std::time::Instant;
    ///
    /// let mut collector = MedianCollector::new();
    ///
    /// // Run benchmark for 50 iterations
    /// for _ in 0..50 {
    ///     let start = Instant::now();
    ///     // ... perform work ...
    ///     collector.record(start.elapsed().as_micros());
    /// }
    ///
    /// // Calculate median across all iterations
    /// let median_us = collector.median();
    /// println!("Median latency: {} μs", median_us);
    /// ```
    #[derive(Debug, Clone, Default)]
    pub struct MedianCollector {
        /// All recorded latency samples in microseconds.
        samples: Vec<u128>,
    }

    impl MedianCollector {
        /// Create a new empty collector.
        pub fn new() -> Self {
            Self {
                samples: Vec::new(),
            }
        }

        /// Create a new collector with pre-allocated capacity.
        ///
        /// Use this when you know how many samples you'll collect to avoid
        /// reallocations during benchmarking.
        pub fn with_capacity(capacity: usize) -> Self {
            Self {
                samples: Vec::with_capacity(capacity),
            }
        }

        /// Record a single latency sample in microseconds.
        pub fn record(&mut self, latency_us: u128) {
            self.samples.push(latency_us);
        }

        /// Record multiple latency samples at once.
        pub fn record_all(&mut self, latencies: impl IntoIterator<Item = u128>) {
            self.samples.extend(latencies);
        }

        /// Calculate the median across all recorded samples.
        ///
        /// Returns `0` if no samples have been recorded.
        pub fn median(&self) -> u128 {
            calculate_median(&self.samples)
        }

        /// Return the number of samples collected.
        pub fn count(&self) -> usize {
            self.samples.len()
        }

        /// Clear all recorded samples.
        pub fn clear(&mut self) {
            self.samples.clear();
        }

        /// Get a reference to the underlying samples.
        pub fn samples(&self) -> &[u128] {
            &self.samples
        }

        /// Calculate additional statistics on the collected samples.
        ///
        /// Returns `(min, max, avg)` in microseconds, or `None` if no samples.
        pub fn stats(&self) -> Option<(u128, u128, f64)> {
            if self.samples.is_empty() {
                return None;
            }
            let min = *self.samples.iter().min().unwrap();
            let max = *self.samples.iter().max().unwrap();
            let sum: u128 = self.samples.iter().sum();
            let avg = sum as f64 / self.samples.len() as f64;
            Some((min, max, avg))
        }
    }

    // ── MedianCollector tests ─────────────────────────────────────────────────────────

    #[test]
    fn median_collector_empty() {
        let collector = MedianCollector::new();
        assert_eq!(collector.median(), 0);
        assert_eq!(collector.count(), 0);
        assert!(collector.stats().is_none());
    }

    #[test]
    fn median_collector_single_sample() {
        let mut collector = MedianCollector::new();
        collector.record(42);
        assert_eq!(collector.median(), 42);
        assert_eq!(collector.count(), 1);
        let stats = collector.stats().unwrap();
        assert_eq!(stats.0, 42); // min
        assert_eq!(stats.1, 42); // max
        assert_eq!(stats.2, 42.0); // avg
    }

    #[test]
    fn median_collector_odd_count() {
        let mut collector = MedianCollector::new();
        for i in 1..=5 {
            collector.record(i * 10);
        }
        assert_eq!(collector.count(), 5);
        // [10, 20, 30, 40, 50] → median is 30
        assert_eq!(collector.median(), 30);
    }

    #[test]
    fn median_collector_even_count() {
        let mut collector = MedianCollector::new();
        for i in 1..=4 {
            collector.record(i * 10);
        }
        assert_eq!(collector.count(), 4);
        // [10, 20, 30, 40] → median is (20 + 30) / 2 = 25
        assert_eq!(collector.median(), 25);
    }

    #[test]
    fn median_collector_with_capacity() {
        let mut collector = MedianCollector::with_capacity(100);
        assert_eq!(collector.count(), 0);
        // Should not reallocate
        for i in 0..100 {
            collector.record(i);
        }
        assert_eq!(collector.count(), 100);
    }

    #[test]
    fn median_collector_record_all() {
        let mut collector = MedianCollector::new();
        let samples = vec![10u128, 20, 30, 40, 50];
        collector.record_all(samples.iter().copied());
        assert_eq!(collector.count(), 5);
        assert_eq!(collector.median(), calculate_median(&samples));
    }

    #[test]
    fn median_collector_stats() {
        let mut collector = MedianCollector::new();
        collector.record(10);
        collector.record(20);
        collector.record(30);

        let stats = collector.stats().unwrap();
        assert_eq!(stats.0, 10); // min
        assert_eq!(stats.1, 30); // max
        assert_eq!(stats.2, 20.0); // avg = (10+20+30)/3
    }

    #[test]
    fn median_collector_clear() {
        let mut collector = MedianCollector::new();
        collector.record(100);
        collector.record(200);
        assert_eq!(collector.count(), 2);

        collector.clear();
        assert_eq!(collector.count(), 0);
        assert_eq!(collector.median(), 0);
        assert!(collector.stats().is_none());
    }

    #[test]
    fn median_collector_samples_ref() {
        let mut collector = MedianCollector::new();
        collector.record(10);
        collector.record(20);
        collector.record(30);

        let samples = collector.samples();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples, &[10, 20, 30]);
    }

    // ── calculate_median tests ───────────────────────────────────────────────────────

    #[test]
    fn calculate_median_empty() {
        let empty: Vec<u128> = vec![];
        assert_eq!(calculate_median(&empty), 0);
    }

    #[test]
    fn calculate_median_single_element() {
        let data = vec![42u128];
        assert_eq!(calculate_median(&data), 42);
    }

    #[test]
    fn calculate_median_odd_count() {
        let data = vec![10u128, 20, 30, 40, 50];
        assert_eq!(calculate_median(&data), 30); // Middle value
    }

    #[test]
    fn calculate_median_even_count() {
        let data = vec![10u128, 20, 30, 40];
        assert_eq!(calculate_median(&data), 25); // Average of 20 and 30
    }

    #[test]
    fn calculate_median_unsorted() {
        let data = vec![50u128, 10, 30, 20, 40];
        // Same as odd_count test after internal sorting
        assert_eq!(calculate_median(&data), 30);
    }

    // ── P99 aggregation utilities ─────────────────────────────────────────────────────────

    /// Collector for aggregating samples across multiple benchmark iterations.
    ///
    /// This struct provides a statistically sound way to aggregate latency measurements
    /// across multiple iterations and calculate a single p99 percentile.
    ///
    /// # Statistical Approach
    ///
    /// The correct way to aggregate percentiles across multiple iterations is to:
    /// 1. **Pool all samples** from all iterations into a single dataset
    /// 2. **Calculate one p99** on the pooled data
    ///
    /// **Do NOT average p99 values** from individual iterations — this is statistically
    /// invalid because percentiles are non-linear statistics. Averaging them produces
    /// misleading results.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use needle::stats::P99Collector;
    /// use std::time::Instant;
    ///
    /// let mut collector = P99Collector::new();
    ///
    /// // Run benchmark for 50 iterations
    /// for _ in 0..50 {
    ///     let start = Instant::now();
    ///     // ... perform work ...
    ///     collector.record(start.elapsed().as_micros());
    /// }
    ///
    /// // Calculate p99 across all iterations
    /// let p99_us = collector.p99();
    /// println!("p99 latency: {} μs", p99_us);
    /// ```
    #[derive(Debug, Clone, Default)]
    pub struct P99Collector {
        /// All recorded latency samples in microseconds.
        samples: Vec<u128>,
    }

    impl P99Collector {
        /// Create a new empty collector.
        pub fn new() -> Self {
            Self {
                samples: Vec::new(),
            }
        }

        /// Create a new collector with pre-allocated capacity.
        ///
        /// Use this when you know how many samples you'll collect to avoid
        /// reallocations during benchmarking.
        pub fn with_capacity(capacity: usize) -> Self {
            Self {
                samples: Vec::with_capacity(capacity),
            }
        }

        /// Record a single latency sample in microseconds.
        pub fn record(&mut self, latency_us: u128) {
            self.samples.push(latency_us);
        }

        /// Record multiple latency samples at once.
        pub fn record_all(&mut self, latencies: impl IntoIterator<Item = u128>) {
            self.samples.extend(latencies);
        }

        /// Calculate the p99 percentile across all recorded samples.
        ///
        /// Returns `0` if no samples have been recorded.
        pub fn p99(&self) -> u128 {
            calculate_p99(&self.samples)
        }

        /// Return the number of samples collected.
        pub fn count(&self) -> usize {
            self.samples.len()
        }

        /// Clear all recorded samples.
        pub fn clear(&mut self) {
            self.samples.clear();
        }

        /// Get a reference to the underlying samples.
        pub fn samples(&self) -> &[u128] {
            &self.samples
        }

        /// Calculate additional statistics on the collected samples.
        ///
        /// Returns `(min, max, avg)` in microseconds, or `None` if no samples.
        pub fn stats(&self) -> Option<(u128, u128, f64)> {
            if self.samples.is_empty() {
                return None;
            }
            let min = *self.samples.iter().min().unwrap();
            let max = *self.samples.iter().max().unwrap();
            let sum: u128 = self.samples.iter().sum();
            let avg = sum as f64 / self.samples.len() as f64;
            Some((min, max, avg))
        }
    }

    // ── P99Collector tests ─────────────────────────────────────────────────────────

    #[test]
    fn p99_collector_empty() {
        let collector = P99Collector::new();
        assert_eq!(collector.p99(), 0);
        assert_eq!(collector.count(), 0);
        assert!(collector.stats().is_none());
    }

    #[test]
    fn p99_collector_single_sample() {
        let mut collector = P99Collector::new();
        collector.record(42);
        assert_eq!(collector.p99(), 42);
        assert_eq!(collector.count(), 1);
        let stats = collector.stats().unwrap();
        assert_eq!(stats.0, 42); // min
        assert_eq!(stats.1, 42); // max
        assert_eq!(stats.2, 42.0); // avg
    }

    #[test]
    fn p99_collector_multiple_samples() {
        let mut collector = P99Collector::new();
        for i in 1..=10 {
            collector.record(i * 10);
        }
        assert_eq!(collector.count(), 10);
        // Should match calculate_p99 on the same data
        let data: Vec<u128> = (1..=10).map(|i| i * 10).collect();
        assert_eq!(collector.p99(), calculate_p99(&data));
    }

    #[test]
    fn p99_collector_with_capacity() {
        let mut collector = P99Collector::with_capacity(100);
        assert_eq!(collector.count(), 0);
        // Should not reallocate
        for i in 0..100 {
            collector.record(i);
        }
        assert_eq!(collector.count(), 100);
    }

    #[test]
    fn p99_collector_record_all() {
        let mut collector = P99Collector::new();
        let samples = vec![10u128, 20, 30, 40, 50];
        collector.record_all(samples.iter().copied());
        assert_eq!(collector.count(), 5);
        assert_eq!(collector.p99(), calculate_p99(&samples));
    }

    #[test]
    fn p99_collector_stats() {
        let mut collector = P99Collector::new();
        collector.record(10);
        collector.record(20);
        collector.record(30);

        let stats = collector.stats().unwrap();
        assert_eq!(stats.0, 10); // min
        assert_eq!(stats.1, 30); // max
        assert_eq!(stats.2, 20.0); // avg = (10+20+30)/3
    }

    #[test]
    fn p99_collector_clear() {
        let mut collector = P99Collector::new();
        collector.record(100);
        collector.record(200);
        assert_eq!(collector.count(), 2);

        collector.clear();
        assert_eq!(collector.count(), 0);
        assert_eq!(collector.p99(), 0);
        assert!(collector.stats().is_none());
    }

    #[test]
    fn p99_collector_samples_ref() {
        let mut collector = P99Collector::new();
        collector.record(10);
        collector.record(20);
        collector.record(30);

        let samples = collector.samples();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples, &[10, 20, 30]);
    }

    // ── calculate_p99 tests ───────────────────────────────────────────────────────

    #[test]
    fn calculate_p99_empty() {
        let empty: Vec<u128> = vec![];
        assert_eq!(calculate_p99(&empty), 0);
    }

    #[test]
    fn calculate_p99_single_element() {
        let data = vec![42u128];
        assert_eq!(calculate_p99(&data), 42);
    }

    #[test]
    fn calculate_p99_sorted() {
        let data = vec![10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100];
        // Linear interpolation: rank = 0.99 * 9 = 8.91, floor=8, frac=0.91
        // 90 + (100-90) * 0.91 = 99.1 → 99
        assert_eq!(calculate_p99(&data), 99);
    }

    #[test]
    fn calculate_p99_unsorted() {
        let data = vec![100u128, 10, 50, 30, 70, 40, 60, 20, 80, 90];
        // Same as sorted test after internal sorting
        assert_eq!(calculate_p99(&data), 99);
    }

    #[test]
    fn calculate_p99_twenty_elements() {
        let data = vec![
            10u128, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160, 170, 180,
            190, 200,
        ];
        // Linear interpolation: rank = 0.99 * 19 = 18.81, floor=18, frac=0.81
        // 190 + (200-190) * 0.81 = 198.1 → 198
        assert_eq!(calculate_p99(&data), 198);
    }
}
