#![cfg_attr(
    all(windows, not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]

mod engine;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Application, Bounds, ClickEvent, Context, CursorStyle, FocusHandle, KeyBinding,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, SharedString,
    Timer, TitlebarOptions, Window, WindowBounds, WindowOptions, actions, canvas, div, point,
    prelude::*, px, quad, rgb, size,
};

use engine::{
    DEFAULT_BPM, EngineEvent, EngineHandle, LOOP_BEATS, MAX_BPM, MIN_BPM, Note, ParamInfo,
    TRACK_COUNT,
};

const ROWS: usize = 24;
const KEYBOARD_WIDTH: f32 = 66.0;
const SNAP: f64 = 0.25;
const DEFAULT_NOTE_LENGTH: f64 = 1.0;
const TAP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TAP_INTERVALS: usize = 4;
const HISTORY_LIMIT: usize = 100;
const ICON_VOLUME: &str = "\u{E767}";
const ICON_MUTE: &str = "\u{E74F}";

const BG: u32 = 0x0D1015;
const PANEL: u32 = 0x151922;
const PANEL_RAISED: u32 = 0x1B202A;
const BORDER: u32 = 0x28303E;
const TEXT: u32 = 0xE7EBF2;
const TEXT_MUTED: u32 = 0x8B95A8;
const GREEN: u32 = 0x45C486;
const RED: u32 = 0xE06C5F;

actions!(easy_daw, [TogglePlayback, Undo, Redo]);

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragMode {
    Move,
    Resize,
}

#[derive(Clone, Copy)]
struct Drag {
    track: usize,
    index: usize,
    mode: DragMode,
    grab_offset: f64,
}

struct Track {
    name: &'static str,
    color: u32,
    muted: bool,
    notes: Vec<Note>,
    plugin: Option<String>,
    vendor: String,
    params: Vec<ParamInfo>,
}

struct GridPaintData {
    notes: Vec<Note>,
    selected_note: Option<usize>,
    base_pitch: i32,
    playhead: f64,
    color: u32,
}

#[derive(Default)]
struct TapTempo {
    // Five taps provide the four most recent timing intervals.
    taps: Vec<Instant>,
}

impl TapTempo {
    fn tap(&mut self, now: Instant) -> Option<f64> {
        if self
            .taps
            .last()
            .is_some_and(|last| now.duration_since(*last) > TAP_TIMEOUT)
        {
            self.taps.clear();
        }

        self.taps.push(now);
        if self.taps.len() > MAX_TAP_INTERVALS + 1 {
            self.taps.remove(0);
        }
        if self.taps.len() < 2 {
            return None;
        }

        let interval_count = self.taps.len() - 1;
        let average_seconds =
            now.duration_since(self.taps[0]).as_secs_f64() / interval_count as f64;
        if average_seconds <= 0.0 {
            return None;
        }
        Some((60.0 / average_seconds).clamp(MIN_BPM, MAX_BPM))
    }
}

#[derive(Clone, Debug, PartialEq)]
struct EditSnapshot {
    tracks: Vec<Vec<Note>>,
    bpm: f64,
}

#[derive(Default)]
struct EditHistory {
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
}

