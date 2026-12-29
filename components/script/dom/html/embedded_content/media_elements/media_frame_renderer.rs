/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex, RwLock, Weak};

use euclid::default::Size2D;
use layout_api::MediaFrame;
use media::{GLPlayerMsg, GLPlayerMsgForward, WindowGLContext};
use paint_api::{CrossProcessPaintApi, ImageUpdate, SerializableImageData};
use pixels::RasterImage;
use servo_base::generic_channel::{GenericCallback, GenericSharedMemory};
use servo_base::id::WebViewId;
use servo_media::player::video::{VideoFrame, VideoFrameRenderer};
use webrender_api::{
    ExternalImageData, ExternalImageId, ExternalImageType, ImageBufferKind, ImageDescriptor,
    ImageDescriptorFlags, ImageFormat, ImageKey,
};

use crate::tasks::task_source::SendableTaskSource;

#[derive(MallocSizeOf, PartialEq)]
enum FrameStatus {
    Locked,
    Unlocked,
}

#[derive(MallocSizeOf)]
pub(crate) struct FrameHolder(FrameStatus, VideoFrame);

impl FrameHolder {
    fn new(frame: VideoFrame) -> FrameHolder {
        FrameHolder(FrameStatus::Unlocked, frame)
    }

    fn lock(&mut self) {
        if self.0 == FrameStatus::Unlocked {
            self.0 = FrameStatus::Locked;
        };
    }

    fn unlock(&mut self) {
        if self.0 == FrameStatus::Locked {
            self.0 = FrameStatus::Unlocked;
        };
    }

    fn set(&mut self, new_frame: VideoFrame) {
        if self.0 == FrameStatus::Unlocked {
            self.1 = new_frame
        };
    }

    fn get(&self) -> (u32, Size2D<i32>, usize) {
        if self.0 == FrameStatus::Locked {
            (
                self.1.get_texture_id(),
                Size2D::new(self.1.get_width(), self.1.get_height()),
                0,
            )
        } else {
            unreachable!();
        }
    }

    pub(crate) fn get_frame(&self) -> VideoFrame {
        self.1.clone()
    }
}

#[derive(MallocSizeOf)]
pub(crate) struct MediaFrameRenderer {
    webview_id: WebViewId,
    player_id: Option<usize>,
    #[conditional_malloc_size_of]
    glplayer_id: Arc<RwLock<Option<u64>>>,
    paint_api: CrossProcessPaintApi,
    player_context: WindowGLContext,
    current_frame: Option<MediaFrame>,
    old_frame: Option<ImageKey>,
    very_old_frame: Option<ImageKey>,
    current_frame_holder: Option<FrameHolder>,
    #[cfg(windows)]
    #[ignore_malloc_size_of = "GPU surfaces are owned by the media backend"]
    video_slots: Vec<(ImageKey, media::d3d::VideoSlot)>,
    /// <https://html.spec.whatwg.org/multipage/#poster-frame>
    poster_frame: Option<MediaFrame>,
    /// The image that layout put on the page last.
    pub(crate) presented: Option<ImageKey>,
}

impl MediaFrameRenderer {
    pub(crate) fn new(
        webview_id: WebViewId,
        paint_api: CrossProcessPaintApi,
        player_context: WindowGLContext,
    ) -> Self {
        Self {
            webview_id,
            player_id: None,
            glplayer_id: Arc::new(RwLock::new(None)),
            paint_api,
            player_context,
            current_frame: None,
            old_frame: None,
            very_old_frame: None,
            current_frame_holder: None,
            #[cfg(windows)]
            video_slots: Vec::new(),
            poster_frame: None,
            presented: None,
        }
    }

    pub(crate) fn current_frame(&self) -> Option<MediaFrame> {
        self.current_frame
    }

    pub(crate) fn poster_frame(&self) -> Option<MediaFrame> {
        self.poster_frame
    }

    pub(crate) fn current_frame_holder(&self) -> Option<&FrameHolder> {
        self.current_frame_holder.as_ref()
    }

    pub(crate) fn setup(
        &mut self,
        player_id: usize,
        task_source: SendableTaskSource,
        weak_video_renderer: Weak<Mutex<MediaFrameRenderer>>,
    ) {
        self.player_id = Some(player_id);
        let glplayer_id = self.glplayer_id.clone();
        let callback = GenericCallback::new(move |message| {
            let message = message.unwrap();
            let weak_video_renderer = weak_video_renderer.clone();

            let glplayer_id = glplayer_id.clone();
            task_source.queue(task!(handle_glplayer_message: move || {
                trace!("GLPlayer message {:?}", message);

                let Some(video_renderer) = weak_video_renderer.upgrade() else {
                    return;
                };

                match message {
                    GLPlayerMsgForward::Lock(sender) => {
                        if let Some(holder) = video_renderer
                            .lock()
                            .unwrap()
                            .current_frame_holder
                            .as_mut() {
                                holder.lock();
                                sender.send(holder.get()).unwrap();
                            };
                    },
                    GLPlayerMsgForward::Unlock() => {
                        if let Some(holder) = video_renderer
                            .lock()
                            .unwrap()
                            .current_frame_holder
                            .as_mut() { holder.unlock() }
                    },
                    GLPlayerMsgForward::PlayerId(id) => {
                        let mut glplayer_id = glplayer_id.write().unwrap();
                        if let Some(already_set_id) = *glplayer_id {
                            error!("Player id already set to {already_set_id} will be replaced with {id}");
                        }
                        *glplayer_id = Some(id);
                    },
                }
            }));
        })
        .expect("Could not create callback");

        if let Some(glplayer_thread_sender) = &self.player_context.glplayer_thread_sender {
            glplayer_thread_sender
                .send(GLPlayerMsg::RegisterPlayer(callback))
                .unwrap();
        }
    }

