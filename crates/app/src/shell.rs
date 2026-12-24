//! The tray shell: one GPUI window, one tray icon, and the actions they share.

use gpui_kit::base::Tabs as SurfaceTabs;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::scroll::ScrollableMask;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_tray::{Icon, Tray};

use crate::connection::ConnectionModel;
use crate::dashboard::{Dashboard, DashboardEvent};
use crate::diagnostics::DiagnosticsModel;
use crate::diagnostics_view::DiagnosticsView;
use crate::engine::EngineModel;
use crate::failed_view::FailedView;
use crate::logs_view::LogsView;
use crate::paths::AppPaths;
use crate::review_view::ReviewView;
use crate::settings::SettingsStore;
use crate::settings_view::{PAGE_UPDATES, SettingsView};
use crate::store::StoreModel;
use crate::tab::Tab;
use crate::update::{INTERVAL, Release, UpdateModel};
use crate::upload::UploadModel;
use crate::upload_view::UploadView;
use sync_core::connection::{ConnectionState, ServerProfile};
use sync_core::status::{Activity, PauseReason};
use sync_core::store::FolderCounts;

use std::sync::{Arc, Mutex};

actions!(
    immich_sync,
    [
        Show,
        Hide,
        Quit,
        Pause,
        Resume,
        SyncNow,
        About,
        Minimize,
        ShowUpdatePane
    ]
);

/// Global holding the tray icon so [`Quit`] can remove it.
struct TrayHandle(Tray);
impl Global for TrayHandle {}

/// The in-flight main-window open task, if one has not resolved yet.
///
/// Holding the task keeps it alive; removing the global drops and cancels it,
/// which is how [`hide_window`] cancels a Show whose window has not appeared.
struct WindowOpening {
    id: u64,
    cancelled: bool,
    _task: Task<gpui_kit::Result<(AnyWindowHandle, Entity<AppShell>)>>,
}
impl Global for WindowOpening {}

/// Identifies each main-window open so an orphaned open can remove its own
/// window if a hide cancelled it before it resolved.
static NEXT_WINDOW_OPEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Actions to run against the main shell once its window opens.
///
/// `About` and the tray's Updates item request a surface while the window may
/// still be opening; they are queued here and drained by the build closure.
type WindowOpenAction = Box<dyn FnOnce(Entity<AppShell>, &mut App)>;

struct WindowOpenActions(Vec<WindowOpenAction>);
impl Global for WindowOpenActions {}

/// Installs the shell: the window actions, the app-level connection model, and
/// the app-scoped tray observer (R1.4).
///
/// Call it once, after [`gpui_kit::init`].
pub fn init(cx: &mut App) {
    // The tray owns the process lifetime: closing the window must not quit.
    // Without this, GPUI quits when the last window closes on Windows and
    // Linux, which would end the tray app.
    cx.set_quit_mode(QuitMode::Explicit);
    // A system notification needs an identity on Windows (the AppUserModelID)
    // and on the test platform, so it is set before any can be posted (R5.4,
    // R10.1). It must match the packager identifier: the NSIS installer stamps
    // shortcuts with that identifier, and a pin or toast only resolves to them
    // when the two agree.
    cx.set_app_identity(crate::BUNDLE_ID, "Immich Sync");
    cx.on_action(show)
        .on_action(hide)
        .on_action(quit)
        .on_action(pause)
        .on_action(resume)
        .on_action(sync_now)
        // The macOS menu bar's own items; nothing else dispatches them, so
        // registering the handlers everywhere leaves Linux and Windows alone.
        .on_action(about)
        .on_action(minimize)
        // The tray's and the app menu's way into the Updates page (R12).
        .on_action(show_update_pane);
    // The macOS menu bar and the shortcuts it advertises (issue #64). The keys
    // are bound before the bar is built: an item draws its key equivalent from
    // the keymap, and GPUI has no `OsAction` for Quit or Close. With no context
    // they apply everywhere; the Edit items carry the inputs' own actions, so
    // `cmd-x/c/v/a` still dispatch to the focused field's handlers.
    #[cfg(target_os = "macos")]
    {
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-w", Hide, None),
        ]);
        cx.set_menus(app_menu(cx));
    }
    let connection = install_connection_with(cx, show_connection_on_tray);
    install_models(cx, connection);
}

/// The app-level handle to the one connection model (R1.4).
///
/// The model is app state, not window state: hiding the window must not stop
/// the tray tooltip from following state transitions. The engine state that
/// later tickets push to the tray attaches here too.
struct ConnectionHandle(Entity<ConnectionModel>);
impl Global for ConnectionHandle {}

/// The one connection model, created by [`init`].
///
/// # Panics
///
/// Panics when [`init`] has not run.
#[must_use]
pub fn connection(cx: &App) -> Entity<ConnectionModel> {
    cx.global::<ConnectionHandle>().0.clone()
}

/// The app-level handle to the one manual-upload model (issue #5).
struct UploadHandle(Entity<UploadModel>);
impl Global for UploadHandle {}

/// The one manual-upload model, created by [`init`].
///
/// # Panics
///
/// Panics when [`init`] has not run.
#[must_use]
pub fn upload(cx: &App) -> Entity<UploadModel> {
    cx.global::<UploadHandle>().0.clone()
}

/// The app-level handle to the one engine model (issue #6).
struct EngineHandle(Entity<EngineModel>);
impl Global for EngineHandle {}

/// The one engine model, created by [`init`].
///
/// # Panics
///
/// Panics when [`init`] has not run.
#[must_use]
pub fn engine(cx: &App) -> Entity<EngineModel> {
    cx.global::<EngineHandle>().0.clone()
}

/// The app-level handle to the one update check (R12).
struct UpdateHandle(Entity<UpdateModel>);
impl Global for UpdateHandle {}

/// The app-level handle to the one shared state store.
struct StoreHandle(Entity<StoreModel>);
impl Global for StoreHandle {}

/// The one shared store model, created by [`init`].
///
/// # Panics
///
/// Panics when [`init`] has not run.
#[must_use]
pub fn store(cx: &App) -> Entity<StoreModel> {
    cx.global::<StoreHandle>().0.clone()
}

/// The last tooltip written to the tray, so the 250 ms status poll does not
/// call the platform with an unchanged string.
struct TrayTooltip(Mutex<String>);
impl Global for TrayTooltip {}

