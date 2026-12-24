//! The app window and its small Settings window: both show `ui.html` (Fluent style) in the
//! system web view (WebView2 on Windows); the Settings one starts with
//! `window.__view = "settings"`. The work happens in `remote`; this file starts it and keeps
//! the pages up to date.

use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Window, WindowBuilder};
use wry::{WebContext, WebView, WebViewBuilder};

use crate::Options;
use crate::media;
use crate::remote::{self, BindError, Config, Player, Remote, VlcLaunch};

const UI: &str = include_str!("../ui.html");
const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "webm", "wmv", "flv", "m4v", "mpg", "mpeg", "ts", "mp3", "m4a", "flac", "wav",
];
const VLC_WEBSITE: &str = "https://www.videolan.org/vlc/";

enum UiEvent {
    /// JavaScript for the main window's page (always a call into `window.app`).
    Script(String),
    /// JavaScript for the Settings window's page, when it is open.
    SettingsScript(String),
    /// The file picker belongs to the main window, so it runs on the event loop.
    PickVideo,
    OpenSettings,
    /// The language changed: the Settings window's title follows it.
    Retitle,
    /// A page has drawn itself, so its window can appear (windows start hidden to avoid a flash).
    ShowMain,
    ShowSettings,
    /// The Mica switch in Settings: apply or clear it on both windows right away.
    SetMica(bool),
    /// The host closed the window and the friends' page has had time to hear about it.
    Exit,
}

struct App {
    settings: PathBuf,
    config: Mutex<Config>,
    options: Options,
    /// Found at start-up; makes Mica default to off (see `windhawk_detected`).
    windhawk: bool,
    /// Whether Mica is on the windows right now.
    mica_on: AtomicBool,
    started: AtomicBool,
    /// Set while cloudflared downloads, so a second click does not start another download.
    installing_tunnel: AtomicBool,
    installing_vlc: AtomicBool,
    link: Mutex<Option<String>>,
    tunnel: Mutex<Option<Child>>,
    /// The page server, once started; settings and the player switch update it while it runs.
    remote: Mutex<Option<Arc<Remote>>>,
    proxy: EventLoopProxy<UiEvent>,
}

impl App {
    fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    /// Calls `window.app[function](value)` in the main window's page.
    fn call(&self, function: &str, value: Value) {
        let _ = self.proxy.send_event(UiEvent::Script(format!("app.{function}({value})")));
    }

    /// Calls `window.app[function](value)` in the Settings window's page, if it is open.
    fn call_settings(&self, function: &str, value: Value) {
        let _ = self.proxy.send_event(UiEvent::SettingsScript(format!("app.{function}({value})")));
    }

    /// Changes the settings and saves them, reporting a failure in the main window.
    fn update_config(&self, change: impl FnOnce(&mut Config)) -> Config {
        let config = {
            let mut config = self.config.lock().unwrap();
            change(&mut config);
            config.clone()
        };
        if let Err(detail) = remote::save_config(&self.settings, &config) {
            self.call("fatal", json!({"code": "settings", "detail": detail}));
        }
        config
    }

    fn stop_tunnel(&self) {
        if let Some(mut child) = self.tunnel.lock().unwrap().take() {
            let _ = child.kill();
        }
    }
}

