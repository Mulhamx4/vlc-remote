//! "Any player": the media sessions Windows shows in its media overlay (YouTube in a browser,
//! Spotify, Netflix, Media Player...). Reports the same status as VLC and takes the same
//! actions. Volume goes through the app's own volume in Windows' Volume Mixer, since media
//! sessions do not expose it.

#[cfg(not(windows))]
use serde_json::{Value, json};

#[cfg(windows)]
pub use windows_media::{act, sessions, status};

#[cfg(not(windows))]
pub fn status(_pinned: Option<&str>) -> Value {
    json!({"ok": false, "error": "media_unsupported"})
}

#[cfg(not(windows))]
pub fn act(_action: &str, pinned: Option<&str>) -> Value {
    status(pinned)
}

#[cfg(not(windows))]
pub fn sessions() -> Value {
    json!([])
}

/// Seconds to move for the seek actions the page sends.
fn seek_seconds(action: &str) -> Option<i64> {
    match action {
        "back60" => Some(-60),
        "back10" => Some(-10),
        "fwd10" => Some(10),
        "fwd60" => Some(60),
        _ => None,
    }
}

/// A readable app name from a media session's app id, such as "Chrome", "MSEdge",
/// "Spotify.exe" or "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic".
fn app_name(id: &str) -> String {
    const KNOWN: &[(&str, &str)] = &[
        ("chrome", "Chrome"),
        ("msedge", "Edge"),
        ("firefox", "Firefox"),
        ("brave", "Brave"),
        ("opera", "Opera"),
        ("vivaldi", "Vivaldi"),
        ("spotify", "Spotify"),
        ("whatsapp", "WhatsApp"),
        // WhatsApp's Store app id is its publisher code, with no "whatsapp" in it.
        ("5319275a.", "WhatsApp"),
        ("zunemusic", "Media Player"),
        ("zunevideo", "Movies & TV"),
        ("netflix", "Netflix"),
        ("vlc", "VLC"),
    ];
    let lower = id.to_lowercase();
    if let Some((_, name)) = KNOWN.iter().find(|(key, _)| lower.contains(key)) {
        return name.to_string();
    }
    let name = id.split('!').next().unwrap_or(id);
    let name = name.split('_').next().unwrap_or(name);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    name.rsplit(['\\', '.']).next().unwrap_or(name).to_string()
}

/// Lowercase letters and digits only, to compare an app name with an exe name
/// ("Media Player" and "Microsoft.Media.Player").
fn simplified(text: &str) -> String {
    text.chars().filter(char::is_ascii_alphanumeric).map(|ch| ch.to_ascii_lowercase()).collect()
}

/// Whether a running exe belongs to the app a media session names ("Edge" and "msedge",
/// "WhatsApp" and "WhatsApp", "Media Player" and "Microsoft.Media.Player").
fn exe_matches(app: &str, exe: &str) -> bool {
    let (app, exe) = (simplified(app), simplified(exe));
    !app.is_empty() && !exe.is_empty() && (exe.contains(&app) || app.contains(&exe))
}

