# RustDesk audio dependency

Source: https://github.com/rustdesk-org/cpal/tree/3361bd6aa877e110f6df6cd98dc7c7f6427cb79b
(Branch osx-screencapturekit, Apache-2.0, see LICENSE.)

This is the source previously pinned in Cargo.lock. Packaging omits CI and
the iOS demo project. Some comment whitespace has been normalized. When updating CPAL, preserve both changes in src/host/screencapturekit.
Keep set_excludes_current_process_audio(true) in mod.rs and the FineTune
application exclusion in enumerate.rs and mod.rs. Capture the original app
audio rather than also capturing the mixer's delayed replay. The app list
is obtained when opening a capture stream. Reconnect after restarting FineTune.
The server process plays incoming microphone samples into BlackHole. Capturing
that output back into the desktop stream creates feedback on the controller.
The receiver and screen audio capture must stay in the same process.

To verify after updates, run the macOS duplex example with ffmpeg, quiet background audio, BlackHole 2ch and
screen recording permission. It plays a quiet external tone via afplay and
checks the capture spectrum without saving captured audio.

    cargo run --manifest-path libs/cpal/Cargo.toml --features screencapturekit --example duplex