pub fn run(options: Options) -> Result<(), String> {
    let settings = remote::config_path();
    let config = remote::load_config(&settings)?;
    let windhawk = windhawk_detected();
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let window = with_icon(
        WindowBuilder::new()
            .with_title("VLC Remote")
            .with_inner_size(LogicalSize::new(config.window_width.max(MIN_WIDTH), config.window_height.max(MIN_HEIGHT)))
            .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT))
            // Hidden until the page has drawn itself (ShowMain), so it never flashes empty.
            .with_visible(false)
            // Always transparent, so the Mica switch in Settings applies right away; the page
            // paints its own solid background whenever Mica is off.
            .with_transparent(true),
    )
    .build(&event_loop)
    .map_err(|error| format!("Could not open the window: {error}"))?;
    fit_and_center(&window);
    let mica = config.mica.unwrap_or(!windhawk) && window_vibrancy::apply_mica(&window, None).is_ok();

    let app = Arc::new(App {
        settings,
        config: Mutex::new(config),
        options,
        windhawk,
        mica_on: AtomicBool::new(mica),
        started: AtomicBool::new(false),
        installing_tunnel: AtomicBool::new(false),
        installing_vlc: AtomicBool::new(false),
        link: Mutex::new(None),
        tunnel: Mutex::new(None),
        remote: Mutex::new(None),
        proxy: event_loop.create_proxy(),
    });
    // WebView2 keeps a browser profile (cache, storage). Keep it with the settings rather than
    // in a folder next to the exe, which may be read-only or end up in a git checkout.
    let mut web_context = WebContext::new(app.settings.parent().map(|dir| dir.join("WebView2")));
    let page_app = Arc::clone(&app);
    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_transparent(true)
        .with_html(UI)
        .with_ipc_handler(move |request| on_message(&page_app, request.body()))
        .build(&window)
        .map_err(|error| {
            format!("Could not show the window contents. Is the Microsoft Edge WebView2 Runtime installed?\n\n{error}")
        })?;
    show_soon(&app, UiEvent::ShowMain);

    let mut settings_window: Option<(Window, WebView)> = None;
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UiEvent::Script(script)) => {
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(UiEvent::SettingsScript(script)) => {
                if let Some((_, view)) = &settings_window {
                    let _ = view.evaluate_script(&script);
                }
            }
            Event::UserEvent(UiEvent::PickVideo) => pick_video(&app, &window),
            Event::UserEvent(UiEvent::OpenSettings) => {
                if let Some((open, _)) = &settings_window {
                    open.set_focus();
                } else {
                    match open_settings(target, &window, &mut web_context, &app) {
                        Ok(opened) => settings_window = Some(opened),
                        Err(detail) => app.call("fatal", json!({"code": "settings", "detail": detail})),
                    }
                }
            }
            Event::UserEvent(UiEvent::Retitle) => {
                if let Some((open, _)) = &settings_window {
                    open.set_title(settings_title(&app.config()));
                }
            }
            Event::UserEvent(UiEvent::ShowMain) => {
                if !window.is_visible() {
                    window.set_visible(true);
                    window.set_focus();
                }
            }
            Event::UserEvent(UiEvent::ShowSettings) => {
                if let Some((open, _)) = &settings_window {
                    if !open.is_visible() {
                        open.set_visible(true);
                        open.set_focus();
                    }
                }
            }
            Event::UserEvent(UiEvent::SetMica(on)) => {
                let mut applied = set_mica(&window, on);
                if let Some((open, _)) = &settings_window {
                    applied &= set_mica(open, on);
                }
                app.mica_on.store(applied, Ordering::SeqCst);
                app.call("setMica", json!(applied));
                app.call_settings("setMica", json!(applied));
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } => {
                if settings_window.as_ref().is_some_and(|(open, _)| open.id() == window_id) {
                    settings_window = None;
                } else if window.is_visible() {
                    settings_window = None;
                    // Remember the size for next time (the window always opens centered).
                    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
                    app.update_config(|config| {
                        config.window_width = size.width.round();
                        config.window_height = size.height.round();
                    });
                    window.set_visible(false);
                    // Tell the friends' page before the link goes away: it polls every 2 s, so
                    // keep answering "the host closed the app" for a bit longer than that.
                    let service = app.remote.lock().unwrap().clone();
                    match service {
                        Some(service) => {
                            service.set_closing();
                            let proxy = app.proxy.clone();
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(2600));
                                let _ = proxy.send_event(UiEvent::Exit);
                            });
                        }
                        None => {
                            let _ = app.proxy.send_event(UiEvent::Exit);
                        }
                    }
                }
            }
            Event::UserEvent(UiEvent::Exit) => {
                app.stop_tunnel();
                remote::close_vlc();
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    })
}

