//! Minimal audio engine for easy_daw.
//!
//! The engine thread owns all plugin instances and renders blocks into a
//! shared ring-like buffer. The cpal callback only copies samples out of that
//! buffer, so VST3 plugins never run on the audio device callback thread and
//! the UI thread never touches plugin state.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use crossbeam_channel::{Receiver, Sender, unbounded};
use vst3_host::audio::AudioBuffers;
use vst3_host::midi::{MidiChannel, MidiEvent};
use vst3_host::plugin::TransportPosition;
use vst3_host::{Plugin as Vst3Plugin, Vst3Host};

pub const LOOP_BEATS: f64 = 16.0;
pub const TRACK_COUNT: usize = 4;
pub const DEFAULT_BPM: f64 = 120.0;
pub const MIN_BPM: f64 = 40.0;
pub const MAX_BPM: f64 = 240.0;
const BLOCK_SIZE: usize = 512;
const WANTED_BUFFER_MS: usize = 30;
const MAX_VST_PARAMETERS: usize = 128;

/// A note in beat space. `start` and `length` are quarter-note beats.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Note {
    pub start: f64,
    pub length: f64,
    pub pitch: u8,
    pub velocity: u8,
}

impl Note {
    pub fn new(start: f64, length: f64, pitch: u8) -> Self {
        Self {
            start,
            length,
            pitch,
            velocity: 100,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParamInfo {
    pub id: u32,
    pub name: String,
    pub value: f32,
    pub text: String,
}

#[derive(Clone, Debug)]
pub enum EngineEvent {
    PluginLoaded {
        track: usize,
        name: String,
        vendor: String,
        params: Vec<ParamInfo>,
    },
    PluginLoadFailed {
        track: usize,
        error: String,
    },
    SynthRestored {
        track: usize,
    },
    ParamChanged {
        track: usize,
        id: u32,
        value: f32,
        text: String,
    },
}

enum Command {
    Play,
    Stop,
    SetBpm(f64),
    Seek(f64),
    SetNotes(usize, Vec<Note>),
    SetMuted(usize, bool),
    LoadPlugin(usize, PathBuf),
    UseSynth(usize),
    SetParam(usize, u32, f32),
    Shutdown,
}

struct Shared {
    playing: AtomicBool,
    /// Transport position in beats, stored as f64 bits.
    position: AtomicU64,
}

/// Handle used by the UI to control the audio engine.
pub struct EngineHandle {
    tx: Sender<Command>,
    events: Receiver<EngineEvent>,
    shared: Arc<Shared>,
    pub sample_rate: u32,
    pub audio_error: Option<String>,
    _stream: Option<cpal::Stream>,
}

impl EngineHandle {
    pub fn new() -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(48_000 * 2)));
        let shared = Arc::new(Shared {
            playing: AtomicBool::new(false),
            position: AtomicU64::new(0.0f64.to_bits()),
        });
        let (cmd_tx, cmd_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();

        let (sample_rate, audio_error, stream) = match build_audio_stream(queue.clone()) {
            Ok((sr, stream)) => (sr, None, Some(stream)),
            Err(error) => (48_000, Some(error), None),
        };

        let thread_queue = queue.clone();
        let thread_shared = shared.clone();
        thread::Builder::new()
            .name("easy-daw-engine".into())
            .spawn(move || {
                engine_loop(cmd_rx, event_tx, thread_queue, thread_shared, sample_rate);
            })
            .ok();

        // `audio_error` is informative: the engine still runs without a device
        // so the piano roll and plugin loading remain usable.
        Self {
            tx: cmd_tx,
            events: event_rx,
            shared,
            sample_rate,
            audio_error,
            _stream: stream,
        }
    }

    pub fn play(&self) {
        let _ = self.tx.send(Command::Play);
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
    }

    pub fn set_bpm(&self, bpm: f64) {
        let _ = self.tx.send(Command::SetBpm(bpm));
    }

    pub fn seek(&self, position: f64) {
        let _ = self.tx.send(Command::Seek(position));
    }

    pub fn set_notes(&self, track: usize, notes: Vec<Note>) {
        let _ = self.tx.send(Command::SetNotes(track, notes));
    }

    pub fn set_muted(&self, track: usize, muted: bool) {
        let _ = self.tx.send(Command::SetMuted(track, muted));
    }

    pub fn load_plugin(&self, track: usize, path: PathBuf) {
        let _ = self.tx.send(Command::LoadPlugin(track, path));
    }

    pub fn use_synth(&self, track: usize) {
        let _ = self.tx.send(Command::UseSynth(track));
    }

    pub fn set_param(&self, track: usize, id: u32, value: f32) {
        let _ = self.tx.send(Command::SetParam(track, id, value));
    }

    pub fn position(&self) -> f64 {
        f64::from_bits(self.shared.position.load(Ordering::Relaxed))
    }

    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Relaxed)
    }

    pub fn try_recv_event(&self) -> Option<EngineEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        // The engine thread owns the plugins, so they are shut down in its
        // context. The cpal stream is dropped with this handle.
    }
}

