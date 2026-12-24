//! Everything the remote does, without a user interface: the settings file, VLC's web
//! interface, the page server for friends and the Cloudflare tunnel. The window
//! (`gui.rs`) and the console mode (`main.rs`) are thin front-ends over this.
//!
//! The page talks to this server and this server talks to VLC, so the VLC password never
//! leaves the machine and only the actions in `ACTIONS` and `VOLUME_STEPS` can be triggered.

use std::env;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::media;

const PAGE: &str = include_str!("../index.html");
const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

/// What the page may ask for -> VLC web-interface query. Nothing else is forwarded.
const ACTIONS: &[(&str, &[(&str, &str)])] = &[
    ("play", &[("command", "pl_forceresume")]),
    ("pause", &[("command", "pl_forcepause")]),
    ("back60", &[("command", "seek"), ("val", "-60S")]),
    ("back10", &[("command", "seek"), ("val", "-10S")]),
    ("fwd10", &[("command", "seek"), ("val", "+10S")]),
    ("fwd60", &[("command", "seek"), ("val", "+60S")]),
    ("next", &[("command", "pl_next")]),
    ("prev", &[("command", "pl_previous")]),
];
/// Skipping through a playlist; only allowed when the host turns it on (`allow_tracks`).
const TRACK_ACTIONS: &[&str] = &["next", "prev"];
/// VLC's volume scale is 0..512 where 256 is 100%; never let the page go above 100%.
const VOLUME_STEPS: &[(&str, i64)] = &[("vol_up", 20), ("vol_down", -20)];
const VOLUME_MAX: i64 = 256;

type Reply = Response<Cursor<Vec<u8>>>;

/// The VLC this app started, so it can be closed together with the app. A VLC that was
/// already running before the app is left alone.
static STARTED_VLC: Mutex<Option<Child>> = Mutex::new(None);

/// Which player the page controls.
#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Player {
    Vlc,
    /// Whatever plays in the system's media overlay (YouTube in a browser, Spotify, ...).
    #[default]
    System,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub player: Player,
    /// The window's Mica background: null = automatic (on, unless Windhawk is found, since
    /// some of its mods stop Mica from drawing and leave light text on a white window), or the
    /// host's own choice from Settings, which then sticks.
    pub mica: Option<bool>,
    /// The main window's last size (logical pixels); it always opens centered.
    pub window_width: f64,
    pub window_height: f64,
    /// "auto" (the system's language), "ar" or "en".
    pub language: String,
    /// Whether friends may skip to the next / previous item (playlists). Off unless the host
    /// turns it on.
    pub allow_tracks: bool,
    /// Whether friends must type a name before using the controls. Off unless the host turns it on.
    pub require_name: bool,
    /// In "any player" mode, the app to control (its media session id, such as "Brave"), so
    /// another app that starts playing (a WhatsApp voice note) does not take over. None = automatic.
    pub media_app: Option<String>,
    pub vlc_url: String,
    pub vlc_password: String,
    pub vlc_path: String,
    pub access_key: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 8765,
            player: Player::default(),
            mica: None,
            window_width: 460.0,
            window_height: 700.0,
            language: "auto".into(),
            allow_tracks: false,
            require_name: false,
            media_app: None,
            vlc_url: "http://127.0.0.1:8090".into(),
            vlc_password: String::new(),
            vlc_path: default_vlc_path().into(),
            access_key: String::new(),
        }
    }
}

impl Config {
    /// The friends page on this PC, with the key, for trying it out.
    pub fn local_link(&self) -> String {
        format!("http://{}:{}/#{}", self.host, self.port, self.access_key)
    }
}

fn default_vlc_path() -> &'static str {
    if cfg!(windows) {
        r"C:\Program Files\VideoLAN\VLC\vlc.exe"
    } else if cfg!(target_os = "macos") {
        "/Applications/VLC.app/Contents/MacOS/VLC"
    } else {
        "/usr/bin/vlc"
    }
}

/// The settings file lives in the system's per-user settings folder.
pub fn config_path() -> PathBuf {
    if let Some(path) = env::var_os("VLC_REMOTE_CONFIG") {
        return path.into();
    }
    let home = env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(windows) {
        env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home.map(|home| home.join("Library").join("Application Support"))
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".config")))
    };
    base.unwrap_or_else(|| PathBuf::from("."))
        .join("vlc-remote")
        .join("config.json")
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|error| format!("Could not create a random key: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Reads the settings file, creating it when missing. The access key and the VLC password
/// are generated when empty: the password only links this app to the VLC it starts, so
/// nobody has to choose or type it.
pub fn load_config(path: &Path) -> Result<Config, String> {
    let existed = path.exists();
    let mut config: Config = if existed {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
        serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?
    } else {
        Config::default()
    };
    let mut changed = !existed;
    if config.access_key.is_empty() {
        config.access_key = random_token()?;
        changed = true;
    }
    if config.vlc_password.is_empty() {
        config.vlc_password = random_token()?;
        changed = true;
    }
    if changed {
        save_config(path, &config)?;
    }
    Ok(config)
}

pub fn save_config(path: &Path, config: &Config) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|error| format!("Could not create {}: {error}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(config).expect("config serializes");
    fs::write(path, text).map_err(|error| format!("Could not write {}: {error}", path.display()))
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| ureq::AgentBuilder::new().timeout(Duration::from_secs(3)).build())
}

