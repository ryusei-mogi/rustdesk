# macOS full remote microphone

Local default input → RustDesk session → BlackHole 2ch → remote app

Both Macs need this build. On the controlled Mac install BlackHole 2ch and verify
that it appears in Audio MIDI Setup at 48 kHz. The controlling Mac needs a
48 kHz input and microphone permission for RustDesk. Use a direct authenticated
connection. In /Library/Application Support/RustDesk configure two local files,
owned by the administrator, one on each Mac. Keep addresses out of Git.

| Mac | File | Plain text value |
| --- | --- | --- |
| Controller | mic-target | Controlled Mac's direct IPv4 address as used in RustDesk |
| Controlled | mic-sender | Controller's IPv4 address observed on the connection |

Start full remote mode. The remote system default input temporarily changes to
BlackHole 2ch. Any process using that device can activate capture and receive the
audio, including a meeting app or microphone meter. Applications pinned to a
physical device need to select the system default or BlackHole 2ch. The local
microphone indicator is the way to check capture. Wait for capture before
speaking. No transcription, saved recording or confirmation dialog is used.

Leaving full remote mode stops the sender. On missed heartbeats the receiver
drops its stream and restores the previous input if the user has not changed it.
A forced termination of the receiving process can leave the default set to
BlackHole. Select the physical microphone in Sound settings if this happens.
Remove the two configuration files with the session closed to disable routing.

## Acceptance checks

1. Check the original input. Verify ordinary viewing leaves it unchanged.
2. Start full remote mode. Verify the new default and no capture while idle.
3. Start an app's microphone. Verify the local recording indicator and a test
   phrase transcribed in the app. Stop recording and verify the indicator clears.
4. Repeat after reconnecting. Check pause, emergency release and network loss
   restore the original input. Verify a manual device selection survives release.
5. An unconfigured peer must not change the default input or open the microphone.

## Simultaneous system audio

Controller microphone → server's RustDesk process → BlackHole 2ch → dictation app

Browser audio → ScreenCaptureKit (excludes the server process) → controller speakers

Enable audio on the controller connection. On the host, leave the ordinary RustDesk
audio source on system sound. Never select the virtual microphone as the playback
source. Explicit hardware voice call inputs remain available. The exclusion uses
the server process identity, so do not move BlackHole playback to a separate process.
It covers digital loopback. Other apps monitoring the mic and physical speaker
pickup are independent audio paths.

Regression check on macOS with 48 kHz BlackHole 2ch, ffmpeg, and screen recording
permission: see [the CPAL test](../libs/cpal/RUSTDESK.md). The in-process 600 Hz
signal must be below 5% of the external 930 Hz reference. Repeat a live check
with browser playback and dictation after any change to the process layout.

FineTune can output a second copy of the browser audio. When the capture
stream starts, RustDesk excludes the running FineTune application by bundle
identifier. Start FineTune before connecting. If it restarts during a session,
reconnect to refresh the process list. Test with FineTune enabled and a browser
playing audio. Check both normal listening and concurrent dictation.
