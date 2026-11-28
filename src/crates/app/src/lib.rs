//! Tray-only desktop host and the single-binary entry point.
//!
//! [`run_main`] selects the desktop or the command line before any Tauri code
//! runs. The command line never starts the host, a webview, the socket server
//! or a module. The desktop path claims the single-instance lock first, creates
//! the tray on the main thread, and only then starts the background host.

#![forbid(unsafe_code)]

pub mod access;
pub mod bar;
pub mod bar_actions;
pub mod bar_bridge;
pub mod bar_keep_awake;
pub mod bar_tiling;
pub mod bindings;
pub mod caps_recovery;
pub mod catalog;
pub mod collision;
pub mod commands;
pub mod config_documents;
pub mod config_edit;
pub mod display;
pub mod frontmost_context;
pub mod hold_to_quit;
pub mod host;
pub mod host_job;
pub mod input;
pub mod keep_awake;
pub mod keybindings;
pub mod logging;
pub mod media_resources;
#[cfg(all(feature = "panel-native-check", not(feature = "smoke")))]
pub mod panel_check;
pub mod permissions;
pub mod popover;
pub mod popover_actions;
pub mod published_state;
pub mod session_action;
pub mod shutdown;
#[cfg(feature = "smoke")]
pub mod smoke;
pub mod startup;
pub mod tray;
pub mod wallpapers;
pub mod windows;

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
#[cfg(feature = "smoke")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use stache_bar::WeatherParts;
use stache_cli::CliEnvironment;
use stache_macos::{
    AccessibilityPermission, ActivationObserver, AssertionOwner, MainThread, TerminateObservation,
};
/// The product name for places with no Tauri package information.
pub use stache_sdk::PRODUCT_NAME;
use stache_sdk::{
    AppEnvironment, AppPaths, ConfigPaths, EventBus, InstanceError, InstanceLock, LogFilter,
    LogLevel, LogRecord, Logger, MainThreadExecutor, ModuleId, Operation, Permission,
    PermissionRequirement,
};
use tauri::{Emitter, Manager, RunEvent};
use tauri_specta::Event as _;

use crate::bar::BarFactory;
use crate::bindings::{HostStatus, StatusChanged};
use crate::frontmost_context::{FrontmostContext, FrontmostContextOwner};
use crate::hold_to_quit::{HoldToQuitFactory, HudOwner, ObserverOwner};
use crate::host::{
    HostDriver, HostHandle, HostServices, HostSettings, HostState, HostUi, KeybindingsFactory,
    ModuleFactories, TilingFactory, new_host,
};
use crate::input::InputTapOwner;
use crate::keep_awake::PowerAssertionOwner;
use crate::logging::StderrLogger;
use crate::permissions::PermissionPoll;
use crate::shutdown::{
    BoundedRecordChannel, ExitAction, ExitGate, InstanceClaim, InstanceOwner, MainHopOwner,
    NativeSlot, SignalBridge, StderrRecordSink, SystemClock, SystemExit, Teardown, TerminalAction,
    TerminalDriver, TerminalProgress, exit_request_action, report_terminate_install_failure,
};
use crate::startup::ProcessCommands;
use crate::wallpapers::WallpapersFactory;
use crate::windows::{NativeWindows, TauriWindowHost, WindowsOwner};

thread_local! {
    /// The `!Send` activation guard. It is installed and removed on main only.
    static ACTIVATION: RefCell<Option<ActivationObserver>> = const { RefCell::new(None) };
}

/// Takes and drops the activation guard on the calling (main) thread.
fn take_activation() {
    ACTIVATION.with(|guard| {
        guard.borrow_mut().take();
    });
}

/// The window bookkeeping, managed once the window backend exists.
#[derive(Clone)]
pub(crate) struct WindowsState(pub(crate) Arc<NativeWindows>);

/// Emits Bar bridge events to exactly one window label.
struct AppBarEvents(tauri::AppHandle);

impl bar_bridge::BarEventSink for AppBarEvents {
    fn emit(&self, label: &str, event: &bar_bridge::BarChanged) -> Result<(), String> {
        event.emit_to(&self.0, label).map_err(|error| error.to_string())
    }
}

struct AppUi {
    app: tauri::AppHandle,
    bar: Arc<bar_bridge::BarBridge>,
}

impl HostUi for AppUi {
    fn status(&self, status: &HostStatus) {
        // Signal only: the bridge worker re-samples the Keep Awake and Tiling
        // projections.
        self.bar.host_changed();
        let _ = self.app.emit(StatusChanged::NAME, StatusChanged { status: status.clone() });
    }

    fn config_changed(&self, files: &[String]) {
        let _ = self.app.emit(
            config_documents::ConfigChanged::NAME,
            config_documents::ConfigChanged { files: files.to_vec() },
        );
    }
}

/// Runs the one terminal action chosen by the coordinator.
///
/// The reply path never calls `app.exit`: once `AppKit` has a pending
/// `applicationShouldTerminate:`, only a single `true` reply may finish it.
/// Every closure shares the coordinator's [`TerminalProgress`] claim, so a
/// closure that loses it does nothing at all.
struct DesktopTerminal {
    app: tauri::AppHandle,
    gate: ExitGate,
    main_thread: Arc<dyn MainThreadExecutor>,
    signals: Arc<Mutex<Option<SignalBridge>>>,
}

