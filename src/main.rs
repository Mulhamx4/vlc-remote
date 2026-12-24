//! VLC Remote: a tiny web page that lets friends play / pause / seek the VLC on this PC.
//!
//! Opens a small window by default. `--headless` runs in the console instead.

// A windowed app on Windows, so double-clicking it does not open a console next to the window.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod gui;
mod media;
mod remote;

use std::env;
use std::io::{self, IsTerminal};
use std::sync::Arc;

use remote::{Player, VlcLaunch};

const USAGE: &str = "\
Usage: vlc-remote [options] [video files]

Starts VLC (with its web interface), the remote page and a public Cloudflare tunnel,
and shows the link to send to your friends. Dragging a video onto the program opens it.

Options:
  --headless    run in the console instead of a window
  --no-vlc      don't start VLC (it must already have its web interface on)
  --no-tunnel   local only, no public link
  -h, --help    show this help

Settings live in the file shown at startup (VLC_REMOTE_CONFIG overrides its path).
Set \"player\" to \"system\" there to control whatever plays in Windows' media overlay
(YouTube in a browser, Spotify, ...) instead of VLC; the window has a switch for it.";

/// What the command line asked for.
pub struct Options {
    pub no_vlc: bool,
    pub no_tunnel: bool,
    pub files: Vec<String>,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    let help = has("-h") || has("--help");
    let console = help || has("--headless");
    if console {
        attach_parent_console();
    }
    if help {
        println!("{USAGE}");
        return;
    }
    let options = Options {
        no_vlc: has("--no-vlc"),
        no_tunnel: has("--no-tunnel"),
        files: args.iter().filter(|arg| !arg.starts_with('-')).cloned().collect(),
    };
    let result = if console { run_headless(&options) } else { gui::run(options) };
    if let Err(message) = result {
        if console {
            eprintln!("{message}");
            if io::stdin().is_terminal() {
                eprintln!("Press Enter to close.");
                let _ = io::stdin().read_line(&mut String::new());
            }
        } else {
            gui::show_error(&message);
        }
        std::process::exit(1);
    }
}

/// The exe is a windowed app; in console mode, print to the terminal it was started from.
#[cfg(windows)]
fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE};
    // Output that is already redirected (to a file or a pipe) is left alone.
    unsafe {
        if GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

fn describe(outcome: &VlcLaunch) -> String {
    match outcome {
        VlcLaunch::Reused { files_ignored: false } => "VLC is already running with its web interface; using it.".into(),
        VlcLaunch::Reused { files_ignored: true } => "VLC is already running with its web interface; using it.\n\
             Open the video in that VLC window; files given to this command are ignored."
            .into(),
        VlcLaunch::Started => "VLC is up.".into(),
        VlcLaunch::Opened => "The video was opened in VLC.".into(),
        VlcLaunch::WrongPassword => "A VLC is already on that port but rejects the password in the settings file.\n\
             Close that VLC window and run this again."
            .into(),
        VlcLaunch::NotFound => {
            "VLC was not found. Set vlc_path in the settings file, or start VLC with its web interface yourself.".into()
        }
        VlcLaunch::Failed(detail) => format!("Could not start VLC ({detail})."),
        VlcLaunch::NotAnswering => "VLC was started but its web interface is not answering yet; check the VLC window.".into(),
    }
}

/// The tunnel in console mode: the friends link and tunnel problems are printed.
fn console_tunnel(config: &remote::Config) -> Option<std::process::Child> {
    remote::start_tunnel(
        config.port,
        &config.access_key,
        |event| match event {
            remote::TunnelEvent::Checking => {
                println!("\nCloudflare is getting the public link ready (usually under a minute)...")
            }
            remote::TunnelEvent::Ready { link, verified } => {
                println!("\nFriends link:  {link}\n");
                if !verified {
                    println!("(Could not confirm that it opens yet. If it shows an error, try again in a minute.)");
                }
                if remote::copy_to_clipboard(&link) {
                    println!("(The link was copied to the clipboard.)");
                }
            }
        },
        |end| match end {
            remote::TunnelEnd::Closed => {
                println!("The tunnel stopped, so the public link no longer works. Restart to get a new one.")
            }
            remote::TunnelEnd::RateLimited(seconds) => {
                let wait = match seconds {
                    Some(seconds) => format!("{} min", seconds.div_ceil(60)),
                    None => "a while".into(),
                };
                println!(
                    "No public link: Cloudflare is limiting new links from this address for now. Wait {wait}, then restart."
                )
            }
            remote::TunnelEnd::Failed(detail) => println!("No public link; cloudflared said: {detail}"),
        },
    )
}

fn run_headless(options: &Options) -> Result<(), String> {
    let path = remote::config_path();
    let config = remote::load_config(&path)?;
    let server = remote::bind(&config).map_err(|error| error.to_string())?;
    println!("VLC Remote is running at http://{}:{}", config.host, config.port);
    println!("Access key: {}", config.access_key);
    println!("Local test link: {}", config.local_link());
    println!("Settings file: {}", path.display());

    if config.player == Player::System {
        println!("Controlling the player in Windows' media overlay (\"player\": \"system\").");
    } else if !options.no_vlc {
        println!("{}", describe(&remote::ensure_vlc(&config, &options.files)));
    }
    // Kept for as long as the server runs; the tunnel closes together with this process.
    let _tunnel = if options.no_tunnel {
        None
    } else {
        let mut tunnel = console_tunnel(&config);
        if tunnel.is_none() && cfg!(windows) {
            println!("cloudflared was not found; downloading it from Cloudflare (about 50 MB)...");
            match remote::install_cloudflared(|_| {}) {
                Ok(path) => {
                    println!("Installed {}", path.display());
                    tunnel = console_tunnel(&config);
                }
                Err(detail) => println!("Could not install cloudflared: {detail}"),
            }
        }
        if tunnel.is_none() {
            println!("cloudflared was not found, so there is no public link. Install it: {}", remote::install_hint());
        }
        tunnel
    };

    let service = remote::Remote::new(config, |who, action| {
        let shown = if who.is_empty() { "?" } else { who };
        println!("{}  {shown}  {action}", remote::now_hms());
    });
    remote::serve(server, Arc::new(service));
    Ok(())
}
