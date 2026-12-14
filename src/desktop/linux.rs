//! What the desktop sees of the player.
//!
//! MPRIS is the interface a desktop reads to show a media player in its shell and to answer the
//! keys on a keyboard. It runs on D-Bus, away from the interface thread.
//!
//! The engine reports what it does to one place, so this holds a copy of that and answers from it.
//! Nothing here asks the engine a question: a D-Bus call that had to wait for the audio thread
//! would stall the desktop's own shell.
//!
//! Two processes can answer for the player: the window, and `canora daemon`, which runs without
//! one so the desktop keeps its controls while the window is closed. Exactly one of them may be
//! the player the desktop sees. The daemon holds [`DAEMON_NAME`] for as long as it runs, and a
//! window that finds that name taken leaves MPRIS to the daemon. The window holds
//! [`WINDOW_NAME`], which is how the daemon knows whether a raise has a window to show already.
//!
//! The player is published only while a track is loaded. An idle player that is always there is
//! one a shell picks over a browser that is actually playing.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use mpris_server::zbus::{Connection, fdo};
use mpris_server::{
    LoopStatus, Metadata, PlaybackRate, PlaybackStatus, PlayerInterface, Property, RootInterface,
    Server, Signal, Time, TrackId, Volume,
};

use crate::models::Track;
use crate::player::state::PlayStatus;
use crate::player::{PlaybackEvent, PlayerHandle, RepeatMode};

/// The name the daemon holds while it runs.
pub const DAEMON_NAME: &str = "dev.canora.Daemon";

/// The name a window holds while it is open. It is the application identifier as well.
pub const WINDOW_NAME: &str = "dev.canora.Canora";

/// Which process this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The window.
    Window,
    /// `canora daemon`, with no window: it opens one when the desktop asks for it.
    Daemon,
}

/// What the desktop is told about.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// The track that is playing.
    pub track: Option<Track>,
    /// What the player is doing.
    pub status: PlayStatus,
    /// Where the track is.
    pub position: Duration,
    /// How loud it is, from zero to one.
    pub volume: f64,
    /// Whether the order is shuffled.
    pub shuffle: bool,
    /// What happens at the end of the queue.
    pub repeat: RepeatMode,
    /// Whether anything follows the track that is playing.
    pub has_next: bool,
}

impl Snapshot {
    /// Writes one event, and says which properties it changed.
    ///
    /// A desktop that is told nothing shows a stale track, and one that is told everything on
    /// every position report wakes for no reason twice a second.
    fn apply(&mut self, event: &PlaybackEvent) -> Vec<Property> {
        match event {
            PlaybackEvent::TrackStarted { track, .. } => {
                self.track = Some((**track).clone());
                self.position = Duration::ZERO;
                vec![
                    Property::Metadata(self.metadata()),
                    Property::CanSeek(true),
                    Property::CanPlay(true),
                    Property::CanPause(true),
                    Property::CanGoPrevious(true),
                ]
            }
            PlaybackEvent::Playing { position } => {
                self.status = PlayStatus::Playing;
                self.position = *position;
                vec![Property::PlaybackStatus(PlaybackStatus::Playing)]
            }
            PlaybackEvent::Paused { position } => {
                self.status = PlayStatus::Paused;
                self.position = *position;
                vec![Property::PlaybackStatus(PlaybackStatus::Paused)]
            }
            PlaybackEvent::Moved { position } => {
                self.position = *position;
                Vec::new()
            }
            PlaybackEvent::Loading => Vec::new(),
            PlaybackEvent::Stopped => {
                // soloist stops when it has nothing loaded or went away; either way there is no
                // track left to show, and the player is withdrawn.
                self.status = PlayStatus::Stopped;
                self.position = Duration::ZERO;
                self.track = None;
                vec![
                    Property::PlaybackStatus(PlaybackStatus::Stopped),
                    Property::Metadata(self.metadata()),
                ]
            }
            PlaybackEvent::VolumeChanged { volume } => {
                self.volume = *volume;
                vec![Property::Volume(*volume)]
            }
            PlaybackEvent::ShuffleChanged(on) => {
                self.shuffle = *on;
                vec![Property::Shuffle(*on)]
            }
            PlaybackEvent::RepeatChanged(repeat) => {
                self.repeat = *repeat;
                vec![Property::LoopStatus(match repeat {
                    RepeatMode::Off => LoopStatus::None,
                    RepeatMode::All => LoopStatus::Playlist,
                    RepeatMode::One => LoopStatus::Track,
                })]
            }
            PlaybackEvent::QueueChanged { upcoming } => {
                self.has_next = !upcoming.is_empty();
                vec![Property::CanGoNext(self.has_next)]
            }
            // The desktop reads the state of the connection from the playback status.
            PlaybackEvent::Connection(_) => Vec::new(),
        }
    }

