//! The app window: a Fluent-style page (`ui.html`) in the system web view (WebView2 on
//! Windows), over the Mica backdrop on Windows 11. The work happens in `remote`; this file
//! starts it and keeps the page up to date.

use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Window, WindowBuilder};
use wry::WebViewBuilder;

use crate::Options;
use crate::remote::{self, BindError, Config, Player, Remote, VlcLaunch};

const UI: &str = include_str!("../ui.html");
const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "webm", "wmv", "flv", "m4v", "mpg", "mpeg", "ts", "mp3", "m4a", "flac", "wav",
];

enum UiEvent {
    /// JavaScript to run in the page (always a call into `window.app`).
    Script(String),
    /// The file picker belongs to the window, so it runs on the event loop.
    PickVideo,
}

struct App {
    settings: PathBuf,
    config: Mutex<Config>,
    options: Options,
    started: AtomicBool,
    link: Mutex<Option<String>>,
    tunnel: Mutex<Option<Child>>,
    /// The page server, once started; the player switch updates it while it runs.
    remote: Mutex<Option<Arc<Remote>>>,
    proxy: EventLoopProxy<UiEvent>,
}

impl App {
    fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    /// Calls `window.app[function](value)` in the page.
    fn call(&self, function: &str, value: Value) {
        let _ = self.proxy.send_event(UiEvent::Script(format!("app.{function}({value})")));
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
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let window = with_icon(
        WindowBuilder::new()
            .with_title("VLC Remote")
            .with_inner_size(LogicalSize::new(460.0, 700.0))
            .with_min_inner_size(LogicalSize::new(380.0, 520.0))
            .with_transparent(true),
    )
    .build(&event_loop)
    .map_err(|error| format!("Could not open the window: {error}"))?;
    // Mica on Windows 11; elsewhere (and on Windows 10) the page paints its own background.
    let mica = window_vibrancy::apply_mica(&window, None).is_ok();

    let app = Arc::new(App {
        settings,
        config: Mutex::new(config),
        options,
        started: AtomicBool::new(false),
        link: Mutex::new(None),
        tunnel: Mutex::new(None),
        remote: Mutex::new(None),
        proxy: event_loop.create_proxy(),
    });
    // WebView2 keeps a browser profile (cache, storage). Keep it with the settings rather than
    // in a folder next to the exe, which may be read-only or end up in a git checkout.
    let mut web_context = wry::WebContext::new(app.settings.parent().map(|dir| dir.join("WebView2")));
    let page_app = Arc::clone(&app);
    let webview = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_transparent(true)
        .with_html(UI)
        .with_ipc_handler(move |request| on_message(&page_app, request.body(), mica))
        .build(&window)
        .map_err(|error| {
            format!("Could not show the window contents. Is the Microsoft Edge WebView2 Runtime installed?\n\n{error}")
        })?;

    event_loop.run(move |event, _, control_flow| {
        let _ = &web_context; // owned by the loop so it lives as long as the web view
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UiEvent::Script(script)) => {
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(UiEvent::PickVideo) => pick_video(&app, &window),
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                // Hide first: closing VLC politely can take a moment.
                window.set_visible(false);
                app.stop_tunnel();
                remote::close_vlc();
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    })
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

/// A message box for errors that happen before the window can show them.
pub fn show_error(message: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("VLC Remote")
        .set_description(message)
        .show();
}

/// Messages from the page: `{"cmd": "...", "value": "..."}`.
fn on_message(app: &Arc<App>, body: &str, mica: bool) {
    let Ok(message) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let value = message["value"].as_str().unwrap_or("").trim();
    match message["cmd"].as_str().unwrap_or("") {
        "ready" => {
            let config = app.config();
            let needs_password = config.vlc_password.is_empty();
            app.call(
                "init",
                json!({
                    "platform": std::env::consts::OS,
                    "mica": mica,
                    "needsPassword": needs_password,
                    "player": config.player,
                }),
            );
            if !needs_password {
                start(app);
            }
        }
        "setPassword" if !value.is_empty() => {
            let config = {
                let mut config = app.config.lock().unwrap();
                config.vlc_password = value.to_string();
                config.clone()
            };
            match remote::save_config(&app.settings, &config) {
                Ok(()) => start(app),
                Err(detail) => app.call("fatal", json!({"code": "settings", "detail": detail})),
            }
        }
        "setPlayer" => {
            let player = match value {
                "vlc" => Player::Vlc,
                "system" => Player::System,
                _ => return,
            };
            let config = {
                let mut config = app.config.lock().unwrap();
                config.player = player;
                config.clone()
            };
            if let Err(detail) = remote::save_config(&app.settings, &config) {
                app.call("fatal", json!({"code": "settings", "detail": detail}));
            }
            if let Some(service) = app.remote.lock().unwrap().as_ref() {
                service.set_player(player);
            }
            app.call("player", json!(player));
            // Switching back to VLC while running: open it if it is not up yet.
            if player == Player::Vlc && !app.options.no_vlc && app.started.load(Ordering::SeqCst) {
                let app = Arc::clone(app);
                thread::spawn(move || {
                    app.call("vlcLaunch", json!({"result": "starting"}));
                    app.call("vlcLaunch", launch_json(&remote::ensure_vlc(&app.config(), &[])));
                });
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
        "openSettings" => {
            if let Some(dir) = app.settings.parent() {
                remote::open_folder(dir);
            }
        }
        _ => {}
    }
}

/// Starts the page server, VLC and the tunnel, then keeps the VLC card up to date.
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
            app.call("vlcLaunch", json!({"result": "starting"}));
            app.call("vlcLaunch", launch_json(&remote::ensure_vlc(&config, &app.options.files)));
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
            thread::sleep(Duration::from_millis(1500));
        }
    });
}

fn start_tunnel(app: &Arc<App>, config: &Config) {
    app.call("tunnel", json!({"state": "starting"}));
    let link_app = Arc::clone(app);
    let on_link = move |link: String| {
        let copied = remote::copy_to_clipboard(&link);
        *link_app.link.lock().unwrap() = Some(link.clone());
        link_app.call("tunnel", json!({"state": "ready", "link": link, "copied": copied}));
    };
    let closed_app = Arc::clone(app);
    let on_closed = move || {
        *closed_app.link.lock().unwrap() = None;
        closed_app.call("tunnel", json!({"state": "closed"}));
    };
    match remote::start_tunnel(config.port, &config.access_key, on_link, on_closed) {
        Some(child) => *app.tunnel.lock().unwrap() = Some(child),
        None => app.call("tunnel", json!({"state": "missing", "hint": remote::install_hint()})),
    }
}

fn pick_video(app: &Arc<App>, window: &Window) {
    let picked = rfd::FileDialog::new()
        .set_title("اختر فيديو")
        .add_filter("فيديو وصوت", MEDIA_EXTENSIONS)
        .add_filter("كل الملفات", &["*"])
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
