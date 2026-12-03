//! Shared application state and the actions the pages trigger. GTK is single
//! threaded, so this is plain `Rc`/`RefCell`; anything blocking is handed to the
//! tokio runtime in `runtime.rs`.

use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::api::{ClashApi, ProxiesResponse};
use crate::config::{AppConfig, GroupKind};
use crate::corectl::{self as core, CoreStatus};
use crate::i18n::{t, tf};
use crate::{paths, runtime, subscription, sysproxy, template};

type Listener = Rc<dyn Fn(&Rc<AppState>)>;

/// A controller/listener configuration that was actually accepted by the
/// core. `subscription` is set only after a successful start/reload, so a
/// failed subscription switch can be distinguished from the last good one.
#[derive(Debug, Clone)]
struct CoreEndpoint {
    controller_url: String,
    secret: String,
    mixed_port: u16,
    tun_enabled: bool,
    binary: String,
    subscription: Option<String>,
    /// True after this exact listener config was started or reloaded by us.
    /// For a merely adopted core, mixed_port is only a guess and must not be
    /// published as the desktop proxy.
    listeners_known: bool,
}

impl CoreEndpoint {
    fn from_config(cfg: &AppConfig) -> Self {
        Self {
            controller_url: cfg.core.controller_url(),
            secret: cfg.core.secret.clone(),
            mixed_port: cfg.core.mixed_port,
            tun_enabled: cfg.core.tun_enabled,
            binary: cfg.core.resolve_binary(),
            subscription: None,
            listeners_known: false,
        }
    }

    fn accepted(mut self, subscription: Option<String>) -> Self {
        self.subscription = subscription;
        self.listeners_known = true;
        self
    }

    fn same_controller(&self, other: &Self) -> bool {
        self.controller_url == other.controller_url && self.secret == other.secret
    }

    /// These listeners are bound at process startup. Hot-reloading them can
    /// leave the old controller/page talking to the wrong endpoint, so apply
    /// does a supervised restart instead.
    fn requires_restart(&self, other: &Self) -> bool {
        !self.same_controller(other)
            || self.mixed_port != other.mixed_port
            || self.tun_enabled != other.tun_enabled
            || self.binary != other.binary
    }
}

#[derive(Clone)]
struct ApplyTarget {
    yaml: String,
    endpoint: CoreEndpoint,
    group_members: HashMap<String, Vec<String>>,
    node_names: Vec<String>,
    subscription: Option<String>,
    /// `Some(previous)` means this was a subscription switch and a failed
    /// reload should restore the old selection. `Some(None)` means there is
    /// no previous subscription to return to, so the old core must be stopped.
    rollback: Option<Option<String>>,
}

pub struct AppState {
    pub config: RefCell<AppConfig>,
    pub status: RefCell<CoreStatus>,
    pub core_version: RefCell<Option<String>>,
    /// Why the last generated config was not accepted, while the old core
    /// keeps serving the configuration it actually loaded.
    pub apply_error: RefCell<Option<String>>,
    listeners: RefCell<Vec<Listener>>,
    toaster: RefCell<Option<adw::ToastOverlay>>,
    /// Set while a page rebuilds itself, so widget signals do not write back.
    refreshing: Cell<bool>,
    /// Incremented whenever the process is stopped or a new start is attempted.
    /// Async startup/reload callbacks carrying an older value are stale.
    lifecycle: Cell<u64>,
    /// Incremented only for an explicit user stop, so a download started with
    /// "update and apply" does not undo that stop when it finishes.
    user_stop_generation: Cell<u64>,
    desired_running: Cell<bool>,
    starting: Cell<bool>,
    /// Subscription carried by the current startup attempt.
    starting_subscription: RefCell<Option<String>>,
    /// An apply arrived while the child was starting; regenerate/reload once
    /// the controller is ready instead of racing the startup probe.
    start_queued: Cell<bool>,
    reload_id: Cell<u64>,
    active_reload: Cell<u64>,
    reload_queued: Cell<bool>,
    probe_id: Cell<u64>,
    failed_probes: Cell<u32>,
    /// Connection and listener settings of the configuration known to have
    /// been accepted by the core. The mutable config may already differ.
    effective: RefCell<Option<CoreEndpoint>>,
    /// Latest fetch generation per subscription. Older responses must not
    /// overwrite a newer URL's metadata or trigger a redundant reload.
    update_generations: RefCell<HashMap<String, u64>>,
    /// Subscription to restore if the latest queued apply cannot be loaded.
    pending_rollback: RefCell<Option<Option<String>>>,
    /// The port this app most recently published to the desktop.
    published_port: Cell<Option<u16>>,
    /// Offline latency results by node name, from the temporary test core. The
    /// live page reads the controller instead; this is only used with the core
    /// stopped.
    pub delays: RefCell<HashMap<String, u32>>,
    /// The group a temporary test core is measuring right now, if any.
    pub testing: RefCell<Option<String>>,
    test_serial: Cell<u64>,
    active_test_id: Cell<u64>,
}

impl AppState {
    pub fn new() -> Rc<Self> {
        let config = AppConfig::load();
        crate::i18n::apply_setting(&config.language);
        Rc::new(Self {
            config: RefCell::new(config),
            status: RefCell::new(CoreStatus::Stopped),
            core_version: RefCell::new(None),
            apply_error: RefCell::new(None),
            listeners: RefCell::new(Vec::new()),
            toaster: RefCell::new(None),
            refreshing: Cell::new(false),
            lifecycle: Cell::new(0),
            user_stop_generation: Cell::new(0),
            desired_running: Cell::new(false),
            starting: Cell::new(false),
            starting_subscription: RefCell::new(None),
            start_queued: Cell::new(false),
            reload_id: Cell::new(0),
            active_reload: Cell::new(0),
            reload_queued: Cell::new(false),
            probe_id: Cell::new(0),
            failed_probes: Cell::new(0),
            effective: RefCell::new(None),
            update_generations: RefCell::new(HashMap::new()),
            pending_rollback: RefCell::new(None),
            published_port: Cell::new(None),
            delays: RefCell::new(HashMap::new()),
            testing: RefCell::new(None),
            test_serial: Cell::new(0),
            active_test_id: Cell::new(0),
        })
    }