impl DesktopTerminal {
    fn stop_signals(&self) {
        let bridge =
            { self.signals.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() };
        if let Some(bridge) = bridge {
            bridge.stop();
        }
    }
}

impl TerminalDriver for DesktopTerminal {
    fn dispatch(&self, action: TerminalAction) -> TerminalProgress {
        let progress = TerminalProgress::new();
        match action {
            TerminalAction::Reply => {
                let claimed = progress.clone();
                let delivered = progress.clone();
                let _ = self.main_thread.execute(Box::new(move || {
                    if !claimed.claim(Instant::now()) {
                        return;
                    }
                    let _ = stache_macos::reply_to_terminate();
                    delivered.mark_delivered();
                }));
            }
            TerminalAction::Exit(code) => {
                let claimed = progress.clone();
                let delivered = progress.clone();
                let app = self.app.clone();
                let fallback = self.app.clone();
                if self
                    .main_thread
                    .execute(Box::new(move || {
                        if !claimed.claim(Instant::now()) {
                            return;
                        }
                        // Tray removal is its own acknowledged owner hop, so
                        // exit stands alone here.
                        app.exit(code);
                        delivered.mark_delivered();
                    }))
                    .is_err()
                    && progress.claim(Instant::now())
                {
                    fallback.exit(code);
                    progress.mark_delivered();
                }
            }
            TerminalAction::Restart => {
                let claimed = progress.clone();
                let delivered = progress.clone();
                let app = self.app.clone();
                let _ = self.main_thread.execute(Box::new(move || {
                    if !claimed.claim(Instant::now()) {
                        return;
                    }
                    app.request_restart();
                    delivered.mark_delivered();
                }));
            }
        }
        progress
    }

    fn open_gate(&self, code: i32) { self.gate.record_exit(code); }

    fn close_signals(&self) { self.stop_signals(); }
}

/// A hook run inside setup after the tray, stack and window bookkeeping exist.
///
/// The smoke build also receives the coordinator so its scenarios can register
/// an owner before the first request; the production type has no such parameter.
#[cfg(feature = "smoke")]
type SetupHook = Box<
    dyn FnOnce(&tauri::AppHandle, &HostHandle, &Arc<NativeWindows>, &ExitGate, &Teardown)
        + Send
        + 'static,
>;

/// A hook run inside setup after the tray, stack and window bookkeeping exist.
#[cfg(not(feature = "smoke"))]
type SetupHook = Box<
    dyn FnOnce(&tauri::AppHandle, &HostHandle, &Arc<NativeWindows>, &ExitGate) + Send + 'static,
>;

/// Runs the desktop host for one resolved configuration directory.
///
/// A second launch returns success before creating a tray, registry, listener
/// or webview.
///
/// # Errors
/// Returns a human-readable failure for path, instance-lock, catalog or Tauri
/// startup errors.
pub fn run(config_paths: ConfigPaths) -> Result<(), String> {
    run_with(config_paths, None, Instant::now())
}

/// Runs the desktop with the opt-in live non-activating panel gate.
///
/// # Errors
/// Returns the same failures as [`run`].
#[cfg(all(feature = "panel-native-check", not(feature = "smoke")))]
pub fn run_panel_check(
    config_paths: ConfigPaths,
    args: panel_check::PanelCheckArgs,
) -> Result<(), String> {
    panel_check::prepare_disabled_config(&config_paths)?;
    run_with(
        config_paths,
        Some(Box::new(move |_app, host, windows, _gate| {
            panel_check::start(args, host.clone(), Arc::clone(windows));
        })),
        Instant::now(),
    )
}

/// Runs the desktop with the opt-in native smoke harness.
///
/// # Errors
/// Returns the same failures as [`run`].
#[cfg(feature = "smoke")]
pub fn run_smoke(config_paths: ConfigPaths) -> Result<(), String> {
    let smoke_config = config_paths.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let hook_completed = Arc::clone(&completed);
    let final_gate = Arc::new(Mutex::new(None::<ExitGate>));
    let hook_gate = Arc::clone(&final_gate);
    let result = run_with(
        config_paths,
        Some(Box::new(move |app, host, windows, gate, _teardown| {
            *hook_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(gate.clone());
            smoke::start(smoke::SmokeContext {
                app: app.clone(),
                host: host.clone(),
                windows: Arc::clone(windows),
                config: smoke_config,
                completed: hook_completed,
            });
        })),
        Instant::now(),
    );
    let host_finished = final_gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|gate| gate.exit_code() == Some(0));
    match result {
        Ok(()) if completed.load(Ordering::SeqCst) && host_finished => Ok(()),
        Ok(()) => Err("smoke exited before checks and host shutdown completed".to_owned()),
        Err(error) => Err(error),
    }
}

