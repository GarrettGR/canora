//! Playback through soloist, Spotify's headless Connect client.
//!
//! Spotify serves no audio to librespot for some accounts, so canora does not decode anything.
//! soloist runs as its own daemon, plays the audio, and offers a WebSocket API. This task is the
//! one client of that API: it turns the interface's instructions into soloist commands and
//! soloist's events into [`PlaybackEvent`]s, so the rest of the application cannot tell which
//! engine is behind the handle.
//!
//! One instruction does not fit the WebSocket. soloist's `play` takes a single URI and no
//! offset, and a row in a list means "this list, from this track". The Web API's Connect endpoint
//! says exactly that, aimed at soloist's device, so starting a list goes over HTTP and everything
//! after it over the socket.
//!
//! soloist owns the queue, the shuffle and the repeat. This task only reports them.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::api::ApiClient;
use crate::models::{AlbumId, AlbumRef, ArtistId, ArtistRef, ImageRef, Track, TrackId};
use crate::player::commands::PlayerCommand;
use crate::player::events::PlaybackEvent;
use crate::player::queue::{PlayContext, RepeatMode};

/// Where to find soloist, when set: `ws://127.0.0.1:5770` or `127.0.0.1:5770`.
pub const ADDRESS_VAR: &str = "CANORA_SOLOIST_WS";

/// How many upcoming tracks to ask for after each change.
const UPCOMING: u32 = 50;

/// The longest wait between two attempts to reach soloist.
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// The most track URIs one Web API play request carries.
///
/// A list with no context behind it (search results, a station) goes as URIs. The endpoint takes
/// a few hundred at most; a window from the chosen track onwards is what matters.
const MAX_URIS: usize = 100;

/// What the task remembers between messages.
struct Engine<F> {
    report: F,
    api: Arc<ApiClient>,
    /// The name soloist announces itself by, which is how the Web API's device list finds it.
    device_name: Option<String>,
    /// The track soloist is on, by URI.
    current: Option<String>,
    /// Whether soloist is playing.
    playing: bool,
    /// The last position soloist reported, extrapolated to now when asked.
    position: Position,
    /// The list the last play request started, for the "3 of 40" in the header and for the
    /// fuller track descriptions the Web API gave.
    list: Vec<Track>,
    /// Whether a `get_queue` is out. soloist answers it and broadcasts changes with the same
    /// event, and only the answer is long: a broadcast stops at ten entries.
    queue_asked: bool,
}

/// soloist's position anchor.
#[derive(Debug, Clone, Copy, Default)]
struct Position {
    millis: u64,
    /// When it was true, in milliseconds since the epoch.
    at: u64,
    speed: f64,
}