    pub fn attach_toaster(&self, overlay: &adw::ToastOverlay) {
        *self.toaster.borrow_mut() = Some(overlay.clone());
    }

    pub fn toast(&self, message: &str) {
        if let Some(overlay) = self.toaster.borrow().as_ref() {
            overlay.add_toast(adw::Toast::builder().title(message).timeout(4).build());
        } else {
            eprintln!("mihomo-manifold: {message}");
        }
    }

    /// Pages call this to rebuild themselves whenever the config or core changes.
    pub fn subscribe(self: &Rc<Self>, listener: impl Fn(&Rc<AppState>) + 'static) {
        self.listeners.borrow_mut().push(Rc::new(listener));
    }

    pub fn notify(self: &Rc<Self>) {
        let listeners = self.listeners.borrow().clone();
        let was_refreshing = self.refreshing.replace(true);
        for listener in listeners {
            listener(self);
        }
        self.refreshing.set(was_refreshing);
    }

    /// True while widgets are being repopulated programmatically.
    pub fn is_refreshing(&self) -> bool {
        self.refreshing.get()
    }

    pub fn save(self: &Rc<Self>) {
        if let Err(err) = self.config.borrow().save() {
            self.toast(&tf("Could not save settings: {}", &[&err]));
        }
    }

    /// Persist and tell every page to redraw.
    pub fn commit(self: &Rc<Self>) {
        self.save();
        self.notify();
    }

    pub fn api(&self) -> Option<ClashApi> {
        // Pages must keep talking to the controller of the running process,
        // not to a port/secret the user only typed in Settings and has not
        // successfully applied yet.
        let endpoint = self
            .effective
            .borrow()
            .clone()
            .unwrap_or_else(|| CoreEndpoint::from_config(&self.config.borrow()));
        ClashApi::new(&endpoint.controller_url, &endpoint.secret).ok()
    }

    pub fn is_running(&self) -> bool {
        matches!(
            *self.status.borrow(),
            CoreStatus::Running | CoreStatus::Adopted
        )
    }

    /// Running or still starting. User actions such as stop, subscription
    /// switch and tray toggle must behave differently from a stopped core.
    pub fn is_active(&self) -> bool {
        matches!(
            *self.status.borrow(),
            CoreStatus::Starting | CoreStatus::Running | CoreStatus::Adopted
        )
    }

    pub fn effective_mixed_port(&self) -> u16 {
        self.effective
            .borrow()
            .as_ref()
            .map(|endpoint| endpoint.mixed_port)
            .unwrap_or_else(|| self.config.borrow().core.mixed_port)
    }

    pub fn effective_tun_enabled(&self) -> Option<bool> {
        self.effective
            .borrow()
            .as_ref()
            .map(|endpoint| endpoint.tun_enabled)
    }

    pub fn system_proxy_published(&self) -> bool {
        self.published_port.get().is_some()
    }

    pub fn invalidate_update_generation(&self, id: &str) {
        // Keep the tombstone instead of removing the entry: removing and
        // restarting at 1 could make a late response from the deleted
        // subscription look current if the same id were ever reused.
        let mut generations = self.update_generations.borrow_mut();
        let generation = generations.entry(id.to_string()).or_insert(0);
        *generation = generation.wrapping_add(1);
    }
}

// ---------------------------------------------------------------- actions

/// Nodes for the active subscription, read from the cached profile.
pub fn active_proxies(state: &Rc<AppState>) -> Result<Vec<serde_yaml::Value>, String> {
    let cfg = state.config.borrow();
    let Some(sub) = cfg.active() else {
        return Err(t("Add a subscription first.").to_string());
    };
    match subscription::load_cached(sub) {
        Some(proxies) if !proxies.is_empty() => Ok(proxies),
        _ => Err(tf(
            "No downloaded profile for \"{}\" yet — update it first.",
            &[&sub.name],
        )),
    }
}

pub fn render_config(state: &Rc<AppState>) -> Result<String, String> {
    let proxies = active_proxies(state)?;
    let cfg = state.config.borrow();
    template::generate(&cfg, &proxies).map_err(|e| e.to_string())
}

fn apply_target(
    state: &Rc<AppState>,
    rollback: Option<Option<String>>,
) -> Result<ApplyTarget, String> {
    let proxies = active_proxies(state)?;
    let node_names = template::proxy_names(&proxies);
    if node_names.is_empty() {
        return Err(t("The active subscription contains no named proxies.").to_string());
    }
    let mut seen = HashSet::new();
    if let Some(name) = node_names.iter().find(|name| !seen.insert(name.as_str())) {
        return Err(tf(
            "The active subscription contains a duplicate node name: {}",
            &[name],
        ));
    }
    let cfg = state.config.borrow().clone();
    let yaml = template::generate(&cfg, &proxies).map_err(|e| e.to_string())?;
    let group_members = template::group_views(&cfg, &proxies)
        .into_iter()
        .map(|group| (group.name, group.members))
        .collect();
    let subscription = cfg.active().map(|sub| sub.id.clone());
    Ok(ApplyTarget {
        endpoint: CoreEndpoint::from_config(&cfg),
        yaml,
        group_members,
        node_names,
        subscription,
        rollback,
    })
}

/// Check the controller's actual proxy tree. Group membership catches a
/// same-named subscription whose nodes did not replace the previous ones.
fn target_is_active(target: &ApplyTarget, response: &ProxiesResponse) -> bool {
    let mut any_node = false;
    for name in &target.node_names {
        if response.proxies.contains_key(name) {
            any_node = true;
            break;
        }
    }
    if !any_node {
        return false;
    }

    for (group, expected_members) in &target.group_members {
        let Some(actual) = response.proxies.get(group) else {
            return false;
        };
        let all_expected_nodes_exist = expected_members
            .iter()
            .filter(|member| target.node_names.contains(member))
            .all(|member| response.proxies.contains_key(member));
        if all_expected_nodes_exist {
            // The core may reorder members; compare as a set. Special groups
            // such as DIRECT and other policy groups are not nodes.
            for member in expected_members {
                if target.node_names.contains(member) && !actual.all.contains(member) {
                    return false;
                }
            }
        }
    }
    true
}

