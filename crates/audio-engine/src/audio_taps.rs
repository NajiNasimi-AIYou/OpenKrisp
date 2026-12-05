use audio_cpal::{
    AudioTapControl, AudioTapReader, MonotonicClock, RecordingTapControl, RecordingTapReader,
    StreamDirection, TimedAudioBlock,
};
use audio_protocol::RouteId;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct TapSlot {
    route_id: Option<RouteId>,
    capture: Option<AudioTapReader>,
    render: Option<AudioTapReader>,
    capture_control: Option<AudioTapControl>,
    render_control: Option<AudioTapControl>,
    recording: Option<RecordingTapReader>,
    recording_control: Option<RecordingTapControl>,
}
impl TapSlot {
    fn close(&self) {
        for control in [&self.capture_control, &self.render_control]
            .into_iter()
            .flatten()
        {
            control.close();
        }
        if let Some(control) = &self.recording_control {
            // This only stops recorder copies; it never closes the live/AEC tap.
            control.force_disarm();
        }
    }
}

#[derive(Default)]
struct RecordingSession {
    active: bool,
    selected: [bool; 2],
    generation: u64,
    start_ns: u64,
}

/// A cloneable readiness view for the two post-processing render routes: You, Remote.
#[derive(Clone, Default, Debug)]
pub struct RecordingSources {
    taps: NativeAudioTaps,
}

/// An armed recording lease. Drop is the stop path, including append/finalizer failures.
pub struct RecordingLease {
    taps: NativeAudioTaps,
    generation: u64,
    start_ns: u64,
}
impl RecordingLease {
    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }
    pub fn read(&mut self, source: usize) -> Option<TimedAudioBlock> {
        if source >= 2 || !self.is_current_source(source) {
            return None;
        }
        let mut slots = self.taps.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[source];
        let reader = slot.recording.as_mut()?;
        reader.read(self.generation)
    }
    fn is_current_source(&self, source: usize) -> bool {
        let state = self
            .taps
            .recording
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.active && state.generation == self.generation && state.selected[source]
    }
}
impl Drop for RecordingLease {
    fn drop(&mut self) {
        let mut state = self
            .taps
            .recording
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !state.active || state.generation != self.generation {
            return;
        }
        state.active = false;
        let mut slots = self.taps.slots.lock().unwrap_or_else(|e| e.into_inner());
        for slot in slots.iter_mut() {
            if let Some(control) = &slot.recording_control {
                control.disarm(self.generation);
            }
            if let Some(reader) = &mut slot.recording {
                reader.clear();
            }
        }
    }
}
impl RecordingSources {
    pub fn available(&self) -> [bool; 2] {
        self.taps.recording_available()
    }
    pub fn now_ns(&self) -> u64 {
        MonotonicClock::default().now_ns()
    }
    pub fn begin(&self, selected: [bool; 2]) -> Result<RecordingLease, String> {
        if !selected.into_iter().any(|selected| selected) {
            return Err("select at least one recording source".to_owned());
        }
        let mut state = self
            .taps
            .recording
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.active {
            return Err("recording is already active".to_owned());
        }
        let mut slots = self.taps.slots.lock().unwrap_or_else(|e| e.into_inner());
        for (source, wanted) in selected.into_iter().enumerate() {
            if wanted && !NativeAudioTaps::slot_ready(&slots[source]) {
                return Err(format!("recording source {} is no longer ready", source));
            }
        }
        state.generation = state.generation.saturating_add(1).max(1);
        state.selected = selected;
        state.start_ns = MonotonicClock::default().now_ns();
        state.active = true;
        for (source, slot) in slots.iter_mut().enumerate() {
            if selected[source] {
                slot.recording.as_mut().expect("checked ready").clear();
                slot.recording_control
                    .as_ref()
                    .expect("checked ready")
                    .arm_generation(state.generation);
            }
        }
        Ok(RecordingLease {
            taps: self.taps.clone(),
            generation: state.generation,
            start_ns: state.start_ns,
        })
    }
}