impl Position {
    fn read(value: &Value) -> Option<Self> {
        Some(Self {
            millis: value.get("position_ms")?.as_f64()? as u64,
            at: value.get("timestamp_ms").and_then(Value::as_f64).unwrap_or(0.0) as u64,
            speed: value.get("speed").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    /// Where the track is now.
    fn now(self) -> Duration {
        let mut millis = self.millis as f64;
        if self.speed > 0.0 && self.at > 0 {
            millis += now_ms().saturating_sub(self.at) as f64 * self.speed;
        }
        Duration::from_millis(millis as u64)
    }
}

/// Starts the task that talks to soloist.
pub fn spawn(
    api: Arc<ApiClient>,
    runtime: &tokio::runtime::Handle,
    report: impl FnMut(PlaybackEvent) + Send + 'static,
) -> crate::player::PlayerHandle {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Engine {
        report,
        api,
        device_name: None,
        current: None,
        playing: false,
        position: Position::default(),
        list: Vec::new(),
        queue_asked: false,
    };
    runtime.spawn(engine.run(rx));
    crate::player::PlayerHandle::new(tx)
}

impl<F: FnMut(PlaybackEvent) + Send + 'static> Engine<F> {
    /// Keeps a connection to soloist until the interface asks the task to stop.
    ///
    /// soloist restarts on its own schedule (a rebuild, a crash, a login), so a lost socket is
    /// normal: the task reconnects, and asks for the whole state again when it does.
    async fn run(mut self, mut commands: tokio::sync::mpsc::UnboundedReceiver<PlayerCommand>) {
        let mut wait = Duration::from_secs(1);
        loop {
            let url = address();
            match tokio_tungstenite::connect_async(url.as_str()).await {
                Ok((socket, _)) => {
                    tracing::info!(%url, "connected to soloist");
                    wait = Duration::from_secs(1);
                    if self.session(socket, &mut commands).await {
                        return;
                    }
                    tracing::warn!("lost soloist; reconnecting");
                }
                Err(error) => tracing::warn!(%error, %url, ?wait, "cannot reach soloist"),
            }
            self.current = None;
            self.playing = false;
            (self.report)(PlaybackEvent::Stopped);

            // Commands sent while soloist is away have nothing to act on. Wait, but stop at once
            // if the window goes.
            let deadline = tokio::time::sleep(wait);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    () = &mut deadline => break,
                    command = commands.recv() => match command {
                        Some(PlayerCommand::Shutdown) | None => return,
                        Some(command) => tracing::warn!(?command, "soloist is unreachable; dropped"),
                    },
                }
            }
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }

    /// Serves one connection. Returns whether the task should stop.
    async fn session(
        &mut self,
        socket: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        commands: &mut tokio::sync::mpsc::UnboundedReceiver<PlayerCommand>,
    ) -> bool {
        let (mut sink, mut stream) = socket.split();
        // soloist sends `auth_state` and `playback_state` on connect; the queue it sends only
        // when it changes.
        let _ = sink.send(self.ask_queue()).await;

        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(PlayerCommand::Shutdown) | None => {
                        let _ = sink.close().await;
                        return true;
                    }
                    Some(command) => {
                        for message in self.handle_command(command) {
                            if sink.send(message).await.is_err() {
                                return false;
                            }
                        }
                    }
                },
                message = stream.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        for message in self.handle_event(&value) {
                            if sink.send(message).await.is_err() {
                                return false;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return false,
                    Some(Ok(_)) => {}
                },
            }
        }
    }

    /// Turns one instruction into what to send soloist.
    fn handle_command(&mut self, command: PlayerCommand) -> Vec<Message> {
        match command {
            PlayerCommand::PlayTracks {
                tracks,
                start,
                context,
            } => {
                self.start(tracks, start, context);
                Vec::new()
            }
            PlayerCommand::TogglePlay => {
                // Say so before soloist agrees, so the button answers the press.
                let position = self.position.now();
                self.playing = !self.playing;
                if self.playing {
                    (self.report)(PlaybackEvent::Playing { position });
                    vec![msg("play", json!({}))]
                } else {
                    self.position = Position {
                        millis: position.as_millis() as u64,
                        at: now_ms(),
                        speed: 0.0,
                    };
                    (self.report)(PlaybackEvent::Paused { position });
                    vec![msg("pause", json!({}))]
                }
            }
            PlayerCommand::Next => vec![msg("skip_next", json!({}))],
            PlayerCommand::Previous => vec![msg("skip_prev", json!({}))],
            PlayerCommand::Seek(position) => {
                (self.report)(PlaybackEvent::Moved { position });
                vec![msg(
                    "seek",
                    json!({ "position_ms": position.as_millis() as u64 }),
                )]
            }
            PlayerCommand::SetVolume(volume) => {
                let volume = volume.clamp(0.0, 1.0);
                (self.report)(PlaybackEvent::VolumeChanged { volume });
                vec![msg(
                    "set_volume",
                    json!({ "volume": (volume * 100.0).round() as u32 }),
                )]
            }
            PlayerCommand::SetShuffle(on) => {
                (self.report)(PlaybackEvent::ShuffleChanged(on));
                vec![msg("set_shuffle", json!({ "enabled": on }))]
            }
            PlayerCommand::SetRepeat(repeat) => {
                (self.report)(PlaybackEvent::RepeatChanged(repeat));
                // soloist has one switch per kind of repeat. Turn the other off first, so the
                // two never both read as on.
                let (context, track) = match repeat {
                    RepeatMode::Off => (false, false),
                    RepeatMode::All => (true, false),
                    RepeatMode::One => (false, true),
                };
                if track {
                    vec![
                        msg("set_repeat_context", json!({ "enabled": context })),
                        msg("set_repeat_track", json!({ "enabled": track })),
                    ]
                } else {
                    vec![
                        msg("set_repeat_track", json!({ "enabled": track })),
                        msg("set_repeat_context", json!({ "enabled": context })),
                    ]
                }
            }
            PlayerCommand::PlayNext(track) => {
                vec![msg("add_to_queue", json!({ "uri": track.id.uri() }))]
            }
            PlayerCommand::Shutdown => Vec::new(),
        }
    }

    /// Starts `tracks` at `start` on soloist, through the Web API.
    ///
    /// The request runs on its own task: it is two round trips to Spotify, and the socket keeps
    /// reading while it is out. What it changes comes back as soloist's own events.
    fn start(&mut self, tracks: Vec<Track>, start: usize, context: PlayContext) {
        let Some(chosen) = tracks.get(start).map(|it| it.id.uri()) else {
            return;
        };
        (self.report)(PlaybackEvent::Loading);
        self.list = tracks;

        let api = self.api.clone();
        let device_name = self.device_name.clone();
        let uris: Vec<String> = self
            .list
            .iter()
            .skip(start)
            .take(MAX_URIS)
            .map(|it| it.id.uri())
            .collect();

        tokio::spawn(async move {
            let context_uri = match &context {
                PlayContext::Playlist(id) => Some(id.uri()),
                PlayContext::Album(id) => Some(id.uri()),
                PlayContext::Liked => match api.me().await {
                    Ok(me) => Some(format!("spotify:user:{}:collection", me.id)),
                    Err(error) => {
                        tracing::warn!(%error, "cannot read the account for Liked Songs");
                        None
                    }
                },
                PlayContext::Radio { .. } | PlayContext::Adhoc => None,
            };
            let body = match context_uri {
                Some(context_uri) => json!({
                    "context_uri": context_uri,
                    "offset": { "uri": chosen },
                    "position_ms": 0,
                }),
                None => json!({ "uris": uris, "position_ms": 0 }),
            };

            let Some(name) = device_name else {
                tracing::warn!("soloist has not said what its device is called yet");
                return;
            };
            if let Err(error) = api.play_on(&name, &body).await {
                tracing::warn!(%error, ?body, "the Web API would not start playback on soloist");
            }
        });
    }

    /// Reads one soloist event. Returns what to send in answer.
    fn handle_event(&mut self, value: &Value) -> Vec<Message> {
        let kind = value.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "auth_state" | "device_changed" => {
                if let Some(name) = value.get("device_name").and_then(Value::as_str) {
                    self.device_name = Some(name.to_owned());
                }
                if value.get("logged_in").and_then(Value::as_bool) == Some(false) {
                    tracing::warn!("soloist is not signed in; pair it with `soloist --pair`");
                }
                Vec::new()
            }
            "playback_state" => {
                let mut answer = Vec::new();
                if let Some(item) = value.get("item").filter(|it| !it.is_null()) {
                    answer = self.track_changed(item);
                } else if self.current.take().is_some() {
                    (self.report)(PlaybackEvent::Stopped);
                }
                if let Some(volume) = value.get("volume").and_then(Value::as_f64) {
                    (self.report)(PlaybackEvent::VolumeChanged {
                        volume: (volume / 100.0).clamp(0.0, 1.0),
                    });
                }
                if let Some(options) = value.get("options") {
                    self.options_changed(options);
                }
                if let Some(position) = value.get("position").and_then(Position::read) {
                    self.position = position;
                }
                if let Some(status) = value.get("status").and_then(Value::as_str) {
                    self.status_changed(status);
                }
                answer
            }
            "track_changed" => value
                .get("item")
                .map(|item| self.track_changed(item))
                .unwrap_or_default(),
            "playback_changed" => {
                if let Some(status) = value.get("status").and_then(Value::as_str) {
                    self.status_changed(status);
                }
                Vec::new()
            }
            "position_sync" => {
                if let Some(position) = value.get("position").and_then(Position::read) {
                    self.position = position;
                    (self.report)(PlaybackEvent::Moved {
                        position: position.now(),
                    });
                }
                Vec::new()
            }
            "volume_changed" => {
                if let Some(volume) = value.get("volume").and_then(Value::as_f64) {
                    (self.report)(PlaybackEvent::VolumeChanged {
                        volume: (volume / 100.0).clamp(0.0, 1.0),
                    });
                }
                Vec::new()
            }
            "options_changed" => {
                if let Some(options) = value.get("options") {
                    self.options_changed(options);
                }
                Vec::new()
            }
            "queue_changed" => {
                // A broadcast is cut short at ten. Show it at once, and ask for the rest.
                let answer = if std::mem::take(&mut self.queue_asked) {
                    Vec::new()
                } else {
                    vec![self.ask_queue()]
                };
                let upcoming = value
                    .get("upcoming")
                    .and_then(Value::as_array)
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(|entry| entry.get("item"))
                            .filter_map(|item| self.track_from(item))
                            .collect()
                    })
                    .unwrap_or_default();
                (self.report)(PlaybackEvent::QueueChanged { upcoming });
                answer
            }
            "error" => {
                let message = value.get("message").and_then(Value::as_str).unwrap_or("?");
                tracing::warn!(%message, "soloist refused a command");
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Reports the track soloist moved to, and asks for the queue behind it.
    ///
    /// The queue soloist broadcasts by itself stops at ten entries; the panel shows more.
    fn track_changed(&mut self, item: &Value) -> Vec<Message> {
        let uri = item.get("uri").and_then(Value::as_str).unwrap_or_default();
        if self.current.as_deref() == Some(uri) {
            return Vec::new();
        }
        let Some(track) = self.track_from(item) else {
            // An episode or an advert: nothing the interface can draw as a track.
            return Vec::new();
        };
        self.current = Some(uri.to_owned());
        self.position = Position {
            millis: 0,
            at: now_ms(),
            speed: if self.playing { 1.0 } else { 0.0 },
        };
        // Where it sits in the list the person started, when it came from that list. A track
        // the queue or autoplay brought in has no place there, and the header then shows none.
        let (index, queue_len) = match self.list.iter().position(|it| it.id == track.id) {
            Some(index) => (index, self.list.len()),
            None => (0, 0),
        };
        (self.report)(PlaybackEvent::TrackStarted {
            track: Box::new(track),
            index,
            queue_len,
        });
        vec![self.ask_queue()]
    }

    /// Asks soloist for the queue, further than its broadcasts go.
    fn ask_queue(&mut self) -> Message {
        self.queue_asked = true;
        msg("get_queue", json!({ "limit": UPCOMING }))
    }

    fn status_changed(&mut self, status: &str) {
        let position = self.position.now();
        match status {
            "playing" => {
                self.playing = true;
                (self.report)(PlaybackEvent::Playing { position });
            }
            "paused" => {
                self.playing = false;
                (self.report)(PlaybackEvent::Paused { position });
            }
            "buffering" => (self.report)(PlaybackEvent::Loading),
            _ => {
                self.playing = false;
                (self.report)(PlaybackEvent::Stopped);
            }
        }
    }

    fn options_changed(&mut self, options: &Value) {
        if let Some(shuffle) = options.get("shuffle").and_then(Value::as_bool) {
            (self.report)(PlaybackEvent::ShuffleChanged(shuffle));
        }
        let repeat = match options.get("repeat").and_then(Value::as_str) {
            Some("context") => RepeatMode::All,
            Some("track") => RepeatMode::One,
            _ => RepeatMode::Off,
        };
        (self.report)(PlaybackEvent::RepeatChanged(repeat));
    }

    /// A track as the interface draws it.
    ///
    /// The list the person started describes its tracks more fully than soloist does (track
    /// numbers, the explicit mark), so a track from that list is taken from there.
    fn track_from(&self, item: &Value) -> Option<Track> {
        let uri = item.get("uri").and_then(Value::as_str)?;
        let id = uri.strip_prefix("spotify:track:")?;
        if let Some(known) = self.list.iter().find(|it| it.id.0 == id) {
            return Some(known.clone());
        }
        Some(entity_track(id, item))
    }
}