/// Runs the opt-in terminate observation proof.
///
/// The shipped desktop path installs the observation and starts the coordinator
/// before the run loop, so this scenario exercises exactly that path: it only
/// schedules a real `terminate:` and inspects the running coordination. A
/// successful run ends inside `AppKit` and never returns.
///
/// `hang` registers the temporary hanging owner in the HUD slot before the
/// scheduled terminate fires. A successful run ends inside `AppKit`.
///
/// # Errors
/// Never returns `Ok`; a return means setup failed or the run loop stopped
/// without completing termination.
#[cfg(feature = "smoke")]
pub fn run_smoke_terminate(config_paths: ConfigPaths, hang: bool) -> Result<(), String> {
    match run_with(
        config_paths,
        Some(Box::new(move |app, host, _, _, teardown| {
            if hang {
                smoke::register_hanging_owner(teardown);
            }
            smoke::start_terminate(app, host);
        })),
        Instant::now(),
    ) {
        Ok(()) => smoke::fail("the terminate proof left the run loop without terminating"),
        Err(error) => smoke::fail(&format!("desktop setup failed: {error}")),
    }
}

/// Runs the external-quit hold scenario.
///
/// `hang` registers the hanging owner; otherwise the normal teardown owners are
/// the only participants. The scenario opens the explicit test window and waits
/// 120 s for an external quit before it reports `smoke: FAIL`.
///
/// # Errors
/// Never returns `Ok`; a return means the run loop stopped before a quit.
#[cfg(feature = "smoke")]
pub fn run_smoke_hold(config_paths: ConfigPaths, hang: bool) -> Result<(), String> {
    match run_with(
        config_paths,
        Some(Box::new(move |app, host, windows, _, teardown| {
            if hang {
                smoke::register_hanging_owner(teardown);
            }
            smoke::start_hold(app, host, windows);
        })),
        Instant::now(),
    ) {
        Ok(()) => smoke::fail("the hold scenario left the run loop without an external quit"),
        Err(error) => smoke::fail(&format!("desktop setup failed: {error}")),
    }
}

/// Runs the coordinated relaunch scenario.
///
/// The first process writes a marker under its own runtime root and requests a
/// restart through the shipped host path. A process that finds the marker is the
/// successor: it must reach readiness on the held lock, print its line, then
/// request an ordinary shutdown. The verdict is the parent's reading of the log:
/// the restart path replaces the first process and `run_return` does not return.
///
/// # Errors
/// Returns a setup failure, or `Ok` after the successor shut down. A first
/// process that returns before the restart is an error.
#[cfg(feature = "smoke")]
pub fn run_smoke_relaunch(config_paths: ConfigPaths) -> Result<(), String> {
    let environment = AppEnvironment::from_env();
    let app_paths = AppPaths::resolve(&environment).map_err(|error| error.to_string())?;
    let marker = smoke::relaunch_marker(&app_paths);
    let successor = marker.is_file();
    let ran = Arc::new(AtomicBool::new(false));
    let hook_ran = Arc::clone(&ran);
    let result = run_with(
        config_paths,
        Some(Box::new(move |_app, host, _, _, _teardown| {
            hook_ran.store(true, Ordering::SeqCst);
            if successor {
                smoke::start_relaunch_successor(host);
            } else {
                smoke::start_relaunch_first(marker, host);
            }
        })),
        Instant::now(),
    );
    match result {
        Ok(()) if successor && ran.load(Ordering::SeqCst) => Ok(()),
        Ok(()) => Err("the relaunch process exited before its scenario completed".to_owned()),
        Err(error) => Err(error),
    }
}

/// Logs the one legacy-config note at startup, if a legacy source exists and
/// `global.toml` does not. Paths only: the source is never read.
pub fn log_legacy_config_hint(
    paths: &ConfigPaths,
    environment: &stache_sdk::config::ConfigEnvironment,
    catalog: &stache_sdk::ConfigCatalog,
    logger: &dyn Logger,
) {
    if let Some(message) = paths.legacy_config_hint(environment, catalog.ids()) {
        logger.log(LogRecord {
            level: LogLevel::Info,
            module: ModuleId::new("host"),
            operation: Operation::Start,
            message,
        });
    }
}