impl EditHistory {
    fn record(&mut self, before: EditSnapshot, current: &EditSnapshot) {
        if before == *current {
            return;
        }

        self.undo_stack.push(before);
        if self.undo_stack.len() > HISTORY_LIMIT {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn undo(&mut self, current: &EditSnapshot) -> Option<EditSnapshot> {
        let target = self.undo_stack.pop()?;
        self.redo_stack.push(current.clone());
        Some(target)
    }

    fn redo(&mut self, current: &EditSnapshot) -> Option<EditSnapshot> {
        let target = self.redo_stack.pop()?;
        self.undo_stack.push(current.clone());
        Some(target)
    }
}

struct DawApp {
    engine: EngineHandle,
    tracks: Vec<Track>,
    selected: usize,
    selected_note: Option<usize>,
    bpm: f64,
    tap_tempo: TapTempo,
    history: EditHistory,
    pending_edit: Option<EditSnapshot>,
    playing: bool,
    position: f64,
    octave_shift: i32,
    drag: Option<Drag>,
    playhead_drag: bool,
    grid_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    grid_mouse_position: Option<Point<Pixels>>,
    status: Option<String>,
    status_is_error: bool,
    focus_handle: FocusHandle,
    sample_rate: u32,
}

impl DawApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let engine = EngineHandle::new();
        let sample_rate = engine.sample_rate;
        let mut tracks = default_tracks();
        for (index, track) in tracks.iter().enumerate() {
            engine.set_notes(index, track.notes.clone());
        }
        engine.set_bpm(DEFAULT_BPM);

        let (status, status_is_error) = match &engine.audio_error {
            Some(error) => (Some(format!("Audio unavailable: {error}")), true),
            None => (None, false),
        };

        let focus_handle = cx.focus_handle();
        let mut app = Self {
            engine,
            tracks: {
                // Keep the helper's notes in sync with the engine.
                for track in &mut tracks {
                    track.notes.sort_by(|a, b| {
                        a.start
                            .partial_cmp(&b.start)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                }
                tracks
            },
            selected: 0,
            selected_note: None,
            bpm: DEFAULT_BPM,
            tap_tempo: TapTempo::default(),
            history: EditHistory::default(),
            pending_edit: None,
            playing: false,
            position: 0.0,
            octave_shift: 0,
            drag: None,
            playhead_drag: false,
            grid_bounds: Rc::new(RefCell::new(None)),
            grid_mouse_position: None,
            status,
            status_is_error,
            focus_handle: focus_handle.clone(),
            sample_rate,
        };

        window.focus(&focus_handle);
        app.spawn_ticker(cx);

        // Optional convenience for testing / command-line users:
        // `easy_daw C:\...\Instrument.vst3` loads a VST3 instrument on
        // track 1 at startup.
        if let Some(path) = std::env::args_os().nth(1).map(PathBuf::from)
            && path.exists()
        {
            app.status = Some(format!("Loading {} …", path.display()));
            app.status_is_error = false;
            app.engine.load_plugin(0, path);
        }

        app
    }

    fn spawn_ticker(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                Timer::after(Duration::from_millis(33)).await;
                if this
                    .update(cx, |this, cx| {
                        this.poll_engine(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn poll_engine(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;

        while let Some(event) = self.engine.try_recv_event() {
            changed = true;
            match event {
                EngineEvent::PluginLoaded {
                    track,
                    name,
                    vendor,
                    params,
                } => {
                    if let Some(track) = self.tracks.get_mut(track) {
                        track.plugin = Some(name.clone());
                        track.vendor = vendor;
                        track.params = params;
                    }
                    self.status = Some(format!("Loaded VST3 instrument: {name}"));
                    self.status_is_error = false;
                }
                EngineEvent::PluginLoadFailed { track, error } => {
                    let track_name = self
                        .tracks
                        .get(track)
                        .map(|track| track.name)
                        .unwrap_or("track");
                    self.status = Some(format!("Could not load plugin on {track_name}: {error}"));
                    self.status_is_error = true;
                }
                EngineEvent::SynthRestored { track } => {
                    if let Some(track) = self.tracks.get_mut(track) {
                        track.plugin = None;
                        track.vendor.clear();
                        track.params.clear();
                    }
                    self.status = Some("Built-in synth restored".to_string());
                    self.status_is_error = false;
                }
                EngineEvent::ParamChanged {
                    track,
                    id,
                    value,
                    text,
                } => {
                    if let Some(track) = self.tracks.get_mut(track)
                        && let Some(param) = track.params.iter_mut().find(|param| param.id == id)
                    {
                        param.value = value;
                        param.text = text;
                    }
                }
            }
        }

        let playing = self.engine.is_playing();
        let position = self.engine.position();
        if playing != self.playing {
            self.playing = playing;
            changed = true;
        }
        if (position - self.position).abs() > 0.000_001 || (!playing && self.position != 0.0) {
            self.position = position;
            changed = true;
        }

        if changed {
            cx.notify();
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing || self.engine.is_playing() {
            self.engine.stop();
            self.playing = false;
            self.position = 0.0;
            self.status = Some("Stopped".to_string());
            self.status_is_error = false;
        } else {
            self.engine.play();
            self.playing = true;
            self.position = self.engine.position();
            self.status = Some(format!("Playing · {:.0} BPM · 4 bar loop", self.bpm));
            self.status_is_error = false;
        }
        cx.notify();
    }

    fn set_bpm(&mut self, bpm: f64) {
        self.bpm = bpm.clamp(MIN_BPM, MAX_BPM);
        self.engine.set_bpm(self.bpm);
    }

    fn edit_snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            tracks: self
                .tracks
                .iter()
                .map(|track| track.notes.clone())
                .collect(),
            bpm: self.bpm,
        }
    }

    fn begin_edit(&mut self) {
        if self.pending_edit.is_none() {
            self.pending_edit = Some(self.edit_snapshot());
        }
    }

    fn finish_edit(&mut self) {
        let Some(before) = self.pending_edit.take() else {
            return;
        };
        let current = self.edit_snapshot();
        self.history.record(before, &current);
    }

    fn restore_edit(&mut self, snapshot: EditSnapshot) {
        let EditSnapshot { tracks, bpm } = snapshot;
        self.drag = None;
        self.selected_note = None;
        self.pending_edit = None;

        for (track, notes) in self.tracks.iter_mut().zip(tracks) {
            track.notes = notes;
        }
        for (index, track) in self.tracks.iter().enumerate() {
            self.engine.set_notes(index, track.notes.clone());
        }
        self.set_bpm(bpm);
    }

    fn undo_edit(&mut self, cx: &mut Context<Self>) {
        self.finish_edit();
        let current = self.edit_snapshot();
        if let Some(snapshot) = self.history.undo(&current) {
            self.restore_edit(snapshot);
            self.status = Some("Undid last edit".to_string());
        } else {
            self.status = Some("Nothing to undo".to_string());
        }
        self.status_is_error = false;
        cx.notify();
    }

    fn redo_edit(&mut self, cx: &mut Context<Self>) {
        self.finish_edit();
        let current = self.edit_snapshot();
        if let Some(snapshot) = self.history.redo(&current) {
            self.restore_edit(snapshot);
            self.status = Some("Redid last edit".to_string());
        } else {
            self.status = Some("Nothing to redo".to_string());
        }
        self.status_is_error = false;
        cx.notify();
    }

    fn adjust_bpm(&mut self, delta: f64, cx: &mut Context<Self>) {
        self.begin_edit();
        self.set_bpm(self.bpm + delta);
        self.finish_edit();
        cx.notify();
    }

    fn tap_bpm(&mut self, cx: &mut Context<Self>) {
        if let Some(bpm) = self.tap_tempo.tap(Instant::now()) {
            self.begin_edit();
            self.set_bpm((bpm * 10.0).round() / 10.0);
            self.finish_edit();
            self.status = Some(format!("Tap tempo · {:.1} BPM", self.bpm));
        } else {
            self.status = Some("Tap again to set BPM".to_string());
        }
        self.status_is_error = false;
        cx.notify();
    }

    fn shift_octave(&mut self, delta: i32, cx: &mut Context<Self>) {
        self.octave_shift = (self.octave_shift + delta).clamp(-1, 3);
        cx.notify();
    }

    fn base_pitch(&self) -> i32 {
        48 + self.octave_shift * 12
    }

    fn top_pitch(&self) -> i32 {
        self.base_pitch() + ROWS as i32 - 1
    }

    fn set_notes(&mut self, track: usize) {
        if let Some(notes) = self.tracks.get(track).map(|track| track.notes.clone()) {
            self.engine.set_notes(track, notes);
        }
    }

    fn playhead_hit(&self, position: Point<Pixels>) -> bool {
        let Some(bounds) = *self.grid_bounds.borrow() else {
            return false;
        };
        let width = f32::from(bounds.size.width);
        let height = f32::from(bounds.size.height);
        let x = f32::from(position.x - bounds.origin.x);
        let y = f32::from(position.y - bounds.origin.y);
        if width <= 0.0 || height <= 0.0 || y < 0.0 || y >= height {
            return false;
        }
        let playhead_x = (self.position / LOOP_BEATS) as f32 * width;
        (x - playhead_x).abs() <= 6.0
    }

    fn seek_playhead(&mut self, position: Point<Pixels>) {
        let Some(bounds) = *self.grid_bounds.borrow() else {
            return;
        };
        let width = f32::from(bounds.size.width);
        if width <= 0.0 {
            return;
        }
        let x = f32::from(position.x - bounds.origin.x);
        let beat = ((x / width) as f64 * LOOP_BEATS).clamp(0.0, LOOP_BEATS - 1e-6);
        self.engine.seek(beat);
        self.position = beat;
    }

    fn grid_point(&self, position: Point<Pixels>) -> Option<(f64, i32)> {
        let bounds = (*self.grid_bounds.borrow())?;
        let x = f32::from(position.x - bounds.origin.x);
        let y = f32::from(position.y - bounds.origin.y);
        let width = f32::from(bounds.size.width);
        let height = f32::from(bounds.size.height);
        if width <= 0.0 || height <= 0.0 || x < 0.0 || y < 0.0 || x >= width || y >= height {
            return None;
        }
        let beat = (x / width) as f64 * LOOP_BEATS;
        let row = ((y / height) * ROWS as f32).floor() as i32;
        let pitch = self.top_pitch() - row.clamp(0, ROWS as i32 - 1);
        Some((beat, pitch))
    }

    fn note_at(&self, beat: f64, pitch: i32) -> Option<usize> {
        self.tracks[self.selected]
            .notes
            .iter()
            .enumerate()
            .rev()
            .find(|(_, note)| {
                note.pitch as i32 == pitch && beat >= note.start && beat < note.start + note.length
            })
            .map(|(index, _)| index)
    }

    fn grid_cursor(&self) -> CursorStyle {
        if self.playhead_drag {
            return CursorStyle::ResizeLeftRight;
        }
        if let Some(drag) = self.drag {
            return match drag.mode {
                DragMode::Move => CursorStyle::ClosedHand,
                DragMode::Resize => CursorStyle::ResizeLeftRight,
            };
        }

        let Some(position) = self.grid_mouse_position else {
            return CursorStyle::Crosshair;
        };
        if self.playhead_hit(position) {
            return CursorStyle::ResizeLeftRight;
        }

        let Some((beat, pitch)) = self.grid_point(position) else {
            return CursorStyle::Crosshair;
        };
        let Some(index) = self.note_at(beat, pitch) else {
            return CursorStyle::Crosshair;
        };
        let Some(bounds) = *self.grid_bounds.borrow() else {
            return CursorStyle::Crosshair;
        };

        let note = self.tracks[self.selected].notes[index];
        let local_x = f32::from(position.x - bounds.origin.x);
        match note_drag_mode(note, local_x, f32::from(bounds.size.width)) {
            DragMode::Move => CursorStyle::OpenHand,
            DragMode::Resize => CursorStyle::ResizeLeftRight,
        }
    }

    fn grid_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.grid_mouse_position = Some(event.position);

        if event.button == MouseButton::Left && self.playhead_hit(event.position) {
            self.playhead_drag = true;
            self.drag = None;
            self.selected_note = None;
            self.seek_playhead(event.position);
            cx.notify();
            return;
        }

        let Some((beat, pitch)) = self.grid_point(event.position) else {
            return;
        };

        if event.button == MouseButton::Right {
            if let Some(index) = self.note_at(beat, pitch) {
                self.begin_edit();
                self.tracks[self.selected].notes.remove(index);
                self.selected_note = None;
                self.drag = None;
                self.set_notes(self.selected);
                self.finish_edit();
                cx.notify();
            }
            return;
        }

        if event.button != MouseButton::Left {
            return;
        }

        if let Some(index) = self.note_at(beat, pitch) {
            self.begin_edit();
            self.selected_note = Some(index);
            let note = self.tracks[self.selected].notes[index];
            let Some(bounds) = *self.grid_bounds.borrow() else {
                return;
            };
            let width = f32::from(bounds.size.width);
            let local_x = f32::from(event.position.x - bounds.origin.x);
            self.drag = Some(Drag {
                track: self.selected,
                index,
                mode: note_drag_mode(note, local_x, width),
                grab_offset: beat - note.start,
            });
            cx.notify();
            return;
        }

        self.begin_edit();
        let start = snap(beat).clamp(0.0, LOOP_BEATS - SNAP);
        let length = DEFAULT_NOTE_LENGTH.clamp(SNAP, LOOP_BEATS - start);
        let note = Note::new(start, length, pitch.clamp(0, 127) as u8);
        self.tracks[self.selected].notes.push(note);
        let index = self.tracks[self.selected].notes.len() - 1;
        self.selected_note = Some(index);
        self.drag = Some(Drag {
            track: self.selected,
            index,
            mode: DragMode::Move,
            grab_offset: beat - start,
        });
        self.set_notes(self.selected);
        cx.notify();
    }

    fn grid_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let previous_cursor = self.grid_cursor();
        self.grid_mouse_position = Some(event.position);

        if self.playhead_drag {
            self.seek_playhead(event.position);
            cx.notify();
            return;
        }

        let Some(drag) = self.drag else {
            if self.grid_cursor() != previous_cursor {
                cx.notify();
            }
            return;
        };
        let Some((beat, pitch)) = self.grid_point(event.position) else {
            return;
        };
        if drag.track >= self.tracks.len() {
            return;
        }
        let Some(note) = self.tracks[drag.track].notes.get_mut(drag.index) else {
            return;
        };

        match drag.mode {
            DragMode::Move => {
                let start = snap(beat - drag.grab_offset).clamp(0.0, LOOP_BEATS - note.length);
                note.start = start;
                note.pitch = pitch.clamp(0, 127) as u8;
            }
            DragMode::Resize => {
                let end = snap(beat).clamp(note.start + SNAP, LOOP_BEATS);
                note.length = end - note.start;
            }
        }

        self.set_notes(drag.track);
        cx.notify();
    }

    fn grid_mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        self.grid_mouse_position = Some(event.position);

        if self.playhead_drag {
            self.playhead_drag = false;
            cx.notify();
            return;
        }

        let was_dragging = self.drag.take().is_some();
        self.finish_edit();
        if was_dragging {
            cx.notify();
        }
    }

    fn select_track(&mut self, track: usize, cx: &mut Context<Self>) {
        if self.selected != track {
            self.selected = track;
            self.selected_note = None;
            self.drag = None;
            cx.notify();
        }
    }

    fn toggle_mute(&mut self, track_index: usize, cx: &mut Context<Self>) {
        if let Some(track) = self.tracks.get_mut(track_index) {
            track.muted = !track.muted;
            let muted = track.muted;
            self.engine.set_muted(track_index, muted);
        }
        cx.notify();
    }

    fn adjust_param(&mut self, track_index: usize, id: u32, delta: f32, cx: &mut Context<Self>) {
        if let Some(track) = self.tracks.get_mut(track_index)
            && let Some(param) = track.params.iter_mut().find(|param| param.id == id)
        {
            param.value = (param.value + delta).clamp(0.0, 1.0);
            let value = param.value;
            self.engine.set_param(track_index, id, value);
            cx.notify();
        }
    }

    fn load_vst3(&mut self, cx: &mut Context<Self>) {
        let track = self.selected;
        let track_name = self.tracks[track].name;
        self.status = Some(format!("Choose a VST3 bundle for {track_name} …"));
        self.status_is_error = false;

        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Load VST3".into()),
        });
        cx.spawn(async move |this, cx| {
            let selected = match selection.await {
                Ok(Ok(Some(mut paths))) => paths.drain(..).next(),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    this.update(cx, |this, cx| {
                        this.status = Some(format!("Could not open VST3 picker: {error}"));
                        this.status_is_error = true;
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.status = Some(format!("VST3 picker closed unexpectedly: {error}"));
                        this.status_is_error = true;
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };

            this.update(cx, |this, cx| {
                let Some(path) = selected else {
                    this.status = Some("VST3 selection cancelled".to_string());
                    this.status_is_error = false;
                    cx.notify();
                    return;
                };
                if !is_vst3_path(&path) {
                    this.status = Some("Select a .vst3 bundle folder".to_string());
                    this.status_is_error = true;
                    cx.notify();
                    return;
                }

                this.engine.load_plugin(track, path.clone());
                let file = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                this.status = Some(format!("Loading {file} …"));
                this.status_is_error = false;
                cx.notify();
            })
            .ok();
        })
        .detach();

        cx.notify();
    }

    fn use_synth(&mut self, cx: &mut Context<Self>) {
        self.engine.use_synth(self.selected);
        cx.notify();
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let playing = self.playing;
        let position = format_position(self.position);
        let play_label = if playing { "■  Stop" } else { "▶  Play" };
        let audio_ok = self.engine.audio_error.is_none();

        div()
            .flex_none()
            .h(px(62.0))
            .w_full()
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .bg(rgb(PANEL))
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(small_button("undo", "UNDO", cx, |this, cx| {
                                this.undo_edit(cx)
                            }))
                            .child(small_button("redo", "REDO", cx, |this, cx| {
                                this.redo_edit(cx)
                            })),
                    )
                    .child(action_button(
                        "transport-toggle",
                        play_label,
                        if playing {
                            ButtonKind::Danger
                        } else {
                            ButtonKind::Primary
                        },
                        cx,
                        |this, cx| this.toggle_play(cx),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .w(px(92.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("POSITION"),
                            )
                            .child(
                                div()
                                    .text_lg()
                                    .font_family("Consolas")
                                    .text_color(rgb(TEXT))
                                    .child(position),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child("BPM"))
                            .child(small_button("bpm-down", "−", cx, |this, cx| {
                                this.adjust_bpm(-2.0, cx)
                            }))
                            .child(
                                div()
                                    .w(px(42.0))
                                    .text_center()
                                    .text_lg()
                                    .font_family("Consolas")
                                    .child(format!("{:.0}", self.bpm)),
                            )
                            .child(small_button("bpm-up", "+", cx, |this, cx| {
                                this.adjust_bpm(2.0, cx)
                            }))
                            .child(small_button("tap-tempo", "TAP", cx, |this, cx| {
                                this.tap_bpm(cx)
                            })),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_full()
                            .border_1()
                            .border_color(rgb(0x35507A))
                            .bg(rgb(0x1A2A42))
                            .text_xs()
                            .text_color(rgb(0x9FC4FF))
                            .child("LOOP · 4 BARS"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(8.0)).rounded_full().bg(rgb(if audio_ok {
                        GREEN
                    } else {
                        RED
                    })))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(if audio_ok { TEXT_MUTED } else { RED }))
                                    .child(if audio_ok {
                                        format!("{:.1} kHz", self.sample_rate as f32 / 1000.0)
                                    } else {
                                        "audio offline".to_string()
                                    }),
                            )
                            .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(
                                if audio_ok {
                                    "WASAPI · 64-bit"
                                } else {
                                    "check audio device"
                                },
                            )),
                    ),
            )
    }

    fn render_track_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = div()
            .flex_none()
            .w(px(238.0))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(PANEL))
            .border_r_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex_none()
                    .h(px(48.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_MUTED))
                            .child("TRACKS"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family("Consolas")
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("{TRACK_COUNT:02}")),
                    ),
            );

        for (index, track) in self.tracks.iter().enumerate() {
            let selected = index == self.selected;
            let name = track.name;
            let color = track.color;
            let muted = track.muted;
            let instrument = match &track.plugin {
                Some(plugin) => plugin.clone(),
                None => "Built-in Synth".to_string(),
            };
            let note_count = track.notes.len();

            panel = panel.child(
                div()
                    .id(SharedString::from(format!("track-{index}")))
                    .mx_2()
                    .mt_2()
                    .px_2()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(if selected { color } else { BORDER }))
                    .bg(rgb(if selected { PANEL_RAISED } else { 0x181C25 }))
                    .cursor_pointer()
                    .hover(|this| this.bg(rgb(0x202632)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_track(index, cx);
                    }))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(px(3.0)).h(px(36.0)).rounded_full().bg(rgb(color)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(name),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family("Consolas")
                                            .text_color(rgb(TEXT_MUTED))
                                            .child(format!("{note_count}")),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .truncate()
                                    .child(instrument),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("mute-{index}")))
                            .flex_none()
                            .size(px(24.0))
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(if muted { 0x713A34 } else { BORDER }))
                            .bg(rgb(if muted { 0x40231F } else { 0x202632 }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family("Segoe MDL2 Assets")
                            .text_size(px(14.0))
                            .text_color(rgb(if muted { RED } else { TEXT_MUTED }))
                            .cursor_pointer()
                            .hover(move |this| {
                                this.bg(rgb(if muted { 0x4A2A25 } else { 0x2A3140 }))
                            })
                            .child(if muted { ICON_MUTE } else { ICON_VOLUME })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.toggle_mute(index, cx);
                            })),
                    ),
            );
        }

        panel.child(div().flex_1()).child(
            div()
                .flex_none()
                .p_3()
                .border_t_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_MUTED))
                        .child("Select a track, then load a VST3 instrument from the inspector."),
                ),
        )
    }

    fn render_piano_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let track = &self.tracks[self.selected];
        let track_name = track.name;
        let color = track.color;
        let base = self.base_pitch();
        let top = self.top_pitch();
        let range_label = format!("{} – {}", note_name(base), note_name(top));

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(0x0E1117))
            .child(
                div()
                    .flex_none()
                    .h(px(56.0))
                    .px_4()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .child(div().flex_none().size(px(10.0)).rounded_full().bg(rgb(color)))
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(format!("{track_name} · Piano Roll")),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Click to add · drag to move · drag right edge to resize · right-click to delete"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(small_button("octave-down", "OCT −", cx, |this, cx| {
                                this.shift_octave(-1, cx)
                            }))
                            .child(
                                div()
                                    .w(px(86.0))
                                    .text_center()
                                    .text_xs()
                                    .font_family("Consolas")
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(range_label),
                            )
                            .child(small_button("octave-up", "OCT +", cx, |this, cx| {
                                this.shift_octave(1, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(self.render_ruler())
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .flex()
                            .child(self.render_keyboard())
                            .child(self.render_grid(cx)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("1/16 snap · 4 bar loop · notes follow the selected track"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(if self.playing {
                                        "playing"
                                    } else {
                                        "press play to audition"
                                    }),
                            ),
                    ),
            )
    }

    fn render_ruler(&self) -> impl IntoElement {
        let mut ruler = div()
            .flex_none()
            .h(px(28.0))
            .w_full()
            .flex()
            .child(div().flex_none().w(px(KEYBOARD_WIDTH)));

        let mut grid = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .rounded_t_md()
            .overflow_hidden();
        for bar in 0..4 {
            grid = grid.child(
                div()
                    .flex_1()
                    .h_full()
                    .border_l_1()
                    .border_color(rgb(if bar == 0 { 0x354158 } else { 0x2A3342 }))
                    .pl_2()
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_family("Consolas")
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!("{}", bar + 1)),
            );
        }
        ruler = ruler.child(grid);
        ruler
    }

    fn render_keyboard(&self) -> impl IntoElement {
        let base = self.base_pitch();
        let mut keyboard = div()
            .flex_none()
            .w(px(KEYBOARD_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .rounded_l_md()
            .overflow_hidden()
            .border_r_1()
            .border_color(rgb(BORDER));

        for row in 0..ROWS {
            let pitch = base + (ROWS as i32 - 1 - row as i32);
            let is_black = matches!(pitch.rem_euclid(12), 1 | 3 | 6 | 8 | 10);
            let is_c = pitch.rem_euclid(12) == 0;
            keyboard = keyboard.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr_2()
                    .border_b_1()
                    .border_color(rgb(0x0F131A))
                    .bg(rgb(if is_black {
                        0x10151C
                    } else if is_c {
                        0x38465A
                    } else {
                        0x29313E
                    }))
                    .text_xs()
                    .text_color(rgb(if is_c { TEXT } else { TEXT_MUTED }))
                    .child(if is_c {
                        note_name(pitch)
                    } else {
                        String::new()
                    }),
            );
        }
        keyboard
    }

    fn render_grid(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let track = &self.tracks[self.selected];
        let data = GridPaintData {
            notes: track.notes.clone(),
            selected_note: self.selected_note,
            base_pitch: self.base_pitch(),
            playhead: self.position,
            color: track.color,
        };
        let bounds_slot = self.grid_bounds.clone();

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .relative()
            .cursor(self.grid_cursor())
            .child(
                canvas(
                    move |bounds, _, _| {
                        *bounds_slot.borrow_mut() = Some(bounds);
                    },
                    move |bounds, _, window, _| {
                        paint_piano_roll(bounds, &data, window);
                    },
                )
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.grid_mouse_down(event, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.grid_mouse_down(event, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.grid_mouse_move(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    this.grid_mouse_up(event, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    this.grid_mouse_up(event, cx);
                }),
            )
    }

    fn render_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let track = &self.tracks[self.selected];
        let track_name = track.name;
        let color = track.color;
        let plugin = track.plugin.clone();
        let vendor = track.vendor.clone();
        let params = track.params.clone();
        let is_vst3 = plugin.is_some();
        let instrument_name = plugin
            .clone()
            .unwrap_or_else(|| "Built-in Synth".to_string());
        let selected = self.selected;

        let mut panel =
            div()
                .flex_none()
                .w(px(308.0))
                .h_full()
                .flex()
                .flex_col()
                .bg(rgb(PANEL))
                .border_l_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .flex_none()
                        .h(px(48.0))
                        .px_3()
                        .flex()
                        .items_center()
                        .justify_between()
                        .border_b_1()
                        .border_color(rgb(BORDER))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(TEXT_MUTED))
                                .child("INSTRUMENT"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family("Consolas")
                                .text_color(rgb(TEXT_MUTED))
                                .child(format!("{:02}", selected + 1)),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .p_3()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(BORDER))
                                .bg(rgb(PANEL_RAISED))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(div().size(px(8.0)).rounded_full().bg(rgb(color)))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .truncate()
                                                .child(instrument_name),
                                        ),
                                )
                                .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(
                                    if is_vst3 {
                                        format!("VST3 instrument · {}", vendor_or_fallback(&vendor))
                                    } else {
                                        "Internal polyphonic synth · 32 voices · ADSR".to_string()
                                    },
                                ))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0x6E788A))
                                        .child(format!("Track: {track_name}")),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(div().flex_1().child(action_button(
                                    "load-vst3",
                                    "Load VST3…",
                                    ButtonKind::Primary,
                                    cx,
                                    |this, cx| this.load_vst3(cx),
                                )))
                                .child(div().flex_1().child(action_button(
                                    "use-synth",
                                    "Use Synth",
                                    ButtonKind::Secondary,
                                    cx,
                                    |this, cx| this.use_synth(cx),
                                ))),
                        ),
                )
                .child(div().flex_none().h(px(1.0)).bg(rgb(BORDER)));

        if is_vst3 {
            panel = panel.child(
                div()
                    .flex_none()
                    .h(px(34.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_MUTED))
                            .child("PARAMETERS"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family("Consolas")
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("{}", params.len())),
                    ),
            );

            if params.is_empty() {
                panel = panel.child(
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(rgb(TEXT_MUTED))
                        .child("This plugin does not expose any parameters. Its built-in editor window is not embedded in this minimal host."),
                );
            } else {
                let shown: Vec<ParamInfo> = params.iter().take(60).cloned().collect();
                let remaining = params.len().saturating_sub(shown.len());
                let mut list = div()
                    .id("parameter-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_3()
                    .pb_3();

                for param in shown {
                    let value = param.value;
                    let text = if param.text.trim().is_empty() {
                        format!("{:.0}%", value * 100.0)
                    } else {
                        param.text.clone()
                    };
                    let id = param.id;
                    let name = param.name.clone();
                    let base_id = format!("param-{selected}-{id}");

                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .h(px(25.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(rgb(TEXT))
                                    .child(name),
                            )
                            .child(tiny_button(
                                format!("{base_id}-dec"),
                                "−",
                                cx,
                                move |this, cx| this.adjust_param(selected, id, -0.02, cx),
                            ))
                            .child(
                                div()
                                    .w(px(68.0))
                                    .text_right()
                                    .truncate()
                                    .text_xs()
                                    .font_family("Consolas")
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(text),
                            )
                            .child(tiny_button(
                                format!("{base_id}-inc"),
                                "+",
                                cx,
                                move |this, cx| this.adjust_param(selected, id, 0.02, cx),
                            )),
                    );
                }

                if remaining > 0 {
                    list = list.child(
                        div()
                            .pt_2()
                            .text_xs()
                            .text_color(rgb(0x6E788A))
                            .child(format!("{remaining} more parameters not shown")),
                    );
                }

                panel = panel.child(list).child(
                    div()
                        .flex_none()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(rgb(BORDER))
                        .text_xs()
                        .text_color(rgb(0x6E788A))
                        .child("Minimal host: plugin editor windows are not embedded."),
                );
            }
        } else {
            panel = panel.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(0x2A3B31))
                            .bg(rgb(0x17231D))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(GREEN))
                                    .child("READY TO PLAY"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("A small additive sine synth is standing in for a VST instrument. Press Play and add notes in the piano roll."),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child("VST3 instruments: click Load VST3… and select a 64-bit .vst3 bundle folder. VST2 plugins are not supported by this minimal host."),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x6E788A))
                            .child("Parameters of loaded plugins appear here as small step controls, because embedding native editor windows is out of scope."),
                    ),
            );
        }

        panel.child(
            div()
                .flex_none()
                .p_3()
                .border_t_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .max_h(px(34.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(if self.status_is_error {
                            RED
                        } else {
                            TEXT_MUTED
                        }))
                        .child(self.status.clone().unwrap_or_else(|| "Ready".to_string())),
                ),
        )
    }

    fn render_status_bar(&self) -> impl IntoElement {
        div()
            .flex_none()
            .h(px(26.0))
            .w_full()
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .bg(rgb(0x10141B))
            .border_t_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("SPACE play/stop · Ctrl+Z undo · Ctrl+Shift+Z redo"),
            )
            .child(
                div()
                    .max_w(px(760.0))
                    .truncate()
                    .text_xs()
                    .font_family("Consolas")
                    .text_color(rgb(if self.status_is_error {
                        RED
                    } else {
                        TEXT_MUTED
                    }))
                    .child(
                        self.status
                            .clone()
                            .unwrap_or_else(|| "easy_daw 0.1".to_string()),
                    ),
            )
    }
}

