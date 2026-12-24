/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;

use crate::PlayerError;

pub enum EndOfStreamError {
    Network,
    Decode,
}

/// The media engine's side of a `MediaSource`: <https://w3c.github.io/media-source/>
///
/// Source buffers are named by the number [`MediaSource::add_source_buffer`] returned.
pub trait MediaSource: Send + Sync {
    fn add_source_buffer(&self, media_type: &str) -> Result<u32, PlayerError>;
    fn remove_source_buffer(&self, id: u32);
    /// Starts to append. [`crate::PlayerEvent::SourceBufferUpdated`] with the returned number
    /// follows. [`PlayerError::EnoughData`] when the buffer is full.
    fn append(&self, id: u32, data: &[u8]) -> Result<u64, PlayerError>;
    /// Starts to remove the frames in `range`, finished like an append.
    fn remove(&self, id: u32, range: Range<f64>) -> Result<u64, PlayerError>;
    /// Stops an append and resets the segment parser.
    fn abort(&self, id: u32) -> Result<(), PlayerError>;
    fn buffered(&self, id: u32) -> Vec<Range<f64>>;
    fn timestamp_offset(&self, id: u32) -> f64;
    fn set_timestamp_offset(&self, id: u32, offset: f64) -> Result<(), PlayerError>;
    fn set_append_window(&self, id: u32, window: Range<f64>) -> Result<(), PlayerError>;
    /// Whether appended frames follow each other instead of keeping their own timestamps.
    fn set_sequence_mode(&self, id: u32, sequence: bool) -> Result<(), PlayerError>;
    fn duration(&self) -> f64;
    fn set_duration(&self, duration: f64) -> Result<(), PlayerError>;
    fn end_of_stream(&self, error: Option<EndOfStreamError>) -> Result<(), PlayerError>;
}
