/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use script_bindings::reflector::reflect_dom_object;
use script_bindings::root::Dom;
use servo_media::player::PlayerError;
use stylo_atoms::Atom;

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::ReadyState;
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::eventtarget::EventTarget;
use crate::dom::media::mediasource::{MediaSource, MediaSourceBackend};
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};
use crate::dom::window::Window;

/// An append or removal that has not finished.
#[derive(Clone, Copy, JSTraceable, MallocSizeOf, PartialEq)]
enum Update {
    Append(u64),
    Remove(u64),
}

/// <https://w3c.github.io/media-source/#sourcebuffer>
#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    media_source: Dom<MediaSource>,
    /// The number of the buffer in the media engine.
    id: u32,
    /// Whether the buffer was taken out of its media source.
    removed: Cell<bool>,
    update: Cell<Option<Update>>,
    mode: Cell<AppendMode>,
    append_window_start: Cell<f64>,
    append_window_end: Cell<f64>,
}

impl SourceBuffer {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        media_source: &MediaSource,
        id: u32,
        mode: AppendMode,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                eventtarget: EventTarget::new_inherited(),
                media_source: Dom::from_ref(media_source),
                id,
                removed: Cell::new(false),
                update: Cell::new(None),
                mode: Cell::new(mode),
                append_window_start: Cell::new(0.),
                append_window_end: Cell::new(f64::INFINITY),
            }),
            window,
        )
    }

    /// The media engine's side of the media source, while this buffer belongs to it.
    fn backend(&self) -> Fallible<MediaSourceBackend> {
        self.media_source
            .backend()
            .filter(|_| !self.removed.get())
            .ok_or_else(|| {
                Error::InvalidState(Some("The buffer was removed from its MediaSource".into()))
            })
    }

    /// The checks before most changes, which also open a media source that had ended.
    fn prepare_change(&self) -> Fallible<MediaSourceBackend> {
        let backend = self.backend()?;
        if self.is_updating() {
            return Err(Error::InvalidState(Some("The buffer is updating".into())));
        }
        self.media_source.reopen();
        Ok(backend)
    }

    pub(crate) fn is_updating(&self) -> bool {
        self.update.get().is_some()
    }

    pub(crate) fn buffered_end(&self) -> f64 {
        self.backend()
            .ok()
            .and_then(|backend| backend.buffered(self.id).last().map(|range| range.end))
            .unwrap_or(0.)
    }

    fn queue_event(&self, name: &str) {
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue_simple_event(self.upcast(), Atom::from(name));
    }

    fn start(&self, update: Update) {
        self.update.set(Some(update));
        self.queue_event("updatestart");
    }

    /// Stops what is running: <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>, step 4
    fn stop(&self) {
        if self.update.take().is_some() {
            self.queue_event("abort");
            self.queue_event("updateend");
        }
    }

    /// The buffer leaves its media source.
    pub(crate) fn remove_from_source(&self) {
        if let Ok(backend) = self.backend() {
            self.stop();
            backend.remove_source_buffer(self.id);
        }
        self.removed.set(true);
    }

    /// The media engine finished an operation. Returns whether it was the running one of this
    /// buffer.
    pub(crate) fn finish(&self, cx: &mut JSContext, operation: u64, succeeded: bool) -> bool {
        if !matches!(
            self.update.get(),
            Some(Update::Append(number) | Update::Remove(number)) if number == operation
        ) {
            return false;
        }
        self.update.set(None);
        let target = self.upcast::<EventTarget>();
        target.fire_event(cx, Atom::from(if succeeded { "update" } else { "error" }));
        target.fire_event(cx, Atom::from("updateend"));
        true
    }
}