impl Render for DawApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &TogglePlayback, _, cx| {
                this.toggle_play(cx);
            }))
            .on_action(cx.listener(|this, _: &Undo, _, cx| {
                this.undo_edit(cx);
            }))
            .on_action(cx.listener(|this, _: &Redo, _, cx| {
                this.redo_edit(cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Segoe UI")
            .child(self.render_top_bar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.render_track_panel(cx))
                    .child(self.render_piano_panel(cx))
                    .child(self.render_inspector(cx)),
            )
            .child(self.render_status_bar())
    }
}

fn action_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    cx: &mut Context<DawApp>,
    on_click: impl Fn(&mut DawApp, &mut Context<DawApp>) + 'static,
) -> impl IntoElement {
    let (bg, hover, border, fg) = match kind {
        ButtonKind::Primary => (0x2F6BDD, 0x3A79EE, 0x4C86F5, 0xFFFFFF),
        ButtonKind::Secondary => (0x232A36, 0x2C3544, 0x354052, 0xDCE2EC),
        ButtonKind::Danger => (0x8A3A2F, 0x9D4638, 0xB05343, 0xFFFFFF),
    };
    let label: SharedString = label.into();

    div()
        .id(id.into())
        .h(px(32.0))
        .min_w(px(68.0))
        .px_3()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .border_1()
        .border_color(rgb(border))
        .bg(rgb(bg))
        .text_sm()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(rgb(fg))
        .cursor_pointer()
        .hover(move |this| this.bg(rgb(hover)))
        .active(|this| this.opacity(0.82))
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this, cx);
        }))
}