/// Two route slots, each with one capture and one render SPSC consumer. This registry is used
/// only on control/owner threads; take readers before entering a real-time processing loop.
/// Replacement closes previously taken readers too. No PCM or reader is serializable.
#[derive(Clone, Default)]
pub struct NativeAudioTaps {
    slots: Arc<Mutex<[TapSlot; 2]>>,
    recording: Arc<Mutex<RecordingSession>>,
}
impl std::fmt::Debug for NativeAudioTaps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeAudioTaps { .. }")
    }
}
impl NativeAudioTaps {
    pub fn recording_sources(&self) -> RecordingSources {
        RecordingSources { taps: self.clone() }
    }
    fn slot_ready(slot: &TapSlot) -> bool {
        slot.render_control
            .as_ref()
            .is_some_and(AudioTapControl::is_active)
            && slot.recording.is_some()
            && slot.recording_control.is_some()
    }
    fn recording_available(&self) -> [bool; 2] {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        std::array::from_fn(|source| Self::slot_ready(&slots[source]))
    }
    /// Primary timed capture is consumed by the AEC worker. Publish only its revocation control
    /// and remove any observer left by an earlier non-AEC generation of this microphone route.
    #[cfg(feature = "aec-prototype")]
    pub(crate) fn register_consumed_capture(&self, route_id: &RouteId, control: AudioTapControl) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[0];
        if slot.route_id.as_ref() != Some(route_id) {
            slot.close();
            *slot = TapSlot {
                route_id: Some(route_id.clone()),
                ..TapSlot::default()
            };
        }
        if let Some(old) = &slot.capture_control {
            old.close();
        }
        slot.capture = None;
        slot.capture_control = Some(control);
    }
    /// Owner-only acquisition from the incoming slot, optionally restricted to one route ID.
    #[cfg(feature = "aec-prototype")]
    pub(crate) fn take_incoming_render(
        &self,
        route_id: Option<&RouteId>,
    ) -> Option<AudioTapReader> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[1];
        if route_id.is_some() && slot.route_id.as_ref() != route_id {
            return None;
        }
        slot.render.take()
    }

    /// Return a worker's reader after join, preserving the incoming stream's sole consumer
    /// across microphone Stop/restart. A newer generation always wins.
    #[cfg(feature = "aec-prototype")]
    pub(crate) fn return_incoming_render(
        &self,
        route_id: Option<&RouteId>,
        reader: AudioTapReader,
    ) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[1];
        if (route_id.is_none() || slot.route_id.as_ref() == route_id)
            && slot.render.is_none()
            && slot
                .render_control
                .as_ref()
                .is_some_and(|c| c.same_stream(&reader.control()))
            && !reader.is_closed()
        {
            slot.render = Some(reader);
        }
    }
    /// Take the current stream generation's sole reader. Poll again after that reader closes
    /// during device recovery. Startup readers remain inactive until the route's gate opens.
    pub fn take(&self, route_id: &RouteId, direction: StreamDirection) -> Option<AudioTapReader> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots
            .iter_mut()
            .find(|slot| slot.route_id.as_ref() == Some(route_id))?;
        match direction {
            StreamDirection::Input => slot.capture.take(),
            StreamDirection::Output => slot.render.take(),
        }
    }
    pub(crate) fn register(
        &self,
        route_id: &RouteId,
        incoming: bool,
        direction: StreamDirection,
        reader: AudioTapReader,
    ) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[usize::from(incoming)];
        if slot.route_id.as_ref() != Some(route_id) {
            slot.close();
            *slot = TapSlot {
                route_id: Some(route_id.clone()),
                ..TapSlot::default()
            };
        }
        let (current, control) = match direction {
            StreamDirection::Input => (&mut slot.capture, &mut slot.capture_control),
            StreamDirection::Output => (&mut slot.render, &mut slot.render_control),
        };
        if let Some(control) = control {
            control.close();
        }
        *control = Some(reader.control());
        *current = Some(reader);
    }
    pub(crate) fn register_recording_render(
        &self,
        route_id: &RouteId,
        incoming: bool,
        reader: AudioTapReader,
        recording: RecordingTapReader,
    ) {
        // Keep the recording-session -> slots lock order used by begin/drop. A route recovery
        // can register from its owner thread while the recording worker is polling.
        let session = self.recording.lock().unwrap_or_else(|e| e.into_inner());
        let recording_generation = (session.active && session.selected[usize::from(incoming)])
            .then_some(session.generation);
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[usize::from(incoming)];
        if slot.route_id.as_ref() != Some(route_id) {
            slot.close();
            *slot = TapSlot {
                route_id: Some(route_id.clone()),
                ..TapSlot::default()
            };
        }
        if let Some(control) = &slot.render_control {
            control.close();
        }
        if let Some(control) = &slot.recording_control {
            control.force_disarm();
        }
        slot.render_control = Some(reader.control());
        slot.render = Some(reader);
        slot.recording_control = Some(recording.control());
        slot.recording = Some(recording);
        if let Some(generation) = recording_generation {
            slot.recording_control
                .as_ref()
                .expect("just installed")
                .arm_generation(generation);
        }
        drop(slots);
        drop(session);
    }
}