/// The small Settings window: the same page as the main window, showing its settings view.
fn open_settings(
    target: &EventLoopWindowTarget<UiEvent>,
    owner: &Window,
    context: &mut WebContext,
    app: &Arc<App>,
) -> Result<(Window, WebView), String> {
    let window = with_owner(
        with_icon(
            WindowBuilder::new()
                .with_title(settings_title(&app.config()))
                .with_inner_size(LogicalSize::new(420.0, 580.0))
                .with_resizable(false)
                .with_minimizable(false)
                .with_maximizable(false)
                .with_visible(false)
                .with_transparent(true),
        ),
        owner,
    )
    .build(target)
    .map_err(|error| error.to_string())?;
    center_over(&window, owner);
    if app.mica_on.load(Ordering::SeqCst) {
        let _ = window_vibrancy::apply_mica(&window, None);
    }
    let settings_app = Arc::clone(app);
    let view = WebViewBuilder::new_with_web_context(context)
        .with_transparent(true)
        .with_initialization_script("window.__view = 'settings';")
        .with_html(UI)
        .with_ipc_handler(move |request| on_message(&settings_app, request.body()))
        .build(&window)
        .map_err(|error| error.to_string())?;
    show_soon(app, UiEvent::ShowSettings);
    Ok((window, view))
}

const MIN_WIDTH: f64 = 380.0;
const MIN_HEIGHT: f64 = 520.0;

/// Shows the window once its page says it is ready, or after a moment in case it never does.
fn show_soon(app: &Arc<App>, event: UiEvent) {
    let proxy = app.proxy.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(2));
        let _ = proxy.send_event(event);
    });
}

/// Shrinks the window to fit the screen if needed, then puts it in the middle of the screen.
fn fit_and_center(window: &Window) {
    let Some(monitor) = window.primary_monitor().or_else(|| window.current_monitor()) else {
        return;
    };
    let screen = monitor.size().to_logical::<f64>(monitor.scale_factor());
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    if size.width > screen.width * 0.95 || size.height > screen.height * 0.9 {
        window.set_inner_size(LogicalSize::new(
            size.width.min(screen.width * 0.95).max(MIN_WIDTH),
            size.height.min(screen.height * 0.9).max(MIN_HEIGHT),
        ));
    }
    let (origin, area, outer) = (monitor.position(), monitor.size(), window.outer_size());
    let x = origin.x + (area.width as i32 - outer.width as i32) / 2;
    let y = origin.y + (area.height as i32 - outer.height as i32) / 2;
    window.set_outer_position(PhysicalPosition::new(x.max(origin.x), y.max(origin.y)));
}

/// Puts a window in the middle of another one (the Settings window over the main window).
fn center_over(window: &Window, owner: &Window) {
    let Ok(origin) = owner.outer_position() else {
        return fit_and_center(window);
    };
    let (outer, own) = (owner.outer_size(), window.outer_size());
    let x = origin.x + (outer.width as i32 - own.width as i32) / 2;
    let y = origin.y + (outer.height as i32 - own.height as i32) / 2;
    window.set_outer_position(PhysicalPosition::new(x, y));
}

/// Turns Mica on or off on a window; true when it is on afterwards.
fn set_mica(window: &Window, on: bool) -> bool {
    if on {
        window_vibrancy::apply_mica(window, None).is_ok()
    } else {
        let _ = window_vibrancy::clear_mica(window);
        false
    }
}

/// Windhawk injects mods into other apps, and some of them stop Mica from drawing: on a
/// friend's PC the window came out white with white text. So Mica defaults to off when
/// Windhawk is installed or running; the host can still turn it on in Settings.
#[cfg(windows)]
fn windhawk_detected() -> bool {
    let installed = ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|dir| std::path::Path::new(&dir).join("Windhawk").join("windhawk.exe").is_file());
    installed || remote::process_running("windhawk.exe")
}

#[cfg(not(windows))]
fn windhawk_detected() -> bool {
    false
}

fn settings_title(config: &Config) -> &'static str {
    if uses_arabic(config) { "الإعدادات" } else { "Settings" }
}

/// The language the pages show: the setting, or the system's language for "auto" (which is
/// also what the web view reports to the page).
fn uses_arabic(config: &Config) -> bool {
    match config.language.as_str() {
        "ar" => true,
        "en" => false,
        _ => system_is_arabic(),
    }
}

