/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! One media element's `IMFMediaEngine`. The engine plays the sound itself. A thread per player
//! takes its events and copies video frames out of it.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use log::warn;
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use servo_base::generic_channel::{self, GenericCallback};
use servo_media_player::media_source::MediaSource;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData, VideoFrameRenderer};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent, SeekLock, StreamType};
use servo_media_streams::registry::MediaStreamId;
use servo_media_traits::{MediaInstance, MediaInstanceError};
use windows::Win32::Foundation::{E_POINTER, HMODULE, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{BSTR, Error, Interface, Result, implement};

use crate::byte_stream::Bytes;
use crate::media_source::Source;
use crate::{Com, backend_error, ranges};

type PlayerResult<T> = std::result::Result<T, PlayerError>;

/// The largest width or height of a frame. Direct3D and the decoders stop near it too.
const LARGEST_SIDE: u32 = 8192;
/// Frames that may wait to be painted. A page that paints slower drops frames.
const FRAMES_IN_FLIGHT: usize = 6;
const POSITION_INTERVAL: Duration = Duration::from_millis(100);

/// The Direct3D device that decodes and copies video, shared by all players.
#[derive(Clone)]
struct Graphics {
    device: Com<ID3D11Device>,
    context: Com<ID3D11DeviceContext>,
    manager: Com<IMFDXGIDeviceManager>,
}

impl Graphics {
    fn new(driver: D3D_DRIVER_TYPE, flags: D3D11_CREATE_DEVICE_FLAG) -> Result<Self> {
        let (mut device, mut context, mut manager, mut token) = (None, None, None, 0);
        unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let missing = || Error::from(E_POINTER);
            let device = device.ok_or_else(missing)?;
            let manager = manager.ok_or_else(missing)?;
            // The decoder and the players' threads use the device at the same time.
            let _ = device
                .cast::<ID3D10Multithread>()?
                .SetMultithreadProtected(true);
            manager.ResetDevice(&device, token)?;
            Ok(Self {
                device: Com(device),
                context: Com(context.ok_or_else(missing)?),
                manager: Com(manager),
            })
        }
    }

    fn get() -> Result<Self> {
        static GRAPHICS: Mutex<Option<Graphics>> = Mutex::new(None);
        let mut graphics = GRAPHICS.lock().unwrap();
        match &*graphics {
            Some(graphics) if !graphics.is_lost() => Ok(graphics.clone()),
            _ => {
                let new = Self::new(D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
                    .or_else(|_| Self::new(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_FLAG(0)))?;
                Ok(graphics.insert(new).clone())
            },
        }
    }

    fn is_lost(&self) -> bool {
        unsafe { self.device.0.GetDeviceRemovedReason() }.is_err()
    }
}

/// Creates the shared device if there is none yet.
pub(crate) fn warm_up() {
    let _ = Graphics::get();
}

enum Message {
    Event(MF_MEDIA_ENGINE_EVENT),
    /// Something the thread looks at before it waits has changed.
    Wake,
    Stop,
}

#[implement(IMFMediaEngineNotify)]
struct Notify(Sender<Message>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _: usize, _: u32) -> Result<()> {
        let event = MF_MEDIA_ENGINE_EVENT(event as i32);
        if event != MF_MEDIA_ENGINE_EVENT_TIMEUPDATE && event != MF_MEDIA_ENGINE_EVENT_PROGRESS {
            let _ = self.0.send(Message::Event(event));
        }
        Ok(())
    }
}

fn create_engine(
    factory: &IMFMediaEngineClassFactory,
    flags: MF_MEDIA_ENGINE_CREATEFLAGS,
    messages: Sender<Message>,
    set: impl FnOnce(&IMFAttributes) -> Result<()>,
) -> Result<IMFMediaEngine> {
    let notify: IMFMediaEngineNotify = Notify(messages).into();
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 4)?;
        let attributes = attributes.ok_or(Error::from(E_POINTER))?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attributes.SetUINT32(
            &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
            DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
        )?;
        set(&attributes)?;
        factory.CreateInstance(flags.0 as u32, &attributes)
    }
}

