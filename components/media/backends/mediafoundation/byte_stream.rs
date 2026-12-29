/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The downloaded bytes of a plain media file, as Media Foundation reads them.
//!
//! The page's fetch pushes bytes in order from some offset. When Media Foundation wants bytes
//! that are neither here nor about to arrive, the `request` callback asks for a fetch from there.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, E_POINTER};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{BOOL, Error, GUID, IUnknown, Interface, Ref, Result, implement};

/// Bytes kept in memory for one file.
const CAPACITY: u64 = 16 << 20;
/// Bytes kept behind the last read, as audio and video are read at slightly different places.
const KEEP_BEHIND: u64 = 3 << 20;
/// A paused download goes on when fewer bytes than this are left ahead.
const LOW_WATER: u64 = 4 << 20;
/// How far ahead of the download a read waits for it instead of asking for another one.
const WAIT_AHEAD: u64 = 1 << 20;

const BYTES_READ: GUID = GUID::from_u128(0x6f5a4f0c_1c86_4b0e_9d53_0d7c5e0f6a11);

struct PendingRead {
    offset: u64,
    length: u64,
    buffer: *mut u8,
    result: IMFAsyncResult,
}

#[derive(Default)]
struct State {
    /// Downloaded pieces by offset. They never overlap.
    chunks: BTreeMap<u64, Vec<u8>>,
    held: u64,
    length: Option<u64>,
    /// Whether the server can start a download in the middle.
    ranges: bool,
    /// Where the next pushed byte belongs, and where this download began.
    next: u64,
    began: u64,
    /// Whether a download is running.
    active: bool,
    /// Whether a download from another offset was asked for and has not started.
    requested: bool,
    closed: bool,
    position: u64,
    last_read: u64,
    pending: Vec<PendingRead>,
}

// SAFETY: the buffers belong to reads Media Foundation is waiting for, and only the thread that
// holds the lock writes to them.
unsafe impl Send for State {}

impl State {
    /// The end of the bytes held without a gap from `offset`.
    fn held_until(&self, offset: u64) -> u64 {
        self.coverage(offset, u64::MAX)
    }

    /// Small decoder reads shouldn't walk the entire download buffer. Find
    /// the first piece once, then walk adjacent pieces only up to the limit.
    fn coverage(&self, offset: u64, limit: u64) -> u64 {
        let Some((&start, chunk)) = self.chunks.range(..=offset).next_back() else {
            return offset;
        };
        let mut end = start + chunk.len() as u64;
        if end <= offset {
            return offset;
        }
        if end < limit {
            for (&next, bytes) in self.chunks.range(end..limit) {
                if next != end {
                    break;
                }
                end += bytes.len() as u64;
            }
        }
        end.min(limit)
    }

    fn insert_download(&mut self, data: Vec<u8>) {
        // Sequential downloads already own their bytes. Range retries and
        // overlapping seeks still have to fill only the gaps in the map.
        if !data.is_empty() &&
            data.capacity() <= data.len().saturating_add(4096) &&
            self.chunks.last_key_value().is_none_or(|(start, bytes)| {
                start + bytes.len() as u64 <= self.next
            })
        {
            let len = data.len() as u64;
            self.chunks.insert(self.next, data);
            self.held += len;
            self.next += len;
        } else {
            self.insert(&data);
        }
    }

