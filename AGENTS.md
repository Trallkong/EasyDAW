# easy_daw agent guide

## Commands

This is a Windows desktop, single-binary Rust 2024 project. Plugin hosting supports 64-bit VST3 instrument bundles; VST2 is no longer supported.

```powershell
cargo run --release
cargo run --release -- "C:\Program Files\Common Files\VST3\Instrument.vst3"  # auto-load on track 1
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test synth_renders_note_energy               # one focused unit test
```

The first GPUI build is slow. Windows release builds use the GUI subsystem; prefer a debug run or tests when console diagnostics are needed.

The normal suite skips the real-plugin test. To run it, provide a standalone 64-bit VST3 instrument known to produce sound without extra host setup:

```powershell
$env:EASY_DAW_TEST_VST3 = 'C:\Program Files\Common Files\VST3\Instrument.vst3'
cargo test vst3_render_produces_audio -- --ignored --nocapture
```

The test returns without exercising a plugin if the variable is unset, and asserts non-silent output when it is set. A plugin needing a license, factory preset, or proprietary host extensions may load successfully but still fail this test.

## Code boundaries and invariants

- `src/main.rs` contains the GPUI entrypoint, all UI/piano-roll interaction, demo tracks, and tap-tempo state/tests. `src/engine.rs` contains the audio engine, synth, VST3 host, and audio tests; there is no library target.
- Preserve thread ownership: the `easy-daw-engine` thread exclusively owns and calls VST3 plugin instances (`vst3_host::Plugin` is `Send` but not `Sync`). The cpal device callback only drains the shared stereo sample queue; the UI sends crossbeam commands and reads transport atomics. Do not move plugin loading, processing, or parameter calls into the UI or cpal callback.
- The engine thread initializes a Windows COM apartment for VST3 plugins and uninitializes it on shutdown. Any new thread that touches plugins needs the same COM lifecycle. `vst3-host` is built with `default-features = false`; do not enable its CPAL backend or process-isolation helper unintentionally.
- Plugin selection must use GPUI's async `Context::prompt_for_paths`. A synchronous native dialog on the UI thread blocks the GPUI event loop and triggers `RefCell already borrowed` panics from the running ticker.
- Note edits resend the entire track through `EngineHandle::set_notes`; replacing notes, stopping, seeking, muting, changing instruments, and loop wrap use all-notes-off paths to prevent stuck voices. Play preserves a manually seeked position, while Stop still rewinds to zero. Preserve those behaviors when refactoring transport or note state.
- Undo/redo uses whole-edit snapshots of all track notes plus BPM. Wrap undoable mutations with `begin_edit`/`finish_edit`; keep a drag in one transaction, and call `finish_edit` after discrete edits. Playhead position, track selection, mute, and plugin state are intentionally not undoable.
- Piano-roll hover cursors and mouse-down behavior share `note_drag_mode` for the resize zone. Keep hit testing centralized there so the cursor never promises a different action than the one performed.
- MIDI events use sample offsets, with note-offs sorted before note-ons at the same sample. Keep this ordering when changing block scheduling.
- No audio device is a supported degraded mode: the engine falls back to 48 kHz and the UI remains editable with `audio offline`. Do not make device availability a startup requirement.
- Loop and track configuration is not fully data-driven. `LOOP_BEATS`/`TRACK_COUNT` live in `engine.rs`, while the UI and demo data also hard-code four bars/four tracks and 1/16 snapping; changing only the constants will leave the UI inconsistent.
