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
use servo_base::id::WebViewId;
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
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{BSTR, Error, Interface, Result, implement};

use crate::byte_stream::Bytes;
use crate::media_source::Source;
use crate::{Com, backend_error, ranges};

type PlayerResult<T> = std::result::Result<T, PlayerError>;

type Tabs = std::collections::HashMap<WebViewId, Weak<TabMedia>>;
static TABS: std::sync::LazyLock<Mutex<Tabs>> = std::sync::LazyLock::new(Default::default);

/// One handle per embedder tab. No player or page is kept alive by the controls.
pub struct TabMedia {
    players: Mutex<Vec<Weak<Shared>>>,
    muted: AtomicBool,
    speed: Mutex<Option<f64>>,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl TabMedia {
    pub fn new(id: WebViewId, changed: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        let tab = Arc::new(Self {
            players: Default::default(),
            muted: Default::default(),
            speed: Default::default(),
            changed: Box::new(changed),
        });
        let mut tabs = TABS.lock().unwrap();
        tabs.retain(|_, t| t.strong_count() > 0);
        tabs.insert(id, Arc::downgrade(&tab));
        tab
    }

    pub fn mute(&self, on: bool) {
        self.muted.store(on, Ordering::Relaxed);
        for player in self
            .players
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
        {
            let _ = player.change(|c| c.tab_muted = on);
        }
    }

    pub fn audible(&self) -> bool {
        self.players
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|p| {
                let engine = &p.engine.0;
                unsafe {
                    engine.HasAudio().as_bool()
                        && !engine.IsPaused().as_bool()
                        && !engine.IsEnded().as_bool()
                        && !engine.GetMuted().as_bool()
                        && engine.GetVolume() > 0.
                }
            })
    }

    /// Also reach media in subframes that the top-level script cannot access.
    pub fn speed(&self, rate: Option<f64>) -> usize {
        *self.speed.lock().unwrap() = rate.filter(|r| *r != 1.);
        let Some(rate) = rate else { return 0 };
        self.players
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|p| !p.control.lock().unwrap().suspended && p.set_rate(rate).is_ok())
            .count()
    }

    pub fn picture(
        &self,
        automatic: bool,
        redraw: impl Fn() + Send + Sync + 'static,
    ) -> Option<Arc<Picture>> {
        let player = self
            .players
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|p| !p.control.lock().unwrap().suspended)
            .filter(|p| unsafe { p.engine.0.HasVideo().as_bool() })
            .filter(|p| !automatic || unsafe { !p.engine.0.GetMuted().as_bool() })
            .max_by_key(|p| unsafe {
                !p.engine.0.IsPaused().as_bool() && !p.engine.0.IsEnded().as_bool()
            })?;
        if automatic
            && unsafe {
                player.engine.0.IsPaused().as_bool() || player.engine.0.IsEnded().as_bool()
            }
        {
            return None;
        }
        let picture = Arc::new(Picture {
            player: Arc::downgrade(&player),
            frame: Default::default(),
            redraw: Box::new(redraw),
        });
        *player.picture.lock().unwrap() = Some(Arc::downgrade(&picture));
        player.want_frame();
        Some(picture)
    }
}

/// The newest frame replaces an unpainted one. Never queue decoded frames.
pub struct Picture {
    player: Weak<Shared>,
    frame: Mutex<Option<VideoFrame>>,
    redraw: Box<dyn Fn() + Send + Sync>,
}

impl Picture {
    pub fn frame(&self) -> Option<VideoFrame> {
        self.frame.lock().unwrap().clone()
    }

    pub fn active(&self) -> bool {
        self.player
            .upgrade()
            .is_some_and(|p| !p.control.lock().unwrap().suspended)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.notify_tab();
    }
}

/// The largest width or height of a frame. Direct3D and the decoders stop near it too.
const LARGEST_SIDE: u32 = 8192;
/// Frames that may wait to be painted. A page that paints slower drops frames.
const FRAMES_IN_FLIGHT: usize = 4;
const POSITION_INTERVAL: Duration = Duration::from_millis(100);

fn video_trace(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if let Some(path) = std::env::var_os("SEARCHIT_VIDEO_TRACE")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{message}");
    }
}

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
    tab_muted: bool,
}

