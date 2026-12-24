/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::ServoMedia;
use servo_media::player::media_source;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, ReadyState,
};
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::AppendMode;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::htmlmediaelement::HTMLMediaElement;
use crate::dom::media::sourcebuffer::SourceBuffer;
use crate::dom::media::sourcebufferlist::SourceBufferList;
use crate::dom::window::Window;

pub(crate) type MediaSourceBackend = Arc<dyn media_source::MediaSource>;

/// <https://w3c.github.io/media-source/#mediasource>
///
/// The media engine parses, buffers and decodes. This object and its source buffers keep the
/// states, events and exceptions that scripts see.
#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    ready_state: Cell<ReadyState>,
    /// The element that plays this, and its player's side, from the moment they are attached.
    element: MutNullableDom<HTMLMediaElement>,
    #[no_trace]
    #[ignore_malloc_size_of = "The media engine's"]
    backend: DomRefCell<Option<MediaSourceBackend>>,
    source_buffers: MutNullableDom<SourceBufferList>,
    active_source_buffers: MutNullableDom<SourceBufferList>,
}

impl MediaSource {
    pub(crate) fn backend(&self) -> Option<MediaSourceBackend> {
        self.backend.borrow().clone()
    }

    pub(crate) fn ready_state(&self) -> ReadyState {
        self.ready_state.get()
    }

    pub(crate) fn element_has_error(&self) -> bool {
        self.element
            .get()
            .is_some_and(|element| element.in_error_state())
    }

    fn queue_event(&self, name: &str) {
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue_simple_event(self.upcast(), Atom::from(name));
    }

    /// <https://w3c.github.io/media-source/#mediasource-attach>
    ///
    /// The state changes to "open" when the media engine is ready for source buffers.
    pub(crate) fn attach(&self, element: &HTMLMediaElement, backend: MediaSourceBackend) {
        self.element.set(Some(element));
        *self.backend.borrow_mut() = Some(backend);
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.element.get().is_some()
    }

    pub(crate) fn opened(&self, cx: &mut JSContext) {
        if self.ready_state.get() == ReadyState::Closed {
            self.ready_state.set(ReadyState::Open);
            self.upcast::<EventTarget>()
                .fire_event(cx, Atom::from("sourceopen"));
        }
    }

    /// Changes to an ended media source open it again.
    pub(crate) fn reopen(&self) {
        if self.ready_state.get() == ReadyState::Ended {
            self.ready_state.set(ReadyState::Open);
            self.queue_event("sourceopen");
        }
    }

    /// <https://w3c.github.io/media-source/#mediasource-detach>
    pub(crate) fn detach(&self) {
        for buffer in self.buffers() {
            self.remove(&buffer);
        }
        self.element.set(None);
        *self.backend.borrow_mut() = None;
        if self.ready_state.replace(ReadyState::Closed) != ReadyState::Closed {
            self.queue_event("sourceclose");
        }
    }

    /// The media engine finished an operation of one of the source buffers.
    pub(crate) fn finish_update(&self, cx: &mut JSContext, operation: u64, succeeded: bool) {
        let finished = self
            .buffers()
            .iter()
            .any(|buffer| buffer.finish(cx, operation, succeeded));
        // The engine itself reports the error to the media element.
        if finished && !succeeded && self.ready_state.get() == ReadyState::Open {
            self.ready_state.set(ReadyState::Ended);
            self.queue_event("sourceended");
        }
    }

    pub(crate) fn duration(&self) -> f64 {
        match self.backend() {
            Some(backend) if self.ready_state.get() != ReadyState::Closed => backend.duration(),
            _ => f64::NAN,
        }
    }

    fn buffers(&self) -> Vec<DomRoot<SourceBuffer>> {
        self.source_buffers
            .get()
            .map(|list| list.buffers())
            .unwrap_or_default()
    }

    fn remove(&self, buffer: &SourceBuffer) {
        buffer.remove_from_source();
        for list in [&self.source_buffers, &self.active_source_buffers] {
            if let Some(list) = list.get() {
                list.remove(buffer);
            }
        }
    }

    /// The media engine's side of an open media source.
    fn open_backend(&self) -> Fallible<MediaSourceBackend> {
        self.backend()
            .filter(|_| self.ready_state.get() == ReadyState::Open)
            .ok_or_else(|| Error::InvalidState(Some("The MediaSource is not open".into())))
    }

