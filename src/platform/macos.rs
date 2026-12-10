// Copyright 2026 SFG545
//
// Licensed under the MIT license <LICENSE-MIT> or the Apache License, Version
// 2.0 <LICENSE-APACHE>, at your option. This file may not be copied, modified,
// or distributed except according to those terms.

//! Now Playing / Control Center.
//!
//! Uses objc2's typed MediaPlayer bindings rather than souvlaki's hand-rolled
//! `msg_send!` calls -- notably souvlaki reads the seek position out of the
//! private `_positionTime` ivar, where the framework exposes a public
//! `positionTime` accessor. It also never sets
//! `MPNowPlayingInfoPropertyPlaybackRate`, which is why Control Center's
//! scrubber sits frozen even while elapsed time updates.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::NSImage;
use objc2_foundation::{NSCopying, NSMutableDictionary, NSNumber, NSSize, NSString, NSURL};
use objc2_media_player::{
    MPMediaItemArtwork, MPMediaItemPropertyAlbumTitle, MPMediaItemPropertyArtist,
    MPMediaItemPropertyArtwork, MPMediaItemPropertyPlaybackDuration, MPMediaItemPropertyTitle,
    MPNowPlayingInfoCenter, MPNowPlayingInfoPropertyElapsedPlaybackTime,
    MPNowPlayingInfoPropertyPlaybackRate, MPNowPlayingPlaybackState, MPRemoteCommandCenter,
    MPRemoteCommandEvent, MPRemoteCommandHandlerStatus, MPRepeatType, MPShuffleType,
};

use crate::config::PlayerConfig;
use crate::error::Result;
use crate::platform::{Backend, Emitter};
use crate::state::{Event, PlaybackState, Repeat, Track};

/// Artwork loads off the main thread, so a slow fetch for a track the user has
/// already skipped past must not overwrite the current track's art. Each
/// metadata publish takes a ticket; a load only applies if it still holds the
/// latest one.
static ARTWORK_GENERATION: AtomicUsize = AtomicUsize::new(0);

/// Opaque target objects returned by `addTargetWithHandler`, kept so the
/// handlers can be removed again on teardown.
struct Targets(Vec<(&'static str, Retained<AnyObject>)>);

// SAFETY: `Targets` is only ever constructed, mutated, or dropped on the main
// thread via `on_main_thread`.
unsafe impl Send for Targets {}

/// Transfers a freshly-loaded, unshared `NSImage` from the artwork loader
/// thread to the main thread.
struct SendImage(Retained<NSImage>);

// SAFETY: The `NSImage` is created on the loader thread and moved exclusively
// to the main thread before being handed to `MPMediaItemArtwork`.
unsafe impl Send for SendImage {}

pub struct NowPlayingBackend {
    /// `Some` while active, `None` once `stop` has detached on the main thread.
    targets: Arc<Mutex<Option<Targets>>>,
    last_track: Option<Track>,
    last_duration: f64,
}

/// Runs `f` inline when already on the main thread, otherwise queues it
/// asynchronously on the main dispatch queue so MediaPlayer APIs are never
/// touched off the main thread and callers cannot deadlock.
fn on_main_thread(f: impl FnOnce() + Send + 'static) {
    if MainThreadMarker::new().is_some() {
        f();
    } else {
        DispatchQueue::main().exec_async(f);
    }
}

fn ns_string(value: &str) -> Retained<NSString> {
    NSString::from_str(value)
}

impl NowPlayingBackend {
    pub(crate) fn start(_config: &PlayerConfig, emit: Emitter) -> Result<Self> {
        let targets = Arc::new(Mutex::new(Some(Targets(Vec::new()))));
        let targets_for_attach = Arc::clone(&targets);
        on_main_thread(move || attach(&targets_for_attach, emit));

        Ok(Self {
            targets,
            last_track: None,
            last_duration: -1.0,
        })
    }
}

fn attach(targets: &Mutex<Option<Targets>>, emit: Emitter) {
    let mut guard = targets.lock().unwrap_or_else(|e| e.into_inner());
    let Some(targets) = guard.as_mut() else {
        return;
    };

    let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };

    // Commands carrying no payload all share this shape.
    let mut simple = |name: &'static str,
                      command: Retained<objc2_media_player::MPRemoteCommand>,
                      make: fn() -> Event| {
        let emit = emit.clone();
        let handler = RcBlock::new(move |_event: NonNull<MPRemoteCommandEvent>| {
            emit(make());
            MPRemoteCommandHandlerStatus::Success
        });
        unsafe {
            command.setEnabled(true);
            let target = command.addTargetWithHandler(&handler);
            targets.0.push((name, target));
        }
    };

    unsafe {
        simple("play", center.playCommand(), || Event::Play);
        simple("pause", center.pauseCommand(), || Event::Pause);
        simple("toggle", center.togglePlayPauseCommand(), || {
            Event::PlayPause
        });
        simple("next", center.nextTrackCommand(), || Event::Next);
        simple("previous", center.previousTrackCommand(), || {
            Event::Previous
        });
        // souvlaki never wires stopCommand at all.
        simple("stop", center.stopCommand(), || Event::Stop);
    }

    let position_emit = emit.clone();
    let position_handler = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
        // The public accessor, rather than souvlaki's private `_positionTime`
        // ivar read.
        let seconds = unsafe {
            let event = event.as_ref();
            let event: &objc2_media_player::MPChangePlaybackPositionCommandEvent =
                &*(event as *const MPRemoteCommandEvent as *const _);
            event.positionTime()
        };
        position_emit(Event::SeekTo(Duration::from_secs_f64(seconds)));
        MPRemoteCommandHandlerStatus::Success
    });
    unsafe {
        let command = center.changePlaybackPositionCommand();
        command.setEnabled(true);
        let target = command.addTargetWithHandler(&position_handler);
        targets.0.push(("position", target));
    }

    let shuffle_emit = emit.clone();
    let shuffle_handler = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
        let shuffle = unsafe {
            let event = event.as_ref();
            let event: &objc2_media_player::MPChangeShuffleModeCommandEvent =
                &*(event as *const MPRemoteCommandEvent as *const _);
            event.shuffleType() != MPShuffleType::Off
        };
        shuffle_emit(Event::SetShuffle(shuffle));
        MPRemoteCommandHandlerStatus::Success
    });
    unsafe {
        let command = center.changeShuffleModeCommand();
        command.setEnabled(true);
        let target = command.addTargetWithHandler(&shuffle_handler);
        targets.0.push(("shuffle", target));
    }

    let repeat_emit = emit;
    let repeat_handler = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
        let mode = unsafe {
            let event = event.as_ref();
            let event: &objc2_media_player::MPChangeRepeatModeCommandEvent =
                &*(event as *const MPRemoteCommandEvent as *const _);
            match event.repeatType() {
                MPRepeatType::One => Repeat::One,
                MPRepeatType::All => Repeat::All,
                _ => Repeat::Off,
            }
        };
        repeat_emit(Event::SetRepeat(mode));
        MPRemoteCommandHandlerStatus::Success
    });
    unsafe {
        let command = center.changeRepeatModeCommand();
        command.setEnabled(true);
        let target = command.addTargetWithHandler(&repeat_handler);
        targets.0.push(("repeat", target));
    }
}