fn small_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    cx: &mut Context<DawApp>,
    on_click: impl Fn(&mut DawApp, &mut Context<DawApp>) + 'static,
) -> impl IntoElement {
    let label: SharedString = label.into();
    div()
        .id(id.into())
        .h(px(26.0))
        .px_2()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(rgb(0x344052))
        .bg(rgb(0x202632))
        .text_xs()
        .text_color(rgb(TEXT))
        .cursor_pointer()
        .hover(|this| this.bg(rgb(0x2A3342)))
        .active(|this| this.opacity(0.82))
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this, cx);
        }))
}

fn tiny_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    cx: &mut Context<DawApp>,
    on_click: impl Fn(&mut DawApp, &mut Context<DawApp>) + 'static,
) -> impl IntoElement {
    let label: SharedString = label.into();
    div()
        .id(id.into())
        .flex_none()
        .size(px(20.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_xs()
        .border_1()
        .border_color(rgb(0x344052))
        .bg(rgb(0x202632))
        .text_xs()
        .text_color(rgb(TEXT))
        .cursor_pointer()
        .hover(|this| this.bg(rgb(0x2A3342)))
        .active(|this| this.opacity(0.82))
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this, cx);
        }))
}

fn paint_piano_roll(bounds: Bounds<Pixels>, data: &GridPaintData, window: &mut Window) {
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let row_height = height / ROWS as f32;

    // Row backgrounds.
    for row in 0..ROWS {
        let pitch = data.base_pitch + (ROWS as i32 - 1 - row as i32);
        let is_black = matches!(pitch.rem_euclid(12), 1 | 3 | 6 | 8 | 10);
        let fill = if is_black {
            rgb(0x11161E)
        } else {
            rgb(0x161C26)
        };
        let row_bounds = Bounds {
            origin: point(
                bounds.origin.x,
                bounds.origin.y + px(row as f32 * row_height),
            ),
            size: size(px(width), px(row_height)),
        };
        window.paint_quad(quad(
            row_bounds,
            px(0.0),
            fill,
            px(0.0),
            rgb(0x000000),
            Default::default(),
        ));
    }

    // Horizontal octave separators.
    for row in 0..=ROWS {
        let pitch = data.base_pitch + (ROWS as i32 - row as i32);
        let is_c = pitch.rem_euclid(12) == 0;
        let line_bounds = Bounds {
            origin: point(
                bounds.origin.x,
                bounds.origin.y + px(row as f32 * row_height),
            ),
            size: size(px(width), px(1.0)),
        };
        window.paint_quad(quad(
            line_bounds,
            px(0.0),
            rgb(if is_c { 0x3B475C } else { 0x1B222D }),
            px(0.0),
            rgb(0x000000),
            Default::default(),
        ));
    }

    // Vertical 1/16 grid.
    let sixteenths = (LOOP_BEATS * 4.0) as i32;
    for step in 0..=sixteenths {
        let x = width * step as f32 / sixteenths as f32;
        let (line_width, color) = if step % 16 == 0 {
            (2.0, 0x43516A)
        } else if step % 4 == 0 {
            (1.0, 0x2D3747)
        } else {
            (1.0, 0x1B222D)
        };
        let line_bounds = Bounds {
            origin: point(bounds.origin.x + px(x), bounds.origin.y),
            size: size(px(line_width), px(height)),
        };
        window.paint_quad(quad(
            line_bounds,
            px(0.0),
            rgb(color),
            px(0.0),
            rgb(0x000000),
            Default::default(),
        ));
    }

    // Notes.
    for (index, note) in data.notes.iter().enumerate() {
        if note.pitch as i32 > data.base_pitch + ROWS as i32 - 1
            || (note.pitch as i32) < data.base_pitch
        {
            continue;
        }
        let row = (data.base_pitch + ROWS as i32 - 1) - note.pitch as i32;
        let x = (note.start / LOOP_BEATS * width as f64) as f32;
        let w = (note.length / LOOP_BEATS * width as f64).max(3.0) as f32;
        let y = row as f32 * row_height + 2.0;
        let h = (row_height - 4.0).max(3.0);
        let selected = data.selected_note == Some(index);

        let mut fill = rgb(data.color);
        fill.a = 0.58 + (note.velocity as f32 / 127.0) * 0.38;
        let border = if selected {
            rgb(0xF4F7FF)
        } else {
            rgb(0x0A0C10)
        };
        let note_bounds = Bounds {
            origin: point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
            size: size(px(w), px(h)),
        };
        window.paint_quad(quad(
            note_bounds,
            px(3.0),
            fill,
            px(if selected { 1.5 } else { 1.0 }),
            border,
            Default::default(),
        ));

        // Bright strip at the top of each note for a bit of depth.
        let mut highlight = rgb(0xFFFFFF);
        highlight.a = 0.22;
        let highlight_bounds = Bounds {
            origin: point(bounds.origin.x + px(x + 2.0), bounds.origin.y + px(y + 1.5)),
            size: size(px((w - 4.0).max(0.0)), px(1.5)),
        };
        window.paint_quad(quad(
            highlight_bounds,
            px(1.0),
            highlight,
            px(0.0),
            rgb(0x000000),
            Default::default(),
        ));
    }

    // Playhead.
    let playhead_x = (data.playhead / LOOP_BEATS).clamp(0.0, 1.0) as f32 * width;
    let playhead_bounds = Bounds {
        origin: point(bounds.origin.x + px(playhead_x - 1.0), bounds.origin.y),
        size: size(px(2.0), px(height)),
    };
    window.paint_quad(quad(
        playhead_bounds,
        px(0.0),
        rgb(0xF2C94C),
        px(0.0),
        rgb(0x000000),
        Default::default(),
    ));

    // Outer border.
    let border_bounds = Bounds {
        origin: bounds.origin,
        size: bounds.size,
    };
    window.paint_quad(quad(
        border_bounds,
        px(6.0),
        gpui::transparent_black(),
        px(1.0),
        rgb(BORDER),
        Default::default(),
    ));
}