    /// What the desktop shows about the track.
    fn metadata(&self) -> Metadata {
        let mut metadata = Metadata::new();
        let Some(track) = &self.track else {
            return metadata;
        };

        // A track identifier is a D-Bus object path, so it takes the shape of one.
        if let Ok(id) = TrackId::try_from(format!("/dev/canora/track/{}", sanitise(&track.id.0))) {
            metadata.set_trackid(Some(id));
        }
        metadata.set_title(Some(track.name.clone()));
        metadata.set_artist(Some(track.artists.iter().map(|artist| artist.name.clone())));
        if let Some(album) = &track.album {
            metadata.set_album(Some(album.name.clone()));
            if let Some(image) = crate::models::pick_image(&album.images, 640) {
                metadata.set_art_url(Some(image.url.clone()));
            }
        }
        metadata.set_length(Some(Time::from_micros(
            track.duration.as_micros().min(i64::MAX as u128) as i64,
        )));
        metadata
    }
}

/// Only what a D-Bus object path allows.
fn sanitise(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// The player, as the desktop sees it.
struct Media {
    /// What the engine last reported.
    snapshot: Arc<Mutex<Snapshot>>,
    /// Where an instruction goes.
    player: PlayerHandle,
    /// Which process answers.
    role: Role,
    /// The session bus, to ask whether a window is open.
    bus: Connection,
    /// The runtime. zbus answers calls on an executor of its own, outside it.
    runtime: tokio::runtime::Handle,
}

impl Media {
    /// Reads the snapshot, or the default if another thread left it poisoned.
    fn read(&self) -> Snapshot {
        self.snapshot
            .lock()
            .map(|snapshot| snapshot.clone())
            .unwrap_or_default()
    }
}

impl RootInterface for Media {
    async fn raise(&self) -> fdo::Result<()> {
        // On a task of its own: the bus question does not fit in the future MPRIS asks for.
        if self.role == Role::Daemon {
            let bus = self.bus.clone();
            self.runtime.spawn(async move {
                if !has_owner(&bus, WINDOW_NAME).await {
                    open_window();
                }
            });
        }
        Ok(())
    }

    async fn quit(&self) -> fdo::Result<()> {
        Ok(())
    }

    async fn can_quit(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn set_fullscreen(&self, _: bool) -> mpris_server::zbus::Result<()> {
        Ok(())
    }

    async fn can_set_fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn can_raise(&self) -> fdo::Result<bool> {
        // A window cannot bring itself forward on Wayland. The daemon can open one.
        Ok(self.role == Role::Daemon)
    }

    async fn has_track_list(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn identity(&self) -> fdo::Result<String> {
        Ok("canora".to_owned())
    }

    async fn desktop_entry(&self) -> fdo::Result<String> {
        Ok("canora".to_owned())
    }

    async fn supported_uri_schemes(&self) -> fdo::Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn supported_mime_types(&self) -> fdo::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

impl PlayerInterface for Media {
    async fn next(&self) -> fdo::Result<()> {
        self.player.next();
        Ok(())
    }

    async fn previous(&self) -> fdo::Result<()> {
        self.player.previous();
        Ok(())
    }

    async fn pause(&self) -> fdo::Result<()> {
        if self.read().status.is_playing() {
            self.player.toggle_play();
        }
        Ok(())
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        self.player.toggle_play();
        Ok(())
    }

    async fn stop(&self) -> fdo::Result<()> {
        if self.read().status.is_playing() {
            self.player.toggle_play();
        }
        Ok(())
    }

    async fn play(&self) -> fdo::Result<()> {
        if !self.read().status.is_playing() {
            self.player.toggle_play();
        }
        Ok(())
    }

    async fn seek(&self, offset: Time) -> fdo::Result<()> {
        let now = self.read().position.as_micros() as i64;
        let wanted = (now + offset.as_micros()).max(0);
        self.player
            .seek(Duration::from_micros(wanted.unsigned_abs()));
        Ok(())
    }

    async fn set_position(&self, _: TrackId, position: Time) -> fdo::Result<()> {
        self.player
            .seek(Duration::from_micros(position.as_micros().max(0).unsigned_abs()));
        Ok(())
    }

    async fn open_uri(&self, _: String) -> fdo::Result<()> {
        Ok(())
    }

    async fn playback_status(&self) -> fdo::Result<PlaybackStatus> {
        Ok(match self.read().status {
            PlayStatus::Playing => PlaybackStatus::Playing,
            PlayStatus::Paused | PlayStatus::Loading => PlaybackStatus::Paused,
            PlayStatus::Stopped => PlaybackStatus::Stopped,
        })
    }

    async fn loop_status(&self) -> fdo::Result<LoopStatus> {
        Ok(match self.read().repeat {
            RepeatMode::Off => LoopStatus::None,
            RepeatMode::All => LoopStatus::Playlist,
            RepeatMode::One => LoopStatus::Track,
        })
    }

    async fn set_loop_status(&self, status: LoopStatus) -> mpris_server::zbus::Result<()> {
        self.player.set_repeat(match status {
            LoopStatus::None => RepeatMode::Off,
            LoopStatus::Playlist => RepeatMode::All,
            LoopStatus::Track => RepeatMode::One,
        });
        Ok(())
    }

    async fn rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn set_rate(&self, _: PlaybackRate) -> mpris_server::zbus::Result<()> {
        Ok(())
    }

    async fn shuffle(&self) -> fdo::Result<bool> {
        Ok(self.read().shuffle)
    }

    async fn set_shuffle(&self, on: bool) -> mpris_server::zbus::Result<()> {
        self.player.set_shuffle(on);
        Ok(())
    }

    async fn metadata(&self) -> fdo::Result<Metadata> {
        Ok(self.read().metadata())
    }

    async fn volume(&self) -> fdo::Result<Volume> {
        Ok(self.read().volume)
    }

    async fn set_volume(&self, volume: Volume) -> mpris_server::zbus::Result<()> {
        self.player.set_volume(volume.clamp(0.0, 1.0));
        Ok(())
    }

    async fn position(&self) -> fdo::Result<Time> {
        Ok(Time::from_micros(
            self.read().position.as_micros().min(i64::MAX as u128) as i64,
        ))
    }

    async fn minimum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn maximum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn can_go_next(&self) -> fdo::Result<bool> {
        Ok(self.read().has_next)
    }

    async fn can_go_previous(&self) -> fdo::Result<bool> {
        Ok(self.read().track.is_some())
    }

    async fn can_play(&self) -> fdo::Result<bool> {
        Ok(self.read().track.is_some())
    }

    async fn can_pause(&self) -> fdo::Result<bool> {
        Ok(self.read().track.is_some())
    }

    async fn can_seek(&self) -> fdo::Result<bool> {
        Ok(self.read().track.is_some())
    }

    async fn can_control(&self) -> fdo::Result<bool> {
        Ok(true)
    }
}

/// Tells the desktop about the player, and takes what it asks for. This is the window's half.
///
/// Reads the engine's events from `rx`. A desktop with no session bus is reported and the rest of
/// the program carries on: MPRIS is a convenience, not a requirement.
pub fn relay(
    runtime: &tokio::runtime::Handle,
    player: PlayerHandle,
    rx: tokio::sync::mpsc::UnboundedReceiver<PlaybackEvent>,
) {
    runtime.spawn(serve(player, rx, Role::Window));
}

/// The daemon's half: the player, with no window behind it. Runs until the events stop.
pub async fn daemon(
    player: PlayerHandle,
    rx: tokio::sync::mpsc::UnboundedReceiver<PlaybackEvent>,
) {
    serve(player, rx, Role::Daemon).await;
}

/// Publishes the player while a track is loaded, and answers for it.
async fn serve(
    player: PlayerHandle,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<PlaybackEvent>,
    role: Role,
) {
    // Drain, so the sender never fills, and hold the bus (and with it this process's name) for
    // as long as the events run.
    async fn idle(rx: &mut tokio::sync::mpsc::UnboundedReceiver<PlaybackEvent>) {
        while rx.recv().await.is_some() {}
    }

    let bus = match Connection::session().await {
        Ok(bus) => bus,
        Err(error) => {
            tracing::info!(%error, "no session bus: the desktop will not show the player");
            idle(&mut rx).await;
            return;
        }
    };

    let own = match role {
        Role::Window => WINDOW_NAME,
        Role::Daemon => DAEMON_NAME,
    };
    if let Err(error) = bus.request_name(own).await {
        tracing::warn!(%error, name = own, "cannot hold this process's bus name");
    }
    if role == Role::Window && has_owner(&bus, DAEMON_NAME).await {
        tracing::info!("canora daemon is running; it shows the player to the desktop");
        idle(&mut rx).await;
        return;
    }

    let snapshot = Arc::new(Mutex::new(Snapshot::default()));
    let mut server: Option<Server<Media>> = None;

    while let Some(event) = rx.recv().await {
        let seeked = matches!(event, PlaybackEvent::Moved { .. });
        let (changed, loaded) = match snapshot.lock() {
            Ok(mut held) => (held.apply(&event), held.track.is_some()),
            Err(_) => (Vec::new(), false),
        };

        match (&server, loaded) {
            (None, true) => {
                let media = Media {
                    snapshot: snapshot.clone(),
                    player: player.clone(),
                    role,
                    bus: bus.clone(),
                    runtime: tokio::runtime::Handle::current(),
                };
                // A new server reads every property afresh, so what just changed needs no
                // announcement.
                match Server::new("canora", media).await {
                    Ok(published) => {
                        tracing::info!("MPRIS is up");
                        server = Some(published);
                    }
                    Err(error) => {
                        tracing::info!(%error, "no MPRIS: the desktop will not show the player");
                    }
                }
                continue;
            }
            (Some(_), false) => {
                tracing::info!("nothing is loaded; MPRIS is withdrawn");
                server = None;
                continue;
            }
            _ => {}
        }
        let Some(server) = &server else {
            continue;
        };

        if !changed.is_empty()
            && let Err(error) = server.properties_changed(changed).await
        {
            tracing::warn!(%error, "cannot tell the desktop what changed");
        }

        // A seek is a signal rather than a property: a desktop that only heard the new number
        // could not tell a seek from the track running on.
        if seeked {
            let at = snapshot
                .lock()
                .map(|held| held.position)
                .unwrap_or_default();
            let at = Time::from_micros(at.as_micros().min(i64::MAX as u128) as i64);
            if let Err(error) = server.emit(Signal::Seeked { position: at }).await {
                tracing::warn!(%error, "cannot tell the desktop about the seek");
            }
        }
    }
}

/// Whether some process holds `name` on the bus.
async fn has_owner(bus: &Connection, name: &str) -> bool {
    let Ok(name) = mpris_server::zbus::names::BusName::try_from(name) else {
        return false;
    };
    match fdo::DBusProxy::new(bus).await {
        Ok(proxy) => proxy.name_has_owner(name).await.unwrap_or(false),
        Err(_) => false,
    }
}

/// Opens a window: this same program, with no arguments.
///
/// Under systemd (`INVOCATION_ID` is set for every unit) the window becomes a transient unit of
/// its own through `systemd-run`. A child of the daemon would live in the daemon's unit, and die
/// whenever the daemon restarts; it would also inherit the environment the daemon started with,
/// which at login can predate the compositor's `WAYLAND_DISPLAY`. A transient unit takes the
/// manager's environment as it is now. Elsewhere the window is a plain child, waited for on a
/// thread of its own so it leaves no zombie.
fn open_window() {
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(error) => {
            tracing::warn!(%error, "cannot find this program to open a window");
            return;
        }
    };
    let mut command = if std::env::var_os("INVOCATION_ID").is_some() {
        let mut command = std::process::Command::new("systemd-run");
        command
            .args(["--user", "--collect", "--quiet", "--"])
            .arg(&program);
        command
    } else {
        std::process::Command::new(&program)
    };
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(error) => tracing::warn!(%error, "cannot open a window"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AlbumRef, ArtistRef, ImageRef, TrackId};

    /// A track, for a test.
    fn track() -> Track {
        Track {
            id: TrackId("abc123".to_owned()),
            name: "Blinding Lights".to_owned(),
            artists: vec![ArtistRef {
                id: crate::models::ArtistId("art".to_owned()),
                name: "The Weeknd".to_owned(),
            }],
            album: Some(AlbumRef {
                id: crate::models::AlbumId("alb".to_owned()),
                name: "After Hours".to_owned(),
                images: vec![ImageRef {
                    url: "https://i.scdn.co/image/cover".to_owned(),
                    width: Some(640),
                    height: Some(640),
                }],
            }),
            duration: Duration::from_secs(200),
            explicit: false,
            playable: true,
            track_number: 9,
        }
    }

    #[test]
    fn a_position_report_changes_no_property() {
        // Twice a second, and a desktop woken by each one would be woken for nothing.
        let mut snapshot = Snapshot::default();
        let changed = snapshot.apply(&PlaybackEvent::Moved {
            position: Duration::from_secs(3),
        });

        assert!(changed.is_empty());
        assert_eq!(snapshot.position, Duration::from_secs(3));
    }

    #[test]
    fn a_new_track_changes_the_metadata() {
        let mut snapshot = Snapshot::default();
        let changed = snapshot.apply(&PlaybackEvent::TrackStarted {
            track: Box::new(track()),
            index: 0,
            queue_len: 3,
        });

        assert!(
            changed
                .iter()
                .any(|property| matches!(property, Property::Metadata(_)))
        );
        assert_eq!(snapshot.position, Duration::ZERO);
    }

    #[test]
    fn the_metadata_carries_what_a_desktop_shows() {
        let mut snapshot = Snapshot::default();
        snapshot.apply(&PlaybackEvent::TrackStarted {
            track: Box::new(track()),
            index: 0,
            queue_len: 1,
        });
        let metadata = snapshot.metadata();

        assert_eq!(metadata.title(), Some("Blinding Lights"));
        assert_eq!(metadata.album(), Some("After Hours"));
        assert_eq!(metadata.length(), Some(Time::from_secs(200)));
        assert_eq!(
            metadata.art_url().as_deref(),
            Some("https://i.scdn.co/image/cover"),
            "the desktop shows the cover"
        );
    }

    #[test]
    fn a_stop_leaves_nothing_to_show() {
        // The player is published while a track is loaded; a stop is how soloist says nothing
        // is, and it is what withdraws the player from the desktop.
        let mut snapshot = Snapshot::default();
        snapshot.apply(&PlaybackEvent::TrackStarted {
            track: Box::new(track()),
            index: 0,
            queue_len: 1,
        });
        assert!(snapshot.track.is_some());

        snapshot.apply(&PlaybackEvent::Stopped);
        assert!(snapshot.track.is_none());
        assert_eq!(snapshot.metadata().title(), None);
    }

    #[test]
    fn an_identifier_becomes_something_a_bus_accepts() {
        assert_eq!(sanitise("4uLU6hMCjMI75M1A2tKUQC"), "4uLU6hMCjMI75M1A2tKUQC");
        assert_eq!(sanitise("a-b.c"), "a_b_c");
    }
}