/// The part of a player that its thread and the backend use too.
pub(crate) struct Shared {
    tab: std::sync::OnceLock<Weak<TabMedia>>,
    picture: Mutex<Option<Weak<Picture>>>,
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
    fn set_rate(&self, rate: f64) -> PlayerResult<()> {
        let engine = &self.engine.0;
        // The engine goes back to its default rate when it loads.
        unsafe {
            engine
                .SetDefaultPlaybackRate(rate)
                .and_then(|()| engine.SetPlaybackRate(rate))
        }
        .map_err(backend_error)
    }

    fn change(&self, change: impl FnOnce(&mut Control)) -> PlayerResult<()> {
        let mut control = self.control.lock().unwrap();
        change(&mut control);
        let engine = &self.engine.0;
        let result = unsafe {
            engine
                .SetMuted(control.muted || control.context_muted || control.tab_muted)
                .and_then(
                    |()| match control.play && !control.stopped && !control.suspended {
                        true if engine.IsPaused().as_bool() => engine.Play(),
                        false if !engine.IsPaused().as_bool() => engine.Pause(),
                        _ => Ok(()),
                    },
                )
        };
        drop(control);
        self.notify_tab();
        let _ = self.messages.send(Message::Wake);
        result.map_err(backend_error)
    }

    fn notify_tab(&self) {
        if let Some(tab) = self.tab.get().and_then(Weak::upgrade) {
            (tab.changed)();
        }
    }

    pub(crate) fn set_context_muted(&self, muted: bool) {
        let _ = self.change(|control| control.context_muted = muted);
    }

    pub(crate) fn set_suspended(&self, suspended: bool) {
        let _ = self.change(|control| control.suspended = suspended);
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        if self.visible.swap(visible, Ordering::Relaxed) != visible {
            self.want_frame();
        }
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

/// The legacy shared handle is borrowed from the texture, not a closable NT handle.
/// A frame is never recycled while the compositor or canvas holds a reference.
struct SharedFrame {
    graphics: Graphics,
    texture: Com<ID3D11Texture2D>,
    mutex: Com<IDXGIKeyedMutex>,
    handle: usize,
    width: u32,
    height: u32,
}

impl MallocSizeOf for SharedFrame {
    fn size_of(&self, _: &mut MallocSizeOfOps) -> usize {
        0
    }
}

impl SharedFrame {
    fn new(graphics: &Graphics, width: u32, height: u32) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        unsafe {
            graphics
                .device
                .0
                .CreateTexture2D(&desc, None, Some(&mut texture))?
        };
        let texture = texture.ok_or(Error::from(E_POINTER))?;
        let handle = unsafe { texture.cast::<IDXGIResource>()?.GetSharedHandle()? };
        Ok(Self {
            graphics: graphics.clone(),
            mutex: Com(texture.cast()?),
            texture: Com(texture),
            handle: handle.0 as usize,
            width,
            height,
        })
    }

    fn with_lock<T>(&self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        let mutex = &self.mutex.0;
        // WAIT_TIMEOUT and WAIT_ABANDONED are positive HRESULTs, not success.
        let status = unsafe { (Interface::vtable(mutex).AcquireSync)(mutex.as_raw(), 0, 40) };
        if status != S_OK {
            return Err(Error::from(MF_E_NOT_AVAILABLE));
        }
        let result = action();
        unsafe { mutex.ReleaseSync(0)? };
        result
    }

    fn download(&self) -> Result<Vec<u8>> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut staging = None;
        let context = &self.graphics.context.0;
        unsafe {
            self.texture.0.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            self.graphics
                .device
                .0
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
        }
        let staging = staging.ok_or(Error::from(E_POINTER))?;
        self.with_lock(|| {
            unsafe { context.CopyResource(&staging, &self.texture.0) };
            Ok(())
        })?;
        let mut pixels = Vec::with_capacity(self.width as usize * self.height as usize * 4);
        copy_pixels(context, &staging, self.width, self.height, &mut pixels)?;
        Ok(pixels)
    }
}

impl Buffer for SharedFrame {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Direct3D(self.handle))
    }
    fn readback(&self) -> Option<Vec<u8>> {
        self.download().ok()
    }
}

fn copy_pixels(
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
    pixels: &mut Vec<u8>,
) -> Result<()> {
    let row = width as usize * 4;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context.Map(texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let packed = mapped.RowPitch as usize == row;
        for line in 0..if packed { 1 } else { height as usize } {
            // SAFETY: Direct3D maps height rows, each at least row bytes wide.
            pixels.extend_from_slice(std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(line * mapped.RowPitch as usize),
                if packed { row * height as usize } else { row },
            ));
        }
        context.Unmap(texture, 0);
    }
    Ok(())
}

