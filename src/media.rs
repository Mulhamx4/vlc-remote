//! "Any player": the media session Windows shows in its media overlay (YouTube in a browser,
//! Spotify, Netflix, Media Player...). Reports the same status as VLC and takes the same
//! actions, except volume, which media sessions do not expose.

#[cfg(not(windows))]
use serde_json::{Value, json};

#[cfg(windows)]
pub use windows_media::{act, status};

#[cfg(not(windows))]
pub fn status() -> Value {
    json!({"ok": false, "error": "media_unsupported"})
}

#[cfg(not(windows))]
pub fn act(_action: &str) -> Value {
    status()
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

#[cfg(windows)]
mod windows_media {
    use std::sync::Once;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde_json::{Value, json};
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
    };

    use super::{app_name, seek_seconds};

    /// WinRT times (TimeSpan, DateTime) count 100 ns ticks.
    const TICKS_PER_SECOND: i64 = 10_000_000;
    /// Seconds from 1601-01-01 (the WinRT DateTime epoch) to 1970-01-01.
    const EPOCH_GAP_SECONDS: i64 = 11_644_473_600;

    fn current_session() -> Option<Session> {
        static MTA: Once = Once::new();
        // Threads that never joined a COM apartment (the server's) use the process-wide
        // implicit MTA; this keeps it alive so WinRT calls work on them.
        MTA.call_once(|| unsafe {
            let _ = windows::Win32::System::Com::CoIncrementMTAUsage();
        });
        let manager = Manager::RequestAsync().ok()?.join().ok()?;
        manager.GetCurrentSession().ok()
    }

    fn now_ticks() -> i64 {
        let since_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| (elapsed.as_nanos() / 100) as i64)
            .unwrap_or(0);
        since_unix + EPOCH_GAP_SECONDS * TICKS_PER_SECOND
    }

    fn is_playing(session: &Session) -> windows::core::Result<bool> {
        Ok(session.GetPlaybackInfo()?.PlaybackStatus()? == PlaybackStatus::Playing)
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
        Ok(json!({
            "ok": true,
            "state": state,
            "time": position / TICKS_PER_SECOND,
            "length": length / TICKS_PER_SECOND,
            "volume": null,
            "title": title,
            "source": app_name(&session.SourceAppUserModelId()?.to_string()),
            "can": {
                "seek": can_seek,
                "volume": false,
                "next": controls.IsNextEnabled()?,
                "prev": controls.IsPreviousEnabled()?,
            },
        }))
    }

    pub fn status() -> Value {
        let Some(session) = current_session() else {
            return json!({"ok": false, "error": "media_none"});
        };
        describe(&session).unwrap_or_else(|_| json!({"ok": false, "error": "media_none"}))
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

    /// Runs one of the page's actions on the current media session and returns the new status.
    pub fn act(action: &str) -> Value {
        let Some(session) = current_session() else {
            return json!({"ok": false, "error": "media_none"});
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
        assert_eq!(app_name("SomeVendor.CoolPlayer_abc123!App"), "CoolPlayer");
        assert_eq!(app_name(r"C:\Apps\mpv.exe"), "mpv");
    }

    #[test]
    fn seek_actions_map_to_seconds() {
        assert_eq!(seek_seconds("back60"), Some(-60));
        assert_eq!(seek_seconds("fwd10"), Some(10));
        assert_eq!(seek_seconds("vol_up"), None);
    }
}