/// Creates the shared store, the engine, and the manual-upload model at App
/// scope (N2, N4).
///
/// The database opens off the UI thread in [`StoreModel`]; the engine starts
/// when the store and a credential are both ready.
pub fn install_models(
    cx: &mut App,
    connection: Entity<ConnectionModel>,
) -> (Entity<StoreModel>, Entity<EngineModel>) {
    let paths = AppPaths::resolve().unwrap_or_else(|error| {
        eprintln!("immich-sync: could not resolve the state location: {error:#}");
        AppPaths::fallback()
    });
    let store = cx.new(|cx| StoreModel::open(&paths, cx));
    let engine = cx.new(|cx| EngineModel::new(connection.clone(), store.clone(), &paths, cx));
    let upload = cx.new(|cx| UploadModel::new(connection, store.clone(), cx));
    // The check reads the switch and the dismissal from the file it writes
    // through the settings view, which keeps the file's one writer (R12).
    let saved = SettingsStore::open(paths.config_file.clone());
    let settings = saved.settings().clone();
    let updates = cx.new(|_| {
        UpdateModel::new(
            Arc::new(crate::update::GitHubSource::new()),
            INTERVAL,
            settings.check_for_updates,
            settings.dismissed_update.clone(),
        )
    });
    cx.set_global(StoreHandle(store.clone()));
    cx.set_global(EngineHandle(engine.clone()));
    cx.set_global(UploadHandle(upload.clone()));
    cx.set_global(UpdateHandle(updates.clone()));
    cx.set_global(TrayTooltip(Mutex::new(String::new())));
    // The tooltip follows the engine's live activity as well as the connection.
    cx.observe(&engine, |_, cx| show_status_on_tray(cx))
        .detach();
    // The two menus are the surfaces that outlive the window, so they follow
    // the release as it arrives and as it is dismissed (R12).
    cx.observe(&updates, |_, cx| show_update_on_menus(cx))
        .detach();
    (store, engine)
}

/// Runs the update check the settings file asks for (R12).
///
/// Called by the real boot path only: a test boots the shell without it, so no
/// test run reaches GitHub.
pub fn start_updates(cx: &mut App) {
    let Some(handle) = cx.try_global::<UpdateHandle>() else {
        tracing::error!("the update check is not installed, so the startup check did not run");
        return;
    };
    let updates = handle.0.clone();
    updates.update(cx, |model, cx| model.start(cx));
}

/// Rebuilds the menus that can name an available release (R12).
///
/// Vendored `gpui-tray` 0.3.0 runs its menu closure when the tray is built and
/// again after the icon is activated or one of its items is clicked
/// (`vendor/gpui-tray/src/tray.rs:332,348`); it has no callback for the moment
/// the menu opens. So the state that decides the item is pushed here, when it
/// changes, and the menus are already right when the user next opens one.
fn show_update_on_menus(cx: &mut App) {
    if let Some(tray) = cx.try_global::<TrayHandle>() {
        let tray = tray.0.clone();
        if let Err(error) = tray.refresh_menu(cx) {
            // The item is then stale until the next activation rebuilds the
            // menu, so the reason belongs in the log, not nowhere.
            tracing::warn!(
                error = %error,
                "could not rebuild the tray menu for the update item"
            );
        }
    }
    #[cfg(target_os = "macos")]
    cx.set_menus(app_menu(cx));
}

/// Creates the connection model and registers the tray observer at App scope.
///
/// `present` is the production [`show_connection_on_tray`]; the parameter lets
/// a test record what the app scope pushes without a native tray.
fn install_connection_with(
    cx: &mut App,
    present: impl Fn(&ConnectionState, &mut App) + 'static,
) -> Entity<ConnectionModel> {
    let connection = cx.new(|_| {
        ConnectionModel::new(
            ServerProfile::default(),
            crate::credentials::CredentialStoreProvider::new(
                crate::credentials::platform_credential_store,
            ),
        )
    });
    cx.set_global(ConnectionHandle(connection.clone()));
    // App scope, not the window's view context: `hide_window` drops the root
    // view, and a window-scoped observer would die with it (R1.4).
    cx.observe(&connection, move |connection, cx| {
        present(&connection.read(cx).state().clone(), cx);
    })
    .detach();
    connection
}

fn show(_: &Show, cx: &mut App) {
    show_window(cx);
}

fn hide(_: &Hide, cx: &mut App) {
    hide_window(cx);
}

fn pause(_: &Pause, cx: &mut App) {
    with_engine(cx, |engine, cx| engine.pause(cx));
}

fn resume(_: &Resume, cx: &mut App) {
    with_engine(cx, |engine, cx| engine.resume(cx));
}

fn sync_now(_: &SyncNow, cx: &mut App) {
    // #56: the tray runs the same model call the dashboard does, so the window
    // reports the click. A native menu cannot paint the reason a click could
    // not scan; the window is where that answer belongs.
    with_engine(cx, |engine, cx| {
        let _ = engine.sync_now(cx);
    });
}

/// Runs `change` on the app-scoped engine, when one exists.
fn with_engine(cx: &mut App, change: impl FnOnce(&mut EngineModel, &mut Context<EngineModel>)) {
    if let Some(handle) = cx.try_global::<EngineHandle>() {
        let engine = handle.0.clone();
        engine.update(cx, change);
    }
}

fn quit(_: &Quit, cx: &mut App) {
    if cx.has_global::<TrayHandle>() {
        let tray = cx.global::<TrayHandle>().0.clone();
        let _ = tray.close(cx);
    }
    cx.quit();
}

/// About opens the Diagnostics surface for the same reason it exists: version,
/// git revision, and paths, without a dialog this app does not have.
fn about(_: &About, cx: &mut App) {
    with_main_window(cx, |shell, cx| {
        shell.update(cx, |shell, cx| shell.show(ViewMode::Diagnostics, cx));
    });
}

/// The tray's and the app menu's entry point: the Updates page (R12).
///
/// The page is inside the settings surface, so this is the same two steps
/// [`AppShell::show_filtered`] takes for Failed and Review.
fn show_update_pane(_: &ShowUpdatePane, cx: &mut App) {
    with_main_window(cx, |shell, cx| {
        shell.update(cx, |shell, cx| shell.show_update(cx));
    });
}

/// Window > Minimize. [`show_window`] does not undo it: `minimize_window` is
/// `miniaturize:`, and `activate_window()` is only `makeKeyAndOrderFront:`,
/// which does not deminiaturize. gpui exposes no deminiaturize, so after this
/// item, the tray's Show and a Dock click leave the window minimized; only the
/// Dock tile or the Window menu's list restores it (known limit, #64).
fn minimize(_: &Minimize, cx: &mut App) {
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, _| window.minimize_window());
    }
}

/// Brings the main window to the front, opening it if it was closed.
pub fn show_window(cx: &mut App) {
    with_main_window(cx, |_, _| {});
}

/// Runs `action` against the main shell, opening the window when it is closed.
fn with_main_window(cx: &mut App, action: impl FnOnce(Entity<AppShell>, &mut App) + 'static) {
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, _| window.activate_window());
        cx.refresh_windows();
        // `gpui_kit::open_window` wraps every window in its `Root`; the shell
        // is the view inside it.
        let shell = window
            .update(cx, |root, _, cx| {
                root.downcast::<base::Root>()
                    .ok()
                    .and_then(|root| root.read(cx).view().clone().downcast::<AppShell>().ok())
            })
            .ok()
            .flatten();
        if let Some(shell) = shell {
            action(shell, cx);
        }
    } else if cx.has_global::<WindowOpening>() {
        cx.update_global::<WindowOpening, _>(|opening, _| opening.cancelled = false);
        if cx.has_global::<WindowOpenActions>() {
            cx.update_global::<WindowOpenActions, _>(|actions, _| actions.0.push(Box::new(action)));
        } else {
            cx.set_global(WindowOpenActions(vec![Box::new(action)]));
        }
    } else if let Err(error) = open_main_window_with(cx, action) {
        tracing::error!(
            error = %format!("{error:#}"),
            "could not reopen the main window"
        );
    }
}

