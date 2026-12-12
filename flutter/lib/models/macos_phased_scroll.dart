import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../common.dart' show SessionID, isMacOS;
import 'platform_model.dart' show bind;

/// Native gesture routing for one opted-in RustDesk window. Without a
/// compatible peer, or an exact canvas, AppKit leaves its events local.
class MacPhasedScroll {
  MacPhasedScroll(this.sessionId);

  static const _channel = MethodChannel(
    'org.rustdesk.rustdesk/macos-phased-scroll',
  );
  static MacPhasedScroll? _owner;
  static bool _initialized = false;
  static int _generation = 0;
  static const _maxPendingEvents = 128;

  final SessionID sessionId;
  Future<void> Function()? onDictation;
  String? _token;
  Rect? _canvas;
  List<Rect> _excluded = const [];
  int _layoutVersion = 0;
  int _pendingEvents = 0;
  bool _sentScroll = false;
  bool _sentPinch = false;
  bool _captureScroll = false;
  bool _capturePinch = false;
  bool _captureDesktopActions = false;
  bool _unavailable = false;
  bool _disposed = false;
  Future<void> _sendTail = Future.value();

  void update({
    required bool enabled,
    required Rect? canvas,
    List<Rect> excluded = const [],
  }) {
    if (!isMacOS || _disposed) return;
    if (!enabled) _unavailable = false;
    if (!enabled ||
        _unavailable ||
        canvas == null ||
        !canvas.isFinite ||
        canvas.isEmpty ||
        excluded.length > 40 ||
        excluded.any((rect) => !rect.isFinite || rect.isEmpty)) {
      _deactivate();
      return;
    }
    final scroll = bind.sessionGetToggleOptionSync(
      sessionId: sessionId,
      arg: 'macos-phased-scroll-v1',
    );
    final pinch = bind.sessionGetToggleOptionSync(
      sessionId: sessionId,
      arg: 'macos-pinch-v1',
    );
    final desktopActions = bind.sessionGetToggleOptionSync(
      sessionId: sessionId,
      arg: 'macos-desktop-actions-v1',
    );
    if (!scroll && !pinch && !desktopActions) {
      _deactivate();
      return;
    }

    _initChannel();
    if (_owner != this) {
      _owner?._deactivate();
      _owner = this;
      _token = '$sessionId:${++_generation}';
    }
    if (canvas == _canvas &&
        listEquals(excluded, _excluded) &&
        scroll == _captureScroll &&
        pinch == _capturePinch &&
        desktopActions == _captureDesktopActions)
      return;

    _canvas = canvas;
    _excluded = List.of(excluded);
    _captureScroll = scroll;
    _capturePinch = pinch;
    _captureDesktopActions = desktopActions;
    final token = _token;
    final version = ++_layoutVersion;
    unawaited(() async {
      try {
        final installed = await _channel
            .invokeMethod<bool>('enableMacPhasedScroll', {
              'token': token,
              'canvas': _encodeRect(canvas),
              'excluded': excluded.map(_encodeRect).toList(),
              'scroll': scroll,
              'pinch': pinch,
              'desktop_actions': desktopActions,
            });
        if (installed == true) return;
      } on PlatformException catch (error) {
        debugPrint('Native phased scroll unavailable: $error');
      } on MissingPluginException {
        // An older local app can continue using its Flutter scroll path.
      }
      if (_token == token && _layoutVersion == version) {
        _unavailable = true;
        _deactivate();
      }
    }());
  }

  static List<double> _encodeRect(Rect rect) => [
    rect.left,
    rect.top,
    rect.width,
    rect.height,
  ];

  static void _initChannel() {
    if (_initialized) return;
    _initialized = true;
    _channel.setMethodCallHandler((call) async {
      final owner = _owner;
      final args = call.arguments;
      if (owner == null || args is! Map || args['token'] != owner._token) {
        return null;
      }
      switch (call.method) {
        case 'onMacPhasedScroll':
          owner._forward(args);
          break;
        case 'cancelMacPhasedScroll':
          owner._queueCancel();
          break;
        case 'onMacPinch':
          final delta = args['delta'];
          final phase = args['phase'];
          if (owner._capturePinch &&
              delta is num &&
              delta.isFinite &&
              phase is int) {
            owner._queueEvent({
              'type': 'mac_pinch',
              'delta': '$delta',
              'phase': '$phase',
            });
          }
          break;
        case 'cancelMacPinch':
          owner._queuePinchCancel();
          break;
        case 'onMacDesktopAction':
          final action = args['action'];
          if (action == 'dictation' && owner._captureDesktopActions) {
            await owner.onDictation?.call();
          } else if (action is String && owner._captureDesktopActions) {
            owner._queueEvent({'type': 'mac_desktop_action', 'action': action});
          }
          break;
      }
      return null;
    });
  }

  void _forward(Map args) {
    if (!_captureScroll) return;
    final payload = <String, String>{'type': 'mac_scroll'};
    for (final field in ['delta_x', 'delta_y', 'phase', 'momentum_phase']) {
      final value = args[field];
      if (value is! num || !value.isFinite) return;
      payload[field] = '$value';
    }
    for (final modifier in ['alt', 'ctrl', 'shift', 'command']) {
      if (args[modifier] == true) payload[modifier] = '1';
    }
    _queueEvent(payload, scroll: true);
  }

  void _queueEvent(Map<String, String> payload, {bool scroll = false}) {
    if (_pendingEvents >= _maxPendingEvents) {
      _unavailable = true;
      _deactivate();
      return;
    }
    final token = _token;
    _pendingEvents++;
    _enqueue(() async {
      try {
        if (_token == null || _token != token) return;
        if (scroll) _sentScroll = true;
        if (payload['type'] == 'mac_pinch') _sentPinch = true;
        await bind.sessionSendMouse(
          sessionId: sessionId,
          msg: jsonEncode(payload),
        );
      } finally {
        _pendingEvents--;
      }
    });
  }

  void _enqueue(Future<void> Function() send) {
    _sendTail = _sendTail.then((_) => send()).catchError((Object error) {
      if (_token == null || _unavailable) return;
      debugPrint('Native phased scroll stopped: $error');
      _unavailable = true;
      _deactivate();
    });
  }

  void _queueCancel() {
    _enqueue(() async {
      if (!_sentScroll) return;
      _sentScroll = false;
      await bind.sessionSendMouse(
        sessionId: sessionId,
        msg: '{"type":"mac_scroll_cancel"}',
      );
    });
  }

  void _queuePinchCancel() {
    _enqueue(() async {
      if (!_sentPinch) return;
      _sentPinch = false;
      await bind.sessionSendMouse(
        sessionId: sessionId,
        msg: '{"type":"mac_pinch_cancel"}',
      );
    });
  }

  void _deactivate() {
    final token = _token;
    if (token == null) return;
    _token = null;
    _canvas = null;
    _excluded = const [];
    if (_owner == this) _owner = null;
    _queueCancel();
    _queuePinchCancel();
    unawaited(() async {
      try {
        await _channel.invokeMethod<void>('disableMacPhasedScroll', {
          'token': token,
        });
      } on MissingPluginException {
        // This app does not implement the native capture path.
      } on PlatformException catch (error) {
        debugPrint('Could not disable native phased scroll: $error');
      }
    }());
  }

  void dispose() {
    _disposed = true;
    _deactivate();
  }
}