fn build_audio_stream(queue: Arc<Mutex<VecDeque<f32>>>) -> Result<(u32, cpal::Stream), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default output device".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|err| format!("no default output config: {err}"))?;
    let format = supported.sample_format();
    let config = supported.config();
    let sample_rate = config.sample_rate;
    if config.channels == 0 {
        return Err("audio device reported zero output channels".to_string());
    }

    let stream = match format {
        SampleFormat::F32 => build_stream::<f32>(&device, &config, queue),
        SampleFormat::F64 => build_stream::<f64>(&device, &config, queue),
        SampleFormat::I8 => build_stream::<i8>(&device, &config, queue),
        SampleFormat::I16 => build_stream::<i16>(&device, &config, queue),
        SampleFormat::I32 => build_stream::<i32>(&device, &config, queue),
        SampleFormat::I64 => build_stream::<i64>(&device, &config, queue),
        SampleFormat::U8 => build_stream::<u8>(&device, &config, queue),
        SampleFormat::U16 => build_stream::<u16>(&device, &config, queue),
        SampleFormat::U32 => build_stream::<u32>(&device, &config, queue),
        SampleFormat::U64 => build_stream::<u64>(&device, &config, queue),
        SampleFormat::I24 | SampleFormat::U24 => {
            Err(format!("unsupported sample format: {format:?}"))
        }
        other => Err(format!("unsupported sample format: {other:?}")),
    }
    .map_err(|err| format!("could not open audio output: {err}"))?;

    stream
        .play()
        .map_err(|err| format!("could not start audio output: {err}"))?;

    Ok((sample_rate, stream))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    queue: Arc<Mutex<VecDeque<f32>>>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let callback_queue = queue;
    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _info| {
                let mut queue = match callback_queue.lock() {
                    Ok(queue) => queue,
                    Err(poisoned) => poisoned.into_inner(),
                };
                for frame in data.chunks_mut(channels) {
                    let left = queue.pop_front().unwrap_or(0.0);
                    let right = queue.pop_front().unwrap_or(0.0);
                    for (channel, sample) in frame.iter_mut().enumerate() {
                        let value = match channel {
                            0 => left,
                            1 => right,
                            _ => (left + right) * 0.5,
                        };
                        *sample = T::from_sample(value.clamp(-1.0, 1.0));
                    }
                }
            },
            move |err| eprintln!("easy_daw audio stream error: {err}"),
            None,
        )
        .map_err(|err| err.to_string())
}

struct Vst3Instrument {
    plugin: Vst3Plugin,
    buffers: AudioBuffers,
    name: String,
    vendor: String,
}