/// Closes the main window. The process stays alive in the tray.
///
/// GPUI has no cross-platform window hide, so hide closes the window and
/// `show_window` opens a fresh one. The user sees the same show/hide behaviour.
pub fn hide_window(cx: &mut App) {
    if cx.has_global::<WindowOpening>() {
        cx.update_global::<WindowOpening, _>(|opening, _| opening.cancelled = true);
        if cx.has_global::<WindowOpenActions>() {
            cx.remove_global::<WindowOpenActions>();
        }
    }
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, _| window.remove_window());
        cx.refresh_windows();
    }
}

/// The main window's bounds and limits: compact by default, resizable from
/// every edge and corner, and never smaller than the narrowest surface still
/// lays out at (issues #26 and #75).
#[must_use]
pub fn main_window_options(cx: &App) -> WindowOptions {
    WindowOptions {
        // Centred on the primary display's visible bounds, so the taskbar
        // cannot cover the window (issue #26).
        window_bounds: Some(WindowBounds::centered(None, size(px(900.), px(650.)), cx)),
        is_resizable: true,
        // The narrowest surface's layout sets this floor, not the surface
        // switch (#75): the switch scrolls its seven tabs instead of clipping
        // them, so the labels no longer hold the window open. 520 px is the
        // width the widest row of any surface still fits in, the Dashboard's
        // header, whose title block beside the Sync now and Pause buttons needs
        // 509 px; 480 px is the height the Logs surface's cards keep their
        // floors at in their narrowest wrap (#54). `tests/it/shell.rs` stands at
        // exactly this size, so a layout that outgrows it fails there.
        window_min_size: Some(size(px(520.), px(480.))),
        ..Default::default()
    }
}

/// Opens the main window with the dashboard and settings views.
///
/// The window opens asynchronously; a platform failure is logged when the
/// open task resolves.
///
/// # Errors
///
/// Returns an error when the shell globals have not been installed.
pub fn open_main_window(cx: &mut App) -> anyhow::Result<()> {
    open_main_window_with(cx, |_, _| {})
}

/// Opens the main window, running `action` against its shell once built.
///
/// # Errors
///
/// Returns an error when the shell globals have not been installed.
fn open_main_window_with(
    cx: &mut App,
    action: impl FnOnce(Entity<AppShell>, &mut App) + 'static,
) -> anyhow::Result<()> {
    let Some(connection) = cx
        .try_global::<ConnectionHandle>()
        .map(|handle| handle.0.clone())
    else {
        anyhow::bail!("the shell is not installed; call shell::init before opening a window");
    };
    let Some(upload) = cx
        .try_global::<UploadHandle>()
        .map(|handle| handle.0.clone())
    else {
        anyhow::bail!("the shell is not installed; call shell::init before opening a window");
    };
    let engine = cx
        .try_global::<EngineHandle>()
        .map(|handle| handle.0.clone())
        .ok_or_else(|| anyhow::anyhow!("the engine is not installed"))?;
    let store = cx
        .try_global::<StoreHandle>()
        .map(|handle| handle.0.clone())
        .ok_or_else(|| anyhow::anyhow!("the state store is not installed"))?;
    let updates = cx
        .try_global::<UpdateHandle>()
        .map(|handle| handle.0.clone())
        .ok_or_else(|| anyhow::anyhow!("the update check is not installed"))?;
    let mut actions = if cx.has_global::<WindowOpenActions>() {
        cx.remove_global::<WindowOpenActions>().0
    } else {
        Vec::new()
    };
    actions.push(Box::new(action));
    cx.set_global(WindowOpenActions(actions));

    let open_id = NEXT_WINDOW_OPEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let opening = gpui_kit::open_window(main_window_options(cx), cx, move |window, cx| {
        // The connection state is one entity both surfaces read, so the
        // dashboard's global card follows a sign-in from the settings form,
        // and reopening the window after a hide reuses the same state.
        let dashboard = cx.new(|cx| Dashboard::with_engine(engine.clone(), window, cx));
        let settings = cx.new(|cx| {
            SettingsView::from_environment(window, cx, connection.clone(), updates.clone())
        });
        // The Limits card pushes a change straight to the running engine
        // (R7.1, R7.2), and the Tagging section follows its tag state (R3.7).
        settings.update(cx, |view, cx| view.set_engine(engine.clone(), cx));
        let upload_view = cx.new(|cx| UploadView::new(upload.clone(), window, cx));
        let failed_view = cx.new(|cx| FailedView::new(engine.clone(), window, cx));
        let diagnostics_model = cx.new(|cx| {
            DiagnosticsModel::new(
                store.clone(),
                engine.clone(),
                connection.clone(),
                crate::debug_bundle::bundle_directory(),
                cx,
            )
        });
        let diagnostics_view = cx.new(|cx| DiagnosticsView::new(diagnostics_model, cx));
        let review_view = cx.new(|cx| ReviewView::new(engine.clone(), window, cx));
        let shell = cx.new(|cx| {
            AppShell::new(
                dashboard,
                settings,
                upload_view,
                failed_view,
                diagnostics_view,
                review_view,
                connection,
                cx,
            )
        });
        let actions = if cx.has_global::<WindowOpenActions>() {
            cx.remove_global::<WindowOpenActions>().0
        } else {
            Vec::new()
        };
        for action in actions {
            action(shell.clone(), cx);
        }
        crate::theme::follow_system_theme(window, cx);
        shell
    });
    let task = cx.spawn(async move |cx| {
        let result = opening.await;
        let state = cx.update(|cx| {
            if !cx.has_global::<WindowOpening>() {
                return None;
            }
            let cancelled = cx.update_global::<WindowOpening, _>(|opening, _| {
                (opening.id == open_id).then_some(opening.cancelled)
            })?;
            cx.remove_global::<WindowOpening>();
            if result.is_err() && cx.has_global::<WindowOpenActions>() {
                cx.remove_global::<WindowOpenActions>();
            }
            Some(cancelled)
        });
        if state != Some(false)
            && let Ok((window, _)) = &result
        {
            cx.update(|cx| {
                let _ = window.update(cx, |_, window, _| window.remove_window());
                cx.refresh_windows();
            });
        }
        if let Err(error) = &result {
            tracing::error!(
                error = %format!("{error:#}"),
                "could not open the main window"
            );
        }
        result
    });
    cx.set_global(WindowOpening {
        id: open_id,
        cancelled: false,
        _task: task,
    });
    Ok(())
}

/// Which surface the main window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    /// The status dashboard.
    Dashboard,
    /// The settings surface.
    Settings,
    /// The manual one-file upload.
    Upload,
    /// The parked items and their manual retry (R6.5).
    Failed,
    /// The missing files and their keep-or-trash decision (R5.3).
    Review,
    /// The log file and its level control (R10.3).
    Logs,
    /// The server, the state database, and the throughput (R10.2, R10.4).
    Diagnostics,
}