fn default_tracks() -> Vec<Track> {
    let mut tracks = vec![
        Track {
            name: "Lead",
            color: 0xFF9A4D,
            muted: false,
            notes: Vec::new(),
            plugin: None,
            vendor: String::new(),
            params: Vec::new(),
        },
        Track {
            name: "Bass",
            color: 0x58A9FF,
            muted: false,
            notes: Vec::new(),
            plugin: None,
            vendor: String::new(),
            params: Vec::new(),
        },
        Track {
            name: "Pad",
            color: 0x5DD39E,
            muted: false,
            notes: Vec::new(),
            plugin: None,
            vendor: String::new(),
            params: Vec::new(),
        },
        Track {
            name: "Pluck",
            color: 0xC28EFF,
            muted: false,
            notes: Vec::new(),
            plugin: None,
            vendor: String::new(),
            params: Vec::new(),
        },
    ];

    tracks[0].notes = vec![
        Note::new(0.0, 0.75, 60),
        Note::new(1.0, 0.75, 64),
        Note::new(2.0, 0.75, 67),
        Note::new(3.0, 1.5, 71),
        Note::new(4.5, 0.75, 69),
        Note::new(5.5, 0.75, 67),
        Note::new(6.5, 1.0, 64),
        Note::new(8.0, 0.75, 62),
        Note::new(9.0, 0.75, 65),
        Note::new(10.0, 0.75, 69),
        Note::new(11.0, 1.5, 67),
        Note::new(12.5, 0.75, 64),
        Note::new(13.5, 0.75, 62),
        Note::new(14.5, 1.5, 60),
    ];
    tracks[1].notes = vec![
        Note::new(0.0, 1.5, 48),
        Note::new(2.0, 1.5, 48),
        Note::new(4.0, 1.5, 53),
        Note::new(6.0, 1.5, 55),
        Note::new(8.0, 1.5, 48),
        Note::new(10.0, 1.5, 53),
        Note::new(12.0, 1.5, 55),
        Note::new(14.0, 2.0, 48),
    ];

    tracks
}

