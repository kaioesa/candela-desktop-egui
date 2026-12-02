//! Process state: what is running, what it says, and the buttons that change it.
//!
//! Starting and stopping happen off the UI thread; health probes do too. A row
//! only changes state after the observation that justifies it, so the card can
//! never claim RUNNING for a process that already exited.

use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::*;

use crate::domain::process::{ManagedProcess, ProcessState, RuntimeKind, for_config};
use crate::services::paths::Paths;
use crate::services::process::{self, Spawned};

const POLL_INTERVAL: Duration = Duration::from_secs(3);
const STEADY_POLL_INTERVAL: Duration = Duration::from_secs(15);
const HIDDEN_POLL_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) fn probe_interval(visible: bool, any_starting: bool) -> Duration {
    if any_starting {
        POLL_INTERVAL
    } else if visible {
        STEADY_POLL_INTERVAL
    } else {
        HIDDEN_POLL_INTERVAL
    }
}

struct Row {
    process: ManagedProcess,
    spawned: Option<Spawned>,
}

pub struct ProcessStore {
    paths: Paths,
    rows: Vec<Row>,
    /// From the config: start the proxy at launch when it is installed and down.
    auto_start_proxy: bool,
    /// Given to the proxy as `CANDELA_CONFIG`, so it reads the file the app reads.
    config_path: Option<std::path::PathBuf>,
    expanded_log: Option<RuntimeKind>,
    polling: bool,
    visible: bool,
    last_probe: Option<std::time::Instant>,
}

impl ProcessStore {
    pub fn new(providers: Vec<String>, proxy_port: u16, lm_studio_port: u16) -> Self {
        let rows = for_config(&providers, proxy_port, lm_studio_port)
            .into_iter()
            .map(|process| Row {
                process,
                spawned: None,
            })
            .collect();

        Self {
            paths: Paths::from_env(),
            rows,
            auto_start_proxy: false,
            config_path: None,
            expanded_log: None,
            polling: false,
            visible: true,
            last_probe: None,
        }
    }

    pub fn set_auto_start_proxy(&mut self, enabled: bool) {
        self.auto_start_proxy = enabled;
    }

    /// Points the proxy this store starts at the config the app is reading.
    pub fn set_config_path(&mut self, path: impl Into<std::path::PathBuf>) {
        let path = path.into();
        self.config_path = (!path.as_os_str().is_empty()).then_some(path);
    }

    /// Re-reads the parts of the config that decide which rows exist and on
    /// which port, after Settings writes them.
    ///
    /// A row this app is running keeps the port it was started with: changing
    /// the number under a live process would describe something that is not
    /// happening. The next start uses the new value.
    pub fn configure(
        &mut self,
        providers: Vec<String>,
        proxy_port: u16,
        lm_studio_port: u16,
        auto_start_proxy: bool,
    ) {
        self.auto_start_proxy = auto_start_proxy;

        let wanted = for_config(&providers, proxy_port, lm_studio_port);
        let kinds: std::collections::HashSet<RuntimeKind> =
            wanted.iter().map(|process| process.kind).collect();

        // A provider removed from the config loses its row unless this app is
        // running it: dropping the handle would leave a process nothing can stop.
        self.rows
            .retain(|row| row.spawned.is_some() || kinds.contains(&row.process.kind));

        for wanted in wanted {
            match self
                .rows
                .iter_mut()
                .find(|row| row.process.kind == wanted.kind)
            {
                Some(row) if row.spawned.is_none() => {
                    row.process.port = wanted.port;
                }
                Some(_) => {}
                None => self.rows.push(Row {
                    process: wanted,
                    spawned: None,
                }),
            }
        }
    }

    /// A store already reporting a state, for tests and screenshots.
    pub fn seeded(rows: Vec<ManagedProcess>) -> Self {
        Self {
            paths: Paths::from_env(),
            rows: rows
                .into_iter()
                .map(|process| Row {
                    process,
                    spawned: None,
                })
                .collect(),
            auto_start_proxy: false,
            config_path: None,
            expanded_log: None,
            polling: false,
            visible: true,
            last_probe: None,
        }
    }