fn reset_effective(state: &Rc<AppState>) {
    *state.effective.borrow_mut() = None;
    *state.apply_error.borrow_mut() = None;
}

fn clear_published_proxy(state: &Rc<AppState>) {
    // Only undo a proxy this app actually published. Merely matching the
    // configured host/port is not enough: the user may have set it manually.
    if let Some(port) = state.published_port.replace(None) {
        if sysproxy::points_at("127.0.0.1", port) {
            sysproxy::clear();
        } else {
            // The user already moved the desktop proxy elsewhere. Forget our
            // claim so exit cannot clear a later manual setting that happens
            // to reuse this port.
            sysproxy::forget_ours(port);
        }
    }
}

/// Point the desktop at the port of the configuration known to be running.
/// Never follow a half-applied port change: that would route traffic to a
/// listener which may no longer exist.
pub fn sync_system_proxy(state: &Rc<AppState>) {
    let current = state.config.borrow().clone();
    let effective = state.effective.borrow().clone();
    let running = state.is_running() && effective.is_some();
    let wanted = current.core.set_system_proxy
        && running
        && effective
            .as_ref()
            .is_some_and(|endpoint| endpoint.listeners_known && !endpoint.tun_enabled);

    if wanted {
        let endpoint = effective.expect("checked above");
        let port = endpoint.mixed_port;
        if sysproxy::set("127.0.0.1", port) {
            state.published_port.set(Some(port));
        } else {
            state.toast(t(
                "This desktop has no proxy settings to write (gsettings schema missing).",
            ));
        }
    } else {
        clear_published_proxy(state);
    }
}

fn set_stopped(state: &Rc<AppState>, error: Option<String>) {
    state.lifecycle.set(state.lifecycle.get().wrapping_add(1));
    state.probe_id.set(state.probe_id.get().wrapping_add(1));
    state.desired_running.set(false);
    state.starting.set(false);
    *state.starting_subscription.borrow_mut() = None;
    state.start_queued.set(false);
    state.reload_queued.set(false);
    state.active_reload.set(0);
    *state.pending_rollback.borrow_mut() = None;
    *state.status.borrow_mut() = match error {
        Some(err) => CoreStatus::Failed(err),
        None => CoreStatus::Stopped,
    };
    *state.core_version.borrow_mut() = None;
    // Clear the published port while the old endpoint is still known.
    sync_system_proxy(state);
    reset_effective(state);
    state.notify();
}