#[allow(clippy::too_many_lines)] // One ordered Tauri setup and teardown sequence.
fn run_with(
    config_paths: ConfigPaths,
    hook: Option<SetupHook>,
    startup_started: Instant,
) -> Result<(), String> {
    let environment = AppEnvironment::from_env();
    let app_paths = AppPaths::resolve(&environment).map_err(|error| error.to_string())?;
    let wallpapers_home = environment.home.clone();
    let bar_home = environment.home;
    // The media artwork cache lives under this build's identity, never Tauri's
    // config identifier: a debug build without the dev overlay would otherwise
    // write into the release cache.
    let media_cache = app_paths.cache_directory().to_path_buf();
    let instance = match InstanceLock::acquire(&app_paths) {
        Ok(instance) => instance,
        Err(InstanceError::AlreadyRunning { .. }) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let catalog = catalog::catalog().map_err(|error| error.to_string())?;
    let filter = Arc::new(LogFilter::default());
    let logger: Arc<dyn Logger> = Arc::new(
        StderrLogger::new(Arc::clone(&filter))
            .with_log_file(app_paths.logs_directory().to_path_buf()),
    );
    // A foreign process with this identifier refuses before the tray,
    // modules or socket exist; the sibling only warns. Nothing is signaled.
    collision::guard(
        &stache_macos::SystemRunningInstances,
        i32::try_from(std::process::id()).unwrap_or(i32::MAX),
        logger.as_ref(),
    )?;
    log_legacy_config_hint(
        &config_paths,
        &stache_sdk::config::ConfigEnvironment::from_env(),
        &catalog,
        logger.as_ref(),
    );
    let bindings = bindings::builder();
    let invoke = bindings.invoke_handler();
    let gate = ExitGate::new();
    let main_thread: Arc<dyn MainThreadExecutor> = Arc::new(MainThread);
    let signal_logger = Arc::clone(&logger);
    let setup_logger = Arc::clone(&logger);
    let install_logger = Arc::clone(&logger);
    // The claim is shareable so a coordinated restart can release it before
    // Tauri relaunches the next process.
    let instance = InstanceClaim::new(instance);
    let teardown = Teardown::new(
        Arc::new(SystemClock),
        Arc::new(BoundedRecordChannel::new(Arc::new(StderrRecordSink))),
        Arc::new(instance.clone()),
        Arc::clone(&logger),
    );
    // The Keybindings pieces, built once and inert: the bounded dispatcher backs
    // the one shared input service's work reservations, and the Caps recovery
    // step shares the runtime's `CapsRemap`. A crash can leave the global Caps
    // Lock remap behind; the host recovers this build identity's own journal once per launch,
    // whatever the module state, and with no journal does nothing and never
    // starts `hidutil`. No tap or hotkey exists until an enabled module starts.
    let keybindings = keybindings::compose(&app_paths, Arc::clone(&main_thread));
    let input_backend = keybindings.backend;
    // The one host frontmost publisher over its own `ApplicationControl`,
    // publishing into the shared input service. Nothing is leased at startup:
    // no observer or thread exists until a consumer's start takes a lease.
    let frontmost_context =
        FrontmostContext::system(Arc::clone(&main_thread), keybindings.input.context_publisher());
    let keybindings_runtime = keybindings.runtime;
    // Hold-to-Quit shares the publisher through a lease of its own; the runtime,
    // HUD owner and application control are inert until the enabled module
    // starts.
    let hold_to_quit = hold_to_quit::compose(Arc::clone(&main_thread), frontmost_context.clone());
    let hold_to_quit_runtime = hold_to_quit.runtime;
    let (host, driver) = new_host(Arc::clone(&teardown));
    let driver = driver
        .with_input_service(keybindings.input)
        .with_state_schemas(published_state::state_schemas())
        .with_startup_recovery(Arc::new(keybindings.recovery));
    // The composition root owns one Keep Awake assertion owner for the whole
    // module lifetime. The setup closure moves a clone into the production
    // factory; the original is registered below as the teardown acknowledgement
    // over the same ledger.
    let power_owner = AssertionOwner::system();
    let setup_power_owner = power_owner.clone();
    let setup_host = host.clone();
    let setup_gate = gate.clone();
    let outcome_gate = gate.clone();
    let terminal_gate = gate.clone();
    let terminal_main_thread = Arc::clone(&main_thread);
    let owner_main_thread = Arc::clone(&main_thread);
    let signals = Arc::new(Mutex::new(None::<SignalBridge>));
    let setup_signals = Arc::clone(&signals);
    let exit_teardown = Arc::clone(&teardown);
    let setup_teardown = Arc::clone(&teardown);

    let app = tauri::Builder::default()
        .manage(HostState(host.clone()))
        .manage(config_documents::ConfigFilesState {
            catalog: Arc::new(catalog.clone()),
            paths: config_paths.clone(),
        })
        .invoke_handler(invoke)
        .setup(move |app| {
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            bindings.mount_events(app);
            tray::create(app.handle(), setup_host.clone())?;
            let webviews = app.webview_windows().len();
            if webviews != 0 {
                return Err("desktop launch must not create a webview".into());
            }
            setup_logger.log(LogRecord {
                level: LogLevel::Info,
                module: ModuleId::new("host"),
                operation: Operation::Start,
                message: tray_ready_message(startup_started.elapsed(), webviews),
            });
            let window_host = Arc::new(TauriWindowHost::new(app.handle().clone()));
            let window_backend = Arc::new(NativeWindows::new(
                Arc::clone(&main_thread),
                window_host,
                Arc::clone(&logger),
            ));
            // The production factories take the last executor clone: modules
            // dispatch native work through it and never retain a second one.
            // Wallpapers needs the identity paths, configuration directory and
            // home, which only the composition root holds.
            let wallpapers = WallpapersFactory::new(
                app_paths.clone(),
                config_paths.directory(),
                wallpapers_home,
                Arc::clone(&main_thread),
            )
            .map_err(|error| format!("cannot create the Wallpapers factory: {error}"))?;
            // The Bar data bridge is created with the window backend and the
            // host handle, before the factories, so the production Bar factory
            // is attached to it before it can start. It is managed below,
            // before the host starts any module.
            let bar_bridge = bar_bridge::BarBridge::new(
                window_backend.clone(),
                Arc::new(setup_host.clone()),
                Arc::new(AppBarEvents(app.handle().clone())),
            );
            bar_bridge.set_session(Arc::new(setup_host.clone()));
            // The host status sink also wakes the Bar bridge so the Keep Awake
            // projection re-samples after every host lifecycle or session
            // change; there is no timer behind it.
            let ui = Arc::new(AppUi {
                app: app.handle().clone(),
                bar: Arc::clone(&bar_bridge),
            });
            // Weather resolves `weather.api_keys` against the configuration
            // directory and home, and reads one native location per refresh.
            // Media reads the vendored adapter from the resource directory
            // (or the in-repo copy in debug builds) and caches artwork under
            // this build identity's cache directory.
            let media = media_resources::media_parts(
                app.path().resource_dir().ok(),
                Some(media_cache.as_path()),
            );
            let bar = BarFactory::production_with_media(Arc::clone(&main_thread), Some(media))
                .with_weather(WeatherParts::new(
                    Arc::new(stache_macos::SystemLocation),
                    bar_home,
                    config_paths.directory().to_path_buf(),
                ));
            bar.attach_bridge(&bar_bridge);
            // Tiling is registered default disabled. Its construction is inert;
            // the module's own `enabled` setting starts it. The Bar strip click
            // uses its typed exact-focus path; neither crate imports the other.
            // The bundle identifier, not `IDENTITY`: Tiling excludes this process's
            // own windows by the `CFBundleIdentifier` the running bundle reports.
            let tiling =
                TilingFactory::production(Arc::clone(&main_thread), &app.config().identifier);
            bar_bridge.set_tiling_focus(tiling.focus());
            let factories =
                ModuleFactories::production(Arc::clone(&main_thread), setup_power_owner)
                    .with(wallpapers)
                    .with(KeybindingsFactory::new(keybindings_runtime))
                    .with(HoldToQuitFactory::new(hold_to_quit_runtime))
                    .with(tiling)
                    // Bar is registered default disabled. Its construction is
                    // inert (no window, worker or topology feed); the module's
                    // own `enabled` setting starts it.
                    .with(bar);
            let services = HostServices {
                logger: Arc::clone(&logger),
                log_filter: filter,
                events: Arc::new(EventBus::new()),
                settings: Arc::new(access::SystemSettingsOpener::new(Arc::clone(&main_thread))),
                main_thread,
                permissions: Arc::new(AccessibilityPermission),
                windows: window_backend.clone(),
                commands: Arc::new(ProcessCommands::new()),
                poll: PermissionPoll::default(),
                baseline: vec![PermissionRequirement::user_only(Permission::Accessibility)],
            };
            let settings = HostSettings {
                app: app_paths,
                config: config_paths,
                catalog,
                factories,
            };
            // Managed before any module starts so the Bar webview can never
            // call `bar_snapshot` ahead of its state.
            app.manage(bar_bridge::BarBridgeState(bar_bridge));
            if let Err(error) = start_host(driver, settings, services, ui) {
                setup_gate.record_exit(1);
                return Err(error);
            }
            app.manage(WindowsState(window_backend.clone()));
            // Windows only exist once this backend does, so a run that started
            // before this registration has none to acknowledge.
            setup_teardown.register_owner(
                NativeSlot::Windows,
                Arc::new(WindowsOwner::new(window_backend.clone())),
            );
            app.manage(gate.clone());
            #[cfg(not(feature = "smoke"))]
            prewarm_popover(setup_host.clone(), window_backend.clone(), &logger);
            let hook_host = setup_host.clone();
            match SignalBridge::install(move || setup_host.request_shutdown()) {
                Ok(bridge) => {
                    *setup_signals.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(bridge);
                }
                Err(error) => signal_logger.log(stache_sdk::LogRecord {
                    level: stache_sdk::LogLevel::Warn,
                    module: stache_sdk::ModuleId::new("host"),
                    operation: stache_sdk::Operation::Start,
                    message: format!("signal handling is unavailable: {error}"),
                }),
            }
            if let Some(hook) = hook {
                #[cfg(feature = "smoke")]
                hook(app.handle(), &hook_host, &window_backend, &gate, &setup_teardown);
                #[cfg(not(feature = "smoke"))]
                hook(app.handle(), &hook_host, &window_backend, &gate);
            }
            Ok(())
        })
        .build(context())
        .map_err(|error| error.to_string())?;

    teardown.install_exit(Arc::new(SystemExit));
    teardown.install_terminal(Arc::new(DesktopTerminal {
        app: app.handle().clone(),
        gate: terminal_gate,
        main_thread: terminal_main_thread,
        signals: Arc::clone(&signals),
    }));
    // The activation guard stays on main: the cell is set here, and only a
    // main-thread closure takes and drops it. Installing it before the
    // coordinator starts means no request can race its registration.
    let activation_host = app.state::<HostState>().0.clone();
    let activation = ActivationObserver::install(move || activation_host.refresh_permissions())
        .ok_or_else(|| "activation observer requires the main thread".to_owned())?;
    ACTIVATION.with(|guard| *guard.borrow_mut() = Some(activation));
    teardown.register_owner(
        NativeSlot::ApplicationObservers,
        Arc::new(MainHopOwner::new(
            "activation",
            Arc::clone(&owner_main_thread),
            || {
                take_activation();
                Ok(())
            },
        )),
    );
    let tray_app = app.handle().clone();
    teardown.register_owner(
        NativeSlot::Tray,
        Arc::new(MainHopOwner::new("tray", owner_main_thread, move || {
            // Missing means the tray was already removed or never created.
            let _ = tray_app.remove_tray_by_id(tray::TRAY_ID);
            Ok(())
        })),
    );
    // Keep Awake's native cleanup stays with its module `stop` and rollback. This
    // adapter only acknowledges that same ledger after the registry stage, so it
    // is registered before the coordinator starts and can never race a request.
    teardown.register_owner(
        NativeSlot::PowerAssertion,
        Arc::new(PowerAssertionOwner::new(power_owner)),
    );
    // Retained frontmost-context cleanup is acknowledged beside the activation
    // observer. Its release always runs on a short cleanup thread (the context's
    // `cleanup` is a no-op when nothing is retained), never on the coordinator.
    teardown.register_owner(
        NativeSlot::ApplicationObservers,
        Arc::new(FrontmostContextOwner::new(frontmost_context)),
    );
    // A Hold-to-Quit stop that could not prove its cleanup keeps the exact native
    // owner; these acknowledge it beside the other application observers and
    // after them, in the HUD slot. The observer owner always stops its control on
    // a cleanup thread (a no-op when nothing is owned); the HUD owner answers
    // immediately when nothing is retained.
    teardown.register_owner(
        NativeSlot::ApplicationObservers,
        Arc::new(ObserverOwner::new(hold_to_quit.control)),
    );
    teardown.register_owner(NativeSlot::Hud, Arc::new(HudOwner::new(hold_to_quit.hud)));
    // The input owner stops any tap and joins its thread off the main thread.
    teardown.register_owner(NativeSlot::InputTap, Arc::new(InputTapOwner::new(input_backend)));
    // The coordinator exists before the observation and before `run_return`,
    // so no request can arrive without a driver already waiting for it.
    teardown
        .start()
        .map_err(|error| format!("cannot start the teardown coordinator: {error}"))?;
    if let Err(error) = TerminateObservation::install({
        let teardown = Arc::clone(&teardown);
        move || match teardown.begin_terminate() {
            crate::shutdown::TeardownAnswer::Later => stache_macos::TerminateAnswer::Later,
            crate::shutdown::TeardownAnswer::Now => stache_macos::TerminateAnswer::Now,
        }
    }) {
        report_terminate_install_failure(&host, install_logger.as_ref(), &error.to_string());
    }
    let code = app.run_return(move |app, event| match event {
        RunEvent::ExitRequested { code, api, .. } => {
            let gate = app.state::<ExitGate>();
            match exit_request_action(code, gate.is_allowed()) {
                ExitAction::Allow => {}
                ExitAction::PreventOnly => api.prevent_exit(),
                ExitAction::PreventAndShutdown => {
                    api.prevent_exit();
                    app.state::<HostState>().0.request_shutdown_with_code(code);
                }
            }
        }
        RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } => app.state::<WindowsState>().0.window_closed(&label),
        // An unobserved terminate path never reaches the coordinator; the one
        // bypass record keeps that gap visible instead of silent.
        RunEvent::Exit => {
            exit_teardown.note_unrecorded_exit();
        }
        _ => {}
    });
    let intended = outcome_gate.exit_code();
    // The same cell the activation owner clears; a normal return after the
    // terminal action leaves nothing to remove.
    take_activation();
    instance.release();
    finish_result(code, intended)
}