/// Percent-encodes everything except unreserved characters (so "+10S" becomes "%2B10S").
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (byte as char).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

pub fn is_ok(status: &Value) -> bool {
    status["ok"] == true
}

/// Ask VLC for its status, optionally running a command first (status.json does both).
pub fn vlc_status(config: &Config, params: &[(&str, &str)]) -> Value {
    let mut url = format!("{}/requests/status.json", config.vlc_url.trim_end_matches('/'));
    if !params.is_empty() {
        let query: Vec<String> = params
            .iter()
            .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
            .collect();
        url = format!("{url}?{}", query.join("&"));
    }
    let auth = format!("Basic {}", STANDARD.encode(format!(":{}", config.vlc_password)));
    let data = match agent().get(&url).set("Authorization", &auth).call() {
        Ok(response) => response
            .into_string()
            .ok()
            .and_then(|body| serde_json::from_str::<Value>(&body).ok()),
        Err(ureq::Error::Status(401, _)) => return json!({"ok": false, "error": "vlc_auth"}),
        Err(_) => None,
    };
    let Some(data) = data else {
        return json!({"ok": false, "error": "vlc_down"});
    };
    let meta = &data["information"]["category"]["meta"];
    let title = [&meta["title"], &meta["filename"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|title| !title.is_empty())
        .unwrap_or("");
    json!({
        "ok": true,
        "state": data["state"].clone(),
        "time": data["time"].clone(),
        "length": data["length"].clone(),
        "volume": data["volume"].clone(),
        "title": title,
        "source": "VLC",
        "can": {"seek": true, "volume": true, "next": true, "prev": true},
    })
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn header_value<'a>(request: &'a Request, name: &'static str) -> &'a str {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
        .unwrap_or("")
}

/// Compares the whole key every time so the response time does not hint at how much matched.
fn keys_match(sent: &str, expected: &str) -> bool {
    sent.len() == expected.len()
        && sent.bytes().zip(expected.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = text.get(i + 1..i + 3).filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()));
        match (bytes[i], hex) {
            (b'%', Some(hex)) => {
                out.push(u8::from_str_radix(hex, 16).expect("checked hex digits"));
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

/// The name the page sends (percent-encoded), without control characters and at most 20 long.
fn clean_name(raw: &str) -> String {
    let name: String = String::from_utf8_lossy(&percent_decode(raw))
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    name.trim().chars().take(20).collect()
}

fn json_response(code: u16, body: Value) -> Reply {
    Response::from_string(body.to_string())
        .with_status_code(code)
        .with_header(header("Content-Type", "application/json"))
        .with_header(header("Cache-Control", "no-store"))
}

fn page() -> Reply {
    Response::from_string(PAGE)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Content-Type-Options", "nosniff"))
        .with_header(header("Referrer-Policy", "no-referrer"))
}

/// The page server's state: the settings, which player the page controls, and the last
/// action, which everyone on the page sees.
pub struct Remote {
    config: Config,
    player: Mutex<Player>,
    allow_tracks: AtomicBool,
    require_name: AtomicBool,
    media_app: Mutex<Option<String>>,
    /// Set when the host closes the app: for its last couple of seconds the page is told so.
    closing: AtomicBool,
    last: Mutex<Option<Value>>,
    on_action: Box<dyn Fn(&str, &str) + Send + Sync>,
}

impl Remote {
    /// `on_action(who, action)` runs after each action the page triggers successfully.
    pub fn new(config: Config, on_action: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        Self {
            player: Mutex::new(config.player),
            allow_tracks: AtomicBool::new(config.allow_tracks),
            require_name: AtomicBool::new(config.require_name),
            media_app: Mutex::new(config.media_app.clone()),
            closing: AtomicBool::new(false),
            config,
            last: Mutex::new(None),
            on_action: Box::new(on_action),
        }
    }

    pub fn require_name(&self) -> bool {
        self.require_name.load(Ordering::SeqCst)
    }

    pub fn set_require_name(&self, required: bool) {
        self.require_name.store(required, Ordering::SeqCst);
    }

    pub fn media_app(&self) -> Option<String> {
        self.media_app.lock().unwrap().clone()
    }

    pub fn set_media_app(&self, app: Option<String>) {
        *self.media_app.lock().unwrap() = app;
    }

    /// From now on the page is told that the host closed the app.
    pub fn set_closing(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub fn player(&self) -> Player {
        *self.player.lock().unwrap()
    }

    pub fn set_player(&self, player: Player) {
        *self.player.lock().unwrap() = player;
    }

    pub fn allow_tracks(&self) -> bool {
        self.allow_tracks.load(Ordering::SeqCst)
    }

    pub fn set_allow_tracks(&self, allow: bool) {
        self.allow_tracks.store(allow, Ordering::SeqCst);
    }

    /// The status of whichever player the page controls right now.
    pub fn status(&self) -> Value {
        match self.player() {
            Player::Vlc => vlc_status(&self.config, &[]),
            Player::System => media::status(self.media_app().as_deref()),
        }
    }

    /// Adds what every reply to the page carries: the player in use, the host's choices and
    /// the last action.
    fn annotated(&self, mut status: Value) -> Value {
        status["player"] = json!(self.player());
        status["tracks"] = json!(self.allow_tracks());
        status["nameRequired"] = json!(self.require_name());
        status["last"] = self.last.lock().unwrap().clone().unwrap_or(Value::Null);
        status
    }

    fn run_action(&self, action: &str, request: &Request) -> Reply {
        let config = &self.config;
        let volume_step = VOLUME_STEPS.iter().find(|(name, _)| *name == action).map(|&(_, step)| step);
        let params = ACTIONS.iter().find(|(name, _)| *name == action).map(|&(_, params)| params);
        if volume_step.is_none() && params.is_none() {
            return json_response(404, json!({"ok": false, "error": "unknown_action"}));
        }
        // The host can require a name, so everyone sees who did what.
        let who = clean_name(header_value(request, "X-Name"));
        if who.is_empty() && self.require_name() {
            return json_response(400, json!({"ok": false, "error": "name_required"}));
        }
        if TRACK_ACTIONS.contains(&action) && !self.allow_tracks() {
            return json_response(403, json!({"ok": false, "error": "tracks_disabled"}));
        }
        let status = if self.player() == Player::System {
            media::act(action, self.media_app().as_deref())
        } else if let Some(step) = volume_step {
            let current = vlc_status(config, &[]);
            if is_ok(&current) {
                let volume = current["volume"].as_f64().unwrap_or(0.0) as i64;
                let target = (volume + step).clamp(0, VOLUME_MAX);
                let mut status = vlc_status(config, &[("command", "volume"), ("val", &target.to_string())]);
                // VLC applies the volume a moment later, so its reply still has the old one.
                if is_ok(&status) {
                    status["volume"] = json!(target);
                }
                status
            } else {
                current
            }
        } else {
            vlc_status(config, params.unwrap_or_default())
        };
        if is_ok(&status) {
            let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            (self.on_action)(&who, action);
            *self.last.lock().unwrap() = Some(json!({"who": who, "action": action, "at": at}));
        }
        json_response(200, self.annotated(status))
    }

    fn handle(&self, request: Request) {
        let route = request.url().split('?').next().unwrap_or_default().to_string();
        let authorized = keys_match(header_value(&request, "X-Key"), &self.config.access_key);
        let unauthorized = || json_response(401, json!({"ok": false, "error": "unauthorized"}));
        let closing = self.closing.load(Ordering::SeqCst);
        let response = match (request.method(), route.as_str()) {
            (Method::Get, "/" | "/index.html") => page(),
            // The host is closing the app: say so instead of controlling anything.
            (_, api) if closing && api.starts_with("/api/") => {
                json_response(503, json!({"ok": false, "error": "host_closed"}))
            }
            // Artwork for the lock screen / notification media controls on the friends' devices.
            (Method::Get, "/icon.png") => Response::from_data(ICON_PNG)
                .with_header(header("Content-Type", "image/png"))
                .with_header(header("Cache-Control", "max-age=86400")),
            (Method::Get, "/api/status") if !authorized => unauthorized(),
            (Method::Get, "/api/status") => json_response(200, self.annotated(self.status())),
            (Method::Post, _) if !authorized => unauthorized(),
            (Method::Post, route) => self.run_action(route.strip_prefix("/api/").unwrap_or(route), &request),
            _ => json_response(404, json!({"ok": false, "error": "not_found"})),
        };
        let _ = request.respond(response);
    }
}

pub enum BindError {
    InUse(u16),
    Other(String),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse(port) => write!(
                f,
                "Port {port} is already in use. Is VLC Remote already running? Close that window and try again."
            ),
            Self::Other(detail) => write!(f, "Could not start the server: {detail}"),
        }
    }
}

pub fn bind(config: &Config) -> Result<Server, BindError> {
    Server::http((config.host.as_str(), config.port)).map_err(|error| {
        match error.downcast_ref::<io::Error>().map(io::Error::kind) {
            Some(io::ErrorKind::AddrInUse) => BindError::InUse(config.port),
            _ => BindError::Other(error.to_string()),
        }
    })
}

/// Answers the page until the process ends, one thread per request.
pub fn serve(server: Server, remote: Arc<Remote>) {
    for request in server.incoming_requests() {
        let remote = Arc::clone(&remote);
        thread::spawn(move || remote.handle(request));
    }
}

/// What happened when making sure VLC is up, or when opening a video in it.
pub enum VlcLaunch {
    /// A VLC with the web interface was already running; any files given were not opened.
    Reused { files_ignored: bool },
    Started,
    Opened,
    WrongPassword,
    NotFound,
    Failed(String),
    NotAnswering,
}

pub fn vlc_installed(config: &Config) -> bool {
    find_vlc(config).is_some()
}

/// Installs VLC with winget (VLC's installer asks Windows for admin approval). It counts as
/// done once VLC can be found, which also covers winget saying it was already installed.
#[cfg(windows)]
pub fn install_vlc(config: &Config) -> Result<(), String> {
    let status = hidden(
        Command::new("winget")
            .args(["install", "--id", "VideoLAN.VLC", "--exact", "--silent"])
            .args(["--accept-package-agreements", "--accept-source-agreements"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .status()
    .map_err(|_| "winget is not available".to_string())?;
    if vlc_installed(config) { Ok(()) } else { Err(format!("winget finished with {status}")) }
}

#[cfg(not(windows))]
pub fn install_vlc(_config: &Config) -> Result<(), String> {
    Err("install VLC from https://www.videolan.org".into())
}

fn find_vlc(config: &Config) -> Option<PathBuf> {
    let mut candidates = vec![PathBuf::from(&config.vlc_path), PathBuf::from(default_vlc_path())];
    if cfg!(windows) {
        candidates.push(r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe".into());
    }
    if cfg!(target_os = "macos") {
        if let Some(home) = env::var_os("HOME") {
            candidates.push(PathBuf::from(home).join("Applications/VLC.app/Contents/MacOS/VLC"));
        }
    }
    let program = if cfg!(windows) { "vlc.exe" } else { "vlc" };
    candidates.extend(env::var_os("PATH").iter().flat_map(env::split_paths).map(|dir| dir.join(program)));
    candidates.into_iter().find(|path| path.is_file())
}

fn host_and_port(url: &str) -> (String, u16) {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    match authority.rsplit_once(':') {
        Some((host, port)) => (host.to_string(), port.parse().unwrap_or(8080)),
        None => (authority.to_string(), 8080),
    }
}

/// Make sure a VLC with the web interface is up, starting one (with `files`) if needed.
pub fn ensure_vlc(config: &Config, files: &[String]) -> VlcLaunch {
    let status = vlc_status(config, &[]);
    if is_ok(&status) {
        return VlcLaunch::Reused { files_ignored: !files.is_empty() };
    }
    if status["error"] == "vlc_auth" {
        return VlcLaunch::WrongPassword;
    }
    let Some(exe) = find_vlc(config) else {
        return VlcLaunch::NotFound;
    };
    let (host, port) = host_and_port(&config.vlc_url);
    let mut command = Command::new(&exe);
    // Lets this VLC open next to one that is already running. macOS builds have no such option.
    if cfg!(any(windows, target_os = "linux")) {
        command.arg("--no-one-instance");
    }
    let started = command
        .args(["--extraintf", "http", "--http-host", &host, "--http-port", &port.to_string()])
        .args(["--http-password", &config.vlc_password])
        .args(files)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let child = match started {
        Ok(child) => child,
        Err(error) => return VlcLaunch::Failed(format!("{}: {error}", exe.display())),
    };
    // close_vlc() closes it politely when the app closes; the job also ends it if the app is killed.
    close_with_this_process(&child);
    *STARTED_VLC.lock().unwrap() = Some(child);
    for _ in 0..20 {
        thread::sleep(Duration::from_millis(500));
        if is_ok(&vlc_status(config, &[])) {
            return VlcLaunch::Started;
        }
    }
    VlcLaunch::NotAnswering
}

/// Opens a video in the VLC we control, starting VLC with it when it is not running.
pub fn open_video(config: &Config, path: &Path) -> VlcLaunch {
    let file = path.to_string_lossy().into_owned();
    if is_ok(&vlc_status(config, &[])) {
        let status = vlc_status(config, &[("command", "in_play"), ("input", &file)]);
        return if is_ok(&status) { VlcLaunch::Opened } else { VlcLaunch::Failed("VLC did not take the file".into()) };
    }
    match ensure_vlc(config, &[file]) {
        VlcLaunch::Started => VlcLaunch::Opened,
        other => other,
    }
}

/// Closes the VLC this app started: first by asking its window to close (so VLC exits the
/// normal way and keeps its settings), then by force after 3 seconds.
pub fn close_vlc() {
    let Some(mut child) = STARTED_VLC.lock().unwrap().take() else {
        return;
    };
    if matches!(child.try_wait(), Ok(Some(_))) {
        return; // already closed by the user
    }
    ask_to_close(child.id());
    for _ in 0..30 {
        thread::sleep(Duration::from_millis(100));
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Posts WM_CLOSE to the visible top-level windows of a process, like clicking their X button.
#[cfg(windows)]
fn ask_to_close(pid: u32) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };
    use windows_sys::core::BOOL;

    unsafe extern "system" fn close_if_owned(window: HWND, pid: LPARAM) -> BOOL {
        let mut owner = 0u32;
        unsafe {
            GetWindowThreadProcessId(window, &mut owner);
            if owner == pid as u32 && IsWindowVisible(window) != 0 {
                PostMessageW(window, WM_CLOSE, 0, 0);
            }
        }
        1 // keep enumerating
    }
    unsafe {
        EnumWindows(Some(close_if_owned), pid as LPARAM);
    }
}

#[cfg(not(windows))]
fn ask_to_close(pid: u32) {
    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
}

/// Whether a program with this exe name is running (Windows' tasklist; exe names are not
/// translated, so the check works in any Windows language).
#[cfg(windows)]
pub fn process_running(exe: &str) -> bool {
    hidden(
        Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {exe}"), "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null()),
    )
    .output()
    .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).to_lowercase().contains(&exe.to_lowercase()))
}

/// Console helpers (cloudflared, clip, cmd) would otherwise flash a black window next to the app.
fn hidden(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Puts the child in a job that Windows closes when this process ends, however it ends,
/// so neither the public tunnel nor the VLC the app started outlives the app.
#[cfg(windows)]
fn close_with_this_process(child: &Child) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    // The job handle is created once and left open until the process exits.
    static JOB: OnceLock<usize> = OnceLock::new();
    let job = *JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if !job.is_null() {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
        }
        job as usize
    });
    if job != 0 {
        unsafe {
            AssignProcessToJobObject(job as _, child.as_raw_handle() as _);
        }
    }
}

#[cfg(not(windows))]
fn close_with_this_process(_child: &Child) {}

/// The quick-tunnel address in a cloudflared log line. cloudflared also logs
/// https://api.trycloudflare.com/... when something fails; that is not our link.
fn tunnel_link(line: &str) -> Option<String> {
    const SUFFIX: &str = ".trycloudflare.com";
    let mut rest = line;
    while let Some(start) = rest.find("https://") {
        rest = &rest[start + "https://".len()..];
        let host: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '.')
            .collect();
        if let Some(name) = host.strip_suffix(SUFFIX) {
            if !name.is_empty() && !name.contains('.') && name != "api" {
                return Some(format!("https://{host}"));
            }
        }
    }
    None
}

pub fn install_hint() -> &'static str {
    if cfg!(windows) {
        "winget install Cloudflare.cloudflared"
    } else if cfg!(target_os = "macos") {
        "brew install cloudflared"
    } else {
        "https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/"
    }
}