    pub(crate) fn reset(&mut self) {
        self.player_id = None;

        if let Some(glplayer_id) = self.glplayer_id.write().unwrap().take() {
            self.player_context
                .send(GLPlayerMsg::UnregisterPlayer(glplayer_id));
        }

        self.current_frame_holder = None;
        #[cfg(windows)]
        self.video_slots.clear();

        let mut updates = smallvec::smallvec![];

        if let Some(current_frame) = self.current_frame.take() {
            updates.push(ImageUpdate::DeleteImage(current_frame.image_key));
        }

        if let Some(old_image_key) = self.old_frame.take() {
            updates.push(ImageUpdate::DeleteImage(old_image_key));
            #[cfg(windows)]
            self.video_slots.retain(|(key, _)| *key != old_image_key);
        }

        if let Some(very_old_image_key) = self.very_old_frame.take() {
            updates.push(ImageUpdate::DeleteImage(very_old_image_key));
        }

        if !updates.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), updates);
        }
    }

    pub(crate) fn set_poster_frame(&mut self, image: Option<Arc<RasterImage>>) {
        self.poster_frame = image.and_then(|image| {
            image.id.map(|image_key| MediaFrame {
                image_key,
                width: image.metadata.width as i32,
                height: image.metadata.height as i32,
            })
        });
    }
}

impl Drop for MediaFrameRenderer {
    fn drop(&mut self) {
        self.reset();
    }
}

impl VideoFrameRenderer for MediaFrameRenderer {
    fn render(&mut self, frame: VideoFrame) {
        if self.player_id.is_none() ||
            (frame.is_gl_texture() && self.glplayer_id.read().unwrap().is_none())
        {
            return;
        }

        let width = frame.get_width();
        let height = frame.get_height();
        let reuse = self.current_frame.filter(|current| {
            #[cfg(windows)]
            if self.video_slots.iter().any(|(key, _)| *key == current.image_key) !=
                frame.shared_texture().is_some()
            {
                return false;
            }
            current.width == width && current.height == height
        });
        let key = if let Some(current) = reuse {
            current.image_key
        } else {
            let Some(key) = self.paint_api.generate_image_key_blocking(self.webview_id) else {
                return;
            };
            key
        };
        let mut updates = smallvec::smallvec![];
        if let Some(old) = self.very_old_frame.take() {
            updates.push(ImageUpdate::DeleteImage(old));
        }
        if reuse.is_some() {
            if let Some(old) = self.old_frame.take() {
                updates.push(ImageUpdate::DeleteImage(old));
            }
        } else {
            self.very_old_frame = self.old_frame.take();
            self.old_frame = self.current_frame.map(|current| current.image_key);
            self.current_frame = Some(MediaFrame { image_key: key, width, height });
        }
        #[cfg(windows)]
        self.video_slots.retain(|(id, _)| {
            *id == key || Some(*id) == self.old_frame || Some(*id) == self.very_old_frame
        });

        if reuse.is_none() || !frame.is_gl_texture() {
            let descriptor = ImageDescriptor::new(
                width, height, ImageFormat::BGRA8, ImageDescriptorFlags::empty(),
            );
            let data = self.frame_data(key, &frame);
            updates.push(if reuse.is_some() {
                ImageUpdate::UpdateImage(key, descriptor, data, None)
            } else {
                ImageUpdate::AddImage(key, descriptor, data, false)
            });
        }
        self.current_frame_holder
            .get_or_insert_with(|| FrameHolder::new(frame.clone()))
            .set(frame);
        self.paint_api.update_images(self.webview_id.into(), updates);
    }
}

impl MediaFrameRenderer {
    fn frame_data(&mut self, _key: ImageKey, frame: &VideoFrame) -> SerializableImageData {
        #[cfg(windows)]
        if frame.shared_texture().is_some() {
            let slot = match self.video_slots.iter().find(|(key, _)| *key == _key) {
                Some((_, slot)) => slot,
                None => {
                    self.video_slots.push((_key, media::d3d::VideoSlot::new()));
                    &self.video_slots.last().unwrap().1
                },
            };
            return slot.publish(frame.clone());
        }
        if frame.is_gl_texture() &&
            let Some(id) = *self.glplayer_id.read().unwrap()
        {
            let kind = if frame.is_external_oes() {
                ImageBufferKind::TextureExternal
            } else {
                ImageBufferKind::Texture2D
            };
            return SerializableImageData::External(ExternalImageData {
                id: ExternalImageId(id),
                channel_index: 0,
                image_type: ExternalImageType::TextureHandle(kind),
                normalized_uvs: false,
            });
        }
        SerializableImageData::Raw(GenericSharedMemory::from_arc_vec(frame.get_data()))
    }
}
