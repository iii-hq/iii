// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Alerts: rules over the engine's metrics, and what they do when they fire.

use super::config::{AlertAction, AlertRule};
use crate::engine::{Cause, EngineTrait};
use iii_engine_observability::metrics::{
    MetricsAccumulator, StoredDataPoint, StoredMetricType, get_metric_storage,
    get_metrics_accumulator,
};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// State for a single alert
#[derive(Debug, Clone, Serialize)]
pub struct AlertState {
    /// Name of the alert
    pub name: String,
    /// Whether the alert is currently firing
    pub firing: bool,
    /// Last time the alert was evaluated
    pub last_evaluated: u64,
    /// Last time the alert was triggered
    pub last_triggered: Option<u64>,
    /// Current metric value
    pub current_value: Option<f64>,
    /// Threshold value
    pub threshold: f64,
    /// Operator
    pub operator: String,
}

/// Alert event for logging/webhooks
#[derive(Debug, Clone, Serialize)]
pub struct AlertEvent {
    pub name: String,
    pub metric: String,
    pub value: f64,
    pub threshold: f64,
    pub operator: String,
    pub firing: bool,
    pub timestamp: u64,
}

/// Alert manager for evaluating and triggering alerts
pub struct AlertManager {
    /// Configured alert rules. RwLock'd so the configuration-worker apply
    /// path can swap them at runtime; the 10s evaluation task snapshots
    /// under a read lock each cycle.
    rules: std::sync::RwLock<Vec<AlertRule>>,
    /// Current state of each alert
    states: std::sync::RwLock<HashMap<String, AlertState>>,
    /// Engine reference for function invocation (optional for backward compatibility)
    engine: Option<Arc<crate::engine::Engine>>,
}

impl std::fmt::Debug for AlertManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertManager")
            .field(
                "rules_count",
                &self.rules.read().map(|r| r.len()).unwrap_or(0),
            )
            .finish()
    }
}

/// SSRF guard for alert webhook targets. Alert rules are operator-set over the
/// configuration bus (or via a hand-edited persisted file), so a webhook URL is
/// the trust boundary for an outbound request the engine itself makes. Allow
/// only http(s) to a non-private host; reject loopback / link-local (incl. the
/// 169.254.169.254 cloud-metadata address) / private / unspecified targets.
async fn validate_alert_webhook_url(url: &str) -> Result<(), String> {
    let scheme = reqwest::Url::parse(url)
        .map_err(|_| "invalid URL".to_string())?
        .scheme()
        .to_string();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported scheme '{scheme}' (only http/https)"));
    }
    let validator = crate::invocation::url_validator::UrlValidator::new(
        crate::invocation::url_validator::UrlValidatorConfig {
            allowlist: vec!["*".to_string()],
            block_private_ips: true,
            require_https: false,
        },
    )
    .map_err(|e| e.to_string())?;
    validator.validate(url).await.map_err(|e| e.to_string())
}

/// Guard for alert function-action targets: a built-in/internal function id
/// (`engine::*`, `configuration::*`, `iii-*::*`, ...) must not be invokable as
/// an alert action set over the configuration bus.
fn alert_function_target_allowed(path: &str) -> bool {
    !crate::workers::telemetry::is_iii_builtin_function_id(path)
}

impl AlertManager {
    pub fn new(rules: Vec<AlertRule>) -> Self {
        let states = HashMap::new();
        Self {
            rules: std::sync::RwLock::new(rules),
            states: std::sync::RwLock::new(states),
            engine: None,
        }
    }

    pub fn with_engine(rules: Vec<AlertRule>, engine: Arc<crate::engine::Engine>) -> Self {
        let states = HashMap::new();
        Self {
            rules: std::sync::RwLock::new(rules),
            states: std::sync::RwLock::new(states),
            engine: Some(engine),
        }
    }

    /// The currently configured rules.
    pub fn get_rules(&self) -> Vec<AlertRule> {
        self.rules
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replace the rule set at runtime. States for surviving rule names are
    /// preserved (cooldown / firing continuity); states for removed rules
    /// are pruned so stale entries do not linger in `engine::alerts::list`.
    pub fn update_rules(&self, rules: Vec<AlertRule>) {
        let names: std::collections::HashSet<&str> =
            rules.iter().map(|r| r.name.as_str()).collect();
        self.states
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|name, _| names.contains(name.as_str()));
        *self
            .rules
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = rules;
    }