    pub fn rows(&self) -> Vec<&ManagedProcess> {
        self.rows.iter().map(|row| &row.process).collect()
    }

    pub fn row(&self, kind: RuntimeKind) -> Option<&ManagedProcess> {
        self.rows
            .iter()
            .find(|row| row.process.kind == kind)
            .map(|row| &row.process)
    }

    /// True when this app started the process and can therefore stop it.
    ///
    /// A runtime someone else started is detected and reported, never killed: the
    /// app did not create it and does not know what else depends on it.
    pub fn owns(&self, kind: RuntimeKind) -> bool {
        self.rows
            .iter()
            .any(|row| row.process.kind == kind && row.spawned.is_some())
    }

    pub fn expanded_log(&self) -> Option<RuntimeKind> {
        self.expanded_log
    }

    pub fn toggle_log(&mut self, kind: RuntimeKind, cx: &mut Context<Self>) {
        self.expanded_log = if self.expanded_log == Some(kind) {
            None
        } else {
            Some(kind)
        };
        cx.notify();
    }

    pub fn detect(&mut self, cx: &mut Context<Self>) {
        let probes: Vec<(RuntimeKind, u16)> = self
            .rows
            .iter()
            .filter(|row| row.spawned.is_none())
            .map(|row| (row.process.kind, row.process.port))
            .collect();

        let paths = self.paths.clone();
        let task = cx.background_executor().spawn(async move {
            probes
                .into_iter()
                .map(|(kind, port)| {
                    let healthy = process::is_healthy(&kind.health_url(port));
                    let installed = process::is_installed(kind, &paths);
                    (kind, healthy, installed)
                })
                .collect::<Vec<_>>()
        });

        cx.spawn(async move |this, cx| {
            let results = task.await;
            this.update(cx, |this, cx| {
                for (kind, healthy, installed) in results {
                    let Some(row) = this.rows.iter_mut().find(|row| row.process.kind == kind)
                    else {
                        continue;
                    };

                    row.process.state = if healthy {
                        ProcessState::Running
                    } else if installed {
                        ProcessState::Stopped
                    } else {
                        ProcessState::NotInstalled
                    };
                    // A detected process was started by someone else: it has no
                    // uptime and no pid we own.
                    row.process.pid = None;
                    row.process.started_at = None;
                }

                // The auto-start runs on the observation, not at launch, so a
                // running proxy is never doubled.
                if this.auto_start_proxy {
                    let proxy = this
                        .rows
                        .iter()
                        .find(|row| row.process.kind == RuntimeKind::Proxy)
                        .map(|row| {
                            (
                                row.process.state,
                                process::is_installed(RuntimeKind::Proxy, &this.paths),
                            )
                        });

                    if let Some((state, installed)) = proxy
                        && crate::domain::process::should_auto_start_proxy(true, state, installed)
                    {
                        this.start(RuntimeKind::Proxy, cx);
                    }
                }

                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn update_visibility(&mut self, visible: bool) -> bool {
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        if visible {
            self.last_probe = None;
        }
        visible
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.update_visibility(visible) {
            self.tick(cx);
        }
    }

    pub fn tick(&mut self, cx: &mut Context<Self>) {
        if self.polling {
            return;
        }
        self.polling = true;

        // `try_wait` is non-blocking, so an exit is noticed here rather than in
        // the background task that cannot borrow the child.
        let mut exited: Vec<RuntimeKind> = Vec::new();
        let mut probes: Vec<(RuntimeKind, u16)> = Vec::new();

        for row in &mut self.rows {
            if let Some(spawned) = &mut row.spawned
                && matches!(spawned.child.try_wait(), Ok(Some(_)))
            {
                for line in spawned.drain_log() {
                    row.process.push_log(line);
                }
                exited.push(row.process.kind);
                continue;
            }

            if row.spawned.is_some() || row.process.state == ProcessState::Running {
                probes.push((row.process.kind, row.process.port));
            }
        }

        let changed = !exited.is_empty();
        for kind in exited {
            if let Some(row) = self.rows.iter_mut().find(|row| row.process.kind == kind) {
                row.spawned = None;
                row.process.state = ProcessState::Stopped;
                row.process.pid = None;
                row.process.started_at = None;
                row.process
                    .push_log("process exited on its own; see the log above");
            }
        }

        let any_starting = self
            .rows
            .iter()
            .any(|row| row.process.state == ProcessState::Starting);
        let interval = probe_interval(self.visible, any_starting);
        let probe_due = self.last_probe.is_none_or(|t| t.elapsed() >= interval);

        if probes.is_empty() || !probe_due {
            self.polling = false;
            if changed {
                cx.notify();
            }
            return;
        }

        if changed {
            cx.notify();
        }
        self.last_probe = Some(std::time::Instant::now());

        let task = cx.background_executor().spawn(async move {
            probes
                .into_iter()
                .map(|(kind, port)| (kind, process::is_healthy(&kind.health_url(port))))
                .collect::<Vec<_>>()
        });

        cx.spawn(async move |this, cx| {
            let results: HashMap<RuntimeKind, bool> = task.await.into_iter().collect();
            this.update(cx, |this, cx| {
                this.polling = false;
                let mut changed = false;
                for row in &mut this.rows {
                    if let Some(healthy) = results.get(&row.process.kind) {
                        let next_state = if *healthy {
                            ProcessState::Running
                        } else if row.spawned.is_some() {
                            // We own it and it is not answering yet: still coming up.
                            ProcessState::Starting
                        } else {
                            ProcessState::Stopped
                        };
                        if row.process.state != next_state {
                            row.process.state = next_state;
                            changed = true;
                        }
                    }
                }
                if changed {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn start(&mut self, kind: RuntimeKind, cx: &mut Context<Self>) {
        let Some(row) = self.rows.iter_mut().find(|row| row.process.kind == kind) else {
            return;
        };
        if row.spawned.is_some() || row.process.state == ProcessState::Running {
            return;
        }

        row.process.state = ProcessState::Starting;
        row.process.error = None;
        let port = row.process.port;
        cx.notify();

        let paths = self.paths.clone();
        let config_path = self.config_path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { process::spawn(kind, port, &paths, config_path.as_deref()) });

        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                let Some(row) = this.rows.iter_mut().find(|row| row.process.kind == kind) else {
                    return;
                };

                match outcome {
                    Ok(spawned) => {
                        row.process.state = ProcessState::Running;
                        row.process.pid = spawned.pid();
                        row.process.started_at = Some(jiff::Timestamp::now());
                        row.process
                            .push_log(format!("started {} on port {port}", kind.display_name()));
                        row.spawned = Some(spawned);
                    }
                    Err(error) => {
                        row.process.state = match error {
                            process::SpawnError::NotFound(_) => ProcessState::NotInstalled,
                            _ => ProcessState::Error,
                        };
                        row.process.error = Some(error.to_string());
                        row.process.push_log(error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn stop(&mut self, kind: RuntimeKind, cx: &mut Context<Self>) {
        let Some(row) = self.rows.iter_mut().find(|row| row.process.kind == kind) else {
            return;
        };
        let Some(mut spawned) = row.spawned.take() else {
            row.process.state = ProcessState::Stopped;
            cx.notify();
            return;
        };

        row.process.state = ProcessState::Stopping;
        cx.notify();

        cx.spawn(async move |this, cx| {
            // SIGTERM, then SIGKILL after a grace period. Blocking for up to 3s,
            // which is why it is not on the UI thread.
            let outcome = cx
                .background_executor()
                .spawn(async move { process::stop(&mut spawned) })
                .await;

            this.update(cx, |this, cx| {
                if let Some(row) = this.rows.iter_mut().find(|row| row.process.kind == kind) {
                    match outcome {
                        Ok(()) => {
                            row.process.state = ProcessState::Stopped;
                            row.process.pid = None;
                            row.process.started_at = None;
                            row.process
                                .push_log(format!("stopped {}", kind.display_name()));
                        }
                        Err(error) => {
                            row.process.state = ProcessState::Error;
                            row.process.error = Some(error.clone());
                            row.process.push_log(format!("stop failed: {error}"));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Starts every stopped runtime, the way the tray's Start All does.
    ///
    /// Selection is pure (`start_all_targets`), so the rule is tested without
    /// spawning anything; this only dispatches.
    pub fn start_all(&mut self, cx: &mut Context<Self>) {
        for kind in crate::domain::process::start_all_targets(&self.rows()) {
            self.start(kind, cx);
        }
    }

    /// Stops every running, starting, or errored runtime this app may stop.
    pub fn stop_all(&mut self, cx: &mut Context<Self>) {
        for kind in crate::domain::process::stop_all_targets(&self.rows()) {
            self.stop(kind, cx);
        }
    }

    pub fn restart(&mut self, kind: RuntimeKind, cx: &mut Context<Self>) {
        self.stop(kind, cx);
        // The stop completes off-thread; the caller can press Start, which the
        // store accepts once the row is back to STOPPED.
    }

    /// Polls until the store is dropped.
    pub fn start_polling(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;

                let alive = this
                    .update(cx, |this, cx| {
                        this.tick(cx);
                        true
                    })
                    .is_ok();

                if !alive {
                    break;
                }
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    // Explicit imports: this module globs `gpui_kit::*`, so `use super::*` would
    // shadow the builtin `#[test]` attribute.
    use std::time::{Duration, Instant};

    use super::{ProcessStore, probe_interval};
    use crate::domain::process::{ManagedProcess, ProcessState, RuntimeKind};

    fn row(kind: RuntimeKind, state: ProcessState) -> ManagedProcess {
        ManagedProcess {
            state,
            ..ManagedProcess::new(kind, kind.default_port())
        }
    }

    #[test]
    fn configured_runtimes_become_rows_with_their_ports() {
        let store = ProcessStore::new(vec!["ollama".to_owned()], 8181, 4321);

        assert_eq!(store.rows().len(), 2);
        assert_eq!(store.row(RuntimeKind::Ollama).unwrap().port, 11434);
        assert_eq!(store.row(RuntimeKind::Proxy).unwrap().port, 8181);
    }

    #[test]
    fn a_seeded_store_reports_the_state_it_was_given() {
        let store = ProcessStore::seeded(vec![
            row(RuntimeKind::Ollama, ProcessState::Running),
            row(RuntimeKind::Proxy, ProcessState::Stopped),
        ]);

        assert_eq!(
            store.row(RuntimeKind::Ollama).unwrap().state,
            ProcessState::Running
        );
        assert_eq!(
            store.row(RuntimeKind::Proxy).unwrap().state,
            ProcessState::Stopped
        );
        assert_eq!(store.expanded_log(), None);
    }

    #[test]
    fn configuring_again_retargets_ports_and_adds_the_new_providers() {
        let mut store = ProcessStore::new(Vec::new(), 8181, 1234);
        store.configure(vec!["ollama".to_owned()], 9191, 4321, true);

        assert_eq!(store.row(RuntimeKind::Proxy).unwrap().port, 9191);
        assert_eq!(store.row(RuntimeKind::Ollama).unwrap().port, 11434);
        assert_eq!(
            store.row(RuntimeKind::Ollama).unwrap().state,
            ProcessState::Detecting
        );

        store.configure(Vec::new(), 8181, 1234, false);
        assert!(store.row(RuntimeKind::Ollama).is_none());
        assert!(store.row(RuntimeKind::Proxy).is_some());
    }

    #[test]
    fn probe_interval_adapts_to_visibility_and_startup() {
        assert_eq!(probe_interval(true, true), Duration::from_secs(3));
        assert_eq!(probe_interval(false, true), Duration::from_secs(3));
        assert_eq!(probe_interval(true, false), Duration::from_secs(15));
        assert_eq!(probe_interval(false, false), Duration::from_secs(30));
    }

    #[test]
    fn visibility_tracking_resets_last_probe_when_shown() {
        let mut store = ProcessStore::new(Vec::new(), 8181, 1234);
        assert!(store.visible);

        store.last_probe = Some(Instant::now());
        assert!(!store.update_visibility(true));
        assert!(store.last_probe.is_some());

        assert!(!store.update_visibility(false));
        assert!(!store.visible);
        assert!(store.last_probe.is_some());

        assert!(store.update_visibility(true));
        assert!(store.visible);
        assert!(store.last_probe.is_none());
    }
}