/// Formats the one-shot host startup measurement read by release tooling.
/// How long after the host reports ready the popover is prewarmed.
#[cfg(not(feature = "smoke"))]
const POPOVER_PREWARM_DELAY: Duration = Duration::from_secs(1);

/// Builds the popover hidden off the startup path, once the host is ready, so
/// the first tray click only positions and shows it. Skipped once shutdown is
/// requested; a failure is logged and the first click creates it instead.
/// The smoke run keeps its zero-webview and empty-bookkeeping checks.
#[cfg(not(feature = "smoke"))]
fn prewarm_popover(host: HostHandle, windows: Arc<NativeWindows>, logger: &Arc<dyn Logger>) {
    let thread_logger = Arc::clone(logger);
    let spawned =
        std::thread::Builder::new()
            .name("stache-popover-prewarm".into())
            .spawn(move || {
                while !host.status().ready {
                    if host.shutdown_requested() || host.is_finished() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(POPOVER_PREWARM_DELAY);
                if host.shutdown_requested() {
                    return;
                }
                if let Err(error) = windows.prewarm_popover() {
                    thread_logger.log(LogRecord {
                        level: LogLevel::Warn,
                        module: ModuleId::new("host"),
                        operation: Operation::Start,
                        message: format!("popover prewarm failed: {error}"),
                    });
                }
            });
    if let Err(error) = spawned {
        logger.log(LogRecord {
            level: LogLevel::Warn,
            module: ModuleId::new("host"),
            operation: Operation::Start,
            message: format!("popover prewarm thread failed: {error}"),
        });
    }
}

fn tray_ready_message(ready_after: Duration, webviews: usize) -> String {
    format!(
        "startup: tray ready after {} ms, webviews={webviews}",
        ready_after.as_millis()
    )
}

/// Preserves the host's intended exit code through the CLI boundary.
///
/// `run_return` can return zero even when `app.exit(1)` was requested, so the
/// recorded host outcome wins for failure. A non-zero runtime result still fails
/// when the host recorded success, and an untouched gate cannot turn an early
/// loop completion into success by itself.
///
/// # Errors
/// Returns a human-readable failure for a non-zero host or runtime exit.
fn finish_result(code: i32, intended: Option<i32>) -> Result<(), String> {
    if let Some(host) = intended
        && host != 0
    {
        return Err(format!("desktop host exited with code {host}"));
    }
    if code != 0 {
        return Err(format!("desktop runtime exited with code {code}"));
    }
    Ok(())
}

fn start_host(
    driver: HostDriver,
    settings: HostSettings,
    services: HostServices,
    ui: Arc<AppUi>,
) -> Result<(), Box<dyn std::error::Error>> {
    driver
        .start(settings, services, ui)
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
}

fn context() -> tauri::Context<tauri::Wry> { tauri::generate_context!() }

/// Runs the selected mode with the process environment and streams.
///
/// A desktop failure is reported as `stache: {error}` with exit code 1, so the
/// single binary has one error convention.
pub fn run_main(args: Vec<OsString>, current_exe: &Path) -> ExitCode {
    let started = Instant::now();
    run_main_with(args, current_exe, move |paths| run_with(paths, None, started))
}

/// [`run_main`] with an injected desktop entry point.
///
/// The process streams are passed unlocked: desktop mode runs for the whole
/// session, and host threads log to stderr, so holding the stdout/stderr locks
/// here would block every background log line forever.
fn run_main_with(
    args: Vec<OsString>,
    current_exe: &Path,
    desktop: impl FnOnce(ConfigPaths) -> Result<(), String>,
) -> ExitCode {
    let environment = CliEnvironment::from_env();
    let ansi = std::io::stdout().is_terminal();
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    dispatch(
        args,
        current_exe,
        &environment,
        ansi,
        &mut out,
        &mut err,
        desktop,
    )
}

/// Runs the selected mode with injected streams and desktop entry point.
pub fn dispatch<I, W, E>(
    args: I,
    current_exe: &Path,
    environment: &CliEnvironment,
    ansi: bool,
    out: &mut W,
    err: &mut E,
    desktop: impl FnOnce(ConfigPaths) -> Result<(), String>,
) -> ExitCode
where
    I: IntoIterator<Item = OsString>,
    W: Write,
    E: Write,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let commands = commands::catalog_for(environment);
    let mut command = stache_cli::commands::compose(&commands);
    let matches = match command.try_get_matches_from_mut(&args) {
        Ok(matches) => matches,
        Err(error) => {
            let code = u8::try_from(error.exit_code()).unwrap_or(2);
            if error.use_stderr() {
                let _ = write!(err, "{error}");
            } else {
                let _ = write!(out, "{error}");
            }
            return ExitCode::from(code);
        }
    };
    // A validated re-entered child selects CLI before bundle precedence;
    // without the flag the ordinary direct/Finder/`--desktop` rules apply.
    let internal_cli = match stache_cli::mode::internal_cli_requested(&mut command, &matches) {
        Ok(requested) => requested,
        Err(error) => {
            let _ = write!(err, "{error}");
            return ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2));
        }
    };
    if !internal_cli
        && (stache_cli::mode::is_app_bundle(current_exe)
            || matches.subcommand_name().is_none()
            || matches.get_flag("desktop"))
    {
        let paths = match ConfigPaths::resolve(
            matches.get_one::<std::path::PathBuf>("config").cloned(),
            &environment.config,
        ) {
            Ok(paths) => paths,
            Err(error) => {
                let _ = writeln!(err, "stache: {error}");
                return ExitCode::FAILURE;
            }
        };
        return match desktop(paths) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let _ = writeln!(err, "stache: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let configurations = match catalog::catalog() {
        Ok(catalog) => catalog,
        Err(error) => {
            let _ = writeln!(err, "stache: {error}");
            return ExitCode::FAILURE;
        }
    };
    stache_cli::run_with_io(args, &configurations, &commands, environment, ansi, out, err)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use stache_sdk::AppEnvironment;
    use stache_sdk::config::ConfigEnvironment;

    use super::*;

    fn environment(home: &Path, temporary: &Path) -> CliEnvironment {
        CliEnvironment::new(
            ConfigEnvironment {
                xdg_config_home: None,
                home: Some(home.to_path_buf()),
            },
            AppEnvironment {
                home: Some(home.to_path_buf()),
                temporary: Some(temporary.to_path_buf()),
            },
        )
    }

    #[test]
    fn a_non_zero_host_exit_is_a_cli_failure() {
        assert!(finish_result(0, None).is_ok());
        assert!(finish_result(0, Some(1)).is_err());
        assert!(finish_result(0, Some(7)).is_err());
        assert!(finish_result(1, None).is_err());
        assert!(finish_result(2, Some(0)).is_err());
        assert!(finish_result(0, Some(0)).is_ok());
    }

    #[test]
    fn startup_measurement_reports_milliseconds_and_webviews() {
        assert_eq!(
            tray_ready_message(Duration::from_millis(123), 0),
            "startup: tray ready after 123 ms, webviews=0"
        );
    }

    #[test]
    fn desktop_identity_and_window_policy_are_isolated() {
        // The base config holds the release identity; tests compile as debug,
        // so the runtime paths use the development identity.
        let config = super::context();
        assert_eq!(config.config().identifier, stache_sdk::RELEASE_IDENTITY);
        assert_eq!(stache_sdk::IDENTITY, stache_sdk::DEVELOPMENT_IDENTITY);
        assert!(config.config().app.windows.is_empty());
    }

    #[test]
    fn validation_and_help_precede_every_desktop_choice() {
        let root = tempfile::tempdir().expect("root");
        for executable in [
            "/usr/local/bin/stache",
            "/Applications/Next.app/Contents/MacOS/stache",
        ] {
            for (args, expected) in [
                (vec!["stache", "--config"], 2),
                (vec!["stache", "--desktop", "--garbage"], 2),
                (vec!["stache", "--garbage"], 2),
                (vec!["stache", "--desktop", "--help"], 0),
                (vec!["stache", "--version"], 0),
            ] {
                let code = dispatch(
                    args.into_iter().map(OsString::from),
                    Path::new(executable),
                    &environment(root.path(), root.path()),
                    false,
                    &mut Vec::new(),
                    &mut Vec::new(),
                    |_| panic!("desktop must not start"),
                );
                assert_eq!(code, ExitCode::from(expected));
            }
        }
    }

    #[test]
    fn valid_desktop_choices_receive_the_selected_config_directory() {
        let root = tempfile::tempdir().expect("root");
        let selected = root.path().join("selected");
        for (executable, command) in [
            ("/usr/local/bin/stache", vec![]),
            ("/usr/local/bin/stache", vec!["--desktop"]),
            ("/Applications/Next.app/Contents/MacOS/stache", vec!["schema"]),
        ] {
            let mut args = vec![
                OsString::from("stache"),
                OsString::from("--config"),
                selected.clone().into_os_string(),
            ];
            args.extend(command.into_iter().map(OsString::from));
            let code = dispatch(
                args,
                Path::new(executable),
                &environment(root.path(), root.path()),
                false,
                &mut Vec::new(),
                &mut Vec::new(),
                |paths| {
                    assert_eq!(paths.directory(), selected);
                    Ok(())
                },
            );
            assert_eq!(code, ExitCode::SUCCESS);
        }
    }

    #[test]
    fn desktop_mode_does_not_hold_the_process_streams() {
        let root = tempfile::tempdir().expect("temp dir");
        let args = [
            OsString::from("stache"),
            OsString::from("--desktop"),
            OsString::from("--config"),
            root.path().as_os_str().to_owned(),
        ];
        let code = run_main_with(args.to_vec(), Path::new("/usr/local/bin/stache"), |_| {
            // A host thread logging while the desktop runs must not block.
            let (done, finished) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = writeln!(std::io::stderr(), "background log line");
                let _ = writeln!(std::io::stdout(), "background output line");
                let _ = done.send(());
            });
            finished
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| "a background thread blocked on a process stream".to_owned())
        });
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[test]
    fn builtins_never_start_the_desktop() {
        let root = tempfile::tempdir().expect("temp dir");
        let started = AtomicBool::new(false);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            ["stache", "cache", "path"].map(OsString::from),
            Path::new("/usr/local/bin/stache"),
            &environment(root.path(), root.path()),
            false,
            &mut out,
            &mut err,
            |_| {
                started.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        assert_eq!(code, ExitCode::SUCCESS, "{err:?}");
        assert!(!started.load(Ordering::SeqCst));
        assert!(
            String::from_utf8(out).expect("utf-8").starts_with(
                root.path()
                    .canonicalize()
                    .expect("canonical")
                    .join("Library")
                    .to_str()
                    .expect("utf-8")
            )
        );
    }

    #[test]
    fn desktop_mode_calls_only_the_desktop_entry_point() {
        let root = tempfile::tempdir().expect("temp dir");
        let started = AtomicBool::new(false);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = dispatch(
            ["stache"].map(OsString::from),
            Path::new("/usr/local/bin/stache"),
            &environment(root.path(), root.path()),
            false,
            &mut out,
            &mut err,
            |_| {
                started.store(true, Ordering::SeqCst);
                Err("sentinel".to_owned())
            },
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert!(started.load(Ordering::SeqCst));
        assert_eq!(String::from_utf8(err).expect("utf-8"), "stache: sentinel\n");
    }
}