impl ViewMode {
    /// Every surface, in the order the switch shows them.
    const ALL: [Self; 7] = [
        Self::Dashboard,
        Self::Upload,
        Self::Failed,
        Self::Review,
        Self::Settings,
        Self::Logs,
        Self::Diagnostics,
    ];

    /// The element id this surface's tab carries.
    ///
    /// The tests that click their way to one surface find the switch by these
    /// ids, so they are part of the surface's contract, not a rendering detail.
    const fn nav_id(self) -> &'static str {
        match self {
            Self::Dashboard => "nav-dashboard",
            Self::Upload => "nav-upload",
            Self::Failed => "nav-failed",
            Self::Review => "nav-review",
            Self::Settings => "nav-settings",
            Self::Logs => "nav-logs",
            Self::Diagnostics => "nav-diagnostics",
        }
    }

    /// The tab's label, which is also what assistive technology announces.
    const fn label(self) -> &'static str {
        match self {
            Self::Dashboard => "Dashboard",
            Self::Upload => "Upload",
            Self::Failed => "Failed items",
            Self::Review => "Review",
            Self::Settings => "Settings",
            Self::Logs => "Logs",
            Self::Diagnostics => "Diagnostics",
        }
    }

    /// This surface's place in the switch, counted from zero.
    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|mode| *mode == self)
            .expect("every ViewMode is in ViewMode::ALL")
    }
}

/// The environment variable that pins a folder detail open (#43).
///
/// Set it to a source folder's stored path and the dashboard opens that
/// folder's detail once the store has loaded it, so a screenshot run captures
/// the dialog. A product run never sets it.
pub const FORCE_DETAIL_ENV: &str = "IMMICH_SYNC_FOLDER_DETAIL";

/// The element id of the wrapper around the strip the surface switch's tabs
/// scroll in.
///
/// It sits at the same bounds as the `nav-switch` scroller inside it and hosts
/// the wheel mask, so it is what a wheel over the switch scrolls; the clipping
/// is that scroller's own. It names the switch's viewport rather than any one
/// surface.
const NAV_STRIP: &str = "nav-tabs";

/// The ids of the fades that say the strip continues past an edge.
const FADE_LEFT: &str = "nav-fade-left";
const FADE_RIGHT: &str = "nav-fade-right";

/// The room the strip keeps inside its clip for the tabs' focus ring.
///
/// [`ThemeStyled::focus_ring_style`] paints the ring 3 px outside the tab, and
/// the strip clips, so the strip pads the tabs by this much on every side and a
/// reveal stops this far from the edge instead of flush: 4 px is the ring and
/// one more.
const TAB_ROOM: Pixels = px(4.);

/// The environment variable that pins the visible surface.
///
/// Set it to `dashboard`, `settings`, `upload`, `failed`, `review`, `logs`, or
/// `diagnostics` to open the window on that surface and skip the observer that
/// would otherwise decide. A screenshot run uses it so the capture is
/// reproducible.
pub const FORCE_VIEW_ENV: &str = "IMMICH_SYNC_VIEW";

/// The surface a pinned value names, when one is set.
#[must_use]
pub fn forced_view() -> Option<ViewMode> {
    view_for_name(std::env::var(FORCE_VIEW_ENV).ok()?.as_str())
}

/// The surface a value names, when it names one.
#[must_use]
pub fn view_for_name(value: &str) -> Option<ViewMode> {
    match value {
        "dashboard" => Some(ViewMode::Dashboard),
        "settings" => Some(ViewMode::Settings),
        "upload" => Some(ViewMode::Upload),
        "failed" => Some(ViewMode::Failed),
        "review" => Some(ViewMode::Review),
        "logs" => Some(ViewMode::Logs),
        "diagnostics" => Some(ViewMode::Diagnostics),
        _ => None,
    }
}

/// The main window's view: a view switch above the dashboard, the settings, the
/// upload, the logs, or the diagnostics.
pub struct AppShell {
    mode: ViewMode,
    /// Where the switch's tabs are scrolled to. The strip scrolls instead of
    /// clipping its tabs, so the tab of the surface on screen has to be brought
    /// into sight at a narrow window (#75).
    nav_scroll: ScrollHandle,
    /// The tab the switch still owes the user a look at, and how many frames it
    /// has asked for. A reveal needs the strip's own layout, which arrives a
    /// frame after the surface it follows.
    reveal: Option<usize>,
    reveal_tries: u8,
    /// The tab that held the keyboard in the last frame, so a tab is only
    /// scrolled to when the keyboard moves and not on every repaint, which
    /// would undo the user's own scrolling.
    focused_tab: Option<usize>,
    /// The strip's width in the last frame. A resize re-clips it, and the
    /// surface on screen must stay on it; a wheel does not, so the user's own
    /// scrolling survives.
    strip_width: Option<Pixels>,
    dashboard: Entity<Dashboard>,
    settings: Entity<SettingsView>,
    logs: Entity<LogsView>,
    upload: Entity<UploadView>,
    failed: Entity<FailedView>,
    diagnostics: Entity<DiagnosticsView>,
    review: Entity<ReviewView>,
    _connection: Entity<ConnectionModel>,
    _connection_subscription: Subscription,
    _dashboard_subscription: Subscription,
}