/// An engine that only answers which types it can play.
pub(crate) fn canplay_engine(factory: &IMFMediaEngineClassFactory) -> Result<IMFMediaEngine> {
    create_engine(factory, MF_MEDIA_ENGINE_CREATEFLAGS(0), channel().0, |_| {
        Ok(())
    })
}

struct Control {
    play: bool,
    /// Whether the playback rate is zero, which the engine does not know.
    stopped: bool,
    suspended: bool,
    muted: bool,
    context_muted: bool,
}

/// The part of a player that its thread and the backend use too.
pub(crate) struct Shared {
    engine: Com<IMFMediaEngine>,
    control: Mutex<Control>,
    /// Where the running seek goes to.
    seek: Mutex<Option<f64>>,
    visible: AtomicBool,
    /// Whether to look for a frame even when paused.
    wants_frame: AtomicBool,
    rendered: AtomicU32,
    dropped: AtomicU32,
    messages: Sender<Message>,
}

impl Shared {
    fn change(&self, change: impl FnOnce(&mut Control)) -> PlayerResult<()> {
        let mut control = self.control.lock().unwrap();
        change(&mut control);
        let engine = &self.engine.0;
        let result = unsafe {
            engine
                .SetMuted(control.muted || control.context_muted)
                .and_then(
                    |()| match control.play && !control.stopped && !control.suspended {
                        true if engine.IsPaused().as_bool() => engine.Play(),
                        false if !engine.IsPaused().as_bool() => engine.Pause(),
                        _ => Ok(()),
                    },
                )
        };
        let _ = self.messages.send(Message::Wake);
        result.map_err(backend_error)
    }

    pub(crate) fn set_context_muted(&self, muted: bool) {
        let _ = self.change(|control| control.context_muted = muted);
    }

    pub(crate) fn set_suspended(&self, suspended: bool) {
        let _ = self.change(|control| control.suspended = suspended);
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
        self.want_frame();
    }

    fn want_frame(&self) {
        self.wants_frame.store(true, Ordering::Relaxed);
        let _ = self.messages.send(Message::Wake);
    }

    fn duration(&self) -> f64 {
        unsafe { self.engine.0.GetDuration() }
    }
}

struct Frame(Arc<Vec<u8>>);

impl Buffer for Frame {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.0.clone()))
    }
}

impl MallocSizeOf for Frame {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        self.0.capacity()
    }
}

struct Textures {
    width: u32,
    height: u32,
    /// Where the engine draws, and the copy that can be read.
    target: ID3D11Texture2D,
    readable: ID3D11Texture2D,
}

struct Video {
    graphics: Graphics,
    renderer: Arc<Mutex<dyn VideoFrameRenderer>>,
    textures: Option<Textures>,
    in_flight: Vec<Weak<Vec<u8>>>,
}