struct Textures {
    width: u32,
    height: u32,
    /// Where the engine draws, and the copy that can be read.
    target: ID3D11Texture2D,
    readable: ID3D11Texture2D,
}

struct Video {
    surfaces: Vec<Arc<SharedFrame>>,
    sharing_failed: bool,
    graphics: Graphics,
    renderer: Arc<Mutex<dyn VideoFrameRenderer>>,
    textures: Option<Textures>,
    in_flight: Vec<Arc<Vec<u8>>>,
    frames_with_spare: u8,
}

impl Video {
    // The compositor owns its own reference to the current frame. Dropping
    // unused pool entries leaves that frame available for painting and seeks.
    fn trim_buffers(&mut self) {
        self.surfaces.clear();
        self.textures = None;
        self.frames_with_spare = 0;
        self.in_flight
            .retain(|pixels| Arc::strong_count(pixels) > 1);
    }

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
        if !self.sharing_failed && servo_media_player::video::DIRECT3D_VIDEO.load(Ordering::Acquire)
        {
            match self.gpu_frame(engine, width, height) {
                Ok(frame) => return Ok(frame),
                Err(error) => {
                    warn!("Shared video surface unavailable: {error}");
                    video_trace(format_args!("shared surface failed {error}"));
                    self.sharing_failed = true;
                },
            }
        }
        if !self.surfaces.is_empty() || self.textures.is_none() {
            video_trace(format_args!("CPU frame copy"));
        }
        self.surfaces.clear();
        let context = self.graphics.context.clone();
        // Recycle only pixels that the renderer and compositor have both released.
        let row = width as usize * 4;
        let size = row * height as usize;
        // A resolution change can otherwise leave free, oversized frames in
        // the pool for the remainder of an adaptive stream.
        self.in_flight
            .retain(|p| p.capacity() == size || Arc::strong_count(p) > 1);
        let mut pixels = self
            .in_flight
            .iter()
            .position(|p| Arc::strong_count(p) == 1)
            .and_then(|i| Arc::try_unwrap(self.in_flight.swap_remove(i)).ok())
            .unwrap_or_else(|| Vec::with_capacity(size));
        // A transient backlog can grow the pool by several full-resolution
        // frames. Only retire an extra buffer after two seconds at 60 fps
        // without needing it. Keep recycling the one selected for this frame.
        if let Some(spare) = self
            .in_flight
            .iter()
            .position(|p| Arc::strong_count(p) == 1)
        {
            self.frames_with_spare += 1;
            if self.frames_with_spare >= 120 {
                self.in_flight.swap_remove(spare);
                self.frames_with_spare = 0;
            }
        } else {
            self.frames_with_spare = 0;
        }
        pixels.clear();
        let textures = self.textures(width, height)?;
        let area = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        unsafe {
            engine.TransferVideoFrame(&textures.target, None, &area, None)?;
            context.0.CopyResource(&textures.readable, &textures.target);
        }
        copy_pixels(&context.0, &textures.readable, width, height, &mut pixels)?;
        let pixels = Arc::new(pixels);
        self.in_flight.push(pixels.clone());
        Ok(VideoFrame::new(
            width as i32,
            height as i32,
            Arc::new(Frame(pixels)),
        ))
    }

    fn gpu_frame(
        &mut self,
        engine: &IMFMediaEngine,
        width: u32,
        height: u32,
    ) -> Result<Option<VideoFrame>> {
        self.surfaces
            .retain(|f| f.width == width && f.height == height);
        let surface = match self.surfaces.iter().find(|f| Arc::strong_count(f) == 1) {
            Some(surface) => surface.clone(),
            None if self.surfaces.len() >= FRAMES_IN_FLIGHT => return Ok(None),
            None => {
                let surface = Arc::new(SharedFrame::new(&self.graphics, width, height)?);
                video_trace(format_args!("D3D11 surface {width}x{height}"));
                self.surfaces.push(surface.clone());
                surface
            },
        };
        let area = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        surface.with_lock(|| unsafe {
            engine.TransferVideoFrame(&surface.texture.0, None, &area, None)
        })?;
        Ok(VideoFrame::new(width as i32, height as i32, surface))
    }

    fn is_behind(&self) -> bool {
        self.in_flight.len() >= FRAMES_IN_FLIGHT
            && self
                .in_flight
                .iter()
                .all(|frame| Arc::strong_count(frame) > 1)
    }
}

