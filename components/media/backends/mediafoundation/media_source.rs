/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Media Source Extensions, on top of the ones built into Media Foundation.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use servo_base::generic_channel::GenericCallback;
use servo_media_player::media_source::{EndOfStreamError, MediaSource};
use servo_media_player::{PlayerError, PlayerEvent};
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{
    BOOL, BSTR, Error, HRESULT, IUnknown, Interface, OutRef, Ref, Result, implement,
};

use crate::{Com, backend_error, ranges};

/// Bytes a page may keep in one source buffer.
const VIDEO_QUOTA: f64 = (150 << 20) as f64;
const AUDIO_QUOTA: f64 = (12 << 20) as f64;

struct Buffer {
    buffer: IMFSourceBuffer,
    /// The operations that have not finished, oldest first.
    operations: Arc<Mutex<VecDeque<u64>>>,
    quota: f64,
    /// Roughly how many bytes are held, for how many seconds of media.
    bytes: f64,
    seconds: f64,
}

impl Buffer {
    fn buffered(&self) -> Vec<Range<f64>> {
        ranges(unsafe { self.buffer.GetBuffered() })
    }

    /// Media Foundation does not say how many bytes it holds, so the count shrinks along with
    /// the buffered seconds.
    fn count(&mut self) {
        let seconds = self.buffered().iter().map(|r| r.end - r.start).sum::<f64>();
        if seconds < self.seconds {
            self.bytes *= seconds / self.seconds;
        }
        self.seconds = seconds;
    }
}

pub(crate) struct Source {
    source: Com<IMFMediaSourceExtension>,
    buffers: Mutex<HashMap<u32, Com<Buffer>>>,
    next_id: AtomicU64,
    sender: GenericCallback<PlayerEvent>,
}

impl Source {
    pub(crate) fn new(
        factory: &IMFMediaEngineClassFactory,
        sender: GenericCallback<PlayerEvent>,
    ) -> Result<Self> {
        let callback: IMFMediaSourceExtensionNotify = SourceNotify(sender.clone()).into();
        let source = unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.ok_or(Error::from(E_POINTER))?;
            attributes.SetUnknown(&MF_MSE_CALLBACK, &callback)?;
            factory
                .cast::<IMFMediaEngineClassFactoryEx>()?
                .CreateMediaSourceExtension(0, &attributes)?
        };
        Ok(Self {
            source: Com(source),
            buffers: Default::default(),
            next_id: Default::default(),
            sender,
        })
    }

    /// What the engine asks for the media source when it loads its address.
    pub(crate) fn extension(&self) -> Result<IMFMediaEngineExtension> {
        Ok(Extension(self.source.0.cast()?).into())
    }

    pub(crate) fn is_type_supported(&self, media_type: &str) -> bool {
        unsafe { self.source.0.IsTypeSupported(&BSTR::from(media_type)) }.as_bool()
    }

    fn with<T>(
        &self,
        id: u32,
        action: impl FnOnce(&mut Buffer) -> std::result::Result<T, PlayerError>,
    ) -> std::result::Result<T, PlayerError> {
        match self.buffers.lock().unwrap().get_mut(&id) {
            Some(buffer) => action(&mut buffer.0),
            None => Err(PlayerError::Backend("No such source buffer".into())),
        }
    }

    /// Starts something that ends with `OnUpdateEnd`, which can come before `start` returns.
    fn operation(
        &self,
        buffer: &Buffer,
        start: impl FnOnce(&IMFSourceBuffer) -> Result<()>,
    ) -> std::result::Result<u64, PlayerError> {
        let operation = self.next_id.fetch_add(1, Ordering::Relaxed);
        buffer.operations.lock().unwrap().push_back(operation);
        start(&buffer.buffer).map_err(|error| {
            buffer.operations.lock().unwrap().pop_back();
            backend_error(error)
        })?;
        Ok(operation)
    }
}

