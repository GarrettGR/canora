//! Playing audio.
//!
//! The interface holds a [`PlayerHandle`] and sends instructions. soloist plays the audio, and one
//! task talks to it and reports back through a callback. See [`soloist`] for what the task does.

pub mod commands;
pub mod events;
pub mod queue;
pub mod soloist;
pub mod state;

use std::sync::Arc;

use crate::api::ApiClient;

pub use crate::player::commands::{PlayerCommand, PlayerHandle};
pub use crate::player::events::PlaybackEvent;
pub use crate::player::queue::{PlayContext, RepeatMode};

/// What stopped the player from starting.
///
/// Nothing does any more: soloist is reached in the background and reached again when it goes.
/// The type stays so the start-up path keeps one error per part.
#[derive(Debug, thiserror::Error)]
pub enum PlayerError {}

/// Starts the task that drives soloist.
///
/// `report` runs on that task for every event. Keep it short: hand the event to the interface
/// thread and return.
pub fn spawn(
    api: Arc<ApiClient>,
    runtime: &tokio::runtime::Handle,
    report: impl FnMut(PlaybackEvent) + Send + 'static,
) -> Result<PlayerHandle, PlayerError> {
    Ok(soloist::spawn(api, runtime, report))
}