/// Deterministic source pair used by cross-crate recording tests. It exercises the identical
/// recorder fan-out, registration and lease code as native output routes, without opening a
/// device. This is intentionally unavailable from production builds.
#[cfg(feature = "recording-test-support")]
pub struct RecordingFixtureWriter {
    tap: audio_cpal::AudioTapWriter,
    enabled: Arc<std::sync::atomic::AtomicBool>,
}
#[cfg(feature = "recording-test-support")]
impl RecordingFixtureWriter {
    /// `observed_ns` and `estimated_ns` are process-monotonic values. The fixture is an output
    /// route, so estimated time must not precede observation.
    pub fn submit(
        &mut self,
        samples: &[f32],
        observed_ns: u64,
        estimated_ns: u64,
    ) -> Result<(), audio_cpal::AudioIoError> {
        self.tap
            .submit_synthetic(samples, observed_ns, estimated_ns, observed_ns)
    }
    pub fn set_available(&self, available: bool) {
        self.enabled
            .store(available, std::sync::atomic::Ordering::Release);
    }
}
#[cfg(feature = "recording-test-support")]
pub struct RecordingFixture;
#[cfg(feature = "recording-test-support")]
impl RecordingFixture {
    pub fn pair(
        rates: [u32; 2],
        channels: [u16; 2],
    ) -> Result<(NativeAudioTaps, [RecordingFixtureWriter; 2]), audio_cpal::AudioIoError> {
        use audio_protocol::{AudioFormat, ChannelCount, SampleFormat, SampleRateHz};
        let taps = NativeAudioTaps::default();
        let fixture_taps = taps.clone();
        let make = |source: usize| -> Result<RecordingFixtureWriter, audio_cpal::AudioIoError> {
            let format = AudioFormat {
                sample_rate_hz: SampleRateHz::new(rates[source])
                    .map_err(|_| audio_cpal::AudioIoError::InvalidAudioTapFormat)?,
                channels: ChannelCount::new(channels[source])
                    .map_err(|_| audio_cpal::AudioIoError::InvalidAudioTapFormat)?,
                sample_format: SampleFormat::F32,
                buffer_size_frames: None,
            };
            let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let (tap, reader, recording) = audio_cpal::audio_tap_with_recording(
                format,
                StreamDirection::Output,
                enabled.clone(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )?;
            let route = RouteId::new(if source == 0 {
                "recording-fixture-you"
            } else {
                "recording-fixture-remote"
            })
            .expect("static fixture route id");
            fixture_taps.register_recording_render(&route, source == 1, reader, recording);
            Ok(RecordingFixtureWriter { tap, enabled })
        };
        Ok((taps, [make(0)?, make(1)?]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_protocol::{AudioFormat, ChannelCount, SampleFormat, SampleRateHz};
    use std::sync::atomic::{AtomicBool, Ordering};
    fn tap(cancelled: Arc<AtomicBool>) -> (audio_cpal::AudioTapWriter, AudioTapReader) {
        audio_cpal::audio_tap(
            AudioFormat {
                sample_rate_hz: SampleRateHz::new(48_000).unwrap(),
                channels: ChannelCount::new(2).unwrap(),
                sample_format: SampleFormat::F32,
                buffer_size_frames: None,
            },
            StreamDirection::Output,
            Arc::new(AtomicBool::new(true)),
            cancelled,
        )
        .unwrap()
    }
    #[test]
    fn taking_and_replacing_generations_preserves_independent_route_ownership() {
        let registry = NativeAudioTaps::default();
        let microphone = RouteId::new("mic").unwrap();
        let incoming = RouteId::new("incoming").unwrap();
        let mic_cancel = Arc::new(AtomicBool::new(false));
        let incoming_cancel = Arc::new(AtomicBool::new(false));
        let (_mic, rx) = tap(mic_cancel.clone());
        registry.register(&microphone, false, StreamDirection::Output, rx);
        let mic_reader = registry.take(&microphone, StreamDirection::Output).unwrap();
        assert!(
            registry
                .take(&microphone, StreamDirection::Output)
                .is_none()
        );
        let (_incoming, rx) = tap(incoming_cancel.clone());
        registry.register(&incoming, true, StreamDirection::Output, rx);
        let incoming_reader = registry.take(&incoming, StreamDirection::Output).unwrap();
        let (_replacement, rx) = tap(incoming_cancel.clone());
        registry.register(&incoming, true, StreamDirection::Output, rx);
        assert!(incoming_reader.is_closed());
        assert!(mic_reader.is_active());
        let new_reader = registry.take(&incoming, StreamDirection::Output).unwrap();
        assert!(new_reader.is_active());
        incoming_cancel.store(true, Ordering::Release);
        assert!(new_reader.is_closed());
        assert!(mic_reader.is_active());
        mic_cancel.store(true, Ordering::Release);
        assert!(mic_reader.is_closed());
        assert_eq!(registry.slots.lock().unwrap().len(), 2);
    }
    #[cfg(feature = "aec-prototype")]
    #[test]
    fn aec_reader_return_preserves_ownership_and_cannot_replace_a_new_generation() {
        let registry = NativeAudioTaps::default();
        let microphone = RouteId::new("mic").unwrap();
        let incoming = RouteId::new("incoming").unwrap();
        let (_mic, reader) = tap(Arc::new(AtomicBool::new(false)));
        registry.register(&microphone, false, StreamDirection::Output, reader);
        assert!(registry.take_incoming_render(Some(&microphone)).is_none());
        let (_capture, reader) = tap(Arc::new(AtomicBool::new(false)));
        registry.register(&microphone, false, StreamDirection::Input, reader);
        let observed_capture = registry.take(&microphone, StreamDirection::Input).unwrap();
        let (primary, _reader) = tap(Arc::new(AtomicBool::new(false)));
        registry.register_consumed_capture(&microphone, primary.control());
        assert!(observed_capture.is_closed());
        assert!(registry.take(&microphone, StreamDirection::Input).is_none());
        assert!(primary.control().is_active());
        let (_render, reader) = tap(Arc::new(AtomicBool::new(false)));
        registry.register(&incoming, true, StreamDirection::Output, reader);
        let reader = registry.take_incoming_render(Some(&incoming)).unwrap();
        let old = reader.control();
        registry.return_incoming_render(Some(&incoming), reader);
        let reader = registry.take_incoming_render(Some(&incoming)).unwrap();
        assert!(reader.control().same_stream(&old));
        let (_replacement, next) = tap(Arc::new(AtomicBool::new(false)));
        let new = next.control();
        registry.register(&incoming, true, StreamDirection::Output, next);
        registry.return_incoming_render(Some(&incoming), reader);
        assert!(old.is_closed());
        assert!(
            registry
                .take_incoming_render(Some(&incoming))
                .unwrap()
                .control()
                .same_stream(&new)
        );
        assert!(
            registry
                .take(&microphone, StreamDirection::Output)
                .unwrap()
                .is_active()
        );
    }
    #[test]
    #[cfg(feature = "aec-prototype")]
    fn automatic_aec_follows_only_incoming_generations_and_preserves_microphone_restart() {
        let registry = NativeAudioTaps::default();
        let microphone = RouteId::new("microphone").unwrap();
        let incoming = RouteId::new("incoming").unwrap();
        let replacement = RouteId::new("different-incoming-route").unwrap();
        let (_mic, reader) = tap(Arc::new(AtomicBool::new(false)));
        registry.register(&microphone, false, StreamDirection::Output, reader);
        assert!(registry.take_incoming_render(None).is_none());
        let (_render, reader) = tap(Arc::new(AtomicBool::new(false)));
        let old = reader.control();
        registry.register(&incoming, true, StreamDirection::Output, reader);
        let reader = registry.take_incoming_render(None).unwrap();
        assert!(reader.control().same_stream(&old));
        assert!(
            registry.take_incoming_render(None).is_none(),
            "single consumer"
        );
        registry.return_incoming_render(None, reader);
        let returned = registry.take_incoming_render(None).unwrap();
        assert!(
            returned.is_active(),
            "microphone Stop does not stop incoming playback"
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let (_render, next) = tap(cancelled.clone());
        let next_control = next.control();
        registry.register(&replacement, true, StreamDirection::Output, next);
        assert!(old.is_closed());
        registry.return_incoming_render(None, returned);
        let next = registry.take_incoming_render(None).unwrap();
        assert!(
            next.control().same_stream(&next_control),
            "stale returns cannot overwrite replacement"
        );
        cancelled.store(true, Ordering::Release);
        assert!(next.is_closed());
        registry.return_incoming_render(None, next);
        assert!(
            registry.take_incoming_render(None).is_none(),
            "stopped audio is not returned"
        );
        assert!(
            registry
                .take(&microphone, StreamDirection::Output)
                .unwrap()
                .is_active()
        );
    }

    #[test]
    fn new_route_identity_closes_both_old_directions_even_after_readers_are_taken() {
        let registry = NativeAudioTaps::default();
        let old = RouteId::new("old").unwrap();
        let new = RouteId::new("new").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (_capture, c) = tap(cancel.clone());
        let (_render, r) = tap(cancel.clone());
        registry.register(&old, false, StreamDirection::Input, c);
        registry.register(&old, false, StreamDirection::Output, r);
        let c = registry.take(&old, StreamDirection::Input).unwrap();
        let r = registry.take(&old, StreamDirection::Output).unwrap();
        let (_next, next) = tap(cancel);
        registry.register(&new, false, StreamDirection::Input, next);
        assert!(c.is_closed());
        assert!(r.is_closed());
        assert!(registry.take(&old, StreamDirection::Output).is_none());
        assert!(registry.take(&new, StreamDirection::Output).is_none());
        assert!(
            registry
                .take(&new, StreamDirection::Input)
                .unwrap()
                .is_active()
        );
    }

    #[test]
    #[cfg(feature = "recording-test-support")]
    fn recording_is_cold_until_start_and_independent_of_an_undrained_primary_tap() {
        let (taps, mut writers) = RecordingFixture::pair([48_000, 44_100], [1, 2]).unwrap();
        let sources = taps.recording_sources();
        assert_eq!(sources.available(), [true, true]);
        // The primary readers are deliberately undrained. Idle recorder blocks are never
        // retained, and subsequent recorder fan-out remains live after primary overflow.
        for frame in 0..80_u64 {
            writers[0]
                .submit(&[0.25; 256], frame * 6_000_000 + 1, frame * 6_000_000 + 2)
                .unwrap();
        }
        let mut lease = sources.begin([true, false]).unwrap();
        assert!(lease.read(0).is_none());
        for frame in 80..84_u64 {
            writers[0]
                .submit(&[0.5; 256], frame * 6_000_000 + 1, frame * 6_000_000 + 2)
                .unwrap();
            assert_eq!(lease.read(0).unwrap().samples(), &[0.5; 256]);
        }
        assert!(lease.read(1).is_none());
        drop(lease);
        writers[0]
            .submit(&[0.75; 256], 600_000_001, 600_000_002)
            .unwrap();
        let mut second = sources.begin([true, false]).unwrap();
        assert!(
            second.read(0).is_none(),
            "stopped audio cannot leak into a new lease"
        );
        writers[0]
            .submit(&[1.0; 256], 610_000_001, 610_000_002)
            .unwrap();
        assert_eq!(second.read(0).unwrap().samples(), &[1.0; 256]);
    }
}