impl AppShell {
    /// A shell that starts on the dashboard, or on the surface
    /// [`FORCE_VIEW_ENV`] pins, and mirrors the connection state onto the
    /// global status card (R8.1).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dashboard: Entity<Dashboard>,
        settings: Entity<SettingsView>,
        upload: Entity<UploadView>,
        failed: Entity<FailedView>,
        diagnostics: Entity<DiagnosticsView>,
        review: Entity<ReviewView>,
        connection: Entity<ConnectionModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        // The tray is observed at App scope in `install_connection_with`, so
        // it keeps working while this window (and this observer) is gone.
        let subscription = cx.observe(&connection, |this, connection, cx| {
            let summary = connection.read(cx).summary();
            this.dashboard.update(cx, |dashboard, cx| {
                dashboard.set_connection(Some(summary), cx)
            });
        });
        let summary = connection.read(cx).summary();
        dashboard.update(cx, |dashboard, cx| {
            dashboard.set_connection(Some(summary), cx);
        });
        let logs = cx.new(|cx| LogsView::new(settings.clone(), cx));
        let mode = forced_view().unwrap_or(ViewMode::Dashboard);
        // A pinned Logs surface is on screen from the first frame, so its live
        // tail starts with it.
        if mode == ViewMode::Logs {
            logs.update(cx, |logs, cx| logs.set_visible(true, cx));
        }
        // #43: the folder detail cannot switch surfaces itself, so the
        // dashboard reports the request and the shell opens it.
        let dashboard_subscription = cx.subscribe(
            &dashboard,
            |this, _dashboard, event: &DashboardEvent, cx| {
                let DashboardEvent::OpenView(mode, folder) = event;
                this.show_filtered(*mode, folder.clone(), cx);
            },
        );
        let mut shell = Self {
            mode,
            nav_scroll: ScrollHandle::new(),
            reveal: None,
            reveal_tries: 0,
            focused_tab: None,
            strip_width: None,
            dashboard,
            settings,
            logs,
            upload,
            failed,
            diagnostics,
            review,
            _connection: connection,
            _connection_subscription: subscription,
            _dashboard_subscription: dashboard_subscription,
        };
        // A pinned surface (#43, #75) can be one of the last tabs, so the switch
        // starts out owing it a look: at a narrow window its tab is past the
        // strip's edge until the strip scrolls to it.
        shell.want_tab(shell.mode.index());
        shell
    }

    /// The visible surface.
    #[must_use]
    pub fn mode(&self) -> ViewMode {
        self.mode
    }

    /// The dashboard, so a test can drive the folder detail it owns (#43).
    #[must_use]
    pub fn dashboard(&self) -> Entity<Dashboard> {
        self.dashboard.clone()
    }

    /// Switches the visible surface.
    pub fn show(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.mode != mode {
            self.mode = mode;
            // The live tail reads only while its surface is on screen, so the
            // shell starts it on the way in and stops it on the way out
            // (R10.3).
            self.logs
                .update(cx, |logs, cx| logs.set_visible(mode == ViewMode::Logs, cx));
            self.want_tab(mode.index());
        }
        cx.notify();
    }

    /// Asks the switch to bring tab `ix` into sight.
    ///
    /// The strip scrolls rather than clips, so at a window too narrow for the
    /// seven labels the tab of the surface on screen could sit past the strip's
    /// edge; the tray, a pinned surface, and a folder-detail link all switch
    /// without the pointer ever touching the switch (#75). The scroll itself
    /// waits for the strip's layout, which [`Self::switch`] applies.
    fn want_tab(&mut self, ix: usize) {
        self.reveal = Some(ix);
        self.reveal_tries = 0;
    }

    /// Whether the tab at `ix` lay wholly inside the strip in the last frame.
    fn tab_in_sight(&self, ix: usize) -> bool {
        let Some(tab) = self.nav_scroll.bounds_for_item(ix) else {
            // The strip has not laid out yet, so nothing is known to be in
            // sight.
            return false;
        };
        let strip = self.nav_scroll.bounds();
        let left = tab.origin.x + self.nav_scroll.offset().x;
        let strip_left = strip.origin.x + TAB_ROOM;
        let strip_right = strip.origin.x + strip.size.width - TAB_ROOM;
        left >= strip_left - px(0.5) && left + tab.size.width <= strip_right + px(0.5)
    }

    /// Scrolls the strip the least it can and still shows tab `ix` with room for
    /// its focus ring.
    ///
    /// [`ScrollHandle::scroll_to_item`] would stop the tab flush against the
    /// strip's edge, which cuts off the ring drawn outside it, so the offset is
    /// set to keep [`TAB_ROOM`] instead.
    fn scroll_tab_into_sight(&self, ix: usize) {
        let Some(tab) = self.nav_scroll.bounds_for_item(ix) else {
            // The strip has not laid out yet; the next frame has its bounds.
            return;
        };
        let strip = self.nav_scroll.bounds();
        let offset = self.nav_scroll.offset();
        let x = if tab.left() + offset.x < strip.left() + TAB_ROOM {
            strip.left() + TAB_ROOM - tab.left()
        } else if tab.right() + offset.x > strip.right() - TAB_ROOM {
            strip.right() - TAB_ROOM - tab.right()
        } else {
            return;
        };
        let max = self.nav_scroll.max_offset().x;
        self.nav_scroll
            .set_offset(point(x.clamp(-max, px(0.)), offset.y));
    }

    /// Opens the Updates page: the tray's and the app menu's entry point (R12).
    pub fn show_update(&mut self, cx: &mut Context<Self>) {
        self.settings
            .update(cx, |view, cx| view.show_page(PAGE_UPDATES, cx));
        self.show(ViewMode::Settings, cx);
    }

    /// Opens a list view narrowed to one source folder (#41).
    ///
    /// The folder detail calls this to link into the failed items or the
    /// deletion review for its folder (#43). A surface without a folder filter
    /// ignores the folder and simply opens.
    pub fn show_filtered(&mut self, mode: ViewMode, folder: String, cx: &mut Context<Self>) {
        match mode {
            ViewMode::Failed => self
                .failed
                .update(cx, |view, cx| view.select_folder(folder, cx)),
            ViewMode::Review => self
                .review
                .update(cx, |view, cx| view.select_folder(folder, cx)),
            _ => {}
        }
        self.show(mode, cx);
    }

    /// The Logs surface. Its live tail runs only while [`Self::show`] has it
    /// visible.
    #[must_use]
    pub fn logs(&self) -> Entity<LogsView> {
        self.logs.clone()
    }

    /// The surface switch: one tab per surface, in a strip that scrolls when the
    /// window is too narrow for all seven labels (#75).
    ///
    /// Every tab is its own tab stop, so the keyboard reaches every surface and
    /// Enter or Space shows it (GPUI turns a key on the focused element into a
    /// click). The tab of the surface on screen is filled and set in semibold,
    /// and reports itself as selected, so the selection is not colour alone.
    ///
    /// The tab that holds the keyboard wears the kit's focus ring, and the strip
    /// keeps room for it inside its clip, so the keyboard path is visible rather
    /// than only reachable.
    ///
    /// The tabs ride in the kit's [`SurfaceTabs`] list, but each one is its own
    /// element rather than a `base::Tab`: in 0.8.1 that tab observes itself
    /// before any caller can, so a caller's focus handle still makes it a tab
    /// stop but nothing can read focus back from it, and `component::TabBar`
    /// would rename it to its integer index and lose the stable id the
    /// per-surface tests click. The role, the label, the position, the selected
    /// state and the focus handle below are the ones `base::Tab` writes.
    fn switch(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (background, border) = (theme.background, theme.border);
        // The focus handles are claimed first: the tab loop below needs `cx` for
        // its listeners, and a tab's handle has to outlive that borrow.
        let focus: Vec<FocusHandle> = ViewMode::ALL
            .iter()
            .map(|mode| {
                window
                    .use_keyed_state(mode.nav_id(), cx, |_, cx| cx.focus_handle().tab_stop(true))
                    .read(cx)
                    .clone()
            })
            .collect();
        // The strip clips what does not fit, and a clipped tab clips its focus
        // ring with it, so the tab the keyboard moved to is scrolled into sight.
        let focused = focus.iter().position(|handle| handle.is_focused(window));
        if focused != self.focused_tab {
            self.focused_tab = focused;
            if let Some(ix) = focused {
                self.want_tab(ix);
            }
        }
        // A resize re-clips the strip around whatever the window now shows, so
        // the tab of the surface on screen is brought back into sight. The new
        // width also decides whether an edge hides a tab, and it is measured a
        // frame after the layout that gives it, so that frame is asked for —
        // the fade the strip draws from it would otherwise wait for whatever
        // repaints next.
        let width = self.nav_scroll.bounds().size.width;
        if self.strip_width != Some(width) {
            self.strip_width = Some(width);
            let view = window.current_view();
            window.on_next_frame(move |_, cx| cx.notify(view));
            let shown = self.mode.index();
            if !self.tab_in_sight(shown) {
                self.want_tab(shown);
            }
        }
        // A scroll request is applied by the strip's own prepaint, and the strip
        // does not know it overflows until it has laid out once, so the frame a
        // surface changes in drops its request. Asking for the next frame is
        // what turns the request into a scroll; the count stops a tab wider than
        // the strip from asking forever.
        if let Some(ix) = self.reveal {
            if self.tab_in_sight(ix) || self.reveal_tries >= 3 {
                self.reveal = None;
                self.reveal_tries = 0;
            } else {
                self.scroll_tab_into_sight(ix);
                self.reveal_tries += 1;
                let view = window.current_view();
                window.on_next_frame(move |_, cx| cx.notify(view));
            }
        }

        let mut tabs = Vec::with_capacity(ViewMode::ALL.len());
        for (ix, (mode, focus)) in ViewMode::ALL.iter().zip(&focus).enumerate() {
            let mode = *mode;
            tabs.push(
                Tab::new(
                    mode.nav_id(),
                    mode.label(),
                    mode == self.mode,
                    focus,
                    ix + 1,
                    ViewMode::ALL.len(),
                )
                .render(window, cx)
                .on_click(cx.listener(move |this, _, _, cx| this.show(mode, cx)))
                .into_any_element(),
            );
        }

        // Which edges of the strip have tabs hidden past them: the offset only
        // leaves zero by the wheel, a reveal, or a resize. Compared as `f32`
        // because a strip that fits leaves a zero here, and `Pixels` orders by
        // `total_cmp`, where `px(0.)` is greater than `-px(0.)`.
        let offset = f32::from(self.nav_scroll.offset().x);
        let room = f32::from(self.nav_scroll.max_offset().x);
        let hidden_left = offset < 0.;
        let hidden_right = offset > -room;

        div()
            .flex()
            .flex_row()
            .items_center()
            .px_6()
            // The bar's vertical space sits on the strip instead, so the tabs'
            // outward focus ring has room inside the strip's own clip; the bar
            // and the tabs are where they were.
            .py(TAB_ROOM)
            .bg(background)
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .id(NAV_STRIP)
                    .test_support()
                    .flex()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .child(
                        SurfaceTabs::new("nav-switch")
                            .flex()
                            .items_center()
                            .gap_1()
                            .flex_1()
                            .min_w_0()
                            // Room for the tabs' outward focus ring on every
                            // side; the strip clips, so the ring would otherwise
                            // lose its top and bottom band.
                            .px(TAB_ROOM)
                            .py(TAB_ROOM)
                            .overflow_x_scroll()
                            .track_scroll(&self.nav_scroll)
                            .children(tabs),
                    )
                    // A tab hidden past either edge is otherwise invisible, so
                    // a fade in the bar's own colour says the strip continues,
                    // the way the kit's tab bar keeps a neighbouring tab in
                    // sight; it sits over the strip rather than beside it, so
                    // the tabs stay the scroller's own children.
                    .when(hidden_left, |this| {
                        this.child(
                            div()
                                .id(FADE_LEFT)
                                .test_support()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w_6()
                                .bg(linear_gradient(
                                    90.,
                                    linear_color_stop(background, 0.),
                                    linear_color_stop(background.opacity(0.), 1.),
                                )),
                        )
                    })
                    .when(hidden_right, |this| {
                        this.child(
                            div()
                                .id(FADE_RIGHT)
                                .test_support()
                                .absolute()
                                .right_0()
                                .top_0()
                                .bottom_0()
                                .w_6()
                                .bg(linear_gradient(
                                    90.,
                                    linear_color_stop(background.opacity(0.), 0.),
                                    linear_color_stop(background, 1.),
                                )),
                        )
                    })
                    // Over the strip, not inside it, so a plain wheel's vertical
                    // lines scroll the tabs sideways the way the kit's tab bars
                    // do; tab indices stay the strip's own children.
                    .child(ScrollableMask::vertical_wheel(&self.nav_scroll)),
            )
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let background = theme.background;
        let foreground = theme.foreground;
        let content: AnyElement = match self.mode {
            ViewMode::Dashboard => self.dashboard.clone().into_any_element(),
            ViewMode::Settings => self.settings.clone().into_any_element(),
            ViewMode::Upload => self.upload.clone().into_any_element(),
            ViewMode::Failed => self.failed.clone().into_any_element(),
            ViewMode::Review => self.review.clone().into_any_element(),
            ViewMode::Logs => self.logs.clone().into_any_element(),
            ViewMode::Diagnostics => self.diagnostics.clone().into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(background)
            .text_color(foreground)
            .child(self.switch(window, cx))
            .child(content)
    }
}