/// Where the app keeps the cloudflared it downloads: next to the settings file.
fn local_cloudflared() -> PathBuf {
    config_path().with_file_name(if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" })
}

/// cloudflared on PATH, the one the app downloaded, or where its installers put it. (Apps
/// opened from Finder do not get the shell's PATH, hence the Homebrew folders.)
fn find_cloudflared() -> Option<PathBuf> {
    let program = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
    let mut candidates: Vec<PathBuf> =
        env::var_os("PATH").iter().flat_map(env::split_paths).map(|dir| dir.join(program)).collect();
    candidates.push(local_cloudflared());
    if cfg!(windows) {
        candidates.push(r"C:\Program Files (x86)\cloudflared\cloudflared.exe".into());
        candidates.push(r"C:\Program Files\cloudflared\cloudflared.exe".into());
    } else {
        candidates.push("/opt/homebrew/bin/cloudflared".into());
        candidates.push("/usr/local/bin/cloudflared".into());
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Downloads cloudflared from Cloudflare's GitHub releases into the settings folder (no
/// installer, no admin rights) and keeps it only if Windows confirms it is signed by
/// Cloudflare. `progress(megabytes)` is called every half second while it downloads.
#[cfg(windows)]
pub fn install_cloudflared(progress: impl Fn(u64)) -> Result<PathBuf, String> {
    const URL: &str = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe";
    let target = local_cloudflared();
    let partial = target.with_extension("download");
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    }
    // curl.exe ships with Windows 10 (1803+) and 11.
    let mut curl = hidden(
        Command::new("curl.exe")
            .args(["--location", "--fail", "--silent", "--show-error", "--output"])
            .arg(&partial)
            .arg(URL)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )
    .spawn()
    .map_err(|error| format!("curl.exe: {error}"))?;
    let finished = loop {
        if let Some(status) = curl.try_wait().map_err(|error| error.to_string())? {
            break status;
        }
        progress(fs::metadata(&partial).map(|meta| meta.len() / 1_000_000).unwrap_or(0));
        thread::sleep(Duration::from_millis(500));
    };
    if !finished.success() {
        let mut detail = String::new();
        if let Some(mut stderr) = curl.stderr.take() {
            let _ = io::Read::read_to_string(&mut stderr, &mut detail);
        }
        let _ = fs::remove_file(&partial);
        return Err(format!("download failed: {}", detail.trim()));
    }
    if !signed_by_cloudflare(&partial) {
        let _ = fs::remove_file(&partial);
        return Err("the downloaded file is not signed by Cloudflare, so it was deleted".into());
    }
    let _ = fs::remove_file(&target);
    fs::rename(&partial, &target).map_err(|error| format!("{}: {error}", target.display()))?;
    Ok(target)
}

#[cfg(not(windows))]
pub fn install_cloudflared(_progress: impl Fn(u64)) -> Result<PathBuf, String> {
    Err(format!("install it with: {}", install_hint()))
}

/// Asks Windows (Authenticode, via PowerShell) whether the file carries a valid signature from
/// "Cloudflare, Inc.". The script goes base64-encoded and the path through an environment
/// variable, so nothing needs quoting.
#[cfg(windows)]
fn signed_by_cloudflare(file: &Path) -> bool {
    const SCRIPT: &str = "$s = Get-AuthenticodeSignature -LiteralPath $env:VLC_REMOTE_CHECK\n\
        if ($s.Status -eq 'Valid' -and $s.SignerCertificate.GetNameInfo('SimpleName', $false) -eq 'Cloudflare, Inc.') { exit 0 }\n\
        exit 1";
    let utf16: Vec<u8> = SCRIPT.encode_utf16().flat_map(u16::to_le_bytes).collect();
    hidden(
        Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &STANDARD.encode(utf16)])
            .env("VLC_REMOTE_CHECK", file)
            // Started from PowerShell 7, the child would inherit its module paths and fail to
            // load Get-AuthenticodeSignature; without the variable it uses its own defaults.
            .env_remove("PSModulePath")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .status()
    .is_ok_and(|status| status.success())
}

/// What the tunnel tells the window or the console.
pub enum TunnelEvent {
    /// cloudflared has a link, but Cloudflare may not route it yet; it is being checked.
    Checking,
    /// The friends link. `verified` is false when it could not be confirmed to open in time.
    Ready { link: String, verified: bool },
}

/// Why cloudflared stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum TunnelEnd {
    /// It had given a link, which no longer works.
    Closed,
    /// No link: Cloudflare limits how many quick tunnels one address may create in a while.
    /// With the seconds left until it allows a new one, when Cloudflare says.
    RateLimited(Option<u64>),
    /// No link, with cloudflared's own last error.
    Failed(String),
}