/// The size of the video when its pixels are square.
fn display_size(engine: &IMFMediaEngine) -> Result<(u32, u32)> {
    let (mut width, mut height, mut across, mut down) = (0, 0, 0, 0);
    unsafe {
        engine.GetNativeVideoSize(Some(&mut width), Some(&mut height))?;
        if engine
            .GetVideoAspectRatio(Some(&mut across), Some(&mut down))
            .is_ok()
            && across > 0
            && down > 0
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
    /// Only reselect the track that we disabled. The page may have other tracks.
    hidden_track: Option<u32>,
}

impl Worker {
    fn send(&self, event: PlayerEvent) {
        let _ = self.sender.send(event);
    }

    fn select_video(&self, index: u32, enabled: bool) -> Result<()> {
        let engine: IMFMediaEngineEx = self.shared.engine.0.cast()?;
        unsafe {
            engine.SetStreamSelection(index, enabled)?;
            if let Err(error) = engine.ApplyStreamSelections() {
                let _ = engine.SetStreamSelection(index, !enabled);
                return Err(error);
            }
        }
        Ok(())
    }

    fn audio_only(&self) -> Result<u32> {
        use windows::Win32::System::Com::StructuredStorage::PropVariantToGUID;
        let engine: IMFMediaEngineEx = self.shared.engine.0.cast()?;
        let mut video = None;
        unsafe {
            if !engine.HasAudio().as_bool() {
                return Err(MF_E_NOT_AVAILABLE.into());
            }
            for index in 0..engine.GetNumberOfStreams()? {
                if !engine.GetStreamSelection(index)?.as_bool() {
                    continue;
                }
                let kind = engine
                    .GetStreamAttribute(index, &MF_MT_MAJOR_TYPE)
                    .and_then(|v| PropVariantToGUID(&v));
                if kind.is_ok_and(|k| k == MFMediaType_Video)
                    || engine.GetStreamAttribute(index, &MF_MT_FRAME_SIZE).is_ok()
                {
                    video = Some(index);
                    break;
                }
            }
        }
        let index = video.ok_or(Error::from(MF_E_INVALIDMEDIATYPE))?;
        self.select_video(index, false)?;
        Ok(index)
    }

    fn run(mut self, messages: Receiver<Message>) {
        let mut hidden_since = None;
        let mut tried = false;
        let mut last_attempt = None::<Instant>;
        let mut last_wake = Instant::now();
        loop {
            let engine = &self.shared.engine.0;
            let playing = unsafe { !engine.IsPaused().as_bool() && !engine.IsEnded().as_bool() };
            let visible = self.shared.visible.load(Ordering::Relaxed)
                || self
                    .shared
                    .picture
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|p| p.strong_count() > 0);
            if visible {
                hidden_since = None;
                tried = false;
                if let Some(index) = self.hidden_track
                    && last_attempt.is_none_or(|t| t.elapsed() >= POSITION_INTERVAL)
                {
                    last_attempt = Some(Instant::now());
                    let result = self.select_video(index, true);
                    video_trace(format_args!("restore video {result:?}"));
                    if result.is_ok() {
                        self.hidden_track = None;
                        last_wake = Instant::now();
                        self.shared.wants_frame.store(true, Ordering::Relaxed);
                    }
                }
            // Windows can crash when reselecting a track in a byte-stream MP4.
            // Only MSE supports this optimization here. For file playback we
            // keep draining ticks without transferring or drawing any frames.
            } else if self.media_source
                && playing
                && self.has_video
                && !tried
                && hidden_since.get_or_insert_with(Instant::now).elapsed()
                    >= Duration::from_millis(350)
                && !self.waiting
                && !unsafe { engine.IsSeeking().as_bool() }
            {
                tried = true;
                last_attempt = None;
                if self.hidden_track.is_none() {
                    let result = self.audio_only();
                    video_trace(format_args!("audio only {result:?}"));
                    self.hidden_track = result.ok();
                }
            }
            // A paused seek can take a while to deliver its first picture.
            // Fall back to the position timer instead of polling at 250 Hz.
            let needs_frame = self.has_video
                && visible
                && self.hidden_track.is_none()
                && (playing || self.shared.wants_frame.load(Ordering::Relaxed));
            let ticking =
                needs_frame && (playing || last_wake.elapsed() < Duration::from_millis(500));
            let message = if ticking {
                match messages.try_recv() {
                    Ok(message) => Some(message),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => break,
                }
            } else if playing
                || self.seeked
                || needs_frame
                || (visible && self.hidden_track.is_some())
            {
                let interval = if !visible && self.hidden_track.is_some() {
                    Duration::from_millis(250)
                } else {
                    POSITION_INTERVAL
                };
                match messages.recv_timeout(interval) {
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
                    last_wake = Instant::now();
                    self.handle(event);
                    if self.seeked {
                        self.finish_seek();
                    }
                },
                Some(Message::Wake) => {
                    last_wake = Instant::now();
                    if !self.shared.visible.load(Ordering::Relaxed)
                        && let Some(video) = &mut self.video
                    {
                        video.trim_buffers();
                    }
                },
                None => {
                    if self.seeked {
                        self.finish_seek();
                    }
                    if needs_frame {
                        self.tick();
                    } else if self.has_video && self.hidden_track.is_none() {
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
        // A paused player has no next tick. The first handoff still needs
        // the frame Media Foundation is holding at the current position.
        if !self.has_new_frame()
            && !(self.shared.wants_frame.load(Ordering::Relaxed)
                && self
                    .shared
                    .picture
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .is_some_and(|p| p.frame.lock().unwrap().is_none()))
        {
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
                if let Some(picture) = self
                    .shared
                    .picture
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade)
                {
                    *picture.frame.lock().unwrap() = Some(frame.clone());
                    (picture.redraw)();
                }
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
        if matches!(
            event,
            MF_MEDIA_ENGINE_EVENT_PLAYING
                | MF_MEDIA_ENGINE_EVENT_PAUSE
                | MF_MEDIA_ENGINE_EVENT_ENDED
                | MF_MEDIA_ENGINE_EVENT_VOLUMECHANGE
                | MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA
                | MF_MEDIA_ENGINE_EVENT_ERROR
        ) {
            self.shared.notify_tab();
        }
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
            MF_MEDIA_ENGINE_EVENT_LOADEDDATA
            | MF_MEDIA_ENGINE_EVENT_CANPLAY
            | MF_MEDIA_ENGINE_EVENT_CANPLAYTHROUGH
            | MF_MEDIA_ENGINE_EVENT_PLAYING
            | MF_MEDIA_ENGINE_EVENT_BUFFERINGENDED => {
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
                if let Some(video) = &mut self.video {
                    video.trim_buffers();
                    video.textures = None;
                }
                self.send(PlayerEvent::PositionChanged(self.shared.duration()));
                self.send(PlayerEvent::EndOfStream);
            },
            MF_MEDIA_ENGINE_EVENT_ERROR
            | MF_MEDIA_ENGINE_EVENT_RESOURCELOST
            | MF_MEDIA_ENGINE_EVENT_STREAMRENDERINGERROR => {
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
                surfaces: vec![],
                sharing_failed: false,
                graphics: Graphics::get()?,
                renderer,
                textures: None,
                in_flight: vec![],
                frames_with_spare: 0,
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
            tab: Default::default(),
            picture: Default::default(),
            engine: Com(engine),
            control: Mutex::new(Control {
                play: false,
                stopped: false,
                suspended: false,
                muted: false,
                context_muted: false,
                tab_muted: false,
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
            hidden_track: None,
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
    fn set_webview_id(&self, id: WebViewId) {
        let Some(tab) = TABS.lock().unwrap().get(&id).and_then(Weak::upgrade) else {
            return;
        };
        let _ = self.shared.tab.set(Arc::downgrade(&tab));
        let mut players = tab.players.lock().unwrap();
        players.retain(|p| p.strong_count() > 0);
        players.push(Arc::downgrade(&self.shared));
        let _ = self
            .shared
            .change(|c| c.tab_muted = tab.muted.load(Ordering::Relaxed));
    }

    fn play(&self) -> PlayerResult<()> {
        if let Some(tab) = self.shared.tab.get().and_then(Weak::upgrade)
            && let Some(rate) = *tab.speed.lock().unwrap()
        {
            let _ = self.shared.set_rate(rate);
        }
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
        self.shared.set_rate(rate)?;
        self.shared.change(|control| control.stopped = false)
    }

    fn playback_rate(&self) -> f64 {
        unsafe { self.shared.engine.0.GetPlaybackRate() }
    }

    fn push_data(&self, data: Vec<u8>) -> PlayerResult<()> {
        let room = self.bytes.push(data);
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