impl Vst3Instrument {
    fn load(path: &Path, sample_rate: u32) -> Result<Self, String> {
        let mut host = Vst3Host::builder()
            .sample_rate(sample_rate as f64)
            .block_size(BLOCK_SIZE)
            .input_channels(0)
            .output_channels(2)
            .tempo(DEFAULT_BPM)
            .time_signature(4, 4)
            .build()
            .map_err(|error| error.to_string())?;
        let mut plugin = host.load_plugin(path).map_err(|error| error.to_string())?;
        let info = plugin.info();

        if !info.has_midi_input {
            return Err("VST3 plugin has no MIDI input; load an instrument".to_string());
        }
        if info.audio_outputs == 0 {
            return Err("VST3 plugin has no audio outputs".to_string());
        }

        let name = if info.name.trim().is_empty() {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| "VST3 plugin".to_string())
        } else {
            info.name.clone()
        };
        let vendor = info.vendor.clone();
        let output_channels = plugin.output_channel_count().max(1);

        plugin
            .start_processing()
            .map_err(|error| error.to_string())?;

        Ok(Self {
            plugin,
            buffers: AudioBuffers::new(0, output_channels, BLOCK_SIZE, sample_rate as f64),
            name,
            vendor,
        })
    }

    fn render(
        &mut self,
        events: &[NoteEvent],
        frames: usize,
        start: f64,
        bpm: f64,
        sample_pos: f64,
    ) {
        let _ = self.plugin.set_tempo(bpm);
        let _ = self.plugin.set_playing(true);
        let _ = self.plugin.set_transport_position(TransportPosition {
            samples: sample_pos as i64,
            quarter_notes: start,
        });

        for event in events {
            let midi = if event.on {
                MidiEvent::NoteOn {
                    channel: MidiChannel::Ch1,
                    note: event.pitch,
                    velocity: event.velocity.max(1),
                }
            } else {
                MidiEvent::NoteOff {
                    channel: MidiChannel::Ch1,
                    note: event.pitch,
                    velocity: 0,
                }
            };
            let _ = self.plugin.send_midi_event_at(midi, event.offset as i32);
        }

        for output in &mut self.buffers.outputs {
            output.resize(frames, 0.0);
            output.fill(0.0);
        }
        self.buffers.block_size = frames;

        if let Err(error) = self.plugin.process_audio(&mut self.buffers) {
            eprintln!("easy_daw VST3 process error: {error}");
        }
        // The caller sums the first stereo pair and ignores any extra channels.
    }

    fn all_notes_off(&mut self, active_pitches: &[u8]) {
        for &pitch in active_pitches {
            let _ = self.plugin.send_midi_event(MidiEvent::NoteOff {
                channel: MidiChannel::Ch1,
                note: pitch,
                velocity: 0,
            });
        }
        let _ = self.plugin.midi_panic();
    }

    fn set_param(&mut self, id: u32, value: f32) -> String {
        let value = value.clamp(0.0, 1.0) as f64;
        let _ = self.plugin.set_parameter(id, value);
        self.plugin
            .format_parameter(id, value)
            .unwrap_or_else(|_| format!("{:.0}%", value * 100.0))
    }
}

#[derive(Clone, Copy)]
struct NoteEvent {
    offset: usize,
    on: bool,
    pitch: u8,
    velocity: u8,
}

#[derive(Clone, Copy)]
struct BlockContext {
    start: f64,
    end: f64,
    beats_per_sample: f64,
    bpm: f64,
    sample_pos: f64,
    frames: usize,
}

struct Voice {
    active: bool,
    released: bool,
    pitch: u8,
    phase: f32,
    freq: f32,
    env: f32,
    velocity: f32,
    pan: f32,
    age: u64,
}

impl Voice {
    fn new() -> Self {
        Self {
            active: false,
            released: false,
            pitch: 60,
            phase: 0.0,
            freq: 261.63,
            env: 0.0,
            velocity: 0.8,
            pan: 0.0,
            age: 0,
        }
    }
}

struct Synth {
    voices: Vec<Voice>,
    sample_rate: f32,
    counter: u64,
    attack_step: f32,
    decay_step: f32,
    release_step: f32,
}

const SUSTAIN: f32 = 0.62;

