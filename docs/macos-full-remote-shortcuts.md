# macOS full remote keyboard

Air physical key → selected full remote Mac → target app or macOS shortcut

Control + Option + Shift + Escape → local emergency release

The emergency chord is checked before lookup of a keyboard owner or a peer.
Command must be up. It also works when a toolbar temporarily takes focus.
The toolbar still provides a mouse exit. Leaving full remote mode or changing
owners releases held keys before the next target takes control.

In an active Mac-to-Mac full remote session, raw hardware key positions
travel on the regular authenticated keyboard channel. Both edges bypass
RustDesk shortcut dispatch and relative mouse exit bindings. Normal sessions
retain the selected keyboard mode. Fn tap and JIS input source keys retain
their separate handling. macOS secure input, hardware-only keys and shortcuts
handled earlier by other software are outside this guarantee.

## Manual regression

- Check the target application shortcut locally first. Maccy uses the user's
  own preference, not a RustDesk-specific binding. Keep clipboard contents
  out of diagnostics.
- Send Option-M to a target configured for it. Dismiss the menu with Escape.
- Send Command-Shift-5. Confirm the target's screenshot toolbar appears and
  press Escape without taking a screenshot.
- Check Command-Tab, Command-Space, a shortcut involving Option and a key
  normally used by RustDesk. Verify the controlling Mac stays in RustDesk.
- Move the pointer over the toolbar and press Control-Option-Shift-Escape.
  Verify the local keyboard is restored and the target has no stuck modifiers.
- Resume, switch sessions and disconnect while holding a modifier. Check a
  plain click and an unmodified letter on the next session.

The native full-remote canvas pushes a temporary Carbon symbolic hotkey mode
while active and trusted. It pops the token on window or application deactivation
and on session capture shutdown. No persistent macOS keyboard shortcuts are
edited. Check that Command-Shift-5 opens Screenshot on the peer during capture
and on the local Mac again after emergency release.