    /// Evaluate all alert rules against current metrics
    pub async fn evaluate(&self) -> Vec<AlertEvent> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let accumulator = get_metrics_accumulator();
        let mut events = Vec::new();

        // Snapshot: `take_action` is awaited inside the loop, and a held std
        // read guard across an await point would make this future !Send.
        let rules = self
            .rules
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for rule in &rules {
            if !rule.enabled {
                continue;
            }

            // Calculate time window for SDK metrics (nanoseconds for storage)
            let now_ns = match now.checked_mul(1_000_000) {
                Some(ns) => ns,
                None => {
                    tracing::warn!(
                        "Time overflow when converting to nanoseconds in alert evaluation"
                    );
                    continue; // Skip this rule evaluation
                }
            };
            let window_ns = if rule.window_seconds > 0 {
                match rule.window_seconds.checked_mul(1_000_000_000) {
                    Some(ns) => Some(ns),
                    None => {
                        tracing::warn!(
                            "window_seconds overflow for rule '{}' when converting to nanoseconds",
                            rule.name
                        );
                        continue; // Skip this rule evaluation
                    }
                }
            } else {
                None
            };

            // Get the metric value based on the metric name
            let value = self.get_metric_value(&rule.metric, accumulator, window_ns, now_ns);

            if let Some(value) = value {
                let is_firing = rule.operator.evaluate(value, rule.threshold);

                // Check cooldown
                let should_trigger = {
                    let states = self.states.read().unwrap();
                    if let Some(state) = states.get(&rule.name) {
                        // Check if we're past the cooldown period
                        if let Some(last_triggered) = state.last_triggered {
                            let cooldown_ms = rule.cooldown_seconds * 1000;
                            is_firing && (now - last_triggered) >= cooldown_ms
                        } else {
                            is_firing
                        }
                    } else {
                        is_firing
                    }
                };

                // Update state
                {
                    let mut states = self.states.write().unwrap();
                    let state = states
                        .entry(rule.name.clone())
                        .or_insert_with(|| AlertState {
                            name: rule.name.clone(),
                            firing: false,
                            last_evaluated: now,
                            last_triggered: None,
                            current_value: None,
                            threshold: rule.threshold,
                            operator: format!("{:?}", rule.operator),
                        });

                    state.last_evaluated = now;
                    state.current_value = Some(value);
                    state.firing = is_firing;

                    if should_trigger {
                        state.last_triggered = Some(now);
                    }
                }

                // Create alert event
                if should_trigger {
                    let event = AlertEvent {
                        name: rule.name.clone(),
                        metric: rule.metric.clone(),
                        value,
                        threshold: rule.threshold,
                        operator: format!("{:?}", rule.operator),
                        firing: true,
                        timestamp: now,
                    };

                    // Take action
                    self.take_action(rule, &event).await;

                    events.push(event);
                }
            }
        }