#[cfg(windows)]
fn system_is_arabic() -> bool {
    const LANG_ARABIC: u16 = 0x01;
    // The primary language is the low 10 bits of the language id.
    unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() & 0x3ff == LANG_ARABIC }
}

#[cfg(not(windows))]
fn system_is_arabic() -> bool {
    std::env::var("LANG").is_ok_and(|lang| lang.starts_with("ar"))
}

/// The cone icon for the title bar and the taskbar, read from the exe's resources
/// (build.rs embeds assets/icon.ico as icon 1).
#[cfg(windows)]
fn with_icon(builder: WindowBuilder) -> WindowBuilder {
    use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
    use tao::window::Icon;
    builder
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_taskbar_icon(Icon::from_resource(1, None).ok())
}

#[cfg(not(windows))]
fn with_icon(builder: WindowBuilder) -> WindowBuilder {
    builder
}

/// Keeps the Settings window above the main window and out of the taskbar.
#[cfg(windows)]
fn with_owner(builder: WindowBuilder, owner: &Window) -> WindowBuilder {
    use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
    builder.with_owner_window(owner.hwnd())
}

#[cfg(not(windows))]
fn with_owner(builder: WindowBuilder, _owner: &Window) -> WindowBuilder {
    builder
}

/// A message box for errors that happen before the window can show them.
pub fn show_error(message: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("VLC Remote")
        .set_description(message)
        .show();
}

/// Messages from either page: `{"cmd": "...", "value": ...}` (and `"key"` for settings).
fn on_message(app: &Arc<App>, body: &str) {
    let Ok(message) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let value = message["value"].as_str().unwrap_or("").trim();
    match message["cmd"].as_str().unwrap_or("") {
        "ready" => {
            let config = app.config();
            app.call(
                "init",
                json!({
                    "platform": std::env::consts::OS,
                    "mica": app.mica_on.load(Ordering::SeqCst),
                    "player": config.player,
                    "mediaApp": config.media_app,
                    "language": config.language,
                    "vlcInstalled": remote::vlc_installed(&config),
                }),
            );
            let _ = app.proxy.send_event(UiEvent::ShowMain);
            start(app);
        }
        "settingsReady" => {
            let config = app.config();
            app.call_settings(
                "initSettings",
                json!({
                    "platform": std::env::consts::OS,
                    "language": config.language,
                    "allowTracks": config.allow_tracks,
                    "requireName": config.require_name,
                    "mica": app.mica_on.load(Ordering::SeqCst),
                    "micaAuto": config.mica.is_none(),
                    "windhawk": app.windhawk,
                    "vlcPassword": config.vlc_password,
                }),
            );
            let _ = app.proxy.send_event(UiEvent::ShowSettings);
        }
        "setSetting" => apply_setting(app, message["key"].as_str().unwrap_or(""), &message["value"]),
        "setPlayer" => {
            let player = match value {
                "vlc" => Player::Vlc,
                "system" => Player::System,
                _ => return,
            };
            app.update_config(|config| config.player = player);
            if let Some(service) = app.remote.lock().unwrap().as_ref() {
                service.set_player(player);
            }
            app.call("player", json!(player));
            // Switching to VLC while running: open it if it is not up yet.
            if player == Player::Vlc && !app.options.no_vlc && app.started.load(Ordering::SeqCst) {
                let app = Arc::clone(app);
                thread::spawn(move || launch_vlc(&app, &[]));
            }
        }
        "setMediaApp" => {
            // "" = automatic; otherwise the media session id of the app to stick to.
            let pinned = (!value.is_empty()).then(|| value.to_string());
            app.update_config(|config| config.media_app = pinned.clone());
            if let Some(service) = app.remote.lock().unwrap().as_ref() {
                service.set_media_app(pinned);
            }
        }
        "installTunnel" => install_tunnel(app),
        "retryTunnel" => retry_tunnel(app),
        "installVlc" => install_vlc(app),
        "openVlcWebsite" => remote::open_url(VLC_WEBSITE),
        "openSettings" => {
            let _ = app.proxy.send_event(UiEvent::OpenSettings);
        }
        "openSettingsFolder" => {
            if let Some(dir) = app.settings.parent() {
                remote::open_folder(dir);
            }
        }
        "copy" => {
            let link = app.link.lock().unwrap().clone();
            if let Some(link) = link {
                app.call("copied", json!(remote::copy_to_clipboard(&link)));
            }
        }
        "pickVideo" => {
            let _ = app.proxy.send_event(UiEvent::PickVideo);
        }
        "openPage" => remote::open_url(&app.config().local_link()),
        _ => {}
    }
}