impl Video {
    fn textures(&mut self, width: u32, height: u32) -> Result<&Textures> {
        if self
            .textures
            .as_ref()
            .is_none_or(|old| (old.width, old.height) != (width, height))
        {
            let create = |usage, bind: D3D11_BIND_FLAG, access: D3D11_CPU_ACCESS_FLAG| {
                let description = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: usage,
                    BindFlags: bind.0 as u32,
                    CPUAccessFlags: access.0 as u32,
                    MiscFlags: 0,
                };
                let mut texture = None;
                unsafe {
                    self.graphics.device.0.CreateTexture2D(
                        &description,
                        None,
                        Some(&mut texture),
                    )?;
                }
                texture.ok_or(Error::from(E_POINTER))
            };
            self.textures = Some(Textures {
                width,
                height,
                target: create(
                    D3D11_USAGE_DEFAULT,
                    D3D11_BIND_RENDER_TARGET,
                    D3D11_CPU_ACCESS_FLAG(0),
                )?,
                readable: create(
                    D3D11_USAGE_STAGING,
                    D3D11_BIND_FLAG(0),
                    D3D11_CPU_ACCESS_READ,
                )?,
            });
        }
        self.textures.as_ref().ok_or(Error::from(E_POINTER))
    }

    /// Copies the engine's current frame out of it.
    fn frame(&mut self, engine: &IMFMediaEngine) -> Result<Option<VideoFrame>> {
        let (width, height) = display_size(engine)?;
        let context = self.graphics.context.clone();
        let textures = self.textures(width, height)?;
        let area = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        let row = width as usize * 4;
        let mut pixels = Vec::with_capacity(row * height as usize);
        unsafe {
            engine.TransferVideoFrame(&textures.target, None, &area, None)?;
            context.0.CopyResource(&textures.readable, &textures.target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .0
                .Map(&textures.readable, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            for line in 0..height as usize {
                // SAFETY: Direct3D maps `height` rows of `RowPitch` bytes, each at least `row`.
                pixels.extend_from_slice(std::slice::from_raw_parts(
                    (mapped.pData as *const u8).add(line * mapped.RowPitch as usize),
                    row,
                ));
            }
            context.0.Unmap(&textures.readable, 0);
        }
        let pixels = Arc::new(pixels);
        self.in_flight.push(Arc::downgrade(&pixels));
        Ok(VideoFrame::new(
            width as i32,
            height as i32,
            Arc::new(Frame(pixels)),
        ))
    }

    fn is_behind(&mut self) -> bool {
        self.in_flight.retain(|frame| frame.strong_count() > 0);
        self.in_flight.len() >= FRAMES_IN_FLIGHT
    }
}

/// The size of the video when its pixels are square.
fn display_size(engine: &IMFMediaEngine) -> Result<(u32, u32)> {
    let (mut width, mut height, mut across, mut down) = (0, 0, 0, 0);
    unsafe {
        engine.GetNativeVideoSize(Some(&mut width), Some(&mut height))?;
        if engine
            .GetVideoAspectRatio(Some(&mut across), Some(&mut down))
            .is_ok() &&
            across > 0 &&
            down > 0
        {
            width = (height as u64 * across as u64 / down as u64).min(u32::MAX as u64) as u32;
        }
    }
    if (1..=LARGEST_SIDE).contains(&width) && (1..=LARGEST_SIDE).contains(&height) {
        Ok((width, height))
    } else {
        Err(MF_E_INVALIDMEDIATYPE.into())
    }
}

/// The size a media source announces, which the engine itself only knows after the first frame.
fn announced_size(engine: &IMFMediaEngine) -> Result<(u32, u32)> {
    let engine: IMFMediaEngineEx = engine.cast()?;
    let size = |index| -> Result<u64> {
        u64::try_from(&unsafe { engine.GetStreamAttribute(index, &MF_MT_FRAME_SIZE)? })
    };
    let size = (0..unsafe { engine.GetNumberOfStreams()? })
        .find_map(|index| size(index).ok())
        .ok_or(Error::from(MF_E_INVALIDMEDIATYPE))?;
    let (width, height) = ((size >> 32) as u32, size as u32);
    if (1..=LARGEST_SIDE).contains(&width) && (1..=LARGEST_SIDE).contains(&height) {
        Ok((width, height))
    } else {
        Err(MF_E_INVALIDMEDIATYPE.into())
    }
}

/// The thread of one player.
struct Worker {
    shared: Arc<Shared>,
    sender: GenericCallback<PlayerEvent>,
    video: Option<Video>,
    has_video: bool,
    media_source: bool,
    /// Whether the engine is out of data.
    waiting: bool,
    /// Whether a seek ended that was not reported yet.
    seeked: bool,
    reported: Option<PlaybackState>,
    last_position: Instant,
    /// Media Foundation's count of dropped frames, which starts again after a seek.
    last_dropped: u32,
}

impl Worker {
    fn send(&self, event: PlayerEvent) {
        let _ = self.sender.send(event);
    }

    fn run(mut self, messages: Receiver<Message>) {
        loop {
            let engine = &self.shared.engine.0;
            let playing = unsafe { !engine.IsPaused().as_bool() && !engine.IsEnded().as_bool() };
            let ticking = self.has_video &&
                self.shared.visible.load(Ordering::Relaxed) &&
                (playing || self.shared.wants_frame.load(Ordering::Relaxed));
            let message = if ticking {
                match messages.try_recv() {
                    Ok(message) => Some(message),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => break,
                }
            } else if playing || self.seeked {
                match messages.recv_timeout(POSITION_INTERVAL) {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match messages.recv() {
                    Ok(message) => Some(message),
                    Err(_) => break,
                }
            };
            match message {
                Some(Message::Stop) => break,
                Some(Message::Event(event)) => {
                    self.handle(event);
                    if self.seeked {
                        self.finish_seek();
                    }
                },
                Some(Message::Wake) => {},
                None => {
                    if self.seeked {
                        self.finish_seek();
                    }
                    if ticking {
                        self.tick();
                    } else if self.has_video {
                        // An engine that is never asked for frames gets stuck for good.
                        self.has_new_frame();
                    }
                    if playing && self.last_position.elapsed() >= POSITION_INTERVAL {
                        self.update_position();
                    }
                    if ticking {
                        // `recv_timeout` can only wait for multiples of 15 ms.
                        thread::sleep(Duration::from_millis(4));
                    }
                },
            }
        }
        let _ = unsafe { self.shared.engine.0.Shutdown() };
    }

    fn has_new_frame(&self) -> bool {
        let engine = &self.shared.engine.0;
        let mut time = 0;
        // The wrapper does not tell "a new frame" (S_OK) from "no new frame" (S_FALSE).
        let result =
            unsafe { (Interface::vtable(engine).OnVideoStreamTick)(engine.as_raw(), &mut time) };
        result == S_OK
    }

    /// Shows the frame that is due, if there is a new one.
    fn tick(&mut self) {
        if !self.has_new_frame() {
            return;
        }
        let engine = &self.shared.engine.0;
        let Some(video) = &mut self.video else {
            return;
        };
        if video.is_behind() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            self.shared.wants_frame.store(true, Ordering::Relaxed);
            return;
        }
        match video.frame(engine) {
            Ok(Some(frame)) => {
                self.shared.wants_frame.store(false, Ordering::Relaxed);
                self.shared.rendered.fetch_add(1, Ordering::Relaxed);
                video.renderer.lock().unwrap().render(frame);
                self.send(PlayerEvent::VideoFrameUpdated);
            },
            Ok(None) => {},
            Err(error) => {
                warn!("Could not copy a video frame: {error}");
                if video.graphics.is_lost() || error.code() == MF_E_INVALIDMEDIATYPE {
                    self.has_video = false;
                    self.send(PlayerEvent::Error(error.to_string()));
                }
            },
        }
    }

    fn update_position(&mut self) {
        self.last_position = Instant::now();
        let engine = &self.shared.engine.0;
        let dropped = engine
            .cast::<IMFMediaEngineEx>()
            .and_then(|engine| unsafe {
                engine.GetStatistics(MF_MEDIA_ENGINE_STATISTIC_FRAMES_DROPPED)
            })
            .ok()
            .and_then(|count| u32::try_from(&count).ok());
        if let Some(dropped) = dropped {
            let new = dropped.checked_sub(self.last_dropped).unwrap_or(dropped);
            // Nobody misses the frames of a hidden video.
            if self.shared.visible.load(Ordering::Relaxed) {
                self.shared.dropped.fetch_add(new, Ordering::Relaxed);
            }
            self.last_dropped = dropped;
        }
        if !self.waiting && unsafe { !engine.IsSeeking().as_bool() } {
            self.send(PlayerEvent::PositionChanged(unsafe {
                engine.GetCurrentTime()
            }));
        }
    }

    fn finish_seek(&mut self) {
        let mut seek = self.shared.seek.lock().unwrap();
        // The event can come a little early, or belong to a seek that a newer one replaced.
        if unsafe { self.shared.engine.0.IsSeeking() }.as_bool() {
            return;
        }
        let position = seek.take();
        drop(seek);
        self.seeked = false;
        if let Some(position) = position {
            self.send(PlayerEvent::SeekDone(position));
            self.report_state(true);
        }
    }

    fn report_state(&mut self, again: bool) {
        let state = if self.waiting {
            PlaybackState::Buffering
        } else if unsafe { self.shared.engine.0.IsPaused() }.as_bool() {
            PlaybackState::Paused
        } else {
            PlaybackState::Playing
        };
        if again || self.reported.as_ref() != Some(&state) {
            self.reported = Some(state.clone());
            self.send(PlayerEvent::StateChanged(state));
        }
    }

    fn metadata(&mut self) {
        let engine = &self.shared.engine.0;
        let duration = self.shared.duration();
        let has_audio = unsafe { engine.HasAudio() }.as_bool();
        self.has_video = self.video.is_some() && unsafe { engine.HasVideo() }.as_bool();
        let (width, height) = if self.has_video {
            let size = match self.media_source {
                true => announced_size(engine).or_else(|_| display_size(engine)),
                false => display_size(engine),
            };
            match size {
                Ok(size) => size,
                Err(error) => {
                    self.has_video = false;
                    return self.send(PlayerEvent::Error(error.to_string()));
                },
            }
        } else {
            (0, 0)
        };
        self.send(PlayerEvent::MetadataUpdated(Metadata {
            duration: Duration::try_from_secs_f64(duration).ok(),
            width,
            height,
            format: String::new(),
            is_seekable: duration.is_finite(),
            video_tracks: vec![String::new(); self.has_video as usize],
            audio_tracks: vec![String::new(); has_audio as usize],
            is_live: !duration.is_finite(),
            title: None,
        }));
    }

    fn handle(&mut self, event: MF_MEDIA_ENGINE_EVENT) {
        match event {
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA => {
                self.metadata();
                self.shared.wants_frame.store(true, Ordering::Relaxed);
            },
            MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE => {
                self.send(PlayerEvent::DurationChanged(
                    Duration::try_from_secs_f64(self.shared.duration()).ok(),
                ));
            },
            MF_MEDIA_ENGINE_EVENT_WAITING | MF_MEDIA_ENGINE_EVENT_BUFFERINGSTARTED => {
                self.waiting = true;
                self.report_state(false);
            },
            MF_MEDIA_ENGINE_EVENT_LOADEDDATA |
            MF_MEDIA_ENGINE_EVENT_CANPLAY |
            MF_MEDIA_ENGINE_EVENT_CANPLAYTHROUGH |
            MF_MEDIA_ENGINE_EVENT_PLAYING |
            MF_MEDIA_ENGINE_EVENT_BUFFERINGENDED => {
                self.waiting = false;
                self.report_state(false);
            },
            MF_MEDIA_ENGINE_EVENT_PAUSE => {
                self.report_state(false);
                self.update_position();
            },
            MF_MEDIA_ENGINE_EVENT_SEEKED => {
                self.shared.wants_frame.store(true, Ordering::Relaxed);
                self.seeked = true;
            },
            MF_MEDIA_ENGINE_EVENT_ENDED => {
                self.send(PlayerEvent::PositionChanged(self.shared.duration()));
                self.send(PlayerEvent::EndOfStream);
            },
            MF_MEDIA_ENGINE_EVENT_ERROR |
            MF_MEDIA_ENGINE_EVENT_RESOURCELOST |
            MF_MEDIA_ENGINE_EVENT_STREAMRENDERINGERROR => {
                let error = unsafe { self.shared.engine.0.GetError() }
                    .map(|error| unsafe { (error.GetErrorCode(), error.GetExtendedErrorCode()) });
                self.send(PlayerEvent::Error(format!(
                    "Media Foundation event {}: {error:?}",
                    event.0
                )));
            },
            _ => {},
        }
    }
}

pub(crate) struct MediaFoundationPlayer {
    id: usize,
    shared: Arc<Shared>,
    sender: GenericCallback<PlayerEvent>,
    /// The file, for everything but media sources.
    bytes: Arc<Bytes>,
    loaded: AtomicBool,
    source: Option<Arc<Source>>,
}

impl MediaFoundationPlayer {
    pub(crate) fn new(
        factory: &IMFMediaEngineClassFactory,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    ) -> Result<Self> {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

        let source = match stream_type {
            StreamType::MediaSource => Some(Arc::new(Source::new(factory, sender.clone())?)),
            _ => None,
        };
        let video = match renderer {
            Some(renderer) => Some(Video {
                graphics: Graphics::get()?,
                renderer,
                textures: None,
                in_flight: vec![],
            }),
            None => None,
        };
        let flags = match video {
            Some(_) => MF_MEDIA_ENGINE_CREATEFLAGS(0),
            None => MF_MEDIA_ENGINE_AUDIOONLY,
        };
        let (messages, receiver) = channel();
        let engine = create_engine(factory, flags, messages.clone(), |attributes| unsafe {
            if let Some(video) = &video {
                attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &video.graphics.manager.0)?;
            }
            if let Some(source) = &source {
                attributes.SetUnknown(&MF_MEDIA_ENGINE_EXTENSION, &source.extension()?)?;
            }
            Ok(())
        })?;
        let shared = Arc::new(Shared {
            engine: Com(engine),
            control: Mutex::new(Control {
                play: false,
                stopped: false,
                suspended: false,
                muted: false,
                context_muted: false,
            }),
            seek: Default::default(),
            visible: AtomicBool::new(true),
            wants_frame: AtomicBool::new(true),
            rendered: Default::default(),
            dropped: Default::default(),
            messages,
        });
        let worker = Worker {
            shared: shared.clone(),
            sender: sender.clone(),
            video,
            has_video: false,
            media_source: source.is_some(),
            waiting: true,
            seeked: false,
            reported: None,
            last_position: Instant::now(),
            last_dropped: 0,
        };
        thread::Builder::new()
            .name("MediaPlayer".into())
            .spawn(move || worker.run(receiver))
            .map_err(|_| Error::from(E_POINTER))?;
        let player = Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            shared,
            sender: sender.clone(),
            bytes: Bytes::new(|bytes| {
                Box::new(move |offset| request(bytes.clone(), sender.clone(), offset))
            }),
            loaded: AtomicBool::new(false),
            source,
        };
        // Without this the engine stops after the metadata until it plays.
        let engine = &player.shared.engine.0;
        unsafe { engine.SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC)? };
        if player.source.is_some() {
            unsafe { engine.SetSource(&BSTR::from("mediasource:"))? };
        } else {
            let _ = player.sender.send(PlayerEvent::NeedData);
        }
        Ok(player)
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Gives the engine its file. What it can do with it depends on the length, which is known
    /// when the first bytes come.
    fn load(&self) -> PlayerResult<()> {
        if self.loaded.swap(true, Ordering::Relaxed) {
            return Ok(());
        }
        self.shared
            .engine
            .0
            .cast::<IMFMediaEngineEx>()
            .and_then(|engine| unsafe {
                engine.SetSourceFromByteStream(&self.bytes.stream(), &BSTR::from("media"))
            })
            .map_err(|error| {
                let _ = self.sender.send(PlayerEvent::Error(error.to_string()));
                backend_error(error)
            })
    }
}