        events
    }

    /// Get the value of a metric by name
    ///
    /// For engine metrics (iii.*), returns point-in-time values as these are cumulative counters.
    /// For SDK metrics, applies time-windowed aggregation if `window_ns` is provided:
    /// - Counters/UpDownCounters: sum of values in window
    /// - Gauges: average of values in window (or last value if only one)
    fn get_metric_value(
        &self,
        metric_name: &str,
        accumulator: &MetricsAccumulator,
        window_ns: Option<u64>,
        now_ns: u64,
    ) -> Option<f64> {
        use std::sync::atomic::Ordering;

        // Check engine metrics first - these are cumulative counters, window doesn't apply
        match metric_name {
            "iii.invocations.total" => Some(accumulator.invocation_counts().total as f64),
            "iii.invocations.success" => Some(accumulator.invocation_counts().success as f64),
            "iii.invocations.error" => Some(accumulator.invocation_counts().error as f64),
            "iii.invocations.deferred" => Some(accumulator.invocation_counts().deferred as f64),
            "iii.workers.spawns" => Some(accumulator.workers_spawns.load(Ordering::Relaxed) as f64),
            "iii.workers.deaths" => Some(accumulator.workers_deaths.load(Ordering::Relaxed) as f64),
            "iii.workers.active" => {
                let spawns = accumulator.workers_spawns.load(Ordering::Relaxed);
                let deaths = accumulator.workers_deaths.load(Ordering::Relaxed);
                Some(spawns.saturating_sub(deaths) as f64)
            }
            _ => {
                // Try to get from SDK metrics storage
                if let Some(storage) = get_metric_storage() {
                    // If window is specified, get metrics in time range and aggregate
                    if let Some(window) = window_ns {
                        let start_ns = now_ns.saturating_sub(window);
                        let metrics =
                            storage.get_metrics_by_name_in_range(metric_name, start_ns, now_ns);

                        if metrics.is_empty() {
                            return None;
                        }

                        // Determine metric type from first metric
                        let metric_type = metrics.first().map(|m| m.metric_type.clone());

                        // Collect all numeric values from data points
                        let values: Vec<f64> = metrics
                            .iter()
                            .flat_map(|m| m.data_points.iter())
                            .filter_map(|dp| {
                                if let StoredDataPoint::Number(num_dp) = dp {
                                    Some(num_dp.value)
                                } else {
                                    None
                                }
                            })
                            .collect();

                        if values.is_empty() {
                            return None;
                        }

                        // Aggregate based on metric type
                        match metric_type {
                            Some(StoredMetricType::Counter)
                            | Some(StoredMetricType::UpDownCounter) => {
                                // For counters, sum the values in the window
                                Some(values.iter().sum())
                            }
                            Some(StoredMetricType::Gauge) => {
                                // For gauges, return the average value in the window
                                let sum: f64 = values.iter().sum();
                                Some(sum / values.len() as f64)
                            }
                            Some(StoredMetricType::Histogram) => {
                                // For histograms with number data points, return sum
                                Some(values.iter().sum())
                            }
                            None => {
                                // Default to last value if type unknown
                                values.last().copied()
                            }
                        }
                    } else {
                        // No window specified, return latest value (original behavior)
                        let metrics = storage.get_metrics_by_name(metric_name);
                        if let Some(metric) = metrics.last() {
                            for dp in &metric.data_points {
                                if let StoredDataPoint::Number(num_dp) = dp {
                                    return Some(num_dp.value);
                                }
                            }
                        }
                        None
                    }
                } else {
                    None
                }
            }
        }
    }

    /// Take action when an alert triggers
    async fn take_action(&self, rule: &AlertRule, event: &AlertEvent) {
        match &rule.action {
            AlertAction::Log => {
                tracing::warn!(
                    alert_name = %event.name,
                    metric = %event.metric,
                    value = %event.value,
                    threshold = %event.threshold,
                    operator = %event.operator,
                    "Alert triggered"
                );
            }
            AlertAction::Webhook { url } => {
                if let Err(reason) = validate_alert_webhook_url(url).await {
                    tracing::warn!(
                        alert_name = %event.name,
                        reason = %reason,
                        "iii-observability: alert webhook target rejected (SSRF guard); not sending"
                    );
                    return;
                }
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new());
                let payload = serde_json::json!({
                    "alert": event.name,
                    "metric": event.metric,
                    "value": event.value,
                    "threshold": event.threshold,
                    "operator": event.operator,
                    "timestamp": event.timestamp,
                });

                let url = url.clone();
                let alert_name = event.name.clone();

                iii_compose_base::task::spawn(async move {
                    let delays = [1, 2, 4]; // Exponential backoff: 1s, 2s, 4s
                    let mut last_error = None;

                    for (attempt, delay_secs) in delays.iter().enumerate() {
                        match client.post(&url).json(&payload).send().await {
                            Ok(response) if response.status().is_success() => {
                                tracing::debug!(
                                    alert_name = %alert_name,
                                    attempt = attempt + 1,
                                    "Alert webhook sent successfully"
                                );
                                return;
                            }
                            Ok(response) => {
                                last_error = Some(format!(
                                    "HTTP {} - {}",
                                    response.status(),
                                    response.text().await.unwrap_or_default()
                                ));
                            }
                            Err(e) => {
                                last_error = Some(e.to_string());
                            }
                        }

                        tracing::warn!(
                            alert_name = %alert_name,
                            attempt = attempt + 1,
                            delay_secs = delay_secs,
                            error = ?last_error,
                            "Alert webhook failed, retrying..."
                        );

                        tokio::time::sleep(std::time::Duration::from_secs(*delay_secs)).await;
                    }

                    // All retries exhausted
                    tracing::error!(
                        alert_name = %alert_name,
                        webhook_url = %url,
                        error = ?last_error,
                        "Alert webhook failed after 3 attempts"
                    );
                });
            }
            AlertAction::Function { path } => {
                if !alert_function_target_allowed(path) {
                    tracing::warn!(
                        alert_name = %event.name,
                        function_id = %path,
                        "iii-observability: alert function target rejected; built-in/internal \
                         function ids cannot be invoked as alert actions"
                    );
                    return;
                }
                if let Some(engine) = &self.engine {
                    let engine = engine.clone();
                    let function_id = path.clone();
                    let payload = serde_json::json!({
                        "alert": event.name,
                        "metric": event.metric,
                        "value": event.value,
                        "threshold": event.threshold,
                        "operator": event.operator,
                        "timestamp": event.timestamp,
                        "firing": event.firing,
                    });

                    iii_compose_base::task::spawn(async move {
                        match engine.call(Cause::unknown(), &function_id, payload).await {
                            Ok(_) => {
                                tracing::debug!(
                                    function_id = %function_id,
                                    "Alert function invoked successfully"
                                );
                            }
                            Err(e) => {
                                tracing::error!(
                                    function_id = %function_id,
                                    error = ?e,
                                    "Failed to invoke alert function"
                                );
                            }
                        }
                    });
                } else {
                    tracing::warn!(
                        alert_name = %event.name,
                        function_id = %path,
                        "Alert function action configured but no engine reference available"
                    );
                }
            }
        }
    }

    /// Get current state of all alerts
    pub fn get_states(&self) -> Vec<AlertState> {
        self.states
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|s| self.is_live_rule(&s.name))
            .cloned()
            .collect()
    }

    /// Get alerts that are currently firing
    pub fn get_firing_alerts(&self) -> Vec<AlertState> {
        self.states
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|s| s.firing && self.is_live_rule(&s.name))
            .cloned()
            .collect()
    }

    /// True if `name` matches a currently-configured rule. Used to filter out
    /// states for rules that were removed at runtime — `update_rules` prunes
    /// them, but a concurrent in-flight `evaluate` (which snapshots the rules
    /// then re-inserts state per rule) can resurrect a removed rule's state;
    /// this read-side check keeps such a straggler out of `engine::alerts::list`.
    fn is_live_rule(&self, name: &str) -> bool {
        self.rules
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|r| r.name == name)
    }
}