fn publish_metadata(state: &PlaybackState, generation: usize) {
    let center = unsafe { MPNowPlayingInfoCenter::defaultCenter() };
    let info = NSMutableDictionary::<NSString, AnyObject>::new();

    let track = state.track.clone().unwrap_or_default();
    let artists = state.artists();
    let has_artwork_url = state.has_track() && !track.artwork_url.is_empty();

    unsafe {
        // Keep the previous track's artwork visible while the replacement
        // loads so Now Playing doesn't flicker between tracks.
        if has_artwork_url
            && let Some(existing) = center.nowPlayingInfo()
            && let Some(artwork) = existing.objectForKey(MPMediaItemPropertyArtwork)
        {
            info.setObject_forKey(
                &artwork,
                objc2::runtime::ProtocolObject::from_ref(MPMediaItemPropertyArtwork),
            );
        }

        info.setObject_forKey(
            &*ns_string(&track.title) as &AnyObject,
            objc2::runtime::ProtocolObject::from_ref(MPMediaItemPropertyTitle),
        );
        info.setObject_forKey(
            &*ns_string(&artists.join(", ")) as &AnyObject,
            objc2::runtime::ProtocolObject::from_ref(MPMediaItemPropertyArtist),
        );
        info.setObject_forKey(
            &*ns_string(&track.album) as &AnyObject,
            objc2::runtime::ProtocolObject::from_ref(MPMediaItemPropertyAlbumTitle),
        );
        info.setObject_forKey(
            &*NSNumber::new_f64(state.duration_secs()) as &AnyObject,
            objc2::runtime::ProtocolObject::from_ref(MPMediaItemPropertyPlaybackDuration),
        );

        center.setNowPlayingInfo(Some(&info.copy()));
    }

    if has_artwork_url {
        load_artwork_async(track.artwork_url, generation);
    }
}

fn publish_playback(state: &PlaybackState) {
    let center = unsafe { MPNowPlayingInfoCenter::defaultCenter() };

    unsafe {
        center.setPlaybackState(if !state.has_track() {
            MPNowPlayingPlaybackState::Stopped
        } else if state.playing {
            MPNowPlayingPlaybackState::Playing
        } else {
            MPNowPlayingPlaybackState::Paused
        });

        let Some(existing) = center.nowPlayingInfo() else {
            return;
        };
        let info = NSMutableDictionary::<NSString, AnyObject>::new();
        info.addEntriesFromDictionary(&existing);

        info.setObject_forKey(
            &*NSNumber::new_f64(state.position_secs()) as &AnyObject,
            objc2::runtime::ProtocolObject::from_ref(MPNowPlayingInfoPropertyElapsedPlaybackTime),
        );
        // Without a rate, Control Center treats elapsed time as static and
        // the scrubber never advances between updates. souvlaki omits this.
        info.setObject_forKey(
            &*NSNumber::new_f64(if state.playing { 1.0 } else { 0.0 }) as &AnyObject,
            objc2::runtime::ProtocolObject::from_ref(MPNowPlayingInfoPropertyPlaybackRate),
        );

        center.setNowPlayingInfo(Some(&info.copy()));
    }
}

