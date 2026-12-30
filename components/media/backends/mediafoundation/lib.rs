/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Plays audio and video with Media Foundation, which is part of Windows.
//!
//! Everything else a backend offers (streams, WebRTC, Web Audio) is the dummy backend's.

#![cfg(windows)]

mod byte_stream;
mod media_source;
mod player;
pub use player::{Picture, TabMedia};

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use log::warn;
use player::{MediaFoundationPlayer, Shared, canplay_engine};
use servo_base::generic_channel::GenericCallback;
use servo_media::{Backend, BackendInit, SupportsMediaType};
use servo_media_audio::context::{AudioContext, AudioContextOptions};
use servo_media_audio::sink::AudioSinkError;
use servo_media_dummy::{DummyBackend, DummyPlayer};
use servo_media_player::audio::AudioRenderer;
use servo_media_player::context::PlayerGLContext;
use servo_media_player::video::VideoFrameRenderer;
use servo_media_player::{Player, PlayerError, PlayerEvent, StreamType};
use servo_media_streams::capture::MediaTrackConstraintSet;
use servo_media_streams::device_monitor::MediaDeviceMonitor;
use servo_media_streams::registry::MediaStreamId;
use servo_media_streams::{MediaOutput, MediaSocket, MediaStreamType};
use servo_media_traits::ClientContextId;
use servo_media_webrtc::{WebRtcController, WebRtcSignaller};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};
use windows::core::{BSTR, Error, Result};

/// A COM object used from more than one thread.
#[derive(Clone)]
struct Com<T>(T);

// SAFETY: every thread that touches one is in the multithreaded apartment that `init` keeps
// alive, and Media Foundation's and Direct3D's objects are free-threaded.
unsafe impl<T> Send for Com<T> {}
unsafe impl<T> Sync for Com<T> {}

fn backend_error(error: Error) -> PlayerError {
    PlayerError::Backend(error.to_string())
}

/// Timestamps are rounded, so pieces that belong together can be this many seconds apart.
const JOINED: f64 = 0.1;

fn ranges(ranges: Result<IMFMediaTimeRange>) -> Vec<Range<f64>> {
    let mut joined: Vec<Range<f64>> = vec![];
    let Ok(ranges) = ranges else {
        return joined;
    };
    for index in 0..unsafe { ranges.GetLength() } {
        let (Ok(start), Ok(end)) = (unsafe { ranges.GetStart(index) }, unsafe {
            ranges.GetEnd(index)
        }) else {
            continue;
        };
        match joined.last_mut() {
            Some(last) if start - last.end <= JOINED => last.end = end,
            _ => joined.push(start..end),
        }
    }
    joined
}

/// Whether an engine and a media source agree on this type.
fn answers_alike(media_type: &str) -> bool {
    let media_type = media_type.trim_start().to_ascii_lowercase();
    let is = |container: &str| {
        media_type
            .strip_prefix(container)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([';', ' ']))
    };
    is("video/webm") ||
        is("audio/webm") ||
        ((is("video/mp4") || is("audio/mp4")) &&
            media_type.contains("codecs") &&
            !media_type.contains("mp4v"))
}

#[test]
fn both_checkers_agree() {
    let backend = MediaFoundationBackend::init();
    for media_type in [
        "video/webm",
        "video/webm; codecs=\"vp9\"",
        "video/webm; codecs=\"vp09.02.51.10.01.09.16.09.00\"",
        "video/webm; codecs=\"vp9,opus\"",
        "video/webm; codecs=\"avc1.42E01E\"",
        "audio/webm; codecs=\"opus\"",
        "video/mp4; codecs=\"avc1.4d401f,mp4a.40.2\"",
        "video/mp4; codecs=\"av01.0.05M.08\"",
        "video/mp4; codecs=\"bogus\"",
        "audio/mp4; codecs=\"ec-3\"",
    ] {
        assert!(answers_alike(media_type));
        let factory: IMFMediaEngineClassFactory =
            unsafe { CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER) }
                .unwrap();
        let callback = GenericCallback::new(|_| {}).unwrap();
        let source = media_source::Source::new(&factory, callback).unwrap();
        assert_eq!(
            backend.can_play_media_source_type(media_type),
            source.is_type_supported(media_type),
            "{media_type}"
        );
    }
    assert!(!answers_alike("video/mp4") && !answers_alike("video/mp4; codecs=\"mp4v.20.9\""));
}

/// What is known about the players of one page.
#[derive(Default)]
struct Context {
    players: Vec<Weak<Shared>>,
    muted: bool,
    hidden: bool,
}

pub struct MediaFoundationBackend {
    streams: DummyBackend,
    contexts: Mutex<HashMap<ClientContextId, Context>>,
    factory: Option<Com<IMFMediaEngineClassFactory>>,
    /// Only answer which types can be played.
    checkers: OnceLock<Option<(Com<IMFMediaEngine>, media_source::Source)>>,
}

impl MediaFoundationBackend {
    fn checkers(&self) -> Option<&(Com<IMFMediaEngine>, media_source::Source)> {
        self.checkers
            .get_or_init(|| {
                let factory = &self.factory.as_ref()?.0;
                // A page that asks usually plays something soon, and creating the device takes
                // 0.2 seconds.
                std::thread::spawn(player::warm_up);
                let callback = GenericCallback::new(|_| {}).ok()?;
                let source = media_source::Source::new(factory, callback).ok()?;
                Some((Com(canplay_engine(factory).ok()?), source))
            })
            .as_ref()
    }