    fn check_not_updating(&self) -> ErrorResult {
        if self.buffers().iter().any(|buffer| buffer.is_updating()) {
            return Err(Error::InvalidState(Some("A buffer is updating".into())));
        }
        Ok(())
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    /// <https://w3c.github.io/media-source/#dom-mediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaSource> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(MediaSource {
                eventtarget: EventTarget::new_inherited(),
                ready_state: Cell::new(ReadyState::Closed),
                element: Default::default(),
                backend: Default::default(),
                source_buffers: Default::default(),
                active_source_buffers: Default::default(),
            }),
            window,
            proto,
        )
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-istypesupported>
    fn IsTypeSupported(_: &Window, type_: DOMString) -> bool {
        ServoMedia::get().can_play_media_source_type(&type_.str())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    fn SourceBuffers(&self, cx: &mut JSContext) -> DomRoot<SourceBufferList> {
        self.source_buffers
            .or_init(|| SourceBufferList::new(cx, self.global().as_window()))
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    // shortcut: holds every buffer, until tracks can be turned off.
    fn ActiveSourceBuffers(&self, cx: &mut JSContext) -> DomRoot<SourceBufferList> {
        self.active_source_buffers
            .or_init(|| SourceBufferList::new(cx, self.global().as_window()))
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-readystate>
    fn ReadyState(&self) -> ReadyState {
        self.ready_state.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn Duration(&self) -> f64 {
        self.duration()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn SetDuration(&self, duration: f64) -> ErrorResult {
        if duration.is_nan() || duration < 0. {
            return Err(Error::Type(c"Not a duration".into()));
        }
        let backend = self.open_backend()?;
        self.check_not_updating()?;
        // <https://w3c.github.io/media-source/#duration-change-algorithm>
        if backend.duration() == duration {
            return Ok(());
        }
        if self.buffers().iter().any(|b| b.buffered_end() > duration) {
            return Err(Error::InvalidState(Some(
                "There is media after the new duration".into(),
            )));
        }
        backend
            .set_duration(duration)
            .map_err(|error| Error::InvalidState(Some(format!("{error:?}"))))
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-addsourcebuffer>
    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        type_: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        let media_type = type_.str().to_string();
        if media_type.is_empty() {
            return Err(Error::Type(c"The type is empty".into()));
        }
        if !ServoMedia::get().can_play_media_source_type(&media_type) {
            return Err(Error::NotSupported(Some(format!(
                "{media_type} can not play"
            ))));
        }
        // The engine refuses buffers it has no room for, or that come too late.
        let id = self
            .open_backend()?
            .add_source_buffer(&media_type)
            .map_err(|_| Error::QuotaExceeded {
                quota: None,
                requested: None,
            })?;
        // These have no timestamps of their own.
        let mode = match media_type.split(';').next().map(str::trim) {
            Some("audio/mpeg" | "audio/aac") => AppendMode::Sequence,
            _ => AppendMode::Segments,
        };
        let buffer = SourceBuffer::new(cx, self.global().as_window(), self, id, mode);
        self.SourceBuffers(cx).add(&buffer);
        self.ActiveSourceBuffers(cx).add(&buffer);
        Ok(buffer)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-removesourcebuffer>
    fn RemoveSourceBuffer(&self, buffer: &SourceBuffer) -> ErrorResult {
        if !self.buffers().iter().any(|other| &**other == buffer) {
            return Err(Error::NotFound(Some(
                "Not a buffer of this MediaSource".into(),
            )));
        }
        self.remove(buffer);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-endofstream>
    fn EndOfStream(&self, error: Option<EndOfStreamError>) -> ErrorResult {
        let backend = self.open_backend()?;
        self.check_not_updating()?;
        self.ready_state.set(ReadyState::Ended);
        self.queue_event("sourceended");
        backend
            .end_of_stream(error.map(|error| match error {
                EndOfStreamError::Network => media_source::EndOfStreamError::Network,
                EndOfStreamError::Decode => media_source::EndOfStreamError::Decode,
            }))
            .map_err(|error| Error::InvalidState(Some(format!("{error:?}"))))
    }

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceopen
    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceended
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceclose
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);
}