fn load_artwork_async(url: String, generation: usize) {
    std::thread::spawn(move || {
        let image = NSURL::URLWithString(&ns_string(&url))
            .and_then(|url| NSImage::initWithContentsOfURL(NSImage::alloc(), &url))
            .map(SendImage);

        // A newer track was published while this download was in flight.
        if ARTWORK_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }

        on_main_thread(move || {
            // Re-check on the main thread in case another track was published
            // while this block was queued.
            if ARTWORK_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }

            unsafe {
                let center = MPNowPlayingInfoCenter::defaultCenter();
                let Some(existing) = center.nowPlayingInfo() else {
                    return;
                };
                let info = NSMutableDictionary::<NSString, AnyObject>::new();
                info.addEntriesFromDictionary(&existing);

                let key = MPMediaItemPropertyArtwork;
                match image {
                    Some(SendImage(image)) => {
                        let size = image.size();
                        // The block owns the Retained for its whole life, so a
                        // pointer to it stays valid; deriving one from a
                        // temporary clone would dangle as soon as the request
                        // handler returned.
                        let handler = RcBlock::new(move |_size: NSSize| NonNull::from(&*image));
                        let artwork = MPMediaItemArtwork::initWithBoundsSize_requestHandler(
                            MPMediaItemArtwork::alloc(),
                            size,
                            &handler,
                        );
                        info.setObject_forKey(
                            &*artwork as &AnyObject,
                            objc2::runtime::ProtocolObject::from_ref(key),
                        );
                    }
                    None => {
                        // Loading failed; clear any artwork preserved from the
                        // previous track.
                        info.removeObjectForKey(key);
                    }
                }

                center.setNowPlayingInfo(Some(&info.copy()));
            }
        });
    });
}

fn detach(targets: &Mutex<Option<Targets>>) {
    let Some(mut targets) = targets.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };

    let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };

    unsafe {
        // The change* commands are distinct subclasses rather than plain
        // MPRemoteCommand, so each arm has to detach against its own type.
        macro_rules! detach {
            ($command:expr, $target:expr) => {{
                let command = $command;
                command.removeTarget(Some(&$target));
                command.setEnabled(false);
            }};
        }

        for (kind, target) in targets.0.drain(..) {
            match kind {
                "play" => detach!(center.playCommand(), target),
                "pause" => detach!(center.pauseCommand(), target),
                "toggle" => detach!(center.togglePlayPauseCommand(), target),
                "next" => detach!(center.nextTrackCommand(), target),
                "previous" => detach!(center.previousTrackCommand(), target),
                "stop" => detach!(center.stopCommand(), target),
                "position" => detach!(center.changePlaybackPositionCommand(), target),
                "shuffle" => detach!(center.changeShuffleModeCommand(), target),
                "repeat" => detach!(center.changeRepeatModeCommand(), target),
                _ => continue,
            }
        }

        let center = MPNowPlayingInfoCenter::defaultCenter();
        center.setPlaybackState(MPNowPlayingPlaybackState::Stopped);
        center.setNowPlayingInfo(None);
    }
}

fn is_track_changed(last_track: &Option<Track>, last_duration: f64, state: &PlaybackState) -> bool {
    *last_track != state.track || (last_duration - state.duration_secs()).abs() > f64::EPSILON
}

impl Backend for NowPlayingBackend {
    fn set_state(&mut self, state: &PlaybackState) -> Result<()> {
        let track_changed = is_track_changed(&self.last_track, self.last_duration, state);

        let generation = if track_changed {
            self.last_track = state.track.clone();
            self.last_duration = state.duration_secs();
            Some(ARTWORK_GENERATION.fetch_add(1, Ordering::SeqCst) + 1)
        } else {
            None
        };

        let state = state.clone();
        on_main_thread(move || {
            if let Some(generation) = generation {
                publish_metadata(&state, generation);
            }
            publish_playback(&state);
        });
        Ok(())
    }

    fn stop(&mut self) {
        ARTWORK_GENERATION.fetch_add(1, Ordering::SeqCst);
        let targets = Arc::clone(&self.targets);
        on_main_thread(move || detach(&targets));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<NowPlayingBackend>();
    }

    #[test]
    fn ns_string_round_trips_utf8() {
        let text = "Playwire — テスト 🎵";
        assert_eq!(ns_string(text).to_string(), text);
    }

    #[test]
    fn track_change_detection() {
        let track = Track {
            id: "1".into(),
            title: "Track One".into(),
            ..Track::default()
        };
        let state = PlaybackState {
            track: Some(track.clone()),
            duration: Some(Duration::from_secs(180)),
            ..PlaybackState::default()
        };

        assert!(!is_track_changed(&Some(track.clone()), 180.0, &state));
        assert!(is_track_changed(&Some(track.clone()), 181.0, &state));
        assert!(is_track_changed(&None, 180.0, &state));
    }
}
