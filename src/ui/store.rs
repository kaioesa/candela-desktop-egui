//! The dashboard's owner: config, the fetch, and the poll timer.
//!
//! This is the only place that talks to the local proxy on behalf of the
//! screens. Pages read [`DashboardStore::dashboard`] and call its intent
//! methods; they never build a request.

use std::time::Duration;

use gpui_kit::*;
use jiff::Timestamp;

use crate::domain::dashboard::Dashboard;
use crate::domain::usage::{self, ModelBreakdown, TimeRange, UsageSummary};
use crate::services::config::{ConfigStore, LoadedConfig};
use crate::services::local_api::{LocalApi, SIDECAR_MAX_SPANS, snapshot_from_spans};
use crate::services::notify::{self, Notifier, SystemNotifier};
use crate::services::rpc::ConnectClient;
use crate::services::team;

/// Refresh at most this often, and skip the round-trip inside this window.
///
/// The tick is longer than the TTL on purpose: a tick that lands a few seconds
/// early is a wasted wakeup, not a stale screen.
const POLL_INTERVAL: Duration = Duration::from_secs(60);
const CACHE_TTL: Duration = Duration::from_secs(50);

#[derive(Default)]
struct DerivedCache {
    snapshot_ptr: usize,
    fetched_at: Option<Timestamp>,
    summaries: Vec<((TimeRange, Option<String>), UsageSummary)>,
    models: Vec<(TimeRange, Vec<ModelBreakdown>)>,
}

impl DerivedCache {
    fn sync_snapshot(&mut self, snapshot_ptr: usize, fetched_at: Timestamp) {
        if self.snapshot_ptr != snapshot_ptr || self.fetched_at != Some(fetched_at) {
            self.snapshot_ptr = snapshot_ptr;
            self.fetched_at = Some(fetched_at);
            self.summaries.clear();
            self.models.clear();
        }
    }
}

pub struct DashboardStore {
    api: LocalApi,
    team_client: Option<ConnectClient>,
    config: LoadedConfig,
    dashboard: Dashboard,
    /// Incremented per fetch so a response for a range the user already left
    /// cannot overwrite the current one.
    fetch_id: u64,
    selected_model: Option<String>,
    /// The team backend's own aggregate for today, fetched alongside the range.
    day: Option<team::TeamDashboard>,
    allowance_in_flight: bool,
    /// Fast retries after a transport failure, so a proxy that was auto-started
    /// a moment ago is not reported as down for a whole poll interval.
    retries: u8,
    alerts: crate::domain::alerts::AlertState,
    /// Swappable so the alert path is testable.
    notifier: std::sync::Arc<dyn Notifier>,
    /// Memoized window summaries and model breakdowns for the active snapshot.
    derived_cache: std::cell::RefCell<DerivedCache>,
}

impl DashboardStore {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        let store = ConfigStore::from_env();
        let (config, warnings) = match store.load() {
            Ok(loaded) => (loaded, Vec::new()),
            // A config that cannot be read is a state the app survives: the
            // defaults keep it usable and the warning reaches the UI.
            Err(error) => (failed_config(&store), vec![error.to_string()]),
        };

        let mut config = config;
        config.warnings.extend(warnings);