/// How often and how long a new link is checked before it is shown anyway (2 s x 75 = 150 s).
/// Cloudflare usually makes a quick tunnel reachable within a minute but has taken 90 seconds.
const LINK_CHECK_PAUSE: Duration = Duration::from_secs(2);
const LINK_CHECK_TRIES: usize = 75;
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Runs a Cloudflare quick tunnel to the page. `on_event` hears `Checking` and then `Ready`
/// with the full friends link; `on_closed` hears why if cloudflared stops (and nothing is
/// announced after that). None means cloudflared is missing.
pub fn start_tunnel(
    port: u16,
    key: &str,
    on_event: impl Fn(TunnelEvent) + Send + 'static,
    on_closed: impl FnOnce(TunnelEnd) + Send + 'static,
) -> Option<Child> {
    let mut child = hidden(
        Command::new(find_cloudflared()?)
            .args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{port}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )
    .spawn()
    .ok()?;
    close_with_this_process(&child);
    let stderr = child.stderr.take()?;
    let key = key.to_string();
    // Set (under the lock) when cloudflared stops, so no event is sent after `on_closed`.
    let closed = Arc::new(Mutex::new(false));
    let mut on_event = Some(on_event);
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        let mut last_error = None;
        // Keep draining after the link is found so cloudflared never blocks on a full pipe.
        while matches!(reader.read_until(b'\n', &mut line), Ok(read) if read > 0) {
            let text = String::from_utf8_lossy(&line);
            last_error = log_error(&text).or(last_error);
            if let Some(base) = tunnel_link(&text) {
                if let Some(on_event) = on_event.take() {
                    announce_when_reachable(base, key.clone(), Arc::clone(&closed), on_event);
                }
            }
            line.clear();
        }
        // `on_event` is still here only when no link was ever found.
        let end = match on_event {
            None => TunnelEnd::Closed,
            Some(_) => match why_no_link(last_error) {
                TunnelEnd::RateLimited(_) => TunnelEnd::RateLimited(limit_seconds_left()),
                other => other,
            },
        };
        let mut closed = closed.lock().unwrap();
        *closed = true;
        on_closed(end);
    });
    Some(child)
}