/// A change from the Settings window. Language and next/previous apply right away; the
/// background and the VLC password apply the next time the app starts.
fn apply_setting(app: &Arc<App>, key: &str, value: &Value) {
    match key {
        "language" => {
            let Some(language) = value.as_str().filter(|language| ["auto", "ar", "en"].contains(language)) else {
                return;
            };
            app.update_config(|config| config.language = language.to_string());
            app.call("setLanguage", json!(language));
            app.call_settings("setLanguage", json!(language));
            let _ = app.proxy.send_event(UiEvent::Retitle);
        }
        "allowTracks" => {
            let Some(allow) = value.as_bool() else {
                return;
            };
            app.update_config(|config| config.allow_tracks = allow);
            if let Some(service) = app.remote.lock().unwrap().as_ref() {
                service.set_allow_tracks(allow);
            }
        }
        "requireName" => {
            let Some(required) = value.as_bool() else {
                return;
            };
            app.update_config(|config| config.require_name = required);
            if let Some(service) = app.remote.lock().unwrap().as_ref() {
                service.set_require_name(required);
            }
        }
        "mica" => {
            let Some(on) = value.as_bool() else {
                return;
            };
            // An explicit choice: from now on it wins over the automatic Windhawk check.
            app.update_config(|config| config.mica = Some(on));
            let _ = app.proxy.send_event(UiEvent::SetMica(on));
        }
        "vlcPassword" => {
            let Some(password) = value.as_str().map(str::trim).filter(|password| !password.is_empty()) else {
                return;
            };
            app.update_config(|config| config.vlc_password = password.to_string());
        }
        _ => return,
    }
    app.call_settings("saved", json!(key));
}

/// Starts the page server, VLC (in VLC mode) and the tunnel, then keeps the player card up to date.
fn start(app: &Arc<App>) {
    if app.started.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = Arc::clone(app);
    thread::spawn(move || {
        let config = app.config();
        let server = match remote::bind(&config) {
            Ok(server) => server,
            Err(BindError::InUse(port)) => return app.call("fatal", json!({"code": "port_in_use", "port": port})),
            Err(BindError::Other(detail)) => return app.call("fatal", json!({"code": "server", "detail": detail})),
        };
        let page_app = Arc::clone(&app);
        let service = Arc::new(Remote::new(config.clone(), move |who, action| {
            page_app.call("action", json!({"time": remote::now_hms(), "who": who, "action": action}));
        }));
        *app.remote.lock().unwrap() = Some(Arc::clone(&service));
        let serving = Arc::clone(&service);
        thread::spawn(move || remote::serve(server, serving));
        app.call("serverUp", Value::Null);

        if config.player == Player::Vlc && !app.options.no_vlc {
            launch_vlc(&app, &app.options.files);
        }
        if app.options.no_tunnel {
            app.call("tunnel", json!({"state": "off"}));
        } else {
            start_tunnel(&app, &config);
        }
        loop {
            let mut status = service.status();
            status["player"] = json!(service.player());
            app.call("vlc", status);
            // The apps that could be controlled, for the window's "control" list (never sent
            // to the friends' page).
            if service.player() == Player::System {
                app.call("sessions", media::sessions());
            }
            thread::sleep(Duration::from_millis(1500));
        }
    });
}

fn launch_vlc(app: &Arc<App>, files: &[String]) {
    app.call("vlcLaunch", json!({"result": "starting"}));
    app.call("vlcLaunch", launch_json(&remote::ensure_vlc(&app.config(), files)));
}

/// The one-click install from the "VLC is not installed" note (winget), then open it.
fn install_vlc(app: &Arc<App>) {
    if app.installing_vlc.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = Arc::clone(app);
    thread::spawn(move || {
        app.call("vlcLaunch", json!({"result": "installing_vlc"}));
        let result = remote::install_vlc(&app.config());
        app.installing_vlc.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => launch_vlc(&app, &[]),
            Err(detail) => app.call("vlcLaunch", json!({"result": "install_vlc_failed", "detail": detail})),
        }
    });
}