    fn insert(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let limit = self.next.saturating_add(data.len() as u64);
            let held = self.coverage(self.next, limit) - self.next;
            let skip = held.min(data.len() as u64);
            self.next += skip;
            data = &data[skip as usize..];
            let gap = self
                .chunks
                .range(self.next..)
                .next()
                .map_or(u64::MAX, |(start, _)| start - self.next);
            let take = gap.min(data.len() as u64);
            if take > 0 {
                self.chunks
                    .insert(self.next, data[..take as usize].to_vec());
                self.held += take;
                self.next += take;
                data = &data[take as usize..];
            }
        }
    }

    /// Drops what is least likely to be read again. Returns false when the memory is full of
    /// bytes that are still to be read.
    fn make_room(&mut self) -> bool {
        let wanted = self
            .pending
            .iter()
            .map(|read| read.offset)
            .fold(self.last_read, u64::min);
        while self.held > CAPACITY {
            let first = self.chunks.first_key_value();
            let last = self.chunks.last_key_value();
            let key = match (first, last) {
                (Some((start, chunk)), _) if start + chunk.len() as u64 + KEEP_BEHIND <= wanted => {
                    *start
                },
                (_, Some((start, _))) if *start > self.next => *start,
                _ => return false,
            };
            let chunk = self.chunks.remove(&key).unwrap_or_default();
            self.held -= chunk.len() as u64;
        }
        true
    }

    /// Whether a download that ended here is worth going on with.
    fn is_cut_off(&self) -> bool {
        self.ranges && self.next > self.began && self.length.is_some_and(|end| self.next < end)
    }

    /// The end of a read, or None when bytes are missing.
    fn read_end(&self, offset: u64, length: u64) -> Option<u64> {
        let end = offset
            .saturating_add(length)
            .min(self.length.unwrap_or(u64::MAX))
            .max(offset);
        (self.coverage(offset, end) == end).then_some(end)
    }

    /// Copies held bytes to `buffer`, which has room for `end - offset` bytes.
    unsafe fn copy(&mut self, mut offset: u64, end: u64, mut buffer: *mut u8) {
        while offset < end &&
            let Some((start, chunk)) = self.chunks.range(..=offset).next_back()
        {
            let bytes = &chunk[(offset - start) as usize..];
            let count = bytes.len().min((end - offset) as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, count);
                buffer = buffer.add(count);
            }
            offset += count as u64;
        }
        self.last_read = end;
    }

    /// The offset a new download should start from, if one is needed.
    fn missing(&self, wanted: Option<(u64, u64)>) -> Option<u64> {
        if self.closed || self.requested {
            return None;
        }
        let gap = match wanted {
            Some((offset, _)) => self.held_until(offset),
            None if self.active => return None,
            None => {
                let end = self.coverage(self.last_read, self.last_read.saturating_add(LOW_WATER));
                if end - self.last_read >= LOW_WATER {
                    return None;
                }
                end
            },
        };
        if self.length.is_some_and(|length| gap >= length) {
            return None;
        }
        let arriving =
            self.active && self.next <= gap && (!self.ranges || gap - self.next <= WAIT_AHEAD);
        (!arriving).then_some(gap)
    }
}

pub(crate) struct Bytes {
    state: Mutex<State>,
    arrived: Condvar,
    request: Box<dyn Fn(u64) + Send + Sync>,
}

impl Bytes {
    /// `request` gets this object back, and answers each request with [`Self::restarted`].
    pub(crate) fn new(
        request: impl FnOnce(Weak<Self>) -> Box<dyn Fn(u64) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|bytes| Self {
            state: Mutex::new(State {
                active: true,
                ..Default::default()
            }),
            arrived: Condvar::new(),
            request: request(bytes.clone()),
        })
    }

    pub(crate) fn stream(self: &Arc<Self>) -> IMFByteStream {
        ByteStream(self.clone()).into()
    }

    pub(crate) fn set_length(&self, length: u64) {
        self.state.lock().unwrap().length = Some(length);
    }

    pub(crate) fn set_ranges(&self, ranges: bool) {
        self.state.lock().unwrap().ranges = ranges;
    }

    /// Takes the next bytes of the download. Returns false when the download should stop: it is
    /// asked for again when there is room.
    pub(crate) fn push(&self, data: Vec<u8>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return true;
        }
        state.insert_download(data);
        self.serve(&mut state);
        let room = state.make_room();
        state.active = room;
        self.ask(state);
        room
    }

    /// The download ended, at the end of the file or because the connection broke.
    pub(crate) fn end(&self) {
        let mut state = self.state.lock().unwrap();
        state.active = false;
        if !state.is_cut_off() {
            state.length = Some(state.next);
        }
        self.serve(&mut state);
        self.ask(state);
    }

    /// The download asked for by `request` starts, or can not.
    pub(crate) fn restarted(&self, offset: Option<u64>) {
        let mut state = self.state.lock().unwrap();
        state.requested = false;
        match offset {
            Some(offset) => {
                state.active = true;
                state.next = offset;
                state.began = offset;
            },
            None => self.fail(state),
        }
    }

    pub(crate) fn close(&self) {
        self.fail(self.state.lock().unwrap());
    }

    fn fail(&self, mut state: MutexGuard<State>) {
        state.closed = true;
        state.chunks.clear();
        state.held = 0;
        let pending = std::mem::take(&mut state.pending);
        drop(state);
        self.arrived.notify_all();
        for read in pending {
            finish(&read.result, Err(MF_E_SHUTDOWN.into()));
        }
    }

    /// Completes the reads whose bytes are here.
    fn serve(&self, state: &mut State) {
        for read in std::mem::take(&mut state.pending) {
            match state.read_end(read.offset, read.length) {
                Some(end) => {
                    // SAFETY: the buffer has room for `length` bytes until the read completes.
                    unsafe { state.copy(read.offset, end, read.buffer) };
                    finish(&read.result, Ok((end - read.offset) as u32));
                },
                None => state.pending.push(read),
            }
        }
        self.arrived.notify_all();
    }

    /// Asks for a download when a waiting read or the bytes ahead need one.
    fn ask(&self, mut state: MutexGuard<State>) {
        let wanted = state.pending.first().map(|read| (read.offset, read.length));
        if let Some(offset) = state.missing(wanted) {
            state.requested = true;
            state.active = false;
            drop(state);
            (self.request)(offset);
        }
    }
}

