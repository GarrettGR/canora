//! Where a list of tracks came from, and what happens at its end.
//!
//! soloist keeps the queue itself, along with the play order and shuffle. These are the words the
//! interface uses to ask for one.

use crate::models::{AlbumId, PlaylistId, TrackId};

/// Where the tracks in the queue came from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PlayContext {
    /// One playlist.
    Playlist(PlaylistId),
    /// One album.
    Album(AlbumId),
    /// The saved tracks.
    Liked,
    /// A station built around one track.
    Radio {
        /// The track it was built around.
        seed: TrackId,
    },
    /// Tracks with no list behind them.
    #[default]
    Adhoc,
}

/// What happens at the end of the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    /// Stop.
    #[default]
    Off,
    /// Start again from the top.
    All,
    /// Play the same track again.
    One,
}

impl RepeatMode {
    /// The mode after this one, for a control that steps through them.
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}