/// Global alert manager
static ALERT_MANAGER: OnceLock<Arc<AlertManager>> = OnceLock::new();

/// Initialize the alert manager with the given rules
pub fn init_alert_manager(rules: Vec<AlertRule>) {
    let manager = Arc::new(AlertManager::new(rules));
    if ALERT_MANAGER.set(manager).is_err() {
        tracing::debug!("Alert manager already initialized");
    }
}

/// Initialize the alert manager with engine reference for function invocation
pub fn init_alert_manager_with_engine(rules: Vec<AlertRule>, engine: Arc<crate::engine::Engine>) {
    let manager = Arc::new(AlertManager::with_engine(rules, engine));
    if ALERT_MANAGER.set(manager).is_err() {
        tracing::debug!("Alert manager already initialized");
    }
}

/// Get the global alert manager (if initialized)
pub fn get_alert_manager() -> Option<Arc<AlertManager>> {
    ALERT_MANAGER.get().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workers::observability::config::AlertOperator;

    fn engine_metric_rule(name: &str, threshold: f64) -> AlertRule {
        // Engine metrics resolve their value from the global accumulator, so a
        // rule on one fires deterministically once the accumulator is set.
        AlertRule {
            name: name.to_string(),
            metric: "iii.invocations.total".to_string(),
            threshold,
            operator: AlertOperator::GreaterThan,
            window_seconds: 60,
            action: AlertAction::Log,
            enabled: true,
            cooldown_seconds: 60,
        }
    }

    #[tokio::test]
    async fn webhook_ssrf_guard_blocks_private_and_bad_scheme() {
        // Alert webhook targets are operator-set over the config bus; the SSRF
        // guard must reject cloud-metadata / loopback / private / link-local
        // hosts and any non-http(s) scheme. IP literals avoid DNS in the test.
        assert!(
            validate_alert_webhook_url("http://169.254.169.254/latest/meta-data")
                .await
                .is_err(),
            "cloud-metadata IP must be blocked"
        );
        assert!(
            validate_alert_webhook_url("http://127.0.0.1/hook")
                .await
                .is_err()
        );
        assert!(
            validate_alert_webhook_url("http://10.0.0.5/hook")
                .await
                .is_err()
        );
        assert!(
            validate_alert_webhook_url("file:///etc/passwd")
                .await
                .is_err()
        );
        assert!(
            validate_alert_webhook_url("ftp://example.com/x")
                .await
                .is_err()
        );
        // A public host over http is allowed (8.8.8.8 is an IP literal, so the
        // guard resolves it without a DNS lookup).
        assert!(
            validate_alert_webhook_url("http://8.8.8.8/hook")
                .await
                .is_ok()
        );
    }

    #[test]
    fn function_action_guard_rejects_builtin_ids() {
        // Built-in/internal function ids must not be invocable as alert actions.
        assert!(!alert_function_target_allowed("engine::shutdown"));
        assert!(!alert_function_target_allowed("configuration::set"));
        assert!(!alert_function_target_allowed(
            "iii-observability::on-config-change"
        ));
        assert!(!alert_function_target_allowed("state::set"));
        // A user worker's own function id is allowed.
        assert!(alert_function_target_allowed("my-worker::on-alert"));
        assert!(alert_function_target_allowed("notifications.page-oncall"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn alert_manager_fires_then_prunes_state_on_rule_removal() {
        get_metrics_accumulator().reset_invocations_for_test();
        get_metrics_accumulator().record_local_invocations("alert-fixture", 100, 0);

        let manager = AlertManager::new(vec![engine_metric_rule("too-many", 10.0)]);
        let events = manager.evaluate().await;
        assert_eq!(events.len(), 1);
        assert!(events[0].firing);
        assert_eq!(manager.get_firing_alerts().len(), 1);

        // Removing the rule prunes its lingering AlertState (no resurrection
        // via engine::alerts::list).
        manager.update_rules(Vec::new());
        assert!(
            manager.get_states().is_empty(),
            "state must be pruned together with its rule"
        );
        assert!(manager.get_firing_alerts().is_empty());

        get_metrics_accumulator().reset_invocations_for_test();
    }

    #[test]
    fn alert_state_reads_tolerate_a_poisoned_lock() {
        // A panic while holding the `states` write guard poisons the lock.
        // `get_states` / `get_firing_alerts` must degrade gracefully (recover
        // the inner guard) rather than panic, matching their sibling rule
        // readers. Pre-fix they used `.read().unwrap()` and would panic here.
        let manager = AlertManager::new(Vec::new());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = manager.states.write().unwrap();
            panic!("intentional poison");
        }));
        assert!(panicked.is_err(), "the helper closure must have panicked");
        assert!(
            manager.states.is_poisoned(),
            "the states lock must be poisoned for this test to be meaningful"
        );

        // Must not panic on the poisoned lock.
        let _ = manager.get_states();
        let _ = manager.get_firing_alerts();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn alert_manager_resurrection_filter_hides_removed_rule() {
        get_metrics_accumulator().reset_invocations_for_test();
        get_metrics_accumulator().record_local_invocations("alert-fixture", 100, 0);

        let manager = AlertManager::new(vec![
            engine_metric_rule("keep", 10.0),
            engine_metric_rule("drop-me", 10.0),
        ]);
        manager.evaluate().await;
        assert_eq!(manager.get_firing_alerts().len(), 2, "both rules fire");

        // Keep only "keep". The read-side live_rule_names filter hides
        // "drop-me" from get_states/get_firing_alerts even though its state may
        // linger from a concurrent evaluate.
        manager.update_rules(vec![engine_metric_rule("keep", 10.0)]);
        let firing = manager.get_firing_alerts();
        assert_eq!(firing.len(), 1);
        assert_eq!(firing[0].name, "keep");
        assert!(
            manager.get_states().iter().all(|s| s.name != "drop-me"),
            "removed rule's state must not surface"
        );

        get_metrics_accumulator().reset_invocations_for_test();
    }

    #[tokio::test]
    async fn test_alert_manager_no_rules_emits_no_events() {
        let manager = AlertManager::new(Vec::new());
        let events = manager.evaluate().await;
        assert!(events.is_empty());
    }
}