/// User requested stop. A start/reload callback from an older generation can
/// no longer resurrect the status or kill a replacement process.
pub fn stop(state: &Rc<AppState>) {
    let was_starting = state.starting.get();
    state
        .user_stop_generation
        .set(state.user_stop_generation.get().wrapping_add(1));
    state.lifecycle.set(state.lifecycle.get().wrapping_add(1));
    state.probe_id.set(state.probe_id.get().wrapping_add(1));
    state.desired_running.set(false);
    state.starting.set(false);
    *state.starting_subscription.borrow_mut() = None;
    state.start_queued.set(false);
    state.reload_queued.set(false);
    state.active_reload.set(0);
    *state.pending_rollback.borrow_mut() = None;

    let child = core::stop();
    if child {
        *state.status.borrow_mut() = CoreStatus::Stopped;
        *state.core_version.borrow_mut() = None;
        sync_system_proxy(state);
        reset_effective(state);
        state.notify();
        return;
    }

    // No child of ours, but the user asked for the proxy to be off. Match the
    // binary from the last live config when settings were changed meanwhile.
    let binary = state
        .effective
        .borrow()
        .as_ref()
        .map(|endpoint| endpoint.binary.clone())
        .unwrap_or_else(|| state.config.borrow().core.resolve_binary());
    let stopped = core::stop_external(&binary);

    if stopped.is_empty() {
        if was_starting {
            // The startup probe may already have reaped a child that exited
            // before becoming ready. There is no process left to signal and
            // its stale startup callback is invalidated by the generation
            // bump above, so converge immediately instead of waiting for a
            // controller probe (which may be impossible with an edited URL).
            *state.status.borrow_mut() = CoreStatus::Stopped;
            *state.core_version.borrow_mut() = None;
            sync_system_proxy(state);
            reset_effective(state);
            state.notify();
            return;
        }
        // A failed stop must not claim success. If a child was alive but had
        // already exited, the next probe reports the actual state.
        state.toast(t(
            "No core was found to stop. Another program may be holding the port; \
             MihomoManifold can only stop the core it knows about.",
        ));
        refresh_status(state);
        return;
    }

    *state.status.borrow_mut() = CoreStatus::Stopped;
    *state.core_version.borrow_mut() = None;
    sync_system_proxy(state);
    reset_effective(state);
    state.notify();
    state.toast(&tf(
        "Stopped a core this app did not start ({}).",
        &[&stopped
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")],
    ));
}

fn finish_start(state: &Rc<AppState>, generation: u64, target: ApplyTarget, version: String) {
    if generation != state.lifecycle.get() || !state.desired_running.get() {
        return;
    }
    state.starting.set(false);
    *state.starting_subscription.borrow_mut() = None;
    *state.status.borrow_mut() = CoreStatus::Running;
    *state.core_version.borrow_mut() = Some(version);
    *state.effective.borrow_mut() = Some(
        target
            .endpoint
            .clone()
            .accepted(target.subscription.clone()),
    );
    *state.apply_error.borrow_mut() = None;
    *state.pending_rollback.borrow_mut() = None;
    sync_system_proxy(state);
    state.toast(t("Core started"));
    state.notify();
    replay_selections(state);
    if state.config.borrow().core.auto_test_on_start {
        auto_test(state);
    }
    if state.start_queued.replace(false) {
        apply(state);
    }
}

fn fail_start(state: &Rc<AppState>, generation: u64, err: String) {
    if generation != state.lifecycle.get() {
        return;
    }
    let tail = core::tail_log(12);
    let queued = state.start_queued.get();
    core::stop();
    if !tail.is_empty() {
        eprintln!("mihomo-manifold: core log tail:\n{tail}");
    }
    set_stopped(state, Some(err.clone()));
    state.toast(&tf("{}. Check the Logs page.", &[&err]));
    if queued {
        // The failed target may have been replaced by a valid subscription
        // while the controller was being probed. Try that latest request.
        apply(state);
    }
}

fn start_target(state: &Rc<AppState>, target: ApplyTarget) {
    let generation = state.lifecycle.get().wrapping_add(1);
    state.lifecycle.set(generation);
    state.probe_id.set(state.probe_id.get().wrapping_add(1));
    state.desired_running.set(true);
    state.starting.set(true);
    state.failed_probes.set(0);
    *state.starting_subscription.borrow_mut() = target.subscription.clone();
    state.start_queued.set(false);
    state.reload_queued.set(false);
    state.active_reload.set(0);
    *state.pending_rollback.borrow_mut() = target.rollback.clone();
    *state.apply_error.borrow_mut() = None;

    // A test core shares cache.db with the real one.
    core::stop_scratch();

    // End the status RefCell borrow before `core::start` and the failure
    // branch potentially borrow status mutably.
    let was_adopted = matches!(&*state.status.borrow(), CoreStatus::Adopted);
    let adopted_binary = if was_adopted {
        state
            .effective
            .borrow()
            .as_ref()
            .map(|endpoint| endpoint.binary.clone())
    } else {
        None
    };

    let cfg_snapshot = state.config.borrow().clone();
    if cfg_snapshot.core.tun_enabled {
        if let Some(warning) = core::tun_readiness(&cfg_snapshot.core.resolve_binary()).warning() {
            state.toast(&warning);
        }
    }

    if let Err(err) = core::start(&cfg_snapshot, &target.yaml, adopted_binary.as_deref()) {
        state.starting.set(false);
        *state.starting_subscription.borrow_mut() = None;
        let child_alive = core::is_child_alive();
        let external_alive = was_adopted
            && adopted_binary
                .as_deref()
                .is_some_and(|binary| !core::external_cores(binary).is_empty());
        if child_alive || external_alive {
            // Preparation failed before the old process was replaced, or an
            // external instance is still alive. Keep its last good endpoint
            // instead of detaching the GUI from a working proxy.
            state.lifecycle.set(generation);
            state.desired_running.set(true);
            *state.status.borrow_mut() = if external_alive && !child_alive {
                CoreStatus::Adopted
            } else {
                CoreStatus::Running
            };
            *state.pending_rollback.borrow_mut() = None;
            *state.apply_error.borrow_mut() = Some(err.to_string());
            state.toast(&format!("{err}"));
            state.notify();
        } else {
            set_stopped(state, Some(err.to_string()));
            state.toast(&format!("{err}"));
        }
        return;
    }

    // The old process has been replaced. Do not leave the desktop pointed at
    // its now-closed port while the new controller is still starting.
    clear_published_proxy(state);
    *state.status.borrow_mut() = CoreStatus::Starting;
    state.notify();

    let api = ClashApi::new(&target.endpoint.controller_url, &target.endpoint.secret).ok();
    let probe_target = target.clone();
    let mixed_port = target.endpoint.mixed_port;
    let state_for_task = state.clone();
    runtime::spawn(
        async move {
            let Some(api) = api else {
                return Err(t("controller unreachable").to_string());
            };
            let pid = core::child_pid();
            let mut last_child_alive = true;
            for _ in 0..80 {
                if let Ok(version) = api.version().await {
                    // /version can answer before proxy groups are registered.
                    // Verify the actual proxy tree and the data listener; some
                    // providers contain unsupported entries which mihomo may
                    // legitimately omit from its API.
                    if let Ok(response) = api.proxies().await {
                        if target_is_active(&probe_target, &response)
                            && listener_ready(mixed_port).await
                        {
                            return Ok(version);
                        }
                    }
                }
                if !pid.is_some_and(core::is_child_pid_alive) {
                    last_child_alive = false;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            if !last_child_alive {
                Err(t("the core exited during startup; check the Logs page").to_string())
            } else {
                Err(t("the core did not load the generated config in time").to_string())
            }
        },
        move |result| match result {
            Ok(version) => finish_start(&state_for_task, generation, target, version),
            Err(err) => fail_start(&state_for_task, generation, err),
        },
    );
}

fn restore_after_failed_apply(state: &Rc<AppState>) {
    // A newer selection/request has superseded this failed target. The latest
    // queued apply recomputes its own rollback against the live endpoint.
    if state.reload_queued.get() || state.start_queued.get() {
        return;
    }
    let rollback = state.pending_rollback.borrow_mut().take();
    let Some(previous) = rollback else { return };
    let current = state.config.borrow().active().map(|sub| sub.id.clone());
    if current == previous {
        return;
    }
    let previous_exists = previous
        .as_ref()
        .is_some_and(|id| state.config.borrow().subscription(id).is_some());
    match previous {
        Some(id) if previous_exists => {
            state.config.borrow_mut().active_subscription = Some(id);
            state.save();
            state.toast(t(
                "Subscription switch failed; kept the previous subscription.",
            ));
            state.notify();
        }
        _ => {
            // The previous profile was deleted or no longer exists. Leaving
            // its nodes served after removal would be worse than stopping.
            state.toast(t("No usable subscription remains; stopping the core."));
            stop(state);
        }
    }
}

fn finish_reload(
    state: &Rc<AppState>,
    generation: u64,
    id: u64,
    target: ApplyTarget,
    result: Result<(), String>,
) {
    if generation != state.lifecycle.get() || !state.desired_running.get() {
        return;
    }
    if id != state.active_reload.get() {
        return;
    }
    state.active_reload.set(0);

    match result {
        Ok(()) => {
            *state.effective.borrow_mut() = Some(
                target
                    .endpoint
                    .clone()
                    .accepted(target.subscription.clone()),
            );
            *state.apply_error.borrow_mut() = None;
            *state.pending_rollback.borrow_mut() = None;
            state.toast(t("Configuration reloaded"));
            state.notify();
            if state.config.borrow().core.auto_test_on_apply {
                auto_test(state);
            }
        }
        Err(err) => {
            let message = tf("Reload failed: {}", &[&err]);
            *state.apply_error.borrow_mut() = Some(message.clone());
            state.toast(&message);
            restore_after_failed_apply(state);
            // The old process and its old listener are usually still alive.
            // Probe through the last good endpoint, never the rejected one.
            // A rollback may have stopped the core; do not immediately adopt
            // a process in its shutdown window after an explicit stop.
            if state.desired_running.get() {
                state.probe_id.set(state.probe_id.get().wrapping_add(1));
                probe_status(state, false);
            }
        }
    }
    // Reload failure leaves the process Running, and polling may not emit a
    // status change. Redraw the explicit apply-error subtitle either way.
    state.notify();

    sync_system_proxy(state);
    if state.reload_queued.replace(false) {
        apply(state);
    }
}

fn reload_target(state: &Rc<AppState>, target: ApplyTarget) {
    let generation = state.lifecycle.get();
    let id = state.reload_id.get().wrapping_add(1);
    state.reload_id.set(id);
    state.active_reload.set(id);
    *state.pending_rollback.borrow_mut() = target.rollback.clone();
    *state.apply_error.borrow_mut() = None;

    if let Err(err) = paths::write_private(&paths::generated_config(), &target.yaml) {
        state.active_reload.set(0);
        let message = tf("Could not write the config: {}", &[&err]);
        *state.apply_error.borrow_mut() = Some(message.clone());
        state.toast(&message);
        restore_after_failed_apply(state);
        if state.desired_running.get() && state.reload_queued.replace(false) {
            apply(state);
        }
        return;
    }

    let api = state.api();
    let path = paths::generated_config().to_string_lossy().into_owned();
    let Some(api) = api else {
        state.active_reload.set(0);
        return;
    };
    let probe_target = target.clone();
    let state_for_task = state.clone();
    runtime::spawn(
        async move {
            api.reload(&path).await.map_err(|e| e.to_string())?;
            // A 200 from the reload endpoint is not enough: a subscription
            // switch can fail while parsing/starting some proxies. Verify
            // the controller's actual groups and node membership.
            for _ in 0..20 {
                if let Ok(response) = api.proxies().await {
                    if target_is_active(&probe_target, &response) {
                        return Ok(());
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(t("reload was accepted but the new nodes did not become active").to_string())
        },
        move |result| finish_reload(&state_for_task, generation, id, target, result),
    );
}

/// Start, restart or hot-reload the generated config. Calls made while a start
/// or reload is in flight are coalesced into one latest-config apply.
pub fn apply(state: &Rc<AppState>) {
    // Coalesce before generating the target. Otherwise an invalid newest
    // selection could roll back the config while an older reload is still in
    // flight, and a successful older reload would then record the wrong
    // subscription as effective.
    if state.starting.get() {
        state.start_queued.set(true);
        return;
    }
    if state.active_reload.get() != 0 {
        state.reload_queued.set(true);
        return;
    }

    let previous_subscription = if state.starting.get() {
        state.starting_subscription.borrow().clone()
    } else if state.is_running() {
        state
            .effective
            .borrow()
            .as_ref()
            .and_then(|endpoint| endpoint.subscription.clone())
    } else {
        None
    };
    let current_subscription = state.config.borrow().active().map(|sub| sub.id.clone());
    let rollback = if (state.is_running()
        || (state.starting.get() && previous_subscription.is_some()))
        && previous_subscription != current_subscription
    {
        Some(previous_subscription)
    } else {
        None
    };
    *state.pending_rollback.borrow_mut() = rollback.clone();
    let switching_subscription = rollback.is_some();
    let target = match apply_target(state, rollback) {
        Ok(target) => target,
        Err(err) => {
            state.toast(&err);
            *state.apply_error.borrow_mut() = Some(err.clone());
            if switching_subscription {
                restore_after_failed_apply(state);
            }
            state.notify();
            return;
        }
    };

    let effective = state.effective.borrow().clone();
    let needs_restart = !state.is_running()
        || effective
            .as_ref()
            .map_or(true, |previous| previous.requires_restart(&target.endpoint));

    if needs_restart {
        start_target(state, target);
        return;
    }

    reload_target(state, target);
}

/// Autostart only when no controller is already serving. Without this probe,
/// opening the app twice (or while a system service owns the port) would spawn
/// a second core whose failure then hides the healthy external one.
pub fn autostart(state: &Rc<AppState>) {
    let Some(api) = state.api() else {
        apply(state);
        return;
    };
    let generation = state.lifecycle.get();
    let state_for_task = state.clone();
    runtime::spawn(async move { api.version().await.ok() }, move |version| {
        if generation != state_for_task.lifecycle.get() {
            return;
        }
        if version.is_some() {
            refresh_status(&state_for_task);
        } else if !state_for_task.is_active() {
            apply(&state_for_task);
        }
    });
}

/// Probe the controller; also picks up a core started outside the GUI.
pub fn refresh_status(state: &Rc<AppState>) {
    probe_status(state, true);
}

fn probe_status(state: &Rc<AppState>, adopt_external: bool) {
    if state.starting.get() || state.active_reload.get() != 0 {
        return;
    }
    // Capture the endpoint for this probe. `state.api()` can change when a
    // settings field is edited while the HTTP request is in flight.
    let endpoint = state
        .effective
        .borrow()
        .clone()
        .unwrap_or_else(|| CoreEndpoint::from_config(&state.config.borrow()));
    let Ok(api) = ClashApi::new(&endpoint.controller_url, &endpoint.secret) else {
        return;
    };
    let child_alive = core::is_child_alive();
    let was_running = state.is_running();
    let generation = state.lifecycle.get();
    let id = state.probe_id.get().wrapping_add(1);
    state.probe_id.set(id);
    let state = state.clone();
    runtime::spawn(async move { api.version().await.ok() }, move |version| {
        if generation != state.lifecycle.get() || id != state.probe_id.get() {
            return;
        }
        // A reload may be in flight; a transient failed version probe must
        // not declare the stopped or wipe the endpoint used by that reload.
        if state.active_reload.get() != 0 {
            return;
        }
        let previous = state.status.borrow().clone();
        if version.is_some() {
            state.failed_probes.set(0);
        } else {
            state
                .failed_probes
                .set(state.failed_probes.get().saturating_add(1));
        }
        let next = match (version.is_some(), child_alive) {
            (true, true) => CoreStatus::Running,
            (true, false) if adopt_external || state.effective.borrow().is_none() => {
                CoreStatus::Adopted
            }
            (true, false) => previous.clone(),
            // A single timeout while the child is alive is not evidence that
            // the proxy stopped. Controller requests can stall on DNS/tests.
            (false, alive)
                if was_running
                    && state.failed_probes.get() < 3
                    && (alive || matches!(&previous, CoreStatus::Adopted)) =>
            {
                previous.clone()
            }
            (false, _) => match &previous {
                CoreStatus::Failed(err) => CoreStatus::Failed(err.clone()),
                // `probe_status` returns early while `starting` is true. If
                // previous is still Starting here, stop() cleared that flag
                // after the child vanished but before the startup callback
                // ran. Converge to Stopped instead of remaining stuck.
                CoreStatus::Starting => CoreStatus::Stopped,
                _ => CoreStatus::Stopped,
            },
        };

        if version.is_none() && !matches!(&next, CoreStatus::Failed(_) | CoreStatus::Starting) {
            // The process disappeared. Publish the stopped status before
            // clearing the proxy: sync would otherwise see Running/effective
            // and immediately republish the dead port.
            if (!child_alive && !matches!(&previous, CoreStatus::Adopted))
                || state.failed_probes.get() >= 3
            {
                state.desired_running.set(false);
                state.starting.set(false);
                *state.status.borrow_mut() = next.clone();
                sync_system_proxy(&state);
                reset_effective(&state);
            }
        } else if version.is_some() && state.effective.borrow().is_none() {
            // Adopted/external core: the controller answered with these
            // settings. Its mixed-port is not exposed by `/version`, so do
            // not republish the desktop proxy until a config is applied and
            // the listener is known to match.
            let mut adopted = endpoint;
            adopted.subscription = state.config.borrow().active().map(|sub| sub.id.clone());
            *state.effective.borrow_mut() = Some(adopted);
        }

        *state.core_version.borrow_mut() = version;
        let changed = next != previous;
        *state.status.borrow_mut() = next;
        if changed {
            state.notify();
        }
    });
}

/// Remember a node choice. When the core is up it is told immediately; when it
/// is stopped the choice is kept for the next start, which is what
/// [`replay_selections`] pushes once the controller answers.
pub fn select_node(state: &Rc<AppState>, group: &str, node: &str) {
    state
        .config
        .borrow_mut()
        .selected
        .insert(group.to_string(), node.to_string());
    state.save();

    if !state.is_running() {
        state.notify();
        state.toast(t("Saved — applied when the core starts."));
        return;
    }

    let Some(api) = state.api() else {
        state.notify();
        return;
    };
    let (group, node) = (group.to_string(), node.to_string());
    let state = state.clone();
    runtime::spawn(
        async move { api.select(&group, &node).await.map_err(|e| e.to_string()) },
        move |result| match result {
            Ok(()) => state.notify(),
            Err(err) => state.toast(&tf("Could not switch node: {}", &[&err])),
        },
    );
}

/// Keep the app's idea of the current node in step with the core, so the Nodes
/// page still shows it after the core is stopped. Written only when it actually
/// changed: this runs on every rebuild of that page.
pub fn note_selection(state: &Rc<AppState>, group: &str, node: &str) {
    let changed = {
        let mut cfg = state.config.borrow_mut();
        if cfg.selected.get(group).map(String::as_str) == Some(node) {
            false
        } else {
            cfg.selected.insert(group.to_string(), node.to_string());
            true
        }
    };
    if changed {
        state.save();
    }
}

/// Push node choices made while the core was stopped. `store-selected` only
/// remembers what the core itself was told, so a pick made offline has to be
/// re-sent before the pages read the controller's view.
fn replay_selections(state: &Rc<AppState>) {
    let wanted: Vec<(String, String)> = {
        let cfg = state.config.borrow();
        let groups = cfg.routing.group_names();
        cfg.selected
            .iter()
            .filter(|(group, _)| groups.iter().any(|g| g == *group))
            .map(|(group, node)| (group.clone(), node.clone()))
            .collect()
    };
    if wanted.is_empty() {
        return;
    }
    let Some(api) = state.api() else { return };

    let state = state.clone();
    runtime::spawn(
        async move {
            for (group, node) in wanted {
                // A group that does not take a manual pick simply refuses; the
                // offline choice just does not stick, and there is nothing to
                // report about it.
                let _ = api.select(&group, &node).await;
            }
        },
        move |()| state.notify(),
    );
}

// ---------------------------------------------------------------- latency

/// The URL a delay test fetches through each node. The live page sends the same
/// one to the controller.
pub const TEST_URL: &str = "https://cp.cloudflare.com/generate_204";
pub const TEST_TIMEOUT_MS: u32 = 3000;

/// The group automatic tests measure: the first selector in the routing config,
/// which is where user traffic ends up unless a rule says otherwise.
fn active_selector_group(state: &Rc<AppState>) -> Option<String> {
    state
        .config
        .borrow()
        .routing
        .groups
        .iter()
        .find(|spec| spec.kind == GroupKind::Select)
        .map(|spec| spec.name.clone())
}

/// Measure the active selector group through a temporary core, for the same
/// triggers as [`auto_test`] but with the real core stopped.
pub fn auto_test_offline(state: &Rc<AppState>) {
    if let Some(group) = active_selector_group(state) {
        test_group_offline(state, &group);
    }
}

/// Measure the active selector group through the running core, without any of
/// the ceremony of the manual button: no toast on success or failure, the node
/// list simply refreshes when the answers come back. Runs after the core came
/// up or the config was reloaded, when the old delays may be stale.
fn auto_test(state: &Rc<AppState>) {
    if state.testing.borrow().is_some() {
        return;
    }
    let Some(api) = state.api() else { return };
    let Some(group) = active_selector_group(state) else {
        return;
    };

    *state.testing.borrow_mut() = Some(group.clone());
    state.notify();

    let state = state.clone();
    runtime::spawn(
        async move {
            api.group_delay(&group, TEST_URL, TEST_TIMEOUT_MS)
                .await
                .map_err(|e| e.to_string())
        },
        move |_| {
            *state.testing.borrow_mut() = None;
            state.notify();
        },
    );
}

/// The controller can be up while the mixed listener failed to bind. Probe
/// the actual data port before claiming that the proxy is usable.
async fn listener_ready(port: u16) -> bool {
    tokio::task::spawn_blocking(move || {
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_millis(300),
        )
        .is_ok()
    })
    .await
    .unwrap_or(false)
}

/// A port nothing is listening on right now. It is bound and released, so there
/// is a brief race — the alternative is handing the core a socket we hold.
fn free_port() -> Option<u16> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .ok()?
        .local_addr()
        .ok()
        .map(|addr| addr.port())
}

/// Stops the temporary core when the test returns, however it returns.
struct ScratchGuard;

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        core::stop_scratch();
    }
}

/// Measure one group through a throwaway core, so a node can be judged without
/// turning the real one on. Nothing here touches the system: the test core has
/// no TUN, binds loopback ports only and serves no traffic.
pub fn test_group_offline(state: &Rc<AppState>, group: &str) {
    if state.is_active() || state.testing.borrow().is_some() {
        return;
    }

    let proxies = match active_proxies(state) {
        Ok(proxies) => proxies,
        Err(err) => {
            state.toast(&err);
            return;
        }
    };
    let (cfg, secret) = {
        let cfg = state.config.borrow();
        (cfg.clone(), cfg.core.secret.clone())
    };

    // Two distinct ports; a collision would leave the controller unreachable.
    let (Some(controller_port), Some(mixed_port)) = (free_port(), free_port()) else {
        state.toast(t("Could not find a free port for the test core."));
        return;
    };

    let test_id = state.test_serial.get().wrapping_add(1);
    state.test_serial.set(test_id);
    state.active_test_id.set(test_id);
    *state.testing.borrow_mut() = Some(group.to_string());
    state.notify();
    state.toast(t("Testing through a temporary core…"));

    let state = state.clone();
    let group = group.to_string();
    let lifecycle = state.lifecycle.get();
    runtime::spawn(
        run_scratch_test(cfg, proxies, controller_port, mixed_port, secret, group),
        move |result| {
            // Starting the real core stops the scratch process. Only the
            // latest test may clear the shared indicator or publish delays.
            if test_id != state.active_test_id.get() {
                return;
            }
            state.active_test_id.set(0);
            *state.testing.borrow_mut() = None;
            if lifecycle != state.lifecycle.get() || state.is_active() {
                state.notify();
                return;
            }
            match result {
                Ok(delays) => {
                    let answered = delays.values().any(|delay| *delay > 0);
                    state.delays.borrow_mut().extend(delays);
                    state.notify();
                    if !answered {
                        state.toast(t("No node answered the latency test."));
                    }
                }
                Err(err) => {
                    state.notify();
                    state.toast(&tf("Latency test failed: {}", &[&err]));
                }
            }
        },
    );
}

/// The whole offline test as one future: bring up the throwaway core, wait for
/// its controller and ask it for the group's delays. Kept separate from the UI
/// plumbing so it can also be driven headlessly.
pub(crate) async fn run_scratch_test(
    cfg: AppConfig,
    proxies: Vec<serde_yaml::Value>,
    controller_port: u16,
    mixed_port: u16,
    secret: String,
    group: String,
) -> Result<HashMap<String, u32>, String> {
    let yaml = template::scratch_config(&cfg, &proxies, controller_port, mixed_port, &secret)
        .map_err(|e| e.to_string())?;

    core::start_scratch(&cfg, &yaml).map_err(|e| e.to_string())?;
    let _guard = ScratchGuard;

    let api = ClashApi::new(&format!("http://127.0.0.1:{controller_port}"), &secret)
        .map_err(|e| e.to_string())?;

    let mut ready = false;
    for _ in 0..40 {
        // `/version` answers as soon as the controller is bound, which can be
        // before the configuration — and so the groups — are registered; the
        // group endpoint fails until then. Readiness means the group is really
        // there, not merely that the port answers.
        match api.proxies().await {
            Ok(response) if response.proxies.contains_key(&group) => {
                ready = true;
                break;
            }
            _ => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
        }
    }
    if !ready {
        return Err(t("the test core did not load the proxy groups").to_string());
    }

    let delays = api
        .group_delay(&group, TEST_URL, TEST_TIMEOUT_MS)
        .await
        .map_err(|e| e.to_string())?;

    let groups = cfg.routing.group_names();
    let members = template::group_views(&cfg, &proxies)
        .into_iter()
        .find(|view| view.name == group)
        .map(|view| view.members)
        .unwrap_or_default();

    Ok(mark_failed(delays, &members, &groups))
}

/// The core omits nodes it could not reach, which would leave them looking
/// untested. Record each as 0 — rendered as a timeout — so a run that failed is
/// visibly different from one that never happened. Members that are themselves
/// groups (AUTO) are not testable and are left untouched.
fn mark_failed(
    mut delays: HashMap<String, u32>,
    members: &[String],
    groups: &[String],
) -> HashMap<String, u32> {
    for member in members {
        if !groups.contains(member) {
            delays.entry(member.clone()).or_insert(0);
        }
    }
    delays
}

/// Download one subscription and remember what the panel reported.
pub fn update_subscription(state: &Rc<AppState>, id: &str, then_apply: bool) {
    let stop_generation = state.user_stop_generation.get();
    let (sub, hwid, generation) = {
        let cfg = state.config.borrow();
        let Some(sub) = cfg.subscription(id) else {
            return;
        };
        let mut generations = state.update_generations.borrow_mut();
        let generation = generations.entry(id.to_string()).or_insert(0);
        *generation = generation.wrapping_add(1);
        (sub.clone(), cfg.hwid.clone(), *generation)
    };

    state.toast(&tf("Updating \"{}\"…", &[&sub.name]));
    let state = state.clone();
    let id = id.to_string();
    let request_url = sub.url.clone();
    runtime::spawn(
        async move { subscription::fetch(sub, hwid).await },
        move |result| {
            let is_current = || {
                state
                    .update_generations
                    .borrow()
                    .get(&id)
                    .is_some_and(|current| *current == generation)
            };
            if !is_current() {
                return;
            }

            // The URL is part of the request identity too, even if a caller
            // forgot to bump the generation when editing the subscription.
            let profile_path = {
                let cfg = state.config.borrow();
                let Some(entry) = cfg.subscription(&id) else {
                    return;
                };
                if entry.url != request_url {
                    return;
                }
                entry.profile_path()
            };

            if let Ok(fetched) = &result {
                // Persist on the UI thread only after the generation check.
                // Writing inside fetch would let a late old response replace
                // the profile of a newer URL before this callback is ignored.
                if let Err(err) = paths::write_private(&profile_path, &fetched.raw) {
                    let err = subscription::FetchError::Io(err.to_string());
                    state.toast(&tf("Update failed: {}", &[&err.to_string()]));
                    if let Some(entry) = state.config.borrow_mut().subscription_mut(&id) {
                        entry.last_error = Some(err.to_string());
                    }
                    state.commit();
                    return;
                }
            }

            {
                let mut cfg = state.config.borrow_mut();
                let Some(entry) = cfg.subscription_mut(&id) else {
                    return;
                };
                match &result {
                    Ok(fetched) => {
                        entry.last_error = None;
                        entry.last_updated = Some(chrono::Utc::now().timestamp());
                        entry.node_count = fetched.proxies.len();
                        entry.user_info = fetched.user_info;
                        if let Some(title) = &fetched.title {
                            if entry.name.trim().is_empty() || entry.name == "New subscription" {
                                entry.name = title.clone();
                            }
                        }
                    }
                    Err(err) => entry.last_error = Some(err.to_string()),
                }
                if cfg.active_subscription.is_none() {
                    cfg.active_subscription = Some(id.clone());
                }
            }
            match result {
                Ok(fetched) => {
                    state.toast(&tf("{} nodes downloaded", &[&fetched.proxies.len()]));
                    state.commit();
                    // The nodes just changed; last run's measurements are moot.
                    state.delays.borrow_mut().clear();
                    let feeds_the_core = state
                        .config
                        .borrow()
                        .active()
                        .is_some_and(|active| active.id == id);
                    // A stop followed by a manual start is fine: the current
                    // process is active and should receive the fresh nodes.
                    let stopped_without_restart =
                        stop_generation != state.user_stop_generation.get() && !state.is_active();
                    let should_apply = feeds_the_core
                        && !stopped_without_restart
                        && (state.is_active() || then_apply);
                    if should_apply {
                        apply(&state);
                    }
                }
                Err(subscription::FetchError::DeviceLimit(message)) => {
                    state.commit();
                    show_device_limit(&state, &message);
                }
                Err(err) => {
                    state.toast(&tf("Update failed: {}", &[&err]));
                    state.commit();
                }
            }
        },
    );
}

/// The panel refused the device: show which HWID was sent and how to change it.
fn show_device_limit(state: &Rc<AppState>, message: &str) {
    let hwid = state.config.borrow().hwid.value();
    let dialog = adw::AlertDialog::builder()
        .heading(t("Device slot rejected"))
        .body(tf(
            "{}\n\nThis machine identifies itself as:\n{}\n\nFree a slot in the panel, or set a different HWID in Settings.",
            &[&message, &hwid],
        ))
        .build();
    dialog.add_response("close", t("Close"));
    dialog.add_response("settings", t("Open Settings"));
    dialog.set_response_appearance("settings", adw::ResponseAppearance::Suggested);

    let state_for_response = state.clone();
    dialog.connect_response(None, move |_, response| {
        if response == "settings" {
            state_for_response.toast(t("Settings → Device identity"));
        }
    });

    if let Some(overlay) = state.toaster.borrow().as_ref() {
        if let Some(root) = overlay.root().and_downcast::<gtk::Window>() {
            dialog.present(Some(&root));
            return;
        }
    }
    state.toast(message);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_nodes_are_recorded_as_timeouts() {
        let members = vec![
            "AUTO".to_string(),
            "DIRECT".to_string(),
            "n1".to_string(),
            "n2".to_string(),
        ];
        let groups = vec!["PROXY".to_string(), "AUTO".to_string()];
        let delays = HashMap::from([("n1".to_string(), 120u32)]);

        let marked = mark_failed(delays, &members, &groups);
        assert_eq!(marked.get("n1"), Some(&120)); // measured, kept as is
        assert_eq!(marked.get("n2"), Some(&0)); // tested, unreachable
        assert_eq!(marked.get("DIRECT"), Some(&0)); // a testable special
        assert_eq!(marked.get("AUTO"), None); // a group, not a node
    }
}