fn note_drag_mode(note: Note, local_x: f32, grid_width: f32) -> DragMode {
    let start_x = (note.start / LOOP_BEATS * grid_width as f64) as f32;
    let end_x = ((note.start + note.length) / LOOP_BEATS * grid_width as f64) as f32;
    // Leave most of even a short note draggable; only the last few
    // pixels are the resize handle.
    let resize_zone = 8.0f32.min((end_x - start_x) * 0.35).max(2.0);
    if local_x > end_x - resize_zone {
        DragMode::Resize
    } else {
        DragMode::Move
    }
}

fn snap(beat: f64) -> f64 {
    (beat / SNAP).round() * SNAP
}

fn note_name(pitch: i32) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let pitch = pitch.clamp(0, 127);
    format!("{}{}", NAMES[(pitch % 12) as usize], pitch / 12 - 1)
}

fn format_position(position: f64) -> String {
    let sixteenths = (position * 4.0).floor().max(0.0) as i32;
    let bar = sixteenths / 16 + 1;
    let beat = (sixteenths % 16) / 4 + 1;
    let tick = sixteenths % 4 + 1;
    format!("{bar:02}.{beat}.{tick}")
}

fn vendor_or_fallback(vendor: &str) -> &str {
    if vendor.trim().is_empty() {
        "unknown vendor"
    } else {
        vendor
    }
}