impl Synth {
    fn new(sample_rate: u32) -> Self {
        let sr = sample_rate as f32;
        Self {
            voices: (0..32).map(|_| Voice::new()).collect(),
            sample_rate: sr,
            counter: 0,
            attack_step: 1.0 / (0.008 * sr).max(1.0),
            decay_step: (1.0 - SUSTAIN) / (0.12 * sr).max(1.0),
            release_step: SUSTAIN / (0.22 * sr).max(1.0),
        }
    }

    fn note_on(&mut self, pitch: u8, velocity: u8) {
        self.counter = self.counter.wrapping_add(1);
        let slot = if let Some(index) = self.voices.iter().position(|voice| !voice.active) {
            index
        } else {
            // Steal the quietest / oldest voice.
            self.voices
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    a.env
                        .partial_cmp(&b.env)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.age.cmp(&b.age))
                })
                .map(|(index, _)| index)
                .unwrap_or(0)
        };

        let freq = 440.0 * 2f32.powf((pitch as f32 - 69.0) / 12.0);
        let pan = ((pitch as f32 - 60.0) / 36.0).clamp(-0.45, 0.45);
        let voice = &mut self.voices[slot];
        *voice = Voice {
            active: true,
            released: false,
            pitch,
            phase: 0.0,
            freq,
            env: 0.0,
            velocity: (velocity as f32 / 127.0).clamp(0.05, 1.0),
            pan,
            age: self.counter,
        };
    }

    fn note_off(&mut self, pitch: u8) {
        for voice in &mut self.voices {
            if voice.active && !voice.released && voice.pitch == pitch {
                voice.released = true;
            }
        }
    }

    fn all_notes_off(&mut self) {
        // Transport stop, loop wrap and note-list edits all use this path.
        // Cut immediately instead of leaving a release tail that would leak
        // into the next loop or into a freshly loaded instrument.
        for voice in &mut self.voices {
            voice.active = false;
            voice.released = false;
            voice.env = 0.0;
        }
    }

    fn render_sample(&mut self) -> (f32, f32) {
        let mut left = 0.0;
        let mut right = 0.0;
        for voice in &mut self.voices {
            if !voice.active {
                continue;
            }

            if voice.released {
                voice.env -= self.release_step;
                if voice.env <= 0.0 {
                    voice.active = false;
                    continue;
                }
            } else if voice.env < 1.0 {
                voice.env += self.attack_step;
                if voice.env >= 1.0 {
                    voice.env = 1.0;
                }
            } else if voice.env > SUSTAIN {
                voice.env -= self.decay_step;
                if voice.env < SUSTAIN {
                    voice.env = SUSTAIN;
                }
            } else {
                voice.env = SUSTAIN;
            }

            // A small sine stack gives a warmer default sound than a bare sine.
            let phase = voice.phase;
            let wave =
                (phase.sin() + 0.32 * (phase * 2.0).sin() + 0.12 * (phase * 3.0).sin()) * 0.62;
            let gain = voice.env * voice.velocity * 0.24;
            let pan_left = 1.0 - voice.pan.max(0.0) * 0.55;
            let pan_right = 1.0 + voice.pan.min(0.0) * 0.55;
            left += wave * gain * pan_left;
            right += wave * gain * pan_right;

            voice.phase += std::f32::consts::TAU * voice.freq / self.sample_rate;
            if voice.phase >= std::f32::consts::TAU {
                voice.phase -= std::f32::consts::TAU;
            }
        }
        (left, right)
    }

    fn render(
        &mut self,
        events: &[NoteEvent],
        frames: usize,
        left: &mut [f32; BLOCK_SIZE],
        right: &mut [f32; BLOCK_SIZE],
    ) {
        let mut cursor = 0;
        for event in events {
            let offset = event.offset.min(frames.saturating_sub(1));
            while cursor < offset {
                let (l, r) = self.render_sample();
                left[cursor] += l;
                right[cursor] += r;
                cursor += 1;
            }
            if event.on {
                self.note_on(event.pitch, event.velocity);
            } else {
                self.note_off(event.pitch);
            }
        }
        while cursor < frames {
            let (l, r) = self.render_sample();
            left[cursor] += l;
            right[cursor] += r;
            cursor += 1;
        }
    }
}