/// The error in a cloudflared log line, without its timestamp. The line that ends a failed
/// start has no level at all ("quick tunnel provisioning failed with status 429: ...").
fn log_error(line: &str) -> Option<String> {
    let line = line.trim();
    let text = match line.split_once(" ERR ") {
        Some((_, text)) => text.trim(),
        None if [" INF ", " WRN ", " DBG "].iter().any(|level| line.contains(level)) => return None,
        None => line,
    };
    (!text.is_empty()).then(|| text.chars().take(160).collect())
}

fn why_no_link(last_error: Option<String>) -> TunnelEnd {
    match last_error {
        Some(error) if ["status 429", "error code: 1015", "Too Many Requests"].iter().any(|sign| error.contains(sign)) => {
            TunnelEnd::RateLimited(None)
        }
        Some(error) => TunnelEnd::Failed(error),
        None => TunnelEnd::Failed("cloudflared stopped".into()),
    }
}

/// Asks Cloudflare how long the limit still lasts. Only a POST creates a tunnel; this GET is
/// refused like any other request while the limit is on, and does not make it longer.
fn limit_seconds_left() -> Option<u64> {
    retry_after(&curl_output(&["--dump-header", "-", "--output", NULL_DEVICE, "https://api.trycloudflare.com/tunnel"])?)
}