/// Asks the page to download from `offset`. It answers from its own thread, some time later.
fn request(bytes: Weak<Bytes>, sender: GenericCallback<PlayerEvent>, offset: u64) {
    thread::spawn(move || {
        let Some((lock_channel, answer)) = generic_channel::channel() else {
            return;
        };
        let _ = sender.send(PlayerEvent::SeekData(offset, SeekLock { lock_channel }));
        // Without an answer the page is gone, or has already stopped this player.
        let Ok((started, acknowledge)) = answer.recv() else {
            return;
        };
        if let Some(bytes) = bytes.upgrade() {
            bytes.restarted(started.then_some(offset));
        }
        let _ = acknowledge.send(());
        let _ = sender.send(PlayerEvent::NeedData);
    });
}

impl Drop for MediaFoundationPlayer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl MallocSizeOf for MediaFoundationPlayer {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        0
    }
}

impl MediaInstance for MediaFoundationPlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, muted: bool) -> std::result::Result<(), MediaInstanceError> {
        self.shared.set_context_muted(muted);
        Ok(())
    }

    fn suspend(&self) -> std::result::Result<(), MediaInstanceError> {
        self.shared.set_suspended(true);
        Ok(())
    }

    fn resume(&self) -> std::result::Result<(), MediaInstanceError> {
        self.shared.set_suspended(false);
        Ok(())
    }
}