enum Instrument {
    Synth(Synth),
    Vst3(Box<Vst3Instrument>),
}

struct TrackEngine {
    notes: Vec<Note>,
    muted: bool,
    instrument: Instrument,
    active_pitches: [bool; 128],
}

impl TrackEngine {
    fn new(sample_rate: u32) -> Self {
        Self {
            notes: Vec::new(),
            muted: false,
            instrument: Instrument::Synth(Synth::new(sample_rate)),
            active_pitches: [false; 128],
        }
    }

    fn set_notes(&mut self, mut notes: Vec<Note>) {
        notes.retain(|note| {
            note.pitch < 128 && note.length > 0.0 && note.start >= 0.0 && note.start < LOOP_BEATS
        });
        notes.sort_by(|a, b| {
            a.start
                .partial_cmp(&b.start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.notes = notes;
        self.all_notes_off();
    }

    fn all_notes_off(&mut self) {
        let active: Vec<u8> = self
            .active_pitches
            .iter()
            .enumerate()
            .filter_map(|(pitch, active)| active.then_some(pitch as u8))
            .collect();
        match &mut self.instrument {
            Instrument::Synth(synth) => synth.all_notes_off(),
            Instrument::Vst3(vst) => vst.all_notes_off(&active),
        }
        self.active_pitches = [false; 128];
    }

    fn collect_events(
        &self,
        start: f64,
        end: f64,
        beats_per_sample: f64,
        frames: usize,
    ) -> Vec<NoteEvent> {
        let mut events = Vec::with_capacity(8);
        for note in &self.notes {
            let note_end = note.start + note.length;
            if note.start >= start && note.start < end {
                let offset = ((note.start - start) / beats_per_sample).round() as isize;
                events.push(NoteEvent {
                    offset: offset.clamp(0, frames as isize - 1) as usize,
                    on: true,
                    pitch: note.pitch,
                    velocity: note.velocity,
                });
            }
            if note_end >= start && note_end < end {
                let offset = ((note_end - start) / beats_per_sample).round() as isize;
                events.push(NoteEvent {
                    offset: offset.clamp(0, frames as isize - 1) as usize,
                    on: false,
                    pitch: note.pitch,
                    velocity: 0,
                });
            }
        }
        // Note-offs sort before note-ons at the same sample.
        events.sort_by_key(|event| (event.offset, event.on as u8));
        events
    }

    fn render(
        &mut self,
        block: BlockContext,
        left: &mut [f32; BLOCK_SIZE],
        right: &mut [f32; BLOCK_SIZE],
    ) {
        if self.muted {
            return;
        }
        let events =
            self.collect_events(block.start, block.end, block.beats_per_sample, block.frames);
        for event in &events {
            self.active_pitches[event.pitch as usize] = event.on;
        }
        match &mut self.instrument {
            Instrument::Synth(synth) => synth.render(&events, block.frames, left, right),
            Instrument::Vst3(vst) => {
                vst.render(
                    &events,
                    block.frames,
                    block.start,
                    block.bpm,
                    block.sample_pos,
                );
                let Some(left_output) = vst.buffers.outputs.first() else {
                    return;
                };
                let right_output = vst.buffers.outputs.get(1).unwrap_or(left_output);
                for index in 0..block.frames {
                    left[index] += left_output[index];
                    right[index] += right_output[index];
                }
            }
        }
    }
}

fn normalize_loop_position(position: f64) -> f64 {
    if !position.is_finite() {
        return 0.0;
    }
    let position = position.clamp(0.0, LOOP_BEATS);
    if position >= LOOP_BEATS {
        0.0
    } else {
        position
    }
}

fn engine_loop(
    commands: Receiver<Command>,
    events: Sender<EngineEvent>,
    queue: Arc<Mutex<VecDeque<f32>>>,
    shared: Arc<Shared>,
    sample_rate: u32,
) {
    // VST3 plugins use COM on Windows directly or through parameter/editor
    // helpers. Initialize an apartment for this worker thread.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Com::CoInitializeEx(
            std::ptr::null(),
            windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32,
        );
    }

    let mut tracks: Vec<TrackEngine> = (0..TRACK_COUNT)
        .map(|_| TrackEngine::new(sample_rate))
        .collect();
    let mut bpm = DEFAULT_BPM;
    let mut playing = false;
    let mut position = 0.0f64;
    let mut sample_pos = 0.0f64;
    let beats_per_sample = |bpm: f64| bpm / 60.0 / sample_rate as f64;
    let target_frames = (sample_rate as usize * WANTED_BUFFER_MS / 1000).max(BLOCK_SIZE * 2);

    loop {
        while let Ok(command) = commands.try_recv() {
            match command {
                Command::Play => {
                    // Stop still rewinds, but a manual seek while stopped is
                    // preserved so Play starts from the chosen playhead.
                    playing = true;
                    if let Ok(mut queue) = queue.lock() {
                        queue.clear();
                    }
                    for track in &mut tracks {
                        track.all_notes_off();
                    }
                    shared.playing.store(true, Ordering::Relaxed);
                    shared.position.store(position.to_bits(), Ordering::Relaxed);
                }
                Command::Stop => {
                    playing = false;
                    position = 0.0;
                    sample_pos = 0.0;
                    for track in &mut tracks {
                        track.all_notes_off();
                    }
                    if let Ok(mut queue) = queue.lock() {
                        queue.clear();
                    }
                    shared.playing.store(false, Ordering::Relaxed);
                    shared.position.store(0.0f64.to_bits(), Ordering::Relaxed);
                }
                Command::SetBpm(next) => {
                    bpm = next.clamp(MIN_BPM, MAX_BPM);
                }
                Command::Seek(next) => {
                    position = normalize_loop_position(next);
                    sample_pos = position / beats_per_sample(bpm);
                    for track in &mut tracks {
                        track.all_notes_off();
                    }
                    if let Ok(mut queue) = queue.lock() {
                        queue.clear();
                    }
                    shared.position.store(position.to_bits(), Ordering::Relaxed);
                }
                Command::SetNotes(track, notes) => {
                    if let Some(track) = tracks.get_mut(track) {
                        track.set_notes(notes);
                    }
                }
                Command::SetMuted(track, muted) => {
                    if let Some(track) = tracks.get_mut(track) {
                        track.muted = muted;
                        if muted {
                            track.all_notes_off();
                        }
                    }
                }
                Command::LoadPlugin(track_index, path) => {
                    let Some(track) = tracks.get_mut(track_index) else {
                        continue;
                    };
                    track.all_notes_off();
                    match Vst3Instrument::load(&path, sample_rate) {
                        Ok(vst) => {
                            let name = vst.name.clone();
                            let vendor = vst.vendor.clone();
                            let params = collect_params(&vst);
                            track.instrument = Instrument::Vst3(Box::new(vst));
                            let _ = events.send(EngineEvent::PluginLoaded {
                                track: track_index,
                                name,
                                vendor,
                                params,
                            });
                        }
                        Err(error) => {
                            let _ = events.send(EngineEvent::PluginLoadFailed {
                                track: track_index,
                                error,
                            });
                        }
                    }
                }
                Command::UseSynth(track_index) => {
                    if let Some(track) = tracks.get_mut(track_index) {
                        track.all_notes_off();
                        track.instrument = Instrument::Synth(Synth::new(sample_rate));
                        let _ = events.send(EngineEvent::SynthRestored { track: track_index });
                    }
                }
                Command::SetParam(track_index, id, value) => {
                    if let Some(track) = tracks.get_mut(track_index)
                        && let Instrument::Vst3(vst) = &mut track.instrument
                    {
                        let text = vst.set_param(id, value);
                        let _ = events.send(EngineEvent::ParamChanged {
                            track: track_index,
                            id,
                            value: value.clamp(0.0, 1.0),
                            text,
                        });
                    }
                }
                Command::Shutdown => {
                    for track in &mut tracks {
                        track.all_notes_off();
                    }
                    // Tear down plugin COM objects before leaving the apartment.
                    drop(tracks);
                    #[cfg(windows)]
                    unsafe {
                        windows_sys::Win32::System::Com::CoUninitialize();
                    }
                    return;
                }
            }
        }

        if !playing {
            if let Ok(mut queue) = queue.lock()
                && !queue.is_empty()
            {
                queue.clear();
            }
            thread::sleep(Duration::from_millis(8));
            continue;
        }

        let ready_frames = match queue.lock() {
            Ok(queue) => queue.len() / 2,
            Err(poisoned) => poisoned.into_inner().len() / 2,
        };
        if ready_frames >= target_frames {
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        let bps = beats_per_sample(bpm);
        // Trim the last block so the loop boundary lands on an exact sample.
        let frames_to_loop = ((LOOP_BEATS - position) / bps).ceil().max(1.0) as usize;
        let frames = frames_to_loop.min(BLOCK_SIZE);
        let block_end = position + bps * frames as f64;
        let mut left = [0.0f32; BLOCK_SIZE];
        let mut right = [0.0f32; BLOCK_SIZE];

        let block = BlockContext {
            start: position,
            end: block_end,
            beats_per_sample: bps,
            bpm,
            sample_pos,
            frames,
        };
        for track in &mut tracks {
            track.render(block, &mut left, &mut right);
        }

        if let Ok(mut queue) = queue.lock() {
            queue.reserve(frames * 2);
            for index in 0..frames {
                let l = left[index];
                let r = right[index];
                let l = if l.is_finite() {
                    l.clamp(-2.0, 2.0)
                } else {
                    0.0
                };
                let r = if r.is_finite() {
                    r.clamp(-2.0, 2.0)
                } else {
                    0.0
                };
                queue.push_back(l.tanh());
                queue.push_back(r.tanh());
            }
        }

        sample_pos += frames as f64;
        position += bps * frames as f64;

        if position + 1e-9 >= LOOP_BEATS {
            // Start the next block at exactly the top of the loop so downbeat
            // notes are always scheduled.
            position = 0.0;
            for track in &mut tracks {
                track.all_notes_off();
            }
        }

        shared.position.store(position.to_bits(), Ordering::Relaxed);
    }
}

fn collect_params(vst: &Vst3Instrument) -> Vec<ParamInfo> {
    let Ok(parameters) = vst.plugin.get_parameters() else {
        return Vec::new();
    };
    if parameters.len() > MAX_VST_PARAMETERS {
        eprintln!(
            "easy_daw: VST3 plugin reports {} parameters, showing first {MAX_VST_PARAMETERS}",
            parameters.len()
        );
    }

    parameters
        .into_iter()
        .take(MAX_VST_PARAMETERS)
        .enumerate()
        .map(|(index, param)| {
            let value = param.value.clamp(0.0, 1.0);
            let text = vst
                .plugin
                .format_parameter(param.id, value)
                .unwrap_or_else(|_| param.format_value(value));
            ParamInfo {
                id: param.id,
                name: if param.name.trim().is_empty() {
                    format!("Param {}", index + 1)
                } else {
                    param.name
                },
                value: value as f32,
                text,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synth_renders_note_energy() {
        let mut synth = Synth::new(48_000);
        synth.note_on(60, 100);
        let mut left = [0.0f32; BLOCK_SIZE];
        let mut right = [0.0f32; BLOCK_SIZE];
        synth.render(&[], BLOCK_SIZE, &mut left, &mut right);
        assert!(left.iter().any(|sample| sample.abs() > 1e-5));
        assert!(right.iter().any(|sample| sample.abs() > 1e-5));
    }

    #[test]
    fn note_events_are_scheduled() {
        let sample_rate = 48_000.0;
        let bpm = 120.0;
        let beats_per_sample = bpm / 60.0 / sample_rate;
        let block_beats = beats_per_sample * BLOCK_SIZE as f64;

        let mut track = TrackEngine::new(48_000);
        track.set_notes(vec![Note::new(0.0, 0.25, 60), Note::new(0.5, 0.5, 64)]);

        let events = track.collect_events(0.0, block_beats, beats_per_sample, BLOCK_SIZE);
        assert!(events.iter().any(|event| event.on && event.pitch == 60));
        assert!(!events.iter().any(|event| event.pitch == 64));

        let mut left = [0.0f32; BLOCK_SIZE];
        let mut right = [0.0f32; BLOCK_SIZE];
        track.render(
            BlockContext {
                start: 0.0,
                end: block_beats,
                beats_per_sample,
                bpm,
                sample_pos: 0.0,
                frames: BLOCK_SIZE,
            },
            &mut left,
            &mut right,
        );
        assert!(left.iter().any(|sample| sample.abs() > 1e-5));
        assert!(track.active_pitches[60]);
    }

    #[test]
    fn seek_position_is_normalized() {
        assert_eq!(normalize_loop_position(-1.0), 0.0);
        assert_eq!(normalize_loop_position(4.5), 4.5);
        assert_eq!(normalize_loop_position(LOOP_BEATS), 0.0);
        assert_eq!(normalize_loop_position(LOOP_BEATS + 1.0), 0.0);
        assert_eq!(normalize_loop_position(f64::NAN), 0.0);
    }

    #[test]
    #[ignore = "loads a real VST3 plugin from EASY_DAW_TEST_VST3"]
    fn vst3_render_produces_audio() {
        let Ok(path) = std::env::var("EASY_DAW_TEST_VST3") else {
            return;
        };

        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Com::CoInitializeEx(
                std::ptr::null(),
                windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32,
            );
        }

        let peak = {
            let vst = Vst3Instrument::load(Path::new(&path), 48_000).expect("load VST3");
            let mut track = TrackEngine::new(48_000);
            track.instrument = Instrument::Vst3(Box::new(vst));
            track.set_notes(vec![Note::new(0.0, 4.0, 60)]);

            let bps = 120.0 / 60.0 / 48_000.0;
            let mut peak = 0.0f32;
            for block in 0..64 {
                let start = block as f64 * BLOCK_SIZE as f64 * bps;
                let end = start + BLOCK_SIZE as f64 * bps;
                let sample_pos = block as f64 * BLOCK_SIZE as f64;
                let mut left = [0.0f32; BLOCK_SIZE];
                let mut right = [0.0f32; BLOCK_SIZE];
                track.render(
                    BlockContext {
                        start,
                        end,
                        beats_per_sample: bps,
                        bpm: DEFAULT_BPM,
                        sample_pos,
                        frames: BLOCK_SIZE,
                    },
                    &mut left,
                    &mut right,
                );
                for (l, r) in left.iter().zip(right.iter()) {
                    peak = peak.max(l.abs()).max(r.abs());
                }
            }
            peak
        };

        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Com::CoUninitialize();
        }

        assert!(
            peak > 1e-5,
            "plugin rendered silence for a note (peak = {peak})"
        );
    }

    #[test]
    fn note_off_is_scheduled_inside_block() {
        let sample_rate = 48_000.0;
        let bpm = 120.0;
        let beats_per_sample = bpm / 60.0 / sample_rate;
        let block_beats = beats_per_sample * BLOCK_SIZE as f64;

        let mut track = TrackEngine::new(48_000);
        track.set_notes(vec![Note::new(0.0, 0.001, 60)]);
        let events = track.collect_events(0.0, block_beats, beats_per_sample, BLOCK_SIZE);
        assert!(events.iter().any(|event| event.on && event.pitch == 60));
        assert!(events.iter().any(|event| !event.on && event.pitch == 60));
    }
}