/// The seconds in a Retry-After response header (its other form, a date, is not used here).
fn retry_after(headers: &str) -> Option<u64> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("retry-after").then(|| value.trim().parse().ok())?
    })
}

/// Says the link is being checked, waits until it really opens, then hands it over.
///
/// cloudflared prints the link before Cloudflare routes it: for a few seconds up to over a
/// minute, opening it gives "server not found" or Cloudflare's error 1033 (HTTP 530), and DNS
/// servers may keep answering "no such name" for another minute (the domain's negative-cache
/// time). Friends who got the link right away saw it as broken, so it is shown once it works.
fn announce_when_reachable(
    base: String,
    key: String,
    closed: Arc<Mutex<bool>>,
    on_event: impl Fn(TunnelEvent) + Send + 'static,
) {
    thread::spawn(move || {
        {
            let closed = closed.lock().unwrap();
            if *closed {
                return;
            }
            on_event(TunnelEvent::Checking);
        }
        let host = base.trim_start_matches("https://");
        let verified = wait_for_link(host, || *closed.lock().unwrap());
        let closed = closed.lock().unwrap();
        if !*closed {
            on_event(TunnelEvent::Ready { link: format!("{base}/#{key}"), verified });
        }
    });
}

/// True once the link has opened twice in a row; false when it could not be checked or
/// did not open within the time limit.
fn wait_for_link(host: &str, gone: impl Fn() -> bool) -> bool {
    // Cloudflare's edge, found through a name that always exists. Looking up the new name here
    // would leave exactly the "no such name" answer this check is meant to keep out of caches.
    let edge = std::net::ToSocketAddrs::to_socket_addrs(&("trycloudflare.com", 443))
        .ok()
        .and_then(|mut addresses| addresses.find(|address| address.is_ipv4()))
        .map(|address| address.ip().to_string());
    let Some(edge) = edge else { return false };
    if curl_output(&["--version"]).is_none() {
        return false;
    }
    // cloudflared registers its connection just after printing the link.
    thread::sleep(LINK_CHECK_PAUSE);
    poll_until_stable(|| link_opens(host, &edge), gone, LINK_CHECK_TRIES, LINK_CHECK_PAUSE) == Readiness::Ready
}