fn engine_error(error: PlayerError) -> Error {
    match error {
        PlayerError::EnoughData => Error::QuotaExceeded {
            quota: None,
            requested: None,
        },
        error => Error::InvalidState(Some(format!("{error:?}"))),
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        self.mode.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn SetMode(&self, mode: AppendMode) -> ErrorResult {
        self.prepare_change()?
            .set_sequence_mode(self.id, mode == AppendMode::Sequence)
            .map_err(engine_error)?;
        self.mode.set(mode);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.is_updating()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-buffered>
    fn GetBuffered(&self, cx: &mut JSContext) -> Fallible<DomRoot<TimeRanges>> {
        let mut ranges = TimeRangesContainer::default();
        for range in self.backend()?.buffered(self.id) {
            let _ = ranges.add(range.start, range.end);
        }
        Ok(TimeRanges::new(cx, self.global().as_window(), ranges))
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        let offset = self
            .backend()
            .map(|backend| backend.timestamp_offset(self.id));
        offset
            .ok()
            .and_then(Finite::new)
            .unwrap_or_else(|| Finite::wrap(0.))
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn SetTimestampOffset(&self, offset: Finite<f64>) -> ErrorResult {
        self.prepare_change()?
            .set_timestamp_offset(self.id, *offset)
            .map_err(engine_error)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.append_window_start.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn SetAppendWindowStart(&self, start: Finite<f64>) -> ErrorResult {
        let backend = self.backend()?;
        if self.is_updating() {
            return Err(Error::InvalidState(Some("The buffer is updating".into())));
        }
        let end = self.append_window_end.get();
        if *start < 0. || *start >= end {
            return Err(Error::Type(
                c"The window has to start before its end".into(),
            ));
        }
        backend
            .set_append_window(self.id, *start..end)
            .map_err(engine_error)?;
        self.append_window_start.set(*start);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> f64 {
        self.append_window_end.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn SetAppendWindowEnd(&self, end: f64) -> ErrorResult {
        let backend = self.backend()?;
        if self.is_updating() {
            return Err(Error::InvalidState(Some("The buffer is updating".into())));
        }
        let start = self.append_window_start.get();
        if end.is_nan() || end <= start {
            return Err(Error::Type(c"The window has to end after its start".into()));
        }
        backend
            .set_append_window(self.id, start..end)
            .map_err(engine_error)?;
        self.append_window_end.set(end);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(&self, no_gc: &NoGC, data: ArrayBufferViewOrArrayBuffer) -> ErrorResult {
        self.backend()?;
        if self.media_source.element_has_error() {
            return Err(Error::InvalidState(Some("The media element failed".into())));
        }
        // The backend consumes the slice during append. Only the operation ID
        // survives the call, so there is no need to copy each media segment.
        let operation = self
            .prepare_change()?
            .append(self.id, get_buffer_source_slice(&data, no_gc))
            .map_err(engine_error)?;
        self.start(Update::Append(operation));
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>
    fn Abort(&self) -> ErrorResult {
        let backend = self.backend()?;
        if self.media_source.ready_state() != ReadyState::Open {
            return Err(Error::InvalidState(Some(
                "The MediaSource is not open".into(),
            )));
        }
        if matches!(self.update.get(), Some(Update::Remove(_))) {
            return Err(Error::InvalidState(Some("A removal is running".into())));
        }
        self.stop();
        backend.abort(self.id).map_err(engine_error)?;
        if self.append_window_start.replace(0.) != 0. ||
            self.append_window_end.replace(f64::INFINITY) != f64::INFINITY
        {
            backend
                .set_append_window(self.id, 0. ..f64::INFINITY)
                .map_err(engine_error)?;
        }
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-remove>
    fn Remove(&self, start: Finite<f64>, end: f64) -> ErrorResult {
        self.backend()?;
        if self.is_updating() {
            return Err(Error::InvalidState(Some("The buffer is updating".into())));
        }
        let duration = self.media_source.duration();
        if duration.is_nan() || *start < 0. || *start > duration || end.is_nan() || end <= *start {
            return Err(Error::Type(c"Not a range of the media".into()));
        }
        let operation = self
            .prepare_change()?
            .remove(self.id, *start..end)
            .map_err(engine_error)?;
        self.start(Update::Remove(operation));
        Ok(())
    }

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdatestart
    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdate
    event_handler!(update, GetOnupdate, SetOnupdate);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdateend
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onerror
    event_handler!(error, GetOnerror, SetOnerror);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onabort
    event_handler!(abort, GetOnabort, SetOnabort);
}