impl MediaSource for Source {
    fn add_source_buffer(&self, media_type: &str) -> std::result::Result<u32, PlayerError> {
        let operations = Arc::<Mutex<VecDeque<u64>>>::default();
        let notify: IMFSourceBufferNotify =
            BufferNotify(operations.clone(), self.sender.clone()).into();
        let buffer = unsafe {
            self.source
                .0
                .AddSourceBuffer(&BSTR::from(media_type), &notify)
        }
        .map_err(backend_error)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) as u32;
        let quota = if media_type.trim_start().starts_with("audio/") {
            AUDIO_QUOTA
        } else {
            VIDEO_QUOTA
        };
        self.buffers.lock().unwrap().insert(
            id,
            Com(Buffer {
                buffer,
                operations,
                quota,
                bytes: 0.,
                seconds: 0.,
            }),
        );
        Ok(id)
    }

    fn remove_source_buffer(&self, id: u32) {
        if let Some(buffer) = self.buffers.lock().unwrap().remove(&id) {
            let _ = unsafe { self.source.0.RemoveSourceBuffer(&buffer.0.buffer) };
        }
    }

    fn append(&self, id: u32, data: &[u8]) -> std::result::Result<u64, PlayerError> {
        self.with(id, |buffer| {
            buffer.count();
            let bytes = buffer.bytes + data.len() as f64;
            if bytes > buffer.quota && buffer.seconds > 0. {
                return Err(PlayerError::EnoughData);
            }
            let operation = self.operation(buffer, |buffer| unsafe { buffer.Append(data) })?;
            buffer.bytes = bytes;
            Ok(operation)
        })
    }

    fn remove(&self, id: u32, range: Range<f64>) -> std::result::Result<u64, PlayerError> {
        self.with(id, |buffer| {
            buffer.count();
            self.operation(buffer, |buffer| unsafe {
                buffer.Remove(range.start, range.end)
            })
        })
    }

    fn abort(&self, id: u32) -> std::result::Result<(), PlayerError> {
        self.with(id, |buffer| {
            unsafe { buffer.buffer.Abort() }.map_err(backend_error)
        })
    }

    fn buffered(&self, id: u32) -> Vec<Range<f64>> {
        self.with(id, |buffer| Ok(buffer.buffered()))
            .unwrap_or_default()
    }

    fn timestamp_offset(&self, id: u32) -> f64 {
        self.with(id, |buffer| {
            Ok(unsafe { buffer.buffer.GetTimeStampOffset() })
        })
        .unwrap_or_default()
    }

    fn set_timestamp_offset(&self, id: u32, offset: f64) -> std::result::Result<(), PlayerError> {
        self.with(id, |buffer| {
            unsafe { buffer.buffer.SetTimeStampOffset(offset) }.map_err(backend_error)
        })
    }

    fn set_append_window(
        &self,
        id: u32,
        window: Range<f64>,
    ) -> std::result::Result<(), PlayerError> {
        self.with(id, |buffer| {
            let buffer = &buffer.buffer;
            unsafe {
                // Each call checks against the other end, so make room first.
                buffer
                    .SetAppendWindowEnd(f64::INFINITY)
                    .and_then(|()| buffer.SetAppendWindowStart(window.start))
                    .and_then(|()| buffer.SetAppendWindowEnd(window.end))
            }
            .map_err(backend_error)
        })
    }

    fn set_sequence_mode(&self, id: u32, sequence: bool) -> std::result::Result<(), PlayerError> {
        let mode = if sequence {
            MF_MSE_APPEND_MODE_SEQUENCE
        } else {
            MF_MSE_APPEND_MODE_SEGMENTS
        };
        self.with(id, |buffer| {
            buffer
                .buffer
                .cast::<IMFSourceBufferAppendMode>()
                .and_then(|buffer| unsafe { buffer.SetAppendMode(mode) })
                .map_err(backend_error)
        })
    }

    fn duration(&self) -> f64 {
        unsafe { self.source.0.GetDuration() }
    }

    fn set_duration(&self, duration: f64) -> std::result::Result<(), PlayerError> {
        unsafe { self.source.0.SetDuration(duration) }.map_err(backend_error)
    }

    fn end_of_stream(
        &self,
        error: Option<EndOfStreamError>,
    ) -> std::result::Result<(), PlayerError> {
        let error = match error {
            None => MF_MSE_ERROR_NOERROR,
            Some(EndOfStreamError::Network) => MF_MSE_ERROR_NETWORK,
            Some(EndOfStreamError::Decode) => MF_MSE_ERROR_DECODE,
        };
        unsafe { self.source.0.SetEndOfStream(error) }.map_err(backend_error)
    }
}

#[implement(IMFMediaSourceExtensionNotify)]
struct SourceNotify(GenericCallback<PlayerEvent>);

impl IMFMediaSourceExtensionNotify_Impl for SourceNotify_Impl {
    fn OnSourceOpen(&self) {
        let _ = self.0.send(PlayerEvent::MediaSourceOpened);
    }
    fn OnSourceEnded(&self) {}
    fn OnSourceClose(&self) {}
}

#[implement(IMFSourceBufferNotify)]
struct BufferNotify(Arc<Mutex<VecDeque<u64>>>, GenericCallback<PlayerEvent>);

impl BufferNotify {
    fn send(&self, operation: Option<u64>, succeeded: bool) {
        if let Some(operation) = operation {
            let _ = self.1.send(PlayerEvent::SourceBufferUpdated {
                operation,
                succeeded,
            });
        }
    }
}

impl IMFSourceBufferNotify_Impl for BufferNotify_Impl {
    fn OnUpdateStart(&self) {}
    fn OnAbort(&self) {}
    // `OnUpdateEnd` still follows both of these.
    fn OnError(&self, _: HRESULT) {
        let operation = self.0.lock().unwrap().front().copied();
        self.send(operation, false);
    }
    fn OnUpdate(&self) {}
    fn OnUpdateEnd(&self) {
        let operation = self.0.lock().unwrap().pop_front();
        self.send(operation, true);
    }
}

/// Hands the media source to the engine, which would otherwise look for a file at its address.
#[implement(IMFMediaEngineExtension)]
struct Extension(IUnknown);

impl IMFMediaEngineExtension_Impl for Extension_Impl {
    fn CanPlayType(&self, _: BOOL, _: &BSTR) -> Result<MF_MEDIA_ENGINE_CANPLAY> {
        Ok(MF_MEDIA_ENGINE_CANPLAY_NOT_SUPPORTED)
    }

    fn BeginCreateObject(
        &self,
        _: &BSTR,
        _: Ref<IMFByteStream>,
        kind: MF_OBJECT_TYPE,
        cancel: OutRef<IUnknown>,
        callback: Ref<IMFAsyncCallback>,
        state: Ref<IUnknown>,
    ) -> Result<()> {
        let _ = cancel.write(None);
        if kind != MF_OBJECT_MEDIASOURCE {
            return Err(MF_E_UNEXPECTED.into());
        }
        unsafe {
            let result = MFCreateAsyncResult(&self.0, callback.ok()?, state.as_ref())?;
            MFInvokeCallback(&result)
        }
    }

    fn CancelObjectCreation(&self, _: Ref<IUnknown>) -> Result<()> {
        Ok(())
    }

    fn EndCreateObject(&self, result: Ref<IMFAsyncResult>) -> Result<IUnknown> {
        unsafe { result.ok()?.GetObject() }
    }
}