/// A request through Cloudflare reaches this app (only the app answers /icon.png with 200),
/// and public DNS (1.1.1.1, over HTTPS) knows the name. A network that blocks 1.1.1.1 does
/// not hold the link back: only a clear "no such name" does.
fn link_opens(host: &str, edge: &str) -> bool {
    let web = curl_output(&[
        "--output",
        NULL_DEVICE,
        "--write-out",
        "%{http_code}",
        "--resolve",
        &format!("{host}:443:{edge}"),
        &format!("https://{host}/icon.png"),
    ]);
    if web.as_deref() != Some("200") {
        return false;
    }
    let dns = curl_output(&["--header", "accept: application/dns-json", &format!("https://1.1.1.1/dns-query?name={host}&type=A")]);
    dns.as_deref().and_then(dns_has_answer) != Some(false)
}

/// What curl printed, or None when curl could not be run. curl ships with Windows 10 and 11.
fn curl_output(args: &[&str]) -> Option<String> {
    let mut command = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    command.args(["--silent", "--max-time", "5"]);
    if cfg!(windows) {
        // Windows' curl checks certificate revocation online, which some networks block.
        command.arg("--ssl-no-revoke");
    }
    command.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    let output = hidden(&mut command).output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What 1.1.1.1's JSON reply says about a name: Some(true) it has an address, Some(false)
/// "no such name" or no address yet, None when the reply is not a usable answer.
fn dns_has_answer(reply: &str) -> Option<bool> {
    let reply: Value = serde_json::from_str(reply).ok()?;
    match reply["Status"].as_i64()? {
        0 => Some(reply["Answer"].as_array().is_some_and(|answers| !answers.is_empty())),
        3 => Some(false),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Readiness {
    Ready,
    Gone,
    TimedOut,
}

/// Runs `check` up to `tries` times, `pause` apart, until it passes twice in a row (Ready)
/// or `gone` turns true (Gone).
fn poll_until_stable(mut check: impl FnMut() -> bool, gone: impl Fn() -> bool, tries: usize, pause: Duration) -> Readiness {
    let mut passes = 0;
    for attempt in 0..tries {
        if attempt > 0 {
            thread::sleep(pause);
        }
        if gone() {
            return Readiness::Gone;
        }
        passes = if check() { passes + 1 } else { 0 };
        if passes == 2 {
            return Readiness::Ready;
        }
    }
    if gone() { Readiness::Gone } else { Readiness::TimedOut }
}

pub fn copy_to_clipboard(text: &str) -> bool {
    let tools: &[(&str, &[&str])] = if cfg!(windows) {
        &[("clip", &[])]
    } else if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"])]
    };
    tools.iter().any(|(program, args)| {
        let child = hidden(
            Command::new(program)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .spawn();
        child
            .and_then(|mut child| {
                child.stdin.take().expect("piped stdin").write_all(text.as_bytes())?;
                child.wait()
            })
            .is_ok_and(|status| status.success())
    })
}

/// Opens a web link in the default browser.
pub fn open_url(url: &str) {
    let mut command = if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    } else if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.arg(url);
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    };
    let _ = hidden(&mut command).spawn();
}

/// Shows a folder in the system's file manager.
pub fn open_folder(path: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = Command::new(program).arg(path).spawn();
}

/// The local time as HH:MM:SS, for the activity log.
pub fn now_hms() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_link_ignores_api_and_plain_lines() {
        assert_eq!(tunnel_link(r#"ERR Post "https://api.trycloudflare.com/tunnel": EOF"#), None);
        assert_eq!(tunnel_link("INF Requesting new quick Tunnel on trycloudflare.com..."), None);
        assert_eq!(tunnel_link("see https://example.com/docs"), None);
    }

    #[test]
    fn tunnel_link_finds_the_quick_tunnel() {
        let line = "INF |  https://quiet-lake-1234.trycloudflare.com  |";
        assert_eq!(tunnel_link(line).as_deref(), Some("https://quiet-lake-1234.trycloudflare.com"));
    }

    #[test]
    fn a_failed_start_says_why() {
        let why = |lines: &[&str]| {
            why_no_link(lines.iter().fold(None, |last, line| log_error(line).or(last)))
        };
        let requesting = "2026-12-24T13:53:23Z INF Requesting new quick Tunnel on trycloudflare.com...\n";
        assert_eq!(
            why(&[requesting, "quick tunnel provisioning failed with status 429: error code: 1015\n", "\n"]),
            TunnelEnd::RateLimited(None)
        );
        assert_eq!(
            why(&[requesting, "2026-12-24T13:53:25Z ERR failed to request quick Tunnel: no such host\n"]),
            TunnelEnd::Failed("failed to request quick Tunnel: no such host".into())
        );
        assert_eq!(why(&[requesting]), TunnelEnd::Failed("cloudflared stopped".into()));
    }

    #[test]
    fn retry_after_is_read_from_the_headers() {
        let limited = "HTTP/1.1 429 Too Many Requests\r\nDate: Thu, 24 Dec 2026 14:37:27 GMT\r\nRetry-After: 515\r\n\r\n";
        assert_eq!(retry_after(limited), Some(515));
        assert_eq!(retry_after("HTTP/2 429\r\nretry-after: 7\r\n"), Some(7));
        assert_eq!(retry_after("HTTP/2 405\r\ndate: now\r\n"), None);
        assert_eq!(retry_after("retry-after: Thu, 24 Dec 2026 14:46:00 GMT\r\n"), None);
    }

    #[test]
    fn dns_answer_tells_found_missing_and_unknown_apart() {
        let found = r#"{"Status":0,"Answer":[{"name":"a.trycloudflare.com","type":1,"data":"104.16.230.132"}]}"#;
        let missing = r#"{"Status":3,"Authority":[{"name":"trycloudflare.com","type":6}]}"#;
        let empty = r#"{"Status":0}"#;
        assert_eq!(dns_has_answer(found), Some(true));
        assert_eq!(dns_has_answer(missing), Some(false));
        assert_eq!(dns_has_answer(empty), Some(false));
        assert_eq!(dns_has_answer(""), None);
        assert_eq!(dns_has_answer(r#"{"Status":2}"#), None);
    }

    #[test]
    fn link_is_ready_only_after_two_passes_in_a_row() {
        let mut answers = [false, true, false, true, true, true].into_iter();
        let mut calls = 0;
        let result = poll_until_stable(
            || {
                calls += 1;
                answers.next().unwrap()
            },
            || false,
            10,
            Duration::ZERO,
        );
        assert_eq!(result, Readiness::Ready);
        assert_eq!(calls, 5);
    }

    #[test]
    fn link_check_stops_when_the_tunnel_closes_or_time_runs_out() {
        let mut calls = 0;
        let gone = poll_until_stable(|| true, || true, 10, Duration::ZERO);
        assert_eq!(gone, Readiness::Gone);
        let timed_out = poll_until_stable(
            || {
                calls += 1;
                false
            },
            || false,
            4,
            Duration::ZERO,
        );
        assert_eq!(timed_out, Readiness::TimedOut);
        assert_eq!(calls, 4);
    }

    #[test]
    fn encode_escapes_plus_for_seek() {
        assert_eq!(encode("+10S"), "%2B10S");
        assert_eq!(encode("pl_forcepause"), "pl_forcepause");
    }

    #[test]
    fn clean_name_decodes_arabic_and_strips_controls() {
        assert_eq!(clean_name("%D8%B3%D8%A7%D8%B1%D8%A9"), "سارة");
        assert_eq!(clean_name(&format!("a%01b{}", "x".repeat(40))), format!("ab{}", "x".repeat(18)));
        assert_eq!(clean_name("100%"), "100%");
        assert_eq!(clean_name("%G1"), "%G1");
    }

    #[test]
    fn keys_must_match_exactly() {
        assert!(keys_match("abc123", "abc123"));
        assert!(!keys_match("abc124", "abc123"));
        assert!(!keys_match("abc", "abc123"));
        assert!(!keys_match("", "abc123"));
    }

    #[cfg(windows)]
    #[test]
    fn only_files_signed_by_cloudflare_pass() {
        // Unsigned (this test binary) and validly signed by someone else (Microsoft) both fail.
        assert!(!signed_by_cloudflare(&env::current_exe().unwrap()));
        assert!(!signed_by_cloudflare(Path::new(r"C:\Windows\System32\curl.exe")));
        let installed = Path::new(r"C:\Program Files (x86)\cloudflared\cloudflared.exe");
        if installed.is_file() {
            assert!(signed_by_cloudflare(installed));
        }
    }

    #[test]
    fn host_and_port_from_vlc_url() {
        assert_eq!(host_and_port("http://127.0.0.1:8090"), ("127.0.0.1".to_string(), 8090));
        assert_eq!(host_and_port("http://localhost/"), ("localhost".to_string(), 8080));
    }
}