fn is_vst3_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("vst3"))
}

fn main() {
    Application::new().run(|cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("space", TogglePlayback, None),
            KeyBinding::new("ctrl-z", Undo, None),
            KeyBinding::new("ctrl-shift-z", Redo, None),
            KeyBinding::new("ctrl-y", Redo, None),
        ]);
        cx.on_window_closed(|cx| cx.quit()).detach();

        let bounds = Bounds::centered(None, size(px(1440.0), px(860.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("easy_daw".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(1100.0), px(700.0))),
                focus: true,
                show: true,
                ..Default::default()
            },
            |window, cx| cx.new(|cx| DawApp::new(window, cx)),
        )
        .unwrap();

        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_tempo_needs_two_taps_and_averages_intervals() {
        let start = Instant::now();
        let mut tempo = TapTempo::default();

        assert_eq!(tempo.tap(start), None);
        assert_eq!(tempo.tap(start + Duration::from_millis(500)), Some(120.0));
        assert_eq!(tempo.tap(start + Duration::from_millis(750)), Some(160.0));
    }

    #[test]
    fn tap_tempo_resets_after_two_seconds() {
        let start = Instant::now();
        let mut tempo = TapTempo::default();

        tempo.tap(start);
        assert_eq!(tempo.tap(start + Duration::from_millis(500)), Some(120.0));
        assert_eq!(tempo.tap(start + Duration::from_millis(2_501)), None);
        assert_eq!(tempo.tap(start + Duration::from_millis(3_001)), Some(120.0));
    }

    #[test]
    fn tap_tempo_uses_only_the_last_four_intervals() {
        let start = Instant::now();
        let mut tempo = TapTempo::default();

        tempo.tap(start);
        tempo.tap(start + Duration::from_millis(1_000));
        tempo.tap(start + Duration::from_millis(1_500));
        tempo.tap(start + Duration::from_millis(2_000));
        tempo.tap(start + Duration::from_millis(2_500));
        assert_eq!(tempo.tap(start + Duration::from_millis(3_000)), Some(120.0));
    }

    #[test]
    fn tap_tempo_clamps_to_supported_bpm_range() {
        let start = Instant::now();
        let mut fast = TapTempo::default();
        fast.tap(start);
        assert_eq!(fast.tap(start + Duration::from_millis(100)), Some(240.0));

        let mut slow = TapTempo::default();
        slow.tap(start);
        assert_eq!(slow.tap(start + Duration::from_millis(2_000)), Some(40.0));
    }

    #[test]
    fn note_hit_testing_distinguishes_move_and_resize() {
        let note = Note::new(2.0, 1.0, 60);
        let grid_width = 1_600.0;

        assert_eq!(note_drag_mode(note, 250.0, grid_width), DragMode::Move);
        assert_eq!(note_drag_mode(note, 295.0, grid_width), DragMode::Resize);
    }

    #[test]
    fn vst3_bundle_extension_is_detected() {
        assert!(is_vst3_path(Path::new("Synth.vst3")));
        assert!(is_vst3_path(Path::new("Synth.VST3")));
        assert!(!is_vst3_path(Path::new("Synth.vst2")));
        assert!(!is_vst3_path(Path::new("Synth")));
    }

    #[test]
    fn edit_history_records_and_replays_changes() {
        let initial = EditSnapshot {
            tracks: vec![vec![Note::new(0.0, 1.0, 60)]],
            bpm: DEFAULT_BPM,
        };
        let edited = EditSnapshot {
            tracks: vec![vec![Note::new(1.0, 1.0, 64)]],
            bpm: 140.0,
        };
        let mut history = EditHistory::default();

        history.record(initial.clone(), &initial);
        assert!(history.undo(&initial).is_none());

        history.record(initial.clone(), &edited);
        assert_eq!(history.undo(&edited), Some(initial.clone()));
        assert_eq!(history.redo(&initial), Some(edited));
    }
}