impl Player for MediaFoundationPlayer {
    fn play(&self) -> PlayerResult<()> {
        self.shared.change(|control| control.play = true)
    }

    fn pause(&self) -> PlayerResult<()> {
        self.shared.change(|control| control.play = false)
    }

    fn paused(&self) -> bool {
        !self.shared.control.lock().unwrap().play
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn stop(&self) -> PlayerResult<()> {
        // First, so that a read does not keep the engine from shutting down.
        self.bytes.close();
        let _ = self.shared.messages.send(Message::Stop);
        Ok(())
    }

    fn seek(&self, time: f64) -> PlayerResult<()> {
        let mut seek = self.shared.seek.lock().unwrap();
        unsafe { self.shared.engine.0.SetCurrentTime(time) }.map_err(backend_error)?;
        *seek = Some(time);
        drop(seek);
        self.shared.want_frame();
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        if self.shared.duration() == f64::INFINITY {
            let end = self.buffered().last().map(|range| range.end);
            return end.map(|end| 0. ..end).into_iter().collect();
        }
        ranges(unsafe { self.shared.engine.0.GetSeekable() })
    }

    fn set_mute(&self, muted: bool) -> PlayerResult<()> {
        self.shared.change(|control| control.muted = muted)
    }

    fn muted(&self) -> bool {
        self.shared.control.lock().unwrap().muted
    }

    fn set_volume(&self, volume: f64) -> PlayerResult<()> {
        unsafe { self.shared.engine.0.SetVolume(volume.clamp(0., 1.)) }.map_err(backend_error)
    }

    fn volume(&self) -> f64 {
        unsafe { self.shared.engine.0.GetVolume() }
    }

    fn set_input_size(&self, size: u64) -> PlayerResult<()> {
        self.bytes.set_length(size);
        Ok(())
    }

    fn set_seekable(&self, seekable: bool) -> PlayerResult<()> {
        self.bytes.set_ranges(seekable);
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _: bool) -> PlayerResult<()> {
        Ok(())
    }

    fn set_playback_rate(&self, rate: f64) -> PlayerResult<()> {
        if rate == 0. {
            return self.shared.change(|control| control.stopped = true);
        }
        let engine = &self.shared.engine.0;
        // The engine goes back to its default rate when it loads.
        unsafe {
            engine
                .SetDefaultPlaybackRate(rate)
                .and_then(|()| engine.SetPlaybackRate(rate))
        }
        .map_err(backend_error)?;
        self.shared.change(|control| control.stopped = false)
    }

    fn playback_rate(&self) -> f64 {
        unsafe { self.shared.engine.0.GetPlaybackRate() }
    }

    fn push_data(&self, data: Vec<u8>) -> PlayerResult<()> {
        let room = self.bytes.push(&data);
        self.load()?;
        room.then_some(()).ok_or(PlayerError::EnoughData)
    }

    fn end_of_stream(&self) -> PlayerResult<()> {
        self.bytes.end();
        self.load()
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        ranges(unsafe { self.shared.engine.0.GetBuffered() })
    }

    fn set_stream(&self, _: &MediaStreamId, _: bool) -> PlayerResult<()> {
        Err(PlayerError::SetStreamFailed)
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    // shortcut: only the first track of each kind plays, until a site offers a choice of tracks.
    fn set_audio_track(&self, _: i32, _: bool) -> PlayerResult<()> {
        Ok(())
    }

    fn set_video_track(&self, _: i32, _: bool) -> PlayerResult<()> {
        Ok(())
    }

    fn media_source(&self) -> Option<Arc<dyn MediaSource>> {
        self.source
            .clone()
            .map(|source| source as Arc<dyn MediaSource>)
    }

    fn video_frames(&self) -> (u32, u32) {
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        let rendered = self.shared.rendered.load(Ordering::Relaxed);
        (rendered.saturating_add(dropped), dropped)
    }
}
