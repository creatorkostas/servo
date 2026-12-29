/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;

#[derive(Clone, MallocSizeOf)]
pub enum VideoFrameData {
    Raw(#[conditional_malloc_size_of] Arc<Vec<u8>>),
    /// A legacy DXGI shared handle. The buffer keeps the texture alive.
    #[cfg(windows)]
    Direct3D(usize),
    Texture(u32),
    OESTexture(u32),
}

pub trait Buffer: Send + Sync + MallocSizeOf {
    fn to_vec(&self) -> Option<VideoFrameData>;
    #[cfg(windows)]
    fn readback(&self) -> Option<Vec<u8>> {
        None
    }
}

/// Shared handles only work in the process that installed the ANGLE importer.
#[cfg(windows)]
pub static DIRECT3D_VIDEO: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[derive(Clone, MallocSizeOf)]
pub struct VideoFrame {
    width: i32,
    height: i32,
    data: VideoFrameData,
    #[ignore_malloc_size_of = "Difficult"]
    _buffer: Arc<dyn Buffer>,
}

impl VideoFrame {
    pub fn new(width: i32, height: i32, buffer: Arc<dyn Buffer>) -> Option<Self> {
        let data = buffer.to_vec()?;
        Some(VideoFrame {
            width,
            height,
            data,
            _buffer: buffer,
        })
    }

    pub fn get_width(&self) -> i32 {
        self.width
    }

    pub fn get_height(&self) -> i32 {
        self.height
    }

    pub fn get_data(&self) -> Arc<Vec<u8>> {
        match self.data {
            VideoFrameData::Raw(ref data) => data.clone(),
            #[cfg(windows)]
            VideoFrameData::Direct3D(_) => Arc::new(self._buffer.readback().unwrap_or_else(|| {
                vec![0; self.width as usize * self.height as usize * 4]
            })),
            _ => unreachable!("invalid raw data request for texture frame"),
        }
    }

    #[cfg(windows)]
    pub fn shared_texture(&self) -> Option<usize> {
        match self.data {
            VideoFrameData::Direct3D(handle) => Some(handle),
            _ => None,
        }
    }

    pub fn get_texture_id(&self) -> u32 {
        match self.data {
            VideoFrameData::Texture(data) | VideoFrameData::OESTexture(data) => data,
            _ => unreachable!("invalid texture id request for raw data frame"),
        }
    }

    pub fn is_gl_texture(&self) -> bool {
        matches!(
            self.data,
            VideoFrameData::Texture(_) | VideoFrameData::OESTexture(_)
        )
    }

    pub fn is_external_oes(&self) -> bool {
        matches!(self.data, VideoFrameData::OESTexture(_))
    }
}

pub trait VideoFrameRenderer: Send + MallocSizeOf + 'static {
    fn render(&mut self, frame: VideoFrame);
}