/// Builds the tray icon and stores it for later actions.
///
/// # Errors
///
/// Returns an error when the platform cannot register the tray icon.
pub fn install_tray(cx: &mut App) -> gpui_tray::Result<()> {
    let builder = Tray::builder()
        .icon(icon()?)
        .tooltip("Immich Sync")
        .on_activate(Show)
        .menu(|cx| tray_menu(cx));
    // The macOS menu bar has no room for a text title beside the icon; Windows
    // and Linux keep theirs (issue #64).
    #[cfg(not(target_os = "macos"))]
    let builder = builder.title("Immich Sync");
    let tray = builder.build(cx)?;
    cx.set_global(TrayHandle(tray));
    // The models are created before the window, so push the state they already
    // hold instead of waiting for the first transition.
    show_status_on_tray(cx);
    Ok(())
}

/// The tray menu: Show, Pause, Resume, Sync now, and Quit, plus the available
/// release above the Quit separator (R8.3, R12).
#[must_use]
pub fn tray_menu(cx: &App) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("Show", Show),
        MenuItem::separator(),
        MenuItem::action("Pause", Pause),
        MenuItem::action("Resume", Resume),
        MenuItem::action("Sync now", SyncNow),
    ];
    if let Some(label) = update_menu_item(cx) {
        items.push(MenuItem::action(label, ShowUpdatePane));
    }
    items.push(MenuItem::separator());
    items.push(MenuItem::action("Quit", Quit));
    items
}

/// The one menu item an available release adds, with its label (R12).
///
/// It exists only while a release is known and the user has not silenced it, so
/// the menus read as they did before the check found anything.
fn update_menu_item(cx: &App) -> Option<String> {
    let updates = cx.try_global::<UpdateHandle>()?.0.clone();
    let release = updates.read(cx).available().cloned()?;
    Some(update_menu_label(&release))
}

/// The wording both menus use for an available release (R12).
#[must_use]
fn update_menu_label(release: &Release) -> String {
    format!("Version {} is available…", release.version)
}

