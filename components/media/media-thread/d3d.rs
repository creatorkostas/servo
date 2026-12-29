/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Import Media Foundation's shared D3D11 textures on WebRender's ANGLE thread.
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use euclid::default::Size2D;
use gleam::gl;
use paint_api::{
    D3D_VIDEO_ID_BIT, ExternalImageSource, SerializableImageData, WebRenderExternalImageApi,
    WebRenderExternalImageHandlers,
};
use servo_media::player::video::{DIRECT3D_VIDEO, VideoFrame};
use webrender_api::{ExternalImageData, ExternalImageId, ExternalImageType, ImageBufferKind};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Dxgi::IDXGIKeyedMutex;
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows::core::{Interface, PCSTR};

// Each image key owns one slot. A lock pins the exact frame being sampled,
// even if script publishes a new frame or removes the image in the meantime.
static FRAMES: LazyLock<Mutex<HashMap<u64, VideoFrame>>> = LazyLock::new(Default::default);

pub struct VideoSlot(u64);

impl VideoSlot {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed) | D3D_VIDEO_ID_BIT)
    }

    pub fn publish(&self, frame: VideoFrame) -> SerializableImageData {
        // Release the previous D3D reference outside the process-wide lock.
        let previous = FRAMES.lock().unwrap().insert(self.0, frame);
        drop(previous);
        SerializableImageData::External(ExternalImageData {
            id: ExternalImageId(self.0),
            channel_index: 0,
            image_type: ExternalImageType::TextureHandle(ImageBufferKind::Texture2D),
            normalized_uvs: false,
        })
    }
}

impl Drop for VideoSlot {
    fn drop(&mut self) {
        let previous = FRAMES.lock().unwrap().remove(&self.0);
        drop(previous);
    }
}

type Ptr = *mut c_void;
type TexImage = unsafe extern "system" fn(Ptr, Ptr, i32) -> u32;
const EGL_BACK_BUFFER: i32 = 0x3084;
const EGL_NONE: i32 = 0x3038;

struct Egl {
    display: Ptr,
    config: Ptr,
    create: unsafe extern "system" fn(Ptr, u32, Ptr, Ptr, *const i32) -> Ptr,
    query: unsafe extern "system" fn(Ptr, Ptr, i32, *mut Ptr) -> u32,
    bind: TexImage,
    release: TexImage,
    destroy: unsafe extern "system" fn(Ptr, Ptr) -> u32,
}

impl Egl {
    fn current() -> Option<Self> {
        // Use the EGL already loaded by the current GL context. Its lifetime
        // covers the renderer. Other GL implementations keep the raw path.
        unsafe {
            let module = GetModuleHandleA(PCSTR(c"libEGL.dll".as_ptr().cast())).ok()?;
            let get = std::mem::transmute::<_, unsafe extern "system" fn(*const i8) -> Ptr>(
                GetProcAddress(module, PCSTR(c"eglGetProcAddress".as_ptr().cast()))?,
            );
            macro_rules! proc {
                ($name:expr, $ty:ty) => {{
                    let ptr = match GetProcAddress(module, PCSTR($name.as_ptr().cast())) {
                        Some(p) => p as Ptr,
                        None => get($name.as_ptr()),
                    };
                    if ptr.is_null() {
                        return None;
                    }
                    std::mem::transmute::<Ptr, $ty>(ptr)
                }};
            }
            let display = proc!(c"eglGetCurrentDisplay", unsafe extern "system" fn() -> Ptr)();
            if display.is_null() {
                return None;
            }
            let choose = proc!(
                c"eglChooseConfig",
                unsafe extern "system" fn(Ptr, *const i32, *mut Ptr, i32, *mut i32) -> u32
            );
            // Pbuffer, bindable RGBA8, ES2 or later.
            let attrs = [
                0x3033, 1, 0x303A, 1, 0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3021, 8, 0x3040, 4,
                EGL_NONE,
            ];
            let mut config = std::ptr::null_mut();
            let mut count = 0;
            if choose(display, attrs.as_ptr(), &mut config, 1, &mut count) == 0 || count == 0 {
                return None;
            }
            Some(Self {
                display,
                config,
                create: proc!(
                    c"eglCreatePbufferFromClientBuffer",
                    unsafe extern "system" fn(Ptr, u32, Ptr, Ptr, *const i32) -> Ptr
                ),
                query: proc!(
                    c"eglQuerySurfacePointerANGLE",
                    unsafe extern "system" fn(Ptr, Ptr, i32, *mut Ptr) -> u32
                ),
                bind: proc!(c"eglBindTexImage", TexImage),
                release: proc!(c"eglReleaseTexImage", TexImage),
                destroy: proc!(
                    c"eglDestroySurface",
                    unsafe extern "system" fn(Ptr, Ptr) -> u32
                ),
            })
        }
    }