/// The one-click install from the "cloudflared is missing" note: download it, then open the tunnel.
fn install_tunnel(app: &Arc<App>) {
    if app.installing_tunnel.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = Arc::clone(app);
    thread::spawn(move || {
        app.call("tunnel", json!({"state": "installing", "mb": 0}));
        let progress_app = Arc::clone(&app);
        let result = remote::install_cloudflared(move |mb| {
            progress_app.call("tunnel", json!({"state": "installing", "mb": mb}));
        });
        app.installing_tunnel.store(false, Ordering::SeqCst);
        match result {
            Ok(_) if app.options.no_tunnel => app.call("tunnel", json!({"state": "installed"})),
            Ok(_) => start_tunnel(&app, &app.config()),
            Err(detail) => app.call("tunnel", json!({"state": "install_failed", "detail": detail})),
        }
    });
}

/// The "new link" button after the tunnel closed or could not start. Ignored while one runs.
fn retry_tunnel(app: &Arc<App>) {
    let running =
        app.tunnel.lock().unwrap().as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None)));
    if !running && !app.options.no_tunnel {
        start_tunnel(app, &app.config());
    }
}

fn start_tunnel(app: &Arc<App>, config: &Config) {
    app.call("tunnel", json!({"state": "starting"}));
    let link_app = Arc::clone(app);
    let on_event = move |event: remote::TunnelEvent| match event {
        remote::TunnelEvent::Checking => link_app.call("tunnel", json!({"state": "checking"})),
        remote::TunnelEvent::Ready { link, verified } => {
            let copied = remote::copy_to_clipboard(&link);
            *link_app.link.lock().unwrap() = Some(link.clone());
            link_app.call("tunnel", json!({"state": "ready", "link": link, "copied": copied, "verified": verified}));
        }
    };
    let closed_app = Arc::clone(app);
    let on_closed = move |end: remote::TunnelEnd| {
        *closed_app.link.lock().unwrap() = None;
        closed_app.call(
            "tunnel",
            match end {
                remote::TunnelEnd::Closed => json!({"state": "closed"}),
                remote::TunnelEnd::RateLimited(seconds) => json!({"state": "limited", "seconds": seconds}),
                remote::TunnelEnd::Failed(detail) => json!({"state": "failed", "detail": detail}),
            },
        );
    };
    match remote::start_tunnel(config.port, &config.access_key, on_event, on_closed) {
        Some(child) => *app.tunnel.lock().unwrap() = Some(child),
        None => app.call("tunnel", json!({"state": "missing", "hint": remote::install_hint()})),
    }
}

fn pick_video(app: &Arc<App>, window: &Window) {
    let picked = rfd::FileDialog::new()
        .set_title(if uses_arabic(&app.config()) { "اختر فيديو" } else { "Choose a video" })
        .add_filter("Video / audio", MEDIA_EXTENSIONS)
        .add_filter("*", &["*"])
        .set_parent(window)
        .pick_file();
    let Some(path) = picked else {
        return;
    };
    app.call("vlcLaunch", json!({"result": "opening"}));
    let app = Arc::clone(app);
    thread::spawn(move || {
        let outcome = remote::open_video(&app.config(), &path);
        app.call("vlcLaunch", launch_json(&outcome));
    });
}

fn launch_json(outcome: &VlcLaunch) -> Value {
    match outcome {
        VlcLaunch::Reused { files_ignored } => json!({"result": "reused", "filesIgnored": files_ignored}),
        VlcLaunch::Started => json!({"result": "started"}),
        VlcLaunch::Opened => json!({"result": "opened"}),
        VlcLaunch::WrongPassword => json!({"result": "wrong_password"}),
        VlcLaunch::NotFound => json!({"result": "not_found"}),
        VlcLaunch::Failed(detail) => json!({"result": "failed", "detail": detail}),
        VlcLaunch::NotAnswering => json!({"result": "not_answering"}),
    }
}