/// Reads a track out of soloist's entity description.
fn entity_track(id: &str, item: &Value) -> Track {
    let decorations = item.get("decorations").unwrap_or(&Value::Null);
    let name_of = |entity: &Value| {
        entity
            .pointer("/decorations/identity/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let id_of = |entity: &Value, kind: &str| {
        entity
            .get("uri")
            .and_then(Value::as_str)
            .and_then(|uri| uri.strip_prefix(&format!("spotify:{kind}:")))
            .unwrap_or_default()
            .to_owned()
    };

    let artists = decorations
        .get("creators")
        .and_then(Value::as_array)
        .map(|creators| {
            creators
                .iter()
                .filter_map(|it| it.get("entity"))
                .map(|entity| ArtistRef {
                    id: ArtistId(id_of(entity, "artist")),
                    name: name_of(entity),
                })
                .collect()
        })
        .unwrap_or_default();

    // The cover's sizes are words. The widths are the ones Spotify's picture addresses carry.
    let images: Vec<ImageRef> = decorations
        .pointer("/visual_identity/cover")
        .and_then(Value::as_array)
        .map(|covers| {
            covers
                .iter()
                .filter_map(|cover| {
                    let url = cover.get("url")?.as_str()?.to_owned();
                    let width = match cover.get("size").and_then(Value::as_str) {
                        Some("small") => 64,
                        Some("default") => 300,
                        Some("large") => 640,
                        _ => 1000,
                    };
                    Some(ImageRef {
                        url,
                        width: Some(width),
                        height: Some(width),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let album = decorations.pointer("/parent/entity").map(|entity| AlbumRef {
        id: AlbumId(id_of(entity, "album")),
        name: name_of(entity),
        images,
    });

    let duration = decorations
        .pointer("/playback/duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    Track {
        id: TrackId(id.to_owned()),
        name: name_of(item),
        artists,
        album,
        duration: Duration::from_millis(duration),
        explicit: false,
        playable: true,
        track_number: 0,
    }
}

/// One soloist command, as the socket sends it.
fn msg(name: &str, fields: Value) -> Message {
    let mut message = json!({ "type": "command", "command": name });
    if let (Some(message), Value::Object(fields)) = (message.as_object_mut(), fields) {
        message.extend(fields);
    }
    Message::text(message.to_string())
}

/// Where soloist's WebSocket is.
///
/// The environment wins. Otherwise soloist's own address files, which it writes into its data
/// directory: `$XDG_STATE_HOME/soloist` under a systemd unit with `StateDirectory=soloist`, and
/// `$XDG_DATA_HOME/soloist` when it runs by hand — the same places `soloist ctl` looks.
fn address() -> String {
    if let Ok(address) = std::env::var(ADDRESS_VAR) {
        let address = address.trim();
        if address.starts_with("ws://") || address.starts_with("wss://") {
            return address.to_owned();
        }
        return format!("ws://{address}");
    }
    let candidates: [Option<PathBuf>; 2] = [
        dirs::state_dir().map(|it| it.join("soloist")),
        dirs::data_dir().map(|it| it.join("soloist")),
    ];
    for dir in candidates.into_iter().flatten() {
        let addr = std::fs::read_to_string(dir.join("ws.addr"));
        let port = std::fs::read_to_string(dir.join("ws.port"));
        if let (Ok(addr), Ok(port)) = (addr, port) {
            return format!("ws://{}:{}", addr.trim(), port.trim());
        }
    }
    "ws://127.0.0.1:5770".to_owned()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|it| it.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_soloist_entity_reads_as_a_track() {
        let item = json!({
            "uri": "spotify:track:3Qt3A2x143Eo3PeZb0rRfH",
            "entity_type": "track",
            "decorations": {
                "identity": { "name": "Grow Up" },
                "visual_identity": { "cover": [
                    { "url": "https://i.scdn.co/image/small", "size": "small" },
                    { "url": "https://i.scdn.co/image/large", "size": "large" },
                ]},
                "parent": { "entity": {
                    "uri": "spotify:album:2Pr2RQKoF6y9HI2ytleeM3",
                    "decorations": { "identity": { "name": "Grow Up" } },
                }},
                "creators": [{ "entity": {
                    "uri": "spotify:artist:71o2qG4Qam85pPaPlw4zhN",
                    "decorations": { "identity": { "name": "Late Night Thoughts" } },
                }}],
                "playback": { "duration_ms": 228064 },
            },
        });
        let track = entity_track("3Qt3A2x143Eo3PeZb0rRfH", &item);
        assert_eq!(track.name, "Grow Up");
        assert_eq!(track.artist_line(), "Late Night Thoughts");
        assert_eq!(track.duration, Duration::from_millis(228_064));
        let album = track.album.expect("the parent is the album");
        assert_eq!(album.id.0, "2Pr2RQKoF6y9HI2ytleeM3");
        assert_eq!(album.images.len(), 2);
    }

    #[test]
    fn commands_carry_their_fields_at_the_top_level() {
        let Message::Text(text) = msg("seek", json!({ "position_ms": 30000 })) else {
            panic!("a command is text");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["type"], "command");
        assert_eq!(value["command"], "seek");
        assert_eq!(value["position_ms"], 30000);
    }

    #[test]
    fn a_paused_position_does_not_move() {
        let position = Position {
            millis: 5000,
            at: 1,
            speed: 0.0,
        };
        assert_eq!(position.now(), Duration::from_millis(5000));
    }
}