    fn import(&self, frame: &VideoFrame) -> Option<(Ptr, IDXGIKeyedMutex)> {
        let handle = frame.shared_texture()? as Ptr;
        // EGL_WIDTH, HEIGHT, TEXTURE_FORMAT RGBA, TEXTURE_TARGET 2D
        let attrs = [
            0x3057,
            frame.get_width(),
            0x3056,
            frame.get_height(),
            0x3080,
            0x305E,
            0x3081,
            0x305F,
            EGL_NONE,
        ];
        unsafe {
            // EGL_D3D_TEXTURE_2D_SHARE_HANDLE_ANGLE
            let surface = (self.create)(self.display, 0x3200, handle, self.config, attrs.as_ptr());
            if surface.is_null() {
                return None;
            }
            let mut ptr = std::ptr::null_mut();
            // EGL_DXGI_KEYED_MUTEX_ANGLE returns a borrowed COM interface.
            if (self.query)(self.display, surface, 0x33A2, &mut ptr) != 0
                && let Some(mutex) = IDXGIKeyedMutex::from_raw_borrowed(&ptr)
                && (Interface::vtable(mutex).AcquireSync)(mutex.as_raw(), 0, 16) == S_OK
            {
                if (self.bind)(self.display, surface, EGL_BACK_BUFFER) != 0 {
                    return Some((surface, mutex.clone()));
                }
                let _ = mutex.ReleaseSync(0);
            }
            (self.destroy)(self.display, surface);
            None
        }
    }
}

struct Locked {
    frame: VideoFrame,
    imported: Option<(Ptr, IDXGIKeyedMutex)>,
    texture: u32,
    users: usize,
}

struct Images {
    egl: Egl,
    gl: Rc<dyn gl::Gl>,
    locked: HashMap<u64, Locked>,
    // One unbound texture name per renderer, with no video storage attached.
    spare: Option<u32>,
}

impl WebRenderExternalImageApi for Images {
    fn lock(&mut self, id: u64) -> (ExternalImageSource<'_>, Size2D<i32>) {
        let image = match self.locked.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let frame = FRAMES.lock().unwrap().get(&id).cloned();
                let Some(frame) = frame else {
                    return (ExternalImageSource::Invalid, Size2D::zero());
                };
                let gl = &self.gl;
                let spare = self.spare.take();
                let texture = spare.unwrap_or_else(|| gl.gen_textures(1)[0]);
                let mut old = [0];
                unsafe { gl.get_integer_v(gl::TEXTURE_BINDING_2D, &mut old) };
                gl.bind_texture(gl::TEXTURE_2D, texture);
                if spare.is_none() {
                    for param in [gl::TEXTURE_MIN_FILTER, gl::TEXTURE_MAG_FILTER] {
                        gl.tex_parameter_i(gl::TEXTURE_2D, param, gl::LINEAR as i32);
                    }
                    for param in [gl::TEXTURE_WRAP_S, gl::TEXTURE_WRAP_T] {
                        gl.tex_parameter_i(gl::TEXTURE_2D, param, gl::CLAMP_TO_EDGE as i32);
                    }
                }
                let imported = self.egl.import(&frame);
                if imported.is_none() {
                    DIRECT3D_VIDEO.store(false, Ordering::Release);
                    // Finish the in-flight frame on adapter or driver mismatch.
                    let mut buffer = [0];
                    let mut stride = [0];
                    unsafe {
                        gl.get_integer_v(gl::PIXEL_UNPACK_BUFFER_BINDING, &mut buffer);
                        gl.get_integer_v(gl::UNPACK_ROW_LENGTH, &mut stride);
                    }
                    gl.bind_buffer(gl::PIXEL_UNPACK_BUFFER, 0);
                    gl.pixel_store_i(gl::UNPACK_ROW_LENGTH, 0);
                    gl.tex_image_2d(
                        gl::TEXTURE_2D,
                        0,
                        0x80e1,
                        frame.get_width(),
                        frame.get_height(),
                        0,
                        0x80e1,
                        gl::UNSIGNED_BYTE,
                        Some(&frame.get_data()),
                    );
                    gl.pixel_store_i(gl::UNPACK_ROW_LENGTH, stride[0]);
                    gl.bind_buffer(gl::PIXEL_UNPACK_BUFFER, buffer[0] as u32);
                }
                gl.bind_texture(gl::TEXTURE_2D, old[0] as u32);
                entry.insert(Locked {
                    frame,
                    imported,
                    texture,
                    users: 0,
                })
            },
        };
        image.users += 1;
        (
            ExternalImageSource::NativeTexture(image.texture),
            Size2D::new(image.frame.get_width(), image.frame.get_height()),
        )
    }

    fn unlock(&mut self, id: u64) {
        let Some(image) = self.locked.get_mut(&id) else {
            return;
        };
        image.users -= 1;
        if image.users != 0 {
            return;
        }
        let image = self.locked.remove(&id).unwrap();
        if let Some((surface, mutex)) = image.imported {
            unsafe {
                let released = (self.egl.release)(self.egl.display, surface, EGL_BACK_BUFFER);
                self.gl.flush();
                let _ = mutex.ReleaseSync(0);
                (self.egl.destroy)(self.egl.display, surface);
                if released != 0 && self.spare.is_none() {
                    self.spare = Some(image.texture);
                    return;
                }
            }
        }
        self.gl.delete_textures(&[image.texture]);
    }
}

impl Drop for Images {
    fn drop(&mut self) {
        if let Some(texture) = self.spare.take() {
            self.gl.delete_textures(&[texture]);
        }
    }
}

pub fn install(handlers: &mut WebRenderExternalImageHandlers, gl: Rc<dyn gl::Gl>) {
    if std::env::var_os("SEARCHIT_DISABLE_D3D_VIDEO").is_none()
        && let Some(egl) = Egl::current()
    {
        handlers.d3d_video = Some(Box::new(Images {
            egl,
            gl,
            locked: HashMap::new(),
            spare: None,
        }));
        DIRECT3D_VIDEO.store(true, Ordering::Release);
    }
}