/// The macOS menu bar: the app menu, Edit, and Window (issue #64).
///
/// GPUI has no default bar and no prebuilt menus, so every item is spelled out
/// from the actions [`tray_menu`] already uses. [`init`] installs it on macOS
/// only.
///
/// Built on macOS and under test only; elsewhere it would be a dead menu.
#[cfg(any(test, target_os = "macos"))]
#[must_use]
pub(crate) fn app_menu(cx: &App) -> Vec<Menu> {
    let mut items = vec![MenuItem::action("About Immich Sync", About)];
    // Below About, and only while a release is known and not dismissed (R12).
    if let Some(label) = update_menu_item(cx) {
        items.push(MenuItem::action(label, ShowUpdatePane));
    }
    items.push(MenuItem::separator());
    items.push(MenuItem::action("Quit Immich Sync", Quit));
    vec![
        Menu::new("Immich Sync").items(items),
        // `os_action` gives AppKit the editing selector while the item still
        // carries the action the text inputs already bind to cmd-x/c/v/a.
        Menu::new("Edit").items([
            MenuItem::os_action("Cut", base::input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", base::input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", base::input::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", base::input::SelectAll, OsAction::SelectAll),
        ]),
        // AppKit gives the menu titled "Window" the window roles and the window
        // list; Close is this app's Hide, which removes the window as Cmd+W does.
        Menu::new("Window").items([
            MenuItem::action("Close", Hide),
            MenuItem::action("Minimize", Minimize),
        ]),
    ]
}

/// The tray tooltip for one connection state (R1.4).
///
/// The full message, not just the summary, so a needs-attention state shows its
/// reason from the tray when the window is behind another one.
#[must_use]
pub fn tray_tooltip(state: &ConnectionState) -> String {
    format!("Immich Sync — {}", state.message())
}

/// The tray tooltip for the live activity, the connection, the review count,
/// and the progress (R8.2, R5.4).
///
/// A held sync says why, so a pause the user did not click is never left
/// without an explanation (R8.8).
#[must_use]
pub fn tray_status_tooltip(
    activity: Activity,
    pause: Option<PauseReason>,
    state: &ConnectionState,
    counts: FolderCounts,
    last_error: Option<&str>,
) -> String {
    let total = counts.uploaded + counts.pending;
    let activity = pause.map_or_else(|| activity.label(), PauseReason::line);
    let mut text = format!("Immich Sync — {activity} — {}", state.message());
    if total > 0 {
        text.push_str(&format!(" — {}/{} uploaded", counts.uploaded, total));
    }
    if counts.review > 0 {
        text.push_str(&format!(" — {} to review", counts.review));
    }
    if let Some(error) = last_error {
        text.push_str(&format!(" — last error: {error}"));
    }
    text
}

/// Shows a connection state on the tray tooltip, when a tray is installed.
///
/// The tray can be absent (a desktop without one, or a failed install), so a
/// missing tray is not an error.
pub fn show_connection_on_tray(_state: &ConnectionState, cx: &mut App) {
    show_status_on_tray(cx);
}

/// Pushes the engine's activity and the connection state to the tray tooltip
/// (R8.2).
///
/// The status poll runs four times a second, so an unchanged string is not
/// written to the platform again.
pub fn show_status_on_tray(cx: &mut App) {
    let Some(tray) = cx.try_global::<TrayHandle>().map(|handle| handle.0.clone()) else {
        return;
    };
    let Some(engine) = cx
        .try_global::<EngineHandle>()
        .map(|handle| handle.0.clone())
    else {
        return;
    };
    let state = cx
        .try_global::<ConnectionHandle>()
        .map(|handle| handle.0.read(cx).state().clone())
        .unwrap_or(ConnectionState::NotConfigured);
    let status = engine.read(cx).status().clone();
    let tooltip = tray_status_tooltip(
        status.activity,
        status.pause,
        &state,
        status.counts,
        status.last_error.as_deref(),
    );
    let changed = cx.try_global::<TrayTooltip>().is_none_or(|cache| {
        let mut cached = cache.0.lock().expect("the tray tooltip lock");
        if *cached == tooltip {
            return false;
        }
        *cached = tooltip.clone();
        true
    });
    if changed {
        let _ = tray.set_tooltip(Some(tooltip), cx);
    }
}

/// A solid circular tray icon, drawn in code so the shell needs no asset.
fn icon() -> gpui_tray::Result<Icon> {
    let size = tray_icon_size();
    Icon::from_rgba(tray_icon_rgba(size), size, size).build()
}

/// The status item's pixel size: an 18 pt macOS menu-bar icon, 32 px elsewhere.
fn tray_icon_size() -> u32 {
    if cfg!(target_os = "macos") { 18 } else { 32 }
}

/// A solid disc centred in a transparent square of `size` pixels.
///
/// One colour and no thin strokes keeps it legible on both menu bar
/// appearances without depending on macOS template inversion.
// shortcut: one coloured 18 px icon. Vendored gpui-tray 0.3.0 has macOS
// `template(bool)` and `scale_factor(f64)` builder options, but this icon is
// still colour artwork at one size; #64 tracks revisiting it as a template
// image with a 2x representation.
fn tray_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let centre = size as i32 / 2 - 1;
    let radius = centre - 1;
    for y in 0..size {
        for x in 0..size {
            let offset = ((y * size + x) * 4) as usize;
            let dx = x as i32 - centre;
            let dy = y as i32 - centre;
            if dx * dx + dy * dy <= radius * radius {
                rgba[offset..offset + 4].copy_from_slice(&[45, 105, 220, 255]);
            }
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::{
        About, Hide, Minimize, Quit, ShowUpdatePane, UpdateHandle, app_menu, hide_window,
        install_connection_with, install_models, show_window, tray_icon_rgba, tray_icon_size,
        tray_menu,
    };
    use crate::update::{INTERVAL, Latest, Release, ReleaseSource, UpdateModel, Version};
    use gpui_kit::{Action, AppContext as _, MenuItem, OsAction, TestAppContext, base};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use sync_core::connection::{Attention, ConnectionState};

    /// The labels and OS actions of a menu's real items, in order.
    fn menu_items(menu: &gpui_kit::Menu) -> Vec<(&str, Option<OsAction>)> {
        menu.items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action {
                    name, os_action, ..
                } => Some((name.as_ref(), *os_action)),
                _ => None,
            })
            .collect()
    }

    fn carries(item: &MenuItem, expected: &dyn Action) -> bool {
        matches!(item, MenuItem::Action { action, .. } if action.partial_eq(expected))
    }

    /// #64: the macOS menu bar is the app menu, the Edit menu, and the Window
    /// menu, built from the same actions the tray menu uses. AppKit gives the
    /// items below the first menu no OS role, so About and Quit are plain app
    /// actions and Close is this app's Hide.
    #[gpui_kit::test]
    fn the_app_menu_is_the_macos_app_edit_and_window_bar(cx: &mut TestAppContext) {
        let menus = cx.read(app_menu);
        let names: Vec<&str> = menus.iter().map(|menu| menu.name.as_ref()).collect();
        assert_eq!(names, ["Immich Sync", "Edit", "Window"]);

        assert!(
            menu_items(&menus[0]) == [("About Immich Sync", None), ("Quit Immich Sync", None)],
            "the app menu holds About and Quit"
        );
        assert!(carries(&menus[0].items[0], &About));
        assert!(carries(&menus[0].items[2], &Quit));

        assert!(
            menu_items(&menus[1])
                == [
                    ("Cut", Some(OsAction::Cut)),
                    ("Copy", Some(OsAction::Copy)),
                    ("Paste", Some(OsAction::Paste)),
                    ("Select All", Some(OsAction::SelectAll)),
                ],
            "the Edit menu carries the four AppKit editing roles"
        );
        // The same actions the text inputs bind: the item sends the AppKit
        // selector and dispatches the action the input already handles.
        assert!(carries(&menus[1].items[0], &base::input::Cut));
        assert!(carries(&menus[1].items[1], &base::input::Copy));
        assert!(carries(&menus[1].items[2], &base::input::Paste));
        assert!(carries(&menus[1].items[3], &base::input::SelectAll));

        assert!(
            menu_items(&menus[2]) == [("Close", None), ("Minimize", None)],
            "the Window menu closes and minimizes"
        );
        assert!(carries(&menus[2].items[0], &Hide));
        assert!(carries(&menus[2].items[1], &Minimize));
    }

    /// A source that answers one newer release, so a test can reach the menus
    /// without a request (R12).
    struct OneRelease(Release);

    impl ReleaseSource for OneRelease {
        fn latest(&self) -> Latest<'_> {
            Box::pin(async move { Ok(Some(self.0.clone())) })
        }
    }

    /// A release this build is not: the package version with its patch bumped,
    /// so a release bump cannot turn it into the version already running (R12).
    fn release() -> Release {
        let current = Version::parse(crate::version::package_version())
            .expect("the package version is three numbers");
        let version = Version {
            patch: current.patch + 1,
            ..current
        };
        Release {
            version,
            url: format!("https://github.com/elementalvoid/immich-sync/releases/tag/v{version}"),
            notes: "Fixes.".to_string(),
        }
    }

    /// Installs `updates` as the app's one check and runs its startup check.
    fn install_update(
        cx: &mut TestAppContext,
        updates: UpdateModel,
    ) -> gpui_kit::Entity<UpdateModel> {
        let updates = cx.update(|cx| {
            gpui_kit::init(cx);
            let updates = cx.new(|_| updates);
            cx.set_global(UpdateHandle(updates.clone()));
            updates.update(cx, |model, cx| model.start(cx));
            updates
        });
        cx.executor().allow_parking();
        updates
    }

    /// Waits until the check's answer has landed.
    async fn settled(cx: &mut TestAppContext, updates: &gpui_kit::Entity<UpdateModel>) -> bool {
        for _ in 0..600 {
            cx.run_until_parked();
            if cx.read(|cx| updates.read(cx).status().clone())
                != crate::update::CheckStatus::Checking
            {
                return true;
            }
            cx.executor()
                .timer(std::time::Duration::from_millis(10))
                .await;
        }
        false
    }

    /// R12: both menus name the available release above the Quit separator, and
    /// a dismissed release leaves neither menu with an item.
    #[gpui_kit::test]
    async fn the_menus_name_the_available_release_until_it_is_dismissed(cx: &mut TestAppContext) {
        let updates = install_update(
            cx,
            UpdateModel::new(Arc::new(OneRelease(release())), INTERVAL, true, None),
        );
        assert!(settled(cx, &updates).await, "the check never answered");
        let newest = release();
        let item = format!("Version {} is available…", newest.version);

        let tray = cx.read(|cx| {
            tray_menu(cx)
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Action { name, action, .. } => {
                        Some((name.to_string(), action.partial_eq(&ShowUpdatePane)))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            tray,
            [
                ("Show".to_string(), false),
                ("Pause".to_string(), false),
                ("Resume".to_string(), false),
                ("Sync now".to_string(), false),
                (item.clone(), true),
                ("Quit".to_string(), false),
            ],
            "R12: the item sits above the Quit separator and carries the action"
        );

        let app = cx.read(|cx| {
            let menus = app_menu(cx);
            menus[0]
                .items
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Action { name, .. } => Some(name.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            app,
            [
                "About Immich Sync".to_string(),
                item.clone(),
                "Quit Immich Sync".to_string(),
            ],
            "R12: the app menu keeps the item below About"
        );

        cx.update(|cx| {
            updates.update(cx, |model, cx| {
                model.set_dismissed(Some(newest.version.to_string()), cx)
            });
        });
        let tray = cx.read(|cx| {
            tray_menu(cx)
                .iter()
                .filter(|item| matches!(item, MenuItem::Action { .. }))
                .count()
        });
        assert_eq!(tray, 5, "R12: a dismissed release removes both items");
        let app = cx.read(|cx| {
            let menus = app_menu(cx);
            menus[0].items.len()
        });
        assert_eq!(app, 3, "About, the separator, and Quit");
    }

    /// #64: the status item is 18 pt on macOS and 32 px elsewhere, and the art
    /// is a solid disc: one colour with no thin strokes, which stays legible
    /// on both menu bar appearances.
    #[test]
    fn the_tray_icon_is_menu_bar_sized_on_macos() {
        #[cfg(target_os = "macos")]
        assert_eq!(tray_icon_size(), 18, "an 18 pt menu-bar icon");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(tray_icon_size(), 32, "a 32 px status icon");

        for size in [18, 32] {
            let rgba = tray_icon_rgba(size);
            assert_eq!(rgba.len(), (size * size * 4) as usize);
            assert_eq!(rgba[0..4], [0, 0, 0, 0], "the corner stays transparent");
            let centre = ((size / 2 * size + size / 2) * 4) as usize;
            assert_eq!(
                rgba[centre..centre + 4],
                [45, 105, 220, 255],
                "the disc covers the centre"
            );
        }
    }

    #[gpui_kit::test]
    fn the_tray_mapping_follows_a_state_change_with_no_window(cx: &mut TestAppContext) {
        let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let connection = cx.update(|cx| {
            gpui_kit::init(cx);
            let seen = seen.clone();
            let connection = install_connection_with(cx, move |state, _| {
                seen.borrow_mut().push(state.message());
            });
            // `open_main_window` builds every surface, so the store, engine,
            // and upload models the window needs are installed here too, as
            // `init` does.
            install_models(cx, connection.clone());
            connection
        });

        // A window opens and closes; the observer lives at App scope, not in
        // the root view that `remove_window` drops.
        cx.update(show_window);
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);
        cx.update(hide_window);
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| cx.windows().len()), 0);

        let attention = ConnectionState::NeedsAttention(Attention::Rejected);
        cx.update(|cx| {
            connection.update(cx, |model, cx| model.set_state(attention.clone(), cx));
        });
        cx.run_until_parked();

        assert_eq!(
            seen.borrow().last().map(String::as_str),
            Some(attention.message().as_str()),
            "a state change with no window still reached the tray mapping"
        );
    }
}