#[cfg(windows)]
mod windows_media {
    use std::path::Path;
    use std::sync::Once;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde_json::{Value, json};
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
    };
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Media::Audio::{
        IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
        eMultimedia, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::core::{Interface, PWSTR};

    use super::{app_name, exe_matches, seek_seconds};

    /// WinRT times (TimeSpan, DateTime) count 100 ns ticks.
    const TICKS_PER_SECOND: i64 = 10_000_000;
    /// Seconds from 1601-01-01 (the WinRT DateTime epoch) to 1970-01-01.
    const EPOCH_GAP_SECONDS: i64 = 11_644_473_600;
    /// The page's volume steps are on VLC's scale, where 256 is 100%.
    const VOLUME_SCALE: f32 = 256.0;
    const VOLUME_STEP: f32 = 20.0 / VOLUME_SCALE;

    fn manager() -> Option<Manager> {
        static MTA: Once = Once::new();
        // Threads that never joined a COM apartment (the server's) use the process-wide
        // implicit MTA; this keeps it alive so WinRT and COM calls work on them.
        MTA.call_once(|| unsafe {
            let _ = windows::Win32::System::Com::CoIncrementMTAUsage();
        });
        Manager::RequestAsync().ok()?.join().ok()
    }

    fn app_id(session: &Session) -> String {
        session.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_default()
    }

    fn is_playing(session: &Session) -> windows::core::Result<bool> {
        Ok(session.GetPlaybackInfo()?.PlaybackStatus()? == PlaybackStatus::Playing)
    }

    fn all_sessions(manager: &Manager) -> Vec<Session> {
        let Ok(list) = manager.GetSessions() else {
            return Vec::new();
        };
        (0..list.Size().unwrap_or(0)).filter_map(|i| list.GetAt(i).ok()).collect()
    }

    /// The session to control: the pinned app's, or (automatic) Windows' current one if it
    /// plays, else one that plays, else the current one. So an app that briefly became
    /// "current" (a WhatsApp voice note, say) does not take over while YouTube keeps playing.
    fn pick(pinned: Option<&str>) -> Result<Session, &'static str> {
        let manager = manager().ok_or("media_none")?;
        let all = all_sessions(&manager);
        if let Some(app) = pinned {
            return all.into_iter().find(|session| app_id(session) == app).ok_or("media_pinned_missing");
        }
        let current = manager.GetCurrentSession().ok();
        if let Some(session) = current.as_ref().filter(|session| is_playing(session).unwrap_or(false)) {
            return Ok(session.clone());
        }
        if let Some(session) = all.into_iter().find(|session| is_playing(session).unwrap_or(false)) {
            return Ok(session);
        }
        current.ok_or("media_none")
    }

    /// The apps with a media session right now, for the window's player list.
    pub fn sessions() -> Value {
        let Some(manager) = manager() else {
            return json!([]);
        };
        let list: Vec<Value> = all_sessions(&manager)
            .iter()
            .map(|session| {
                let id = app_id(session);
                let title = session
                    .TryGetMediaPropertiesAsync()
                    .and_then(|operation| operation.join())
                    .and_then(|properties| properties.Title())
                    .map(|title| title.to_string())
                    .unwrap_or_default();
                json!({"id": id, "name": app_name(&id), "title": title, "playing": is_playing(session).unwrap_or(false)})
            })
            .collect();
        json!(list)
    }

    fn process_name(pid: u32) -> Option<String> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buffer = [0u16; 1024];
            let mut size = buffer.len() as u32;
            let found = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut size);
            let _ = CloseHandle(handle);
            found.ok()?;
            let path = String::from_utf16_lossy(&buffer[..size as usize]);
            Path::new(&path).file_stem().map(|stem| stem.to_string_lossy().into_owned())
        }
    }

    /// The app's audio streams in Windows' Volume Mixer (a browser may have several).
    fn app_volumes(app: &str) -> Vec<ISimpleAudioVolume> {
        let found = || -> windows::core::Result<Vec<ISimpleAudioVolume>> {
            unsafe {
                let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
                let mixer: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
                let streams = mixer.GetSessionEnumerator()?;
                let mut volumes = Vec::new();
                for i in 0..streams.GetCount()? {
                    let Ok(stream) = streams.GetSession(i).and_then(|stream| stream.cast::<IAudioSessionControl2>()) else {
                        continue;
                    };
                    let pid = stream.GetProcessId().unwrap_or(0);
                    if pid != 0 && process_name(pid).is_some_and(|exe| exe_matches(app, &exe)) {
                        if let Ok(volume) = stream.cast::<ISimpleAudioVolume>() {
                            volumes.push(volume);
                        }
                    }
                }
                Ok(volumes)
            }
        };
        found().unwrap_or_default()
    }

    /// The app's volume on the page's scale (256 = 100%), if Windows has a stream for it.
    fn app_volume(app: &str) -> Option<i64> {
        let volumes = app_volumes(app);
        let level = unsafe { volumes.first()?.GetMasterVolume().ok()? };
        Some((level * VOLUME_SCALE).round() as i64)
    }

    fn change_volume(app: &str, step: f32) -> bool {
        let volumes = app_volumes(app);
        let Some(level) = volumes.first().and_then(|volume| unsafe { volume.GetMasterVolume().ok() }) else {
            return false;
        };
        let target = (level + step).clamp(0.0, 1.0);
        volumes.iter().all(|volume| unsafe { volume.SetMasterVolume(target, std::ptr::null()).is_ok() })
    }

    fn now_ticks() -> i64 {
        let since_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| (elapsed.as_nanos() / 100) as i64)
            .unwrap_or(0);
        since_unix + EPOCH_GAP_SECONDS * TICKS_PER_SECOND
    }

    /// Where playback is now and how long the media is, in ticks from its start (0 = unknown
    /// length). Apps report the position only now and then, so while playing it is moved
    /// forward by the time since the app last reported it.
    fn timeline(session: &Session, playing: bool) -> windows::core::Result<(i64, i64)> {
        let timeline = session.GetTimelineProperties()?;
        let start = timeline.StartTime()?.Duration;
        let length = (timeline.EndTime()?.Duration - start).max(0);
        let mut position = timeline.Position()?.Duration - start;
        if playing {
            position += (now_ticks() - timeline.LastUpdatedTime()?.UniversalTime).max(0);
        }
        let position = if length > 0 { position.clamp(0, length) } else { position.max(0) };
        Ok((position, length))
    }

    fn describe(session: &Session) -> windows::core::Result<Value> {
        let info = session.GetPlaybackInfo()?;
        let status = info.PlaybackStatus()?;
        let state = if status == PlaybackStatus::Playing {
            "playing"
        } else if status == PlaybackStatus::Paused {
            "paused"
        } else {
            "stopped"
        };
        let (position, length) = timeline(session, state == "playing")?;
        let controls = info.Controls()?;
        let can_seek = controls.IsPlaybackPositionEnabled()? && length > 0;
        let properties = session.TryGetMediaPropertiesAsync()?.join()?;
        let title = properties.Title()?.to_string();
        let artist = properties.Artist()?.to_string();
        let title = if title.is_empty() || artist.is_empty() { title } else { format!("{title} — {artist}") };
        let id = app_id(session);
        let volume = app_volume(&app_name(&id));
        Ok(json!({
            "ok": true,
            "state": state,
            "time": position / TICKS_PER_SECOND,
            "length": length / TICKS_PER_SECOND,
            "volume": volume,
            "title": title,
            "source": app_name(&id),
            "app": id,
            "can": {
                "seek": can_seek,
                "volume": volume.is_some(),
                "next": controls.IsNextEnabled()?,
                "prev": controls.IsPreviousEnabled()?,
            },
        }))
    }

    pub fn status(pinned: Option<&str>) -> Value {
        match pick(pinned) {
            Ok(session) => describe(&session).unwrap_or_else(|_| json!({"ok": false, "error": "media_none"})),
            Err(error) => json!({"ok": false, "error": error}),
        }
    }

    fn seek(session: &Session, seconds: i64) -> windows::core::Result<bool> {
        let (position, length) = timeline(session, is_playing(session)?)?;
        let mut target = (position + seconds * TICKS_PER_SECOND).max(0);
        if length > 0 {
            target = target.min(length);
        }
        let start = session.GetTimelineProperties()?.StartTime()?.Duration;
        session.TryChangePlaybackPositionAsync(start + target)?.join()
    }

    /// Runs one of the page's actions on the chosen media session and returns the new status.
    pub fn act(action: &str, pinned: Option<&str>) -> Value {
        let session = match pick(pinned) {
            Ok(session) => session,
            Err(error) => return json!({"ok": false, "error": error}),
        };
        let done = match action {
            // Asking a player to play while it already plays is refused by some apps, so a
            // request for the state it is already in counts as done (like VLC's force-pause).
            "play" | "pause" => (|| {
                let want_playing = action == "play";
                if is_playing(&session)? == want_playing {
                    Ok(true)
                } else if want_playing {
                    session.TryPlayAsync()?.join()
                } else {
                    session.TryPauseAsync()?.join()
                }
            })(),
            "next" => session.TrySkipNextAsync().and_then(|operation| operation.join()),
            "prev" => session.TrySkipPreviousAsync().and_then(|operation| operation.join()),
            "vol_up" | "vol_down" => {
                let step = if action == "vol_up" { VOLUME_STEP } else { -VOLUME_STEP };
                if !change_volume(&app_name(&app_id(&session)), step) {
                    return json!({"ok": false, "error": "action_unsupported"});
                }
                Ok(true)
            }
            _ => match seek_seconds(action) {
                Some(seconds) => seek(&session, seconds),
                None => return json!({"ok": false, "error": "action_unsupported"}),
            },
        };
        match done {
            Ok(true) => {
                // Give the app a moment to apply it before reporting the new state.
                thread::sleep(Duration::from_millis(250));
                describe(&session).unwrap_or_else(|_| json!({"ok": false, "error": "media_none"}))
            }
            _ => json!({"ok": false, "error": "action_failed"}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_are_readable() {
        assert_eq!(app_name("Chrome"), "Chrome");
        assert_eq!(app_name("MSEdge"), "Edge");
        assert_eq!(app_name("Spotify.exe"), "Spotify");
        assert_eq!(app_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"), "Media Player");
        assert_eq!(app_name("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App"), "WhatsApp");
        assert_eq!(app_name("5319275A.51895FA4EA97F_cv1g1gvanyjgm!App"), "WhatsApp");
        assert_eq!(app_name("SomeVendor.CoolPlayer_abc123!App"), "CoolPlayer");
        assert_eq!(app_name(r"C:\Apps\mpv.exe"), "mpv");
    }

    #[test]
    fn exe_names_match_their_apps() {
        assert!(exe_matches("Edge", "msedge"));
        assert!(exe_matches("Brave", "brave"));
        assert!(exe_matches("WhatsApp", "WhatsApp"));
        assert!(exe_matches("Media Player", "Microsoft.Media.Player"));
        assert!(!exe_matches("Brave", "chrome"));
        assert!(!exe_matches("", "brave"));
    }

    #[test]
    fn seek_actions_map_to_seconds() {
        assert_eq!(seek_seconds("back60"), Some(-60));
        assert_eq!(seek_seconds("fwd10"), Some(10));
        assert_eq!(seek_seconds("vol_up"), None);
    }
}