/// Completes a read. Media Foundation calls back on a thread of its own.
fn finish(result: &IMFAsyncResult, count: Result<u32>) {
    unsafe {
        let status = count.and_then(|count| {
            result
                .GetObject()?
                .cast::<IMFAttributes>()?
                .SetUINT32(&BYTES_READ, count)
        });
        if let Err(error) = status {
            let _ = result.SetStatus(error.code());
        }
        let _ = MFInvokeCallback(result);
    }
}

#[implement(IMFByteStream)]
struct ByteStream(Arc<Bytes>);

impl IMFByteStream_Impl for ByteStream_Impl {
    fn GetCapabilities(&self) -> Result<u32> {
        let mut capabilities = MFBYTESTREAM_IS_READABLE;
        // Without a length there is no way to seek from the end or to know where it is.
        if self.0.state.lock().unwrap().length.is_some() {
            capabilities |= MFBYTESTREAM_IS_SEEKABLE;
        }
        Ok(capabilities)
    }

    fn GetLength(&self) -> Result<u64> {
        Ok(self.0.state.lock().unwrap().length.unwrap_or(u64::MAX))
    }

    fn SetLength(&self, _: u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetCurrentPosition(&self) -> Result<u64> {
        Ok(self.0.state.lock().unwrap().position)
    }

    fn SetCurrentPosition(&self, position: u64) -> Result<()> {
        self.0.state.lock().unwrap().position = position;
        Ok(())
    }

    fn IsEndOfStream(&self) -> Result<BOOL> {
        let state = self.0.state.lock().unwrap();
        Ok(state
            .length
            .is_some_and(|length| state.position >= length)
            .into())
    }

    fn Read(&self, buffer: *mut u8, length: u32, count: *mut u32) -> Result<()> {
        if buffer.is_null() {
            return Err(E_POINTER.into());
        }
        let mut state = self.0.state.lock().unwrap();
        let offset = state.position;
        loop {
            if state.closed {
                return Err(MF_E_SHUTDOWN.into());
            }
            if let Some(end) = state.read_end(offset, length as u64) {
                // SAFETY: the caller gives a buffer of `length` bytes.
                unsafe {
                    state.copy(offset, end, buffer);
                    if !count.is_null() {
                        *count = (end - offset) as u32;
                    }
                }
                state.position = end;
                self.0.ask(state);
                return Ok(());
            }
            if let Some(offset) = state.missing(Some((offset, length as u64))) {
                state.requested = true;
                state.active = false;
                drop(state);
                (self.0.request)(offset);
                state = self.0.state.lock().unwrap();
                continue;
            }
            state = self.0.arrived.wait(state).unwrap();
        }
    }

    fn BeginRead(
        &self,
        buffer: *mut u8,
        length: u32,
        callback: Ref<IMFAsyncCallback>,
        caller_state: Ref<IUnknown>,
    ) -> Result<()> {
        if buffer.is_null() {
            return Err(E_POINTER.into());
        }
        let result = unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes: IUnknown = attributes.ok_or(Error::from(E_POINTER))?.cast()?;
            MFCreateAsyncResult(&attributes, callback.ok()?, caller_state.as_ref())?
        };
        let mut state = self.0.state.lock().unwrap();
        if state.closed {
            return Err(MF_E_SHUTDOWN.into());
        }
        let offset = state.position;
        let length = length as u64;
        state.position = offset
            .saturating_add(length)
            .min(state.length.unwrap_or(u64::MAX))
            .max(offset);
        state.pending.push(PendingRead {
            offset,
            length,
            buffer,
            result,
        });
        self.0.serve(&mut state);
        self.0.ask(state);
        Ok(())
    }