        Self::with_api(LocalApi::new(config.config.port), config)
    }

    /// A store holding one fabricated snapshot, for UI tests.
    ///
    /// No config, no network, no timer: the window renders real rows from data
    /// the test controls.
    pub fn seeded(data: crate::domain::dashboard::TelemetrySnapshot) -> Self {
        Self::seeded_with(data, LoadedConfig::missing("/nonexistent/config.yaml"))
    }

    /// A seeded store whose config reports a file, so a shell built on it shows
    /// the app rather than the first-run wizard.
    pub fn seeded_with(
        data: crate::domain::dashboard::TelemetrySnapshot,
        config: LoadedConfig,
    ) -> Self {
        let mut store = Self::with_api(LocalApi::with_base_url("http://127.0.0.1:1"), config);
        store.dashboard.succeed(data, Timestamp::now());
        store
    }

    /// Builds a store against an explicit endpoint. Tests use it to point at a
    /// fixture server, or at a closed port to pin the error state.
    pub fn with_api(api: LocalApi, config: LoadedConfig) -> Self {
        Self {
            api,
            team_client: None,
            config,
            dashboard: Dashboard::default(),
            fetch_id: 0,
            selected_model: None,
            day: None,
            allowance_in_flight: false,
            retries: 0,
            alerts: Default::default(),
            notifier: std::sync::Arc::new(SystemNotifier),
            derived_cache: std::cell::RefCell::new(DerivedCache::default()),
        }
    }

    /// Attaches a team day aggregate, for tests that need Today's own window.
    #[cfg(test)]
    pub(crate) fn with_day(
        mut self,
        summary: crate::domain::usage::UsageSummary,
        models: Vec<ModelBreakdown>,
    ) -> Self {
        self.day = Some(team::TeamDashboard {
            summary,
            models,
            allowance: None,
            empty: false,
        });
        self
    }

    pub fn with_notifier(mut self, notifier: std::sync::Arc<dyn Notifier>) -> Self {
        self.notifier = notifier;
        self
    }

    /// Starts the first fetch and the poll loop. Called once, after the store is
    /// constructed, because both need a `Context`.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;

                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.dashboard.should_fetch(Timestamp::now(), self::ttl()) {
                            this.refresh(cx);
                        }
                        true
                    })
                    .is_ok();

                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn dashboard(&self) -> &Dashboard {
        &self.dashboard
    }

    pub fn config(&self) -> &LoadedConfig {
        &self.config
    }

    /// Re-reads the config after a settings write and rebuilds the proxy client,
    /// so the window reflects the file rather than the state it had at launch.
    pub fn reload_config(&mut self, cx: &mut Context<Self>) {
        let store = ConfigStore::from_env();
        let (config, warnings) = match store.load() {
            Ok(loaded) => (loaded, Vec::new()),
            Err(error) => (failed_config(&store), vec![error.to_string()]),
        };

        self.config = config;
        self.config.warnings.extend(warnings);
        self.api = LocalApi::new(self.config.config.port);
        self.team_client = None;
        cx.notify();
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self
            .dashboard
            .set_visible(visible, Timestamp::now(), self::ttl())
        {
            self.refresh(cx);
        }
    }

    pub fn port(&self) -> u16 {
        self.config.config.port
    }

    pub fn proxy_url(&self) -> String {
        self.config.config.local_base_url()
    }

    pub fn is_team_mode(&self) -> bool {
        self.config.config.mode().is_team()
    }

    /// Unique model names in the current snapshot, most expensive first.
    pub fn model_names(&self) -> Vec<String> {
        self.dashboard
            .snapshot()
            .map(|snapshot| {
                snapshot
                    .data
                    .models
                    .iter()
                    .map(|row: &ModelBreakdown| row.model.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn selected_model(&self) -> Option<&str> {
        self.selected_model.as_deref()
    }

    pub fn set_model(&mut self, model: Option<String>, cx: &mut Context<Self>) {
        if self.selected_model == model {
            return;
        }
        self.selected_model = model;
        // Selecting a model filters what is already fetched. It deliberately
        // does not refetch: the numbers must stay consistent with the rows.
        cx.notify();
    }

    /// Totals for the range on screen, filtered to the selected model.
    ///
    /// Team mode takes the server's own aggregate. Summing the span page was
    /// wrong twice over: the page is capped at 50 rows, and the rows are a
    /// sample of the window, not the window.
    pub fn filtered_summary(&self) -> Option<crate::domain::usage::UsageSummary> {
        let snapshot = self.dashboard.snapshot()?;
        if snapshot.data.team_mode {
            return Some(match self.selected_model.as_deref() {
                None => snapshot.data.summary.clone(),
                Some(model) => model_summary(&snapshot.data, model),
            });
        }
        self.summary_for(self.dashboard.range)
    }

    /// Today's totals, from the server's own today window in team mode.
    pub fn today_summary(&self) -> Option<crate::domain::usage::UsageSummary> {
        let snapshot = self.dashboard.snapshot()?;
        if snapshot.data.team_mode {
            let day = self.day.as_ref()?;
            return Some(match self.selected_model.as_deref() {
                None => day.summary.clone(),
                Some(model) => model_summary_from(&day.summary, &day.models, model),
            });
        }
        self.summary_for(TimeRange::Today)
    }

    pub fn today_models(&self) -> Vec<ModelBreakdown> {
        let Some(snapshot) = self.dashboard.snapshot() else {
            return Vec::new();
        };
        if snapshot.data.team_mode {
            return self
                .day
                .as_ref()
                .map(|day| day.models.clone())
                .unwrap_or_default();
        }
        self.models_for(TimeRange::Today)
    }

    /// Totals and series for an explicit window.
    ///
    /// Today asks for `Today` regardless of the range the Dashboard is set to:
    /// the page is about today, and its numbers must not change when someone
    /// leaves a 30-day range on another tab.
    pub fn summary_for(&self, range: TimeRange) -> Option<UsageSummary> {
        let snapshot = self.dashboard.snapshot()?;
        let snapshot_ptr = std::sync::Arc::as_ptr(&snapshot.data) as usize;
        let model = self.selected_model.as_deref();

        {
            let mut cache = self.derived_cache.borrow_mut();
            cache.sync_snapshot(snapshot_ptr, snapshot.fetched_at);
            if let Some((_, summary)) =
                cache
                    .summaries
                    .iter()
                    .find(|((cached_range, cached_model), _)| {
                        *cached_range == range && cached_model.as_deref() == model
                    })
            {
                return Some(summary.clone());
            }
        }

        let spans = usage::window(&snapshot.data.spans, range, snapshot.fetched_at);
        let summary = usage::summarize_window_for(&spans, model, range, snapshot.fetched_at);

        self.derived_cache
            .borrow_mut()
            .summaries
            .push(((range, self.selected_model.clone()), summary.clone()));
        Some(summary)
    }

    /// Per-model rows for an explicit window, unfiltered by the model selector.
    ///
    /// The rows exist so a reader can see which model to filter to, so hiding
    /// the others would defeat them.
    pub fn models_for(&self, range: TimeRange) -> Vec<ModelBreakdown> {
        let Some(snapshot) = self.dashboard.snapshot() else {
            return Vec::new();
        };
        if snapshot.data.team_mode && range != TimeRange::Today {
            return snapshot.data.models.clone();
        }
        let snapshot_ptr = std::sync::Arc::as_ptr(&snapshot.data) as usize;

        {
            let mut cache = self.derived_cache.borrow_mut();
            cache.sync_snapshot(snapshot_ptr, snapshot.fetched_at);
            if let Some((_, models)) = cache
                .models
                .iter()
                .find(|(cached_range, _)| *cached_range == range)
            {
                return models.clone();
            }
        }

        let spans = usage::window(&snapshot.data.spans, range, snapshot.fetched_at);
        let models = usage::breakdown_by_model(&spans);

        self.derived_cache
            .borrow_mut()
            .models
            .push((range, models.clone()));
        models
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.dashboard.begin_fetch() {
            return;
        }

        self.fetch_id += 1;
        let fetch_id = self.fetch_id;

        // One writer per mode. Running the local fetch in team mode published an
        // empty solo snapshot over the team one whenever the local store had no
        // spans, which blanked every list for the length of the team round-trip.
        if let Some(base) = self.team_base() {
            self.fetch_team(base, cx);
            cx.notify();
            return;
        }

        let api = self.api.clone();
        let range = self.dashboard.range;

        let task = cx.background_executor().spawn(async move {
            let now = Timestamp::now();
            api.fetch_spans(SIDECAR_MAX_SPANS)
                .map(|spans| snapshot_from_spans(spans, range, now, false))
        });

        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                if this.fetch_id != fetch_id {
                    return;
                }
                match outcome {
                    Ok(snapshot) => {
                        this.retries = 0;
                        this.dashboard.succeed(snapshot, Timestamp::now());
                        this.check_alerts();
                    }
                    Err(error) => {
                        this.dashboard.fail(error);
                        this.retry_soon(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();

        cx.notify();
    }

    /// Raises 80% and 100% notifications for the allowance now on screen, and
    /// returns how many went out.
    ///
    /// Runs on the calling thread: the desktop call is one D-Bus message, and
    /// keeping it here means the alert state and the numbers cannot drift apart.
    pub fn check_alerts(&mut self) -> usize {
        let Some(budget) = self
            .dashboard
            .snapshot()
            .and_then(|snapshot| snapshot.data.allowance.budget.clone())
        else {
            return 0;
        };

        let due = self.alerts.evaluate(&budget);
        if due.is_empty() {
            return 0;
        }

        notify::announce(self.notifier.as_ref(), &budget, &due)
    }

    /// The alert state, so a test can assert what has been announced.
    pub fn alerts(&self) -> &crate::domain::alerts::AlertState {
        &self.alerts
    }

    pub fn alerts_mut(&mut self) -> &mut crate::domain::alerts::AlertState {
        &mut self.alerts
    }

    /// The base team-mode RPCs go to: the *local proxy*, not the remote.
    ///
    /// The CLI's catch-all forwards unmatched paths to the configured remote and
    /// injects both headers itself: an IAP ID token in `Authorization` and the
    /// user's access token in `X-Candela-Auth`. Talking to the remote directly
    /// would need a signed ID token this app does not mint, and would fail at
    /// IAP with a 401 that looks like a credential problem.
    fn team_base(&self) -> Option<String> {
        team_proxy_base(&self.config.config)
    }

    fn team_client_for(&mut self, base: &str) -> ConnectClient {
        let normalized = base.trim_end_matches('/');
        if let Some(cached) = self.team_client.as_ref()
            && cached.base_url() == normalized
        {
            return cached.clone();
        }
        let client = ConnectClient::with_base_url(normalized);
        self.team_client = Some(client.clone());
        client
    }

    /// Fetches the team backend's own usage, models and allowance.
    ///
    /// Runs off the UI thread: it refreshes the ADC token first, which is a
    /// network call on a cold start. The response replaces the snapshot rather
    /// than merging with it, because team numbers and this machine's numbers are
    /// different populations and adding them would be nonsense.
    fn fetch_team(&mut self, base: String, cx: &mut Context<Self>) {
        if self.allowance_in_flight {
            return;
        }
        self.allowance_in_flight = true;

        let environment = match self.dashboard.scope {
            crate::domain::dashboard::UserScope::Global => "global".to_owned(),
            crate::domain::dashboard::UserScope::Personal => String::new(),
        };
        let range = self.dashboard.range;
        // No token here on purpose: the proxy adds IAP and user credentials.
        let client = self.team_client_for(&base);

        let task = cx.background_executor().spawn(async move {
            let now = Timestamp::now();
            let dashboard = team::fetch(&client, "", &environment, range, now)?;

            // Spans are a second RPC, and a failure there must not blank the
            // budget the first one returned: a partial answer beats none.
            let spans = team::fetch_spans(&client, "", range, now).unwrap_or_default();

            // The Today page is its own window, not a slice of the range. A
            // failure here leaves it empty rather than showing the wrong window.
            let day = team::fetch(&client, "", &environment, TimeRange::Today, now).ok();

            Ok::<_, crate::services::rpc::RpcError>((dashboard, spans, day))
        });

        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                this.allowance_in_flight = false;

                match outcome {
                    Ok((mut dashboard, spans, day)) => {
                        this.retries = 0;
                        this.day = day;
                        // The backend sends no cost or token series. Bucket the
                        // span page for the shape, then scale it to the exact
                        // total so the chart and the card cannot disagree.
                        if dashboard.summary.cost_over_time.is_empty() {
                            dashboard.summary.cost_over_time = scaled_series(
                                &spans,
                                range,
                                Timestamp::now(),
                                |span| span.cost_usd,
                                dashboard.summary.total_cost_usd,
                            );
                        }
                        if dashboard.summary.tokens_over_time.is_empty() {
                            dashboard.summary.tokens_over_time = scaled_series(
                                &spans,
                                range,
                                Timestamp::now(),
                                |span| (span.input_tokens + span.output_tokens) as f64,
                                dashboard.summary.total_tokens() as f64,
                            );
                        }
                        this.dashboard.succeed(
                            crate::domain::dashboard::TelemetrySnapshot {
                                summary: dashboard.summary,
                                models: dashboard.models,
                                spans,
                                allowance: dashboard.allowance.unwrap_or_default(),
                                team_mode: true,
                            },
                            Timestamp::now(),
                        );
                        this.check_alerts();
                    }
                    Err(error) => {
                        this.dashboard
                            .fail(crate::domain::dashboard::TelemetryError::Unreachable(
                                error.to_string(),
                            ));
                        this.retry_soon(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Retries a failed fetch a few times, a couple of seconds apart.
    ///
    /// The first request launches at the same instant as the managed proxy, so
    /// without this a cold start paints "connection refused" and leaves it there
    /// until the next poll.
    fn retry_soon(&mut self, cx: &mut Context<Self>) {
        const MAX_RETRIES: u8 = 5;
        if self.retries >= MAX_RETRIES {
            return;
        }
        self.retries += 1;

        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            this.update(cx, |this, cx| this.refresh(cx)).ok();
        })
        .detach();
    }

    pub fn set_range(&mut self, range: TimeRange, cx: &mut Context<Self>) {
        if self.dashboard.set_range(range) {
            self.retries = 0;
            self.refresh(cx);
            cx.notify();
        }
    }

    pub fn toggle_scope(&mut self, cx: &mut Context<Self>) {
        if self.dashboard.toggle_scope() {
            self.retries = 0;
            self.refresh(cx);
            cx.notify();
        }
    }
}

fn ttl() -> jiff::SignedDuration {
    jiff::SignedDuration::from_secs(CACHE_TTL.as_secs() as i64)
}

/// A config that failed to parse, still pointing at the file that failed.
///
/// Without the path, Settings cannot offer the editor that fixes it, and the
/// shell mistakes a broken file for a missing one and shows the first-run wizard.
fn failed_config(store: &ConfigStore) -> LoadedConfig {
    let path = store.resolve_path().unwrap_or_default();
    let mut config = LoadedConfig::missing(path.clone());
    if path.is_file() {
        config.source = crate::services::config::ConfigSource::File;
    }
    config
}

/// The proxy base for team mode, or `None` when this is a solo config.
///
/// Separate from the store so the rule is testable without a window: team mode
/// talks to the local proxy, and the remote address is the proxy's business.
fn scaled_series(
    spans: &[crate::domain::usage::SpanRecord],
    range: TimeRange,
    now: Timestamp,
    metric: impl Fn(&crate::domain::usage::SpanRecord) -> f64,
    total: f64,
) -> Vec<crate::domain::usage::TimeSeriesPoint> {
    use crate::domain::usage::TimeSeriesPoint;

    let points = crate::domain::series::series(spans, range, now, metric);
    let sum: f64 = points.iter().map(|point| point.value).sum();
    if sum <= 0.0 {
        return points;
    }

    let factor = total / sum;
    points
        .into_iter()
        .map(|point| TimeSeriesPoint {
            label: point.label,
            value: point.value * factor,
        })
        .collect()
}

/// One model's totals, with the range's series scaled by its share.
///
/// The server returns no per-model series, and the span page cannot supply one
/// without undercounting, so the chart keeps the range's shape and the cards
/// carry the exact totals.
fn model_summary(
    data: &crate::domain::dashboard::TelemetrySnapshot,
    model: &str,
) -> crate::domain::usage::UsageSummary {
    model_summary_from(&data.summary, &data.models, model)
}

fn model_summary_from(
    summary: &crate::domain::usage::UsageSummary,
    models: &[ModelBreakdown],
    model: &str,
) -> crate::domain::usage::UsageSummary {
    use crate::domain::usage::{TimeSeriesPoint, UsageSummary};

    let Some(row) = models.iter().find(|row| row.model == model) else {
        return UsageSummary::default();
    };

    fn share(part: f64, whole: f64) -> f64 {
        if whole > 0.0 { part / whole } else { 0.0 }
    }
    fn scaled(points: &[TimeSeriesPoint], factor: f64) -> Vec<TimeSeriesPoint> {
        points
            .iter()
            .map(|point| TimeSeriesPoint {
                label: point.label.clone(),
                value: point.value * factor,
            })
            .collect()
    }

    let cost_share = share(row.cost_usd, summary.total_cost_usd);
    let token_share = share(
        (row.input_tokens + row.output_tokens) as f64,
        (summary.total_input_tokens + summary.total_output_tokens) as f64,
    );
    let call_share = share(row.call_count as f64, summary.total_calls as f64);

    UsageSummary {
        total_calls: row.call_count,
        total_input_tokens: row.input_tokens,
        total_output_tokens: row.output_tokens,
        total_cost_usd: row.cost_usd,
        avg_latency_ms: row.avg_latency_ms,
        cost_over_time: scaled(&summary.cost_over_time, cost_share),
        tokens_over_time: scaled(&summary.tokens_over_time, token_share),
        calls_over_time: scaled(&summary.calls_over_time, call_share),
    }
}

pub fn team_proxy_base(config: &crate::domain::config::CandelaConfig) -> Option<String> {
    let remote = config.remote.as_deref()?.trim();
    if remote.is_empty() {
        return None;
    }

    Some(config.local_base_url())
}

#[cfg(test)]
mod tests {
    // Explicit imports: this module globs `gpui_kit::*`, so `use super::*` would
    // shadow the builtin `#[test]` attribute.
    use super::{DashboardStore, failed_config, model_summary, team_proxy_base};
    use crate::domain::config::CandelaConfig;
    use crate::services::config::{ConfigSource, ConfigStore};
    use crate::services::paths::{Paths, Platform};

    fn team_snapshot(
        calls: u64,
        cost: f64,
        spans: usize,
    ) -> crate::domain::dashboard::TelemetrySnapshot {
        use crate::domain::usage::{SpanRecord, SpanStatus};
        use jiff::Timestamp;

        crate::domain::dashboard::TelemetrySnapshot {
            summary: crate::domain::usage::UsageSummary {
                total_calls: calls,
                total_cost_usd: cost,
                ..Default::default()
            },
            models: Vec::new(),
            spans: (0..spans)
                .map(|i| SpanRecord {
                    span_id: format!("s{i}"),
                    trace_id: format!("t{i}"),
                    model: "gemini-3.8-flash".to_owned(),
                    provider: "gemini-oai".to_owned(),
                    input_tokens: 1,
                    output_tokens: 1,
                    total_tokens: 2,
                    cost_usd: 0.01,
                    duration_ms: 10.0,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    status: SpanStatus::Ok,
                    timestamp: Timestamp::now(),
                    name: "chat".to_owned(),
                    input_content: None,
                    output_content: None,
                })
                .collect(),
            allowance: Default::default(),
            team_mode: true,
        }
    }

    #[test]
    fn team_totals_come_from_the_server_not_from_the_span_page() {
        let store = DashboardStore::seeded(team_snapshot(540, 9.86, 50));

        let summary = store.filtered_summary().expect("a snapshot is present");
        assert_eq!(
            summary.total_calls, 540,
            "the 50 spans are a page, not the range"
        );
        assert_eq!(summary.total_cost_usd, 9.86);
    }

    #[test]
    fn today_uses_the_day_aggregate_not_the_range_aggregate() {
        let store = DashboardStore::seeded(team_snapshot(540, 9.86, 50)).with_day(
            crate::domain::usage::UsageSummary {
                total_calls: 529,
                total_cost_usd: 9.83,
                ..Default::default()
            },
            Vec::new(),
        );

        assert_eq!(store.today_summary().unwrap().total_calls, 529);
        assert_eq!(
            store.filtered_summary().unwrap().total_calls,
            540,
            "the range card must not follow the day"
        );
    }

    #[test]
    fn a_filtered_model_takes_the_exact_totals_and_a_share_of_the_series() {
        use crate::domain::usage::{ModelBreakdown, TimeSeriesPoint};

        let mut data = team_snapshot(540, 9.86, 0);
        data.summary.cost_over_time = vec![TimeSeriesPoint {
            label: "whole".to_owned(),
            value: 9.86,
        }];
        data.summary.calls_over_time = vec![TimeSeriesPoint {
            label: "whole".to_owned(),
            value: 540.0,
        }];
        data.models = vec![ModelBreakdown {
            model: "gemini-3.8-flash".to_owned(),
            provider: "gemini-oai".to_owned(),
            call_count: 529,
            input_tokens: 12_032_000,
            output_tokens: 68_096,
            cost_usd: 9.83,
            avg_latency_ms: 4919.0,
            input_price_per_million: None,
            output_price_per_million: None,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }];

        let summary = model_summary(&data, "gemini-3.8-flash");
        assert_eq!(summary.total_calls, 529);
        assert_eq!(summary.total_cost_usd, 9.83);
        assert!((summary.cost_over_time[0].value - 9.83).abs() < 1e-9);
        assert!((summary.calls_over_time[0].value - 529.0).abs() < 1e-9);
    }

    #[test]
    fn an_unknown_model_filter_is_empty_rather_than_the_whole_window() {
        let data = team_snapshot(540, 9.86, 0);
        assert_eq!(model_summary(&data, "not-in-the-window").total_calls, 0);
    }

    #[test]
    fn team_mode_talks_to_the_local_proxy_not_the_remote() {
        let config = CandelaConfig {
            remote: Some("https://team.example".to_owned()),
            port: 9191,
            ..CandelaConfig::default()
        };

        assert_eq!(
            team_proxy_base(&config).as_deref(),
            Some("http://127.0.0.1:9191"),
            "the proxy injects IAP; the remote address is not the app's business"
        );
    }

    #[test]
    fn a_solo_config_has_no_team_base() {
        assert_eq!(team_proxy_base(&CandelaConfig::default()), None);

        let empty_remote = CandelaConfig {
            remote: Some("   ".to_owned()),
            ..CandelaConfig::default()
        };
        assert_eq!(team_proxy_base(&empty_remote), None);
    }

    #[test]
    fn a_broken_file_keeps_its_path_and_counts_as_existing() {
        let dir = std::env::temp_dir().join("candela-store-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("broken.yaml");
        std::fs::write(&file, "- not\n- a map\n").unwrap();

        let paths = Paths::new(
            [("HOME".to_owned(), dir.display().to_string())],
            Platform::Linux,
        );
        let store = ConfigStore::with_explicit_path(paths, &file);
        let loaded = failed_config(&store);

        assert_eq!(loaded.path, file);
        assert_eq!(loaded.source, ConfigSource::File);
        assert!(loaded.exists(), "a broken file is still a file to edit");
    }

    #[test]
    fn team_client_is_reused_for_same_base_and_replaced_on_change() {
        let mut store = DashboardStore::seeded(team_snapshot(1, 0.1, 0));
        assert!(store.team_client.is_none());

        let first = store.team_client_for("http://127.0.0.1:8181");
        assert_eq!(first.base_url(), "http://127.0.0.1:8181");

        let second = store.team_client_for("http://127.0.0.1:8181/");
        assert_eq!(second.base_url(), "http://127.0.0.1:8181");
        assert_eq!(
            store.team_client.as_ref().map(|c| c.base_url()),
            Some("http://127.0.0.1:8181")
        );

        let third = store.team_client_for("http://127.0.0.1:9191");
        assert_eq!(third.base_url(), "http://127.0.0.1:9191");
        assert_eq!(
            store.team_client.as_ref().map(|c| c.base_url()),
            Some("http://127.0.0.1:9191")
        );
    }

    fn solo_snapshot(
        at: jiff::Timestamp,
        spans: Vec<(&str, &str, f64)>,
    ) -> crate::domain::dashboard::TelemetrySnapshot {
        use crate::domain::usage::{SpanRecord, SpanStatus, TimeRange};

        let spans: Vec<SpanRecord> = spans
            .into_iter()
            .enumerate()
            .map(|(i, (id, model, cost))| SpanRecord {
                span_id: format!("s{i}-{id}"),
                trace_id: format!("t{i}"),
                model: model.to_owned(),
                provider: "anthropic".to_owned(),
                input_tokens: 100,
                output_tokens: 50,
                total_tokens: 150,
                cost_usd: cost,
                duration_ms: 120.0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                status: SpanStatus::Ok,
                timestamp: at,
                name: "chat".to_owned(),
                input_content: None,
                output_content: None,
            })
            .collect();

        crate::services::local_api::snapshot_from_spans(spans, TimeRange::Last7d, at, false)
    }

    #[test]
    fn derived_cache_hits_and_invalidates_across_model_and_snapshot_changes() {
        use jiff::{SignedDuration, Timestamp};

        let fetched_at = Timestamp::now();
        let initial = solo_snapshot(
            fetched_at,
            vec![("a", "claude-opus-4", 0.25), ("b", "gemini-2.5-pro", 0.10)],
        );
        let mut store = DashboardStore::with_api(
            crate::services::local_api::LocalApi::with_base_url("http://127.0.0.1:1"),
            crate::services::config::LoadedConfig::missing("/nonexistent/config.yaml"),
        );
        store.dashboard.succeed(initial, fetched_at);

        assert!(store.derived_cache.borrow().summaries.is_empty());
        assert!(store.derived_cache.borrow().models.is_empty());

        let first = store.filtered_summary().expect("snapshot present");
        assert_eq!(first.total_calls, 2);
        assert_eq!(store.derived_cache.borrow().summaries.len(), 1);

        let second = store.filtered_summary().expect("snapshot present");
        assert_eq!(first, second);
        assert_eq!(store.derived_cache.borrow().summaries.len(), 1);

        let models_first = store.today_models();
        assert_eq!(models_first.len(), 2);
        assert_eq!(store.derived_cache.borrow().models.len(), 1);

        let models_second = store.today_models();
        assert_eq!(models_first, models_second);
        assert_eq!(store.derived_cache.borrow().models.len(), 1);

        store.selected_model = Some("gemini-2.5-pro".to_owned());
        let filtered = store.filtered_summary().expect("snapshot present");
        assert_eq!(filtered.total_calls, 1);
        assert!((filtered.total_cost_usd - 0.10).abs() < 1e-9);
        assert_eq!(store.derived_cache.borrow().summaries.len(), 2);

        store.selected_model = None;
        let unfiltered = store.filtered_summary().expect("snapshot present");
        assert_eq!(unfiltered, first);
        assert_eq!(store.derived_cache.borrow().summaries.len(), 2);

        let later = fetched_at + SignedDuration::from_secs(60);
        let next = solo_snapshot(later, vec![("c", "claude-opus-4", 0.50)]);
        store.dashboard.succeed(next, later);

        let updated = store.filtered_summary().expect("snapshot present");
        assert_eq!(updated.total_calls, 1);
        assert!((updated.total_cost_usd - 0.50).abs() < 1e-9);
        assert_eq!(store.derived_cache.borrow().summaries.len(), 1);
        assert!(store.derived_cache.borrow().models.is_empty());
    }
}