    fn for_players(&self, id: &ClientContextId, action: impl Fn(&Shared)) {
        if let Some(context) = self.contexts.lock().unwrap().get(id) {
            context
                .players
                .iter()
                .filter_map(Weak::upgrade)
                .for_each(|player| action(&player));
        }
    }

    fn change_context(&self, id: &ClientContextId, change: impl Fn(&mut Context)) {
        let mut contexts = self.contexts.lock().unwrap();
        change(contexts.entry(*id).or_default());
        contexts.retain(|_, context| {
            context.players.retain(|player| player.strong_count() > 0);
            context.muted || context.hidden || !context.players.is_empty()
        });
    }
}

impl BackendInit for MediaFoundationBackend {
    fn init() -> Box<dyn Backend> {
        let factory = unsafe {
            CoIncrementMTAUsage()
                .and_then(|_| MFStartup(MF_VERSION, MFSTARTUP_FULL))
                .and_then(|()| {
                    CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                })
        };
        // Editions of Windows without the media features have no factory.
        Box::new(Self {
            streams: DummyBackend,
            contexts: Default::default(),
            factory: factory
                .inspect_err(|error| warn!("No Media Foundation: {error}"))
                .ok()
                .map(Com),
            checkers: OnceLock::new(),
        })
    }
}

impl Backend for MediaFoundationBackend {
    fn create_player(
        &self,
        id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        _audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        _gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        let player = match &self.factory {
            Some(factory) if stream_type != StreamType::Stream => {
                MediaFoundationPlayer::new(&factory.0, stream_type, sender.clone(), video_renderer)
                    .map_err(|error| error.to_string())
            },
            _ => Err("Media Foundation can not play this".into()),
        };
        match player {
            Ok(player) => {
                self.change_context(id, |context| {
                    player.shared().set_context_muted(context.muted);
                    player.shared().set_visible(!context.hidden);
                    context.players.push(Arc::downgrade(player.shared()));
                });
                Arc::new(Mutex::new(player))
            },
            Err(error) => {
                let _ = sender.send(PlayerEvent::Error(error));
                Arc::new(Mutex::new(DummyPlayer))
            },
        }
    }

    fn can_play_type(&self, media_type: &str) -> SupportsMediaType {
        // Media Foundation also says maybe to playlists, which it would download by itself.
        let known = media_type.trim_start().to_ascii_lowercase();
        if !(known.starts_with("audio/") || known.starts_with("video/")) ||
            known.contains("mpegurl")
        {
            return SupportsMediaType::No;
        }
        let answer = self
            .checkers()
            .and_then(|(engine, _)| unsafe { engine.0.CanPlayType(&BSTR::from(media_type)) }.ok());
        match answer {
            Some(MF_MEDIA_ENGINE_CANPLAY_PROBABLY) => SupportsMediaType::Probably,
            Some(MF_MEDIA_ENGINE_CANPLAY_MAYBE) => SupportsMediaType::Maybe,
            _ => SupportsMediaType::No,
        }
    }

    fn can_play_media_source_type(&self, media_type: &str) -> bool {
        let Some((engine, source)) = self.checkers() else {
            return false;
        };
        // A media source creates a graphics device each time it is asked about VP9, which takes
        // up to 0.2 seconds, and YouTube asks dozens of times. The engine gives the same answer
        // at once for the types here. It says yes to more than a media source plays elsewhere.
        if answers_alike(media_type) {
            let answer = unsafe { engine.0.CanPlayType(&BSTR::from(media_type)) };
            return answer.is_ok_and(|answer| answer == MF_MEDIA_ENGINE_CANPLAY_PROBABLY);
        }
        source.is_type_supported(media_type)
    }

    fn mute(&self, id: &ClientContextId, muted: bool) {
        self.change_context(id, |context| context.muted = muted);
        self.for_players(id, |player| player.set_context_muted(muted));
    }

    fn suspend(&self, id: &ClientContextId) {
        self.for_players(id, |player| player.set_suspended(true));
    }

    fn resume(&self, id: &ClientContextId) {
        self.for_players(id, |player| player.set_suspended(false));
    }

    fn set_visible(&self, id: &ClientContextId, visible: bool) {
        self.change_context(id, |context| context.hidden = !visible);
        self.for_players(id, |player| player.set_visible(visible));
    }

    fn create_audiostream(&self) -> MediaStreamId {
        self.streams.create_audiostream()
    }

    fn create_videostream(&self) -> MediaStreamId {
        self.streams.create_videostream()
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        self.streams.create_stream_output()
    }

    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        self.streams.create_stream_and_socket(ty)
    }

    fn create_audioinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        self.streams.create_audioinput_stream(set)
    }

    fn create_videoinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        self.streams.create_videoinput_stream(set)
    }

    fn create_audio_context(
        &self,
        id: &ClientContextId,
        options: AudioContextOptions,
    ) -> std::result::Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        self.streams.create_audio_context(id, options)
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        self.streams.create_webrtc(signaller)
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        self.streams.get_device_monitor()
    }
}