    fn EndRead(&self, result: Ref<IMFAsyncResult>) -> Result<u32> {
        let result = result.ok()?;
        unsafe {
            result.GetStatus()?;
            result
                .GetObject()?
                .cast::<IMFAttributes>()?
                .GetUINT32(&BYTES_READ)
        }
    }

    fn Write(&self, _: *const u8, _: u32) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn BeginWrite(
        &self,
        _: *const u8,
        _: u32,
        _: Ref<IMFAsyncCallback>,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EndWrite(&self, _: Ref<IMFAsyncResult>) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn Seek(&self, origin: MFBYTESTREAM_SEEK_ORIGIN, offset: i64, _: u32) -> Result<u64> {
        let mut state = self.0.state.lock().unwrap();
        let base = if origin == msoCurrent {
            state.position
        } else {
            0
        };
        state.position = base
            .checked_add_signed(offset)
            .ok_or(Error::from(E_INVALIDARG))?;
        Ok(state.position)
    }

    fn Flush(&self) -> Result<()> {
        Ok(())
    }

    fn Close(&self) -> Result<()> {
        self.0.close();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_stop_at_the_limit_or_first_gap() {
        let mut state = State::default();
        for i in 0..128 {
            state.insert(&[i; 32]);
        }
        assert_eq!(state.coverage(10, 14), 14);
        assert_eq!(state.read_end(31, 2), Some(33));
        assert_eq!(state.read_end(4096, 0), Some(4096));
        state.chunks.remove(&64);
        assert_eq!(state.coverage(31, 4000), 64);
        assert_eq!(state.read_end(64, 1), None);
        assert_eq!(state.read_end(96, 4000), Some(4096));
    }

    #[test]
    fn pieces_join_and_gaps_are_asked_for() {
        let mut state = State {
            ranges: true,
            active: true,
            length: Some(100 << 20),
            ..Default::default()
        };
        state.next = 10;
        state.insert(&[2; 10]);
        state.next = 0;
        state.insert(&[1; 15]);
        assert_eq!((state.held, state.held_until(0)), (20, 20));
        assert_eq!((state.held_until(20), state.read_end(5, 20)), (20, None));
        assert_eq!(state.read_end(5, 15), Some(20));
        // Close to the download: wait. Far from it, or when it stopped: ask.
        assert_eq!(state.missing(Some((18, 4))), None);
        assert_eq!(state.missing(Some((50 << 20, 4))), Some(50 << 20));
        state.active = false;
        assert_eq!(state.missing(None), Some(20));
        // A download that brought nothing new is not tried again.
        assert!(state.is_cut_off());
        state.began = state.next;
        assert!(!state.is_cut_off());
    }

    #[test]
    fn sequential_download_reuses_bytes_and_range_retries_preserve_them() {
        let mut state = State::default();
        let data = vec![1; 32];
        let ptr = data.as_ptr();
        state.insert_download(data);
        assert_eq!(state.chunks[&0].as_ptr(), ptr);
        state.next = 16;
        state.insert_download(vec![2; 32]);
        assert_eq!(state.held, 48);
        assert_eq!(state.chunks[&0], [1; 32]);
        assert_eq!(state.chunks[&32], [2; 16]);
    }

    #[test]
    fn memory_stays_bounded() {
        let mut state = State::default();
        let piece = vec![0; 1 << 20];
        while state.make_room() {
            state.insert(&piece);
        }
        // Nothing was read yet, so nothing may be dropped.
        assert_eq!(state.held_until(0), CAPACITY + (1 << 20));
        state.last_read = CAPACITY / 2;
        assert!(state.make_room());
        assert_eq!(state.held, CAPACITY);
        assert_eq!(state.held_until(0), 0);
        assert_eq!(state.held_until(1 << 20), CAPACITY + (1 << 20));
        assert_eq!(state.held_until(state.last_read), CAPACITY + (1 << 20));
    }
}
