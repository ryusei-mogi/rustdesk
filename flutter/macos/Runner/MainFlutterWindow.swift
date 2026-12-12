import Cocoa
import Carbon
import AVFoundation
import Speech
import FlutterMacOS
import desktop_multi_window
// import bitsdojo_window_macos

import desktop_drop
import device_info_plus
import flutter_custom_cursor
import package_info_plus
import path_provider_foundation
import screen_retriever
import sqflite
// import tray_manager
import uni_links_desktop
import url_launcher_macos
import wakelock_plus
import window_manager
import window_size
import texture_rgba_renderer

// Global state for relative mouse mode
// All properties and methods must be accessed on the main thread since they
// interact with NSEvent monitors, CoreGraphics APIs, and Flutter channels.
// Note: We avoid @MainActor to maintain macOS 10.14 compatibility.
class RelativeMouseState {
    static let shared = RelativeMouseState()

    var enabled = false
    var eventMonitor: Any?
    var deltaChannel: FlutterMethodChannel?
    var accumulatedDeltaX: CGFloat = 0
    var accumulatedDeltaY: CGFloat = 0

    private init() {}
}

@available(macOS 10.15, *)
private final class RemoteDictation {
    let engine = AVAudioEngine()
    let recognizer = SFSpeechRecognizer(locale: Locale(identifier: "ja-JP"))
    var task: SFSpeechRecognitionTask?
    var listening = false
    var closed = false

    func stop() {
        closed = true
        if listening {
            engine.stop()
            engine.inputNode.removeTap(onBus: 0)
            listening = false
        }
        task?.cancel()
        task = nil
    }

    func start(_ alert: NSAlert, _ field: NSTextField) {
        SFSpeechRecognizer.requestAuthorization { [weak self] status in
            DispatchQueue.main.async {
                guard let self = self, !self.closed else { return }
                guard status == .authorized else {
                    alert.informativeText = "システム設定でRustDeskの音声認識を許可してください。"
                    return
                }
                AVCaptureDevice.requestAccess(for: .audio) { [weak self] allowed in
                    DispatchQueue.main.async {
                        guard let self = self, !self.closed else { return }
                        guard allowed else {
                            alert.informativeText = "システム設定でRustDeskのマイクを許可してください。"
                            return
                        }
                        self.listen(alert, field)
                    }
                }
            }
        }
    }

    func listen(_ alert: NSAlert, _ field: NSTextField) {
        guard let recognizer = recognizer, recognizer.isAvailable,
              recognizer.supportsOnDeviceRecognition else {
            alert.informativeText = "このMacの日本語の音声認識が利用できません。キーボード設定で日本語の音声入力を確認してください。"
            return
        }
        let node = engine.inputNode
        let format = node.outputFormat(forBus: 0)
        guard format.channelCount > 0, format.sampleRate > 0 else {
            alert.informativeText = "マイクが見つかりません。"
            return
        }
        let request = SFSpeechAudioBufferRecognitionRequest()
        request.requiresOnDeviceRecognition = true
        request.shouldReportPartialResults = true
        node.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in
            request.append(buffer)
        }
        listening = true
        do { try engine.start() } catch {
            stop()
            alert.informativeText = "マイクを開始できませんでした。"
            return
        }
        field.isEditable = false
        alert.informativeText = "聞き取り中です。このMacで文字に変換し、送信を押した文章だけを送ります。"
        task = recognizer.recognitionTask(with: request) { [weak self] result, error in
            DispatchQueue.main.async {
                guard let self = self, !self.closed else { return }
                if let result = result { field.stringValue = result.bestTranscription.formattedString }
                if error != nil || result?.isFinal == true {
                    self.stop()
                    field.isEditable = true
                    alert.informativeText = error == nil ? "内容を確認してください。" : "音声認識が停止しました。内容を確認してください。"
                }
            }
        }
    }
}

// Keep one phased scroll recipient on the AppKit main thread. A trackpad
// transaction keeps its initial destination through the momentum tail.
private final class MacPhasedScrollCapture: NSObject {
    static let shared = MacPhasedScrollCapture()

    private enum Transaction {
        case local, remote, remoteAwaitingMomentum, suppressed
    }

    private enum Phase: Int {
        case none = 0, began, changed, ended, cancelled, mayBegin

        init(_ phase: NSEvent.Phase) {
            if phase.contains(.cancelled) { self = .cancelled }
            else if phase.contains(.ended) { self = .ended }
            else if phase.contains(.began) { self = .began }
            else if phase.contains(.changed) || phase.contains(.stationary) { self = .changed }
            else if phase.contains(.mayBegin) { self = .mayBegin }
            else { self = .none }
        }
    }

    private weak var view: NSView?
    private var token: String?
    private var channel: FlutterMethodChannel?
    private var monitor: Any?
    private var fnStarted: UInt64?
    private var scrollStart = 0.0
    private var pendingScroll: CGPoint?
    private var lastClickTime = -Double.infinity
    private var pinchMonitor: Any?
    private var remotePinchActive = false
    private var canvas: CGRect = .zero
    private var excluded: [CGRect] = []
    private var transaction: Transaction?
    private var dockTap: CFMachPort?
    private var dockSource: CFRunLoopSource?
    private var dockSwipe: (axis: Int64, progress: Double)?

    // DockControl's WindowServer layout is private. Restrict its use to the
    // OS family on which these fields were observed in the companion prototype.
    private static let companionGestureEventType: UInt32 = 29
    private static let dockEventType: UInt32 = 30
    private static let rawEventType = CGEventField(rawValue: 55)
    private static let gestureEventMask = (CGEventMask(1) << companionGestureEventType)
        | (CGEventMask(1) << dockEventType)
    private static let dockSubtype = CGEventField(rawValue: 110)
    private static let dockAxis = CGEventField(rawValue: 123)
    private static let dockProgress = CGEventField(rawValue: 124)
    private static let dockPhase = CGEventField(rawValue: 132)

    private override init() {
        super.init()
        NotificationCenter.default.addObserver(
            self, selector: #selector(windowDidResignKey(_:)),
            name: NSWindow.didResignKeyNotification, object: nil
        )
    }

    @objc private func windowDidResignKey(_ notification: Notification) {
        guard let window = view?.window, notification.object as? NSWindow === window else { return }
        resetTransaction()
        resetPinch()
        fnStarted = nil
        dockSwipe = nil
    }

    func configure(_ call: FlutterMethodCall, channel: FlutterMethodChannel, view: NSView?) -> Bool {
        guard let args = call.arguments as? [String: Any],
              let token = args["token"] as? String else { return false }
        if call.method == "disableMacPhasedScroll" {
            guard self.token == token, self.view === view else { return true }
            stop()
            return true
        }
        guard let view = view, view.window != nil,
              let canvas = Self.rect(args["canvas"]),
              let wantsScroll = args["scroll"] as? Bool,
              let wantsPinch = args["pinch"] as? Bool,
              let wantsDesktopActions = args["desktop_actions"] as? Bool,
              let bounds = args["excluded"] as? [Any], bounds.count <= 40 else {
            NSLog("[RustDesk] macOS remote input capture is missing a window or valid input area")
            if self.token == token { stop() }
            return false
        }
        let excluded = bounds.compactMap(Self.rect)
        guard excluded.count == bounds.count else {
            if self.token == token { stop() }
            return false
        }
        let newCapture = self.token != token || self.view !== view
        if newCapture {
            stop()
        }

        if wantsScroll && monitor == nil {
            monitor = NSEvent.addLocalMonitorForEvents(matching: [.scrollWheel, .leftMouseDown, .rightMouseDown, .leftMouseUp, .rightMouseUp]) { [weak self] event in
                guard let self = self else { return event }
                if event.type != .scrollWheel {
                    if event.window === self.view?.window {
                        self.lastClickTime = event.timestamp
                        if self.transaction == .remote || self.transaction == .remoteAwaitingMomentum {
                            self.resetTransaction()
                            self.transaction = .suppressed
                        }
                    }
                    return event
                }
                return self.handle(event)
            }
        }
        if !wantsScroll { stopScroll() }
        if wantsPinch && pinchMonitor == nil {
            pinchMonitor = NSEvent.addLocalMonitorForEvents(matching: .magnify) { [weak self] event in
                guard let self = self else { return event }
                return self.handlePinch(event)
            }
        }
        if !wantsPinch { stopPinch() }
        if wantsDesktopActions && dockTap == nil { startDockSwipe() }
        if !wantsDesktopActions { stopDockSwipe() }
        if newCapture {
            NSLog("[RustDesk] macOS remote input capture scroll=%d pinch=%d swipe=%d",
                  monitor != nil ? 1 : 0, pinchMonitor != nil ? 1 : 0, dockTap != nil ? 1 : 0)
        }
        guard monitor != nil || pinchMonitor != nil || dockTap != nil else { return false }
        self.view = view
        self.token = token
        self.channel = channel
        self.canvas = canvas
        self.excluded = excluded
        return true
    }

    private static func rect(_ value: Any?) -> CGRect? {
        guard let numbers = value as? [NSNumber], numbers.count == 4 else { return nil }
        let coordinates = numbers.map(\.doubleValue)
        guard coordinates.allSatisfy(\.isFinite),
              coordinates[2] > 0, coordinates[3] > 0 else { return nil }
        return CGRect(x: coordinates[0], y: coordinates[1], width: coordinates[2], height: coordinates[3])
    }

    private func stop() {
        stopScroll()
        stopPinch()
        stopDockSwipe()
        token = nil
        view = nil
        channel = nil
    }

    private func stopScroll() {
        resetTransaction()
        if let monitor = monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
    }

    private func resetTransaction() {
        pendingScroll = nil
        if transaction == .remote || transaction == .remoteAwaitingMomentum, let token = token {
            channel?.invokeMethod("cancelMacPhasedScroll", arguments: ["token": token])
        }
        transaction = nil
    }

    private func handle(_ event: NSEvent) -> NSEvent? {
        guard let view = view, let window = view.window, window.isKeyWindow,
              NSApplication.shared.isActive, window.attachedSheet == nil,
              (event.window == nil || event.window === window), event.hasPreciseScrollingDeltas,
              let token = token, let channel = channel else { return event }
        if IsSecureEventInputEnabled() {
            resetTransaction()
            return event
        }

        let phase = Phase(event.phase)
        let momentum = Phase(event.momentumPhase)
        let point = event.window == nil
            ? window.convertPoint(fromScreen: NSEvent.mouseLocation) : event.locationInWindow
        let overCanvas = isRemotePoint(point, view: view)
        let nearClick = event.timestamp - lastClickTime < 0.16
        let pressed = NSEvent.pressedMouseButtons & 3 != 0
        if phase == .mayBegin { return overCanvas ? nil : event }
        if phase == .none && momentum == .none {
            return overCanvas && (pressed || nearClick ||
                max(abs(event.scrollingDeltaX), abs(event.scrollingDeltaY)) < 3) ? nil : event
        }
        if overCanvas && (pressed || (nearClick && phase == .began)) {
            resetTransaction()
            transaction = .suppressed
            return nil
        }

        if phase == .began {
            resetTransaction()
            scrollStart = event.timestamp
            transaction = overCanvas
                ? .remote : .local
        }

        if transaction == .suppressed { return nil }
        guard transaction == .remote || transaction == .remoteAwaitingMomentum else { return event }
        if phase == .cancelled {
            resetTransaction()
            return nil
        }
        // Between finger lift and momentum start, ignore unrelated unowned physical motion.
        if transaction == .remoteAwaitingMomentum && momentum == .none { return event }

        var x = Double(event.scrollingDeltaX)
        var y = Double(event.scrollingDeltaY)
        var forwardedPhase = phase
        if phase == .began { pendingScroll = CGPoint(x: 0, y: 0) }
        if let pending = pendingScroll {
            x += Double(pending.x)
            y += Double(pending.y)
            if phase == .ended || momentum != .none {
                pendingScroll = nil
                transaction = .suppressed
                return nil
            }
            // A slight two-finger movement often precedes the button event.
            let threshold = event.timestamp - scrollStart < 0.075 ? 14.0 : 4.0
            if max(abs(x), abs(y)) < threshold {
                pendingScroll = CGPoint(x: x, y: y)
                return nil
            }
            pendingScroll = nil
            forwardedPhase = .began
        }
        if !x.isFinite || !y.isFinite {
            resetTransaction()
            return nil
        }
        let flags = event.modifierFlags
        channel.invokeMethod("onMacPhasedScroll", arguments: [
            "token": token,
            "delta_x": min(max(x, -4096), 4096),
            "delta_y": min(max(y, -4096), 4096),
            "phase": forwardedPhase.rawValue,
            "momentum_phase": momentum.rawValue,
            "alt": flags.contains(.option),
            "ctrl": flags.contains(.control),
            "shift": flags.contains(.shift),
            "command": flags.contains(.command),
        ])

        if momentum == .ended || momentum == .cancelled {
            transaction = nil
        } else if phase == .ended && momentum == .none {
            transaction = .remoteAwaitingMomentum
        } else if momentum == .began {
            transaction = .remote
        }
        return nil
    }

    private func isRemotePoint(_ pointInWindow: CGPoint, view: NSView) -> Bool {
        let point = view.convert(pointInWindow, from: nil)
        let x = point.x - view.bounds.minX
        let y = view.isFlipped ? point.y - view.bounds.minY : view.bounds.maxY - point.y
        let localPoint = CGPoint(x: x, y: y)
        return canvas.contains(localPoint) && !excluded.contains(where: { $0.contains(localPoint) })
    }

    private func stopPinch() {
        resetPinch()
        if let monitor = pinchMonitor { NSEvent.removeMonitor(monitor) }
        pinchMonitor = nil
    }

    private func resetPinch() {
        if remotePinchActive, let token = token {
            channel?.invokeMethod("cancelMacPinch", arguments: ["token": token])
        }
        remotePinchActive = false
    }

    private func handlePinch(_ event: NSEvent) -> NSEvent? {
        guard let view = view, let window = view.window, window.isKeyWindow,
              NSApplication.shared.isActive, window.attachedSheet == nil,
              event.window === window,
              let token = token, let channel = channel else { return event }
        if IsSecureEventInputEnabled() {
            resetPinch()
            return event
        }
        let phase = Phase(event.phase)
        if phase == .none || phase == .mayBegin { return event }

        let send: (Phase, Double) -> Void = { phase, delta in
            channel.invokeMethod("onMacPinch", arguments: [
                "token": token, "phase": phase.rawValue, "delta": delta,
            ])
        }
        if phase == .began {
            resetPinch()
            remotePinchActive = isRemotePoint(event.locationInWindow, view: view)
            if remotePinchActive { send(.began, 0) }
        }
        guard remotePinchActive else { return event }
        if phase == .cancelled {
            resetPinch()
            return nil
        }
        let delta = Double(event.magnification)
        if delta > -1.0 && delta <= 1.0 && delta != 0.0 {
            send(.changed, delta)
        }
        if phase == .ended {
            send(.ended, 0)
            remotePinchActive = false
        }
        return nil
    }

    private func startDockSwipe() {
        let version = ProcessInfo.processInfo.operatingSystemVersion
        var mask: CGEventMask = version.majorVersion == 27 && version.minorVersion == 2
            ? Self.gestureEventMask : 0
        for type: CGEventType in [.flagsChanged, .keyDown, .leftMouseDown, .rightMouseDown, .scrollWheel] {
            mask |= CGEventMask(1) << type.rawValue
        }
        guard let tap = CGEvent.tapCreate(
            tap: .cgSessionEventTap, place: .headInsertEventTap, options: .defaultTap,
            eventsOfInterest: mask, callback: { _, type, event, context in
                guard let context = context else { return Unmanaged.passUnretained(event) }
                let capture = Unmanaged<MacPhasedScrollCapture>.fromOpaque(context).takeUnretainedValue()
                return capture.handleDockSwipe(type, event: event) ? nil : Unmanaged.passUnretained(event)
            }, userInfo: Unmanaged.passUnretained(self).toOpaque()
        ) else {
            NSLog("[RustDesk] macOS remote swipe event tap could not be created")
            return
        }
        guard let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0) else {
            CFMachPortInvalidate(tap)
            return
        }
        dockTap = tap
        dockSource = source
        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
        CGEvent.tapEnable(tap: tap, enable: true)
    }

    private func stopDockSwipe() {
        fnStarted = nil
        dockSwipe = nil
        if let tap = dockTap {
            CGEvent.tapEnable(tap: tap, enable: false)
            CFMachPortInvalidate(tap)
        }
        if let source = dockSource {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), source, .commonModes)
        }
        dockTap = nil
        dockSource = nil
    }

    private func handleDockSwipe(_ type: CGEventType, event: CGEvent) -> Bool {
        if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
            dockSwipe = nil
            fnStarted = nil
            if let tap = dockTap {
                CGEvent.tapEnable(tap: tap, enable: true)
            }
            return false
        }
        if type == .flagsChanged && event.getIntegerValueField(.keyboardEventKeycode) == 63 {
            let start = fnStarted
            fnStarted = nil
            guard let token = token, let window = view?.window, window.isKeyWindow,
                  NSApp.isActive, window.attachedSheet == nil, !IsSecureEventInputEnabled(),
                  event.flags.intersection([.maskControl, .maskAlternate, .maskCommand, .maskShift]).isEmpty
            else { return false }
            if event.flags.contains(.maskSecondaryFn) {
                fnStarted = event.timestamp
                let stamp = event.timestamp
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.48) { [weak self, weak window] in
                    guard let self = self, self.fnStarted == stamp, self.token == token,
                          window?.isKeyWindow == true, NSApp.isActive, !IsSecureEventInputEnabled() else { return }
                    self.fnStarted = nil
                    self.channel?.invokeMethod("onMacDesktopAction",
                        arguments: ["token": token, "action": "dictation"])
                }
            } else if let start = start, event.timestamp >= start, event.timestamp - start < 480_000_000 {
                DispatchQueue.main.async { [weak self, weak window] in
                    guard let self = self, self.token == token, window?.isKeyWindow == true,
                          self.view?.window === window, !IsSecureEventInputEnabled() else { return }
                    self.channel?.invokeMethod("onMacDesktopAction",
                        arguments: ["token": token, "action": "input_toggle"])
                }
            }
            return true
        }
        if type == .flagsChanged || type == .keyDown || type == .leftMouseDown ||
            type == .rightMouseDown || type == .scrollWheel {
            fnStarted = nil
            return false
        }
        // The WindowServer can deliver DockControl through a gesture alias.
        let rawType = Self.rawEventType.map { event.getIntegerValueField($0) }
        let isDockControl = type.rawValue == Self.dockEventType || rawType == Int64(Self.dockEventType)
        let isCompanion = !isDockControl && dockSwipe != nil &&
            (type.rawValue == Self.companionGestureEventType || rawType == Int64(Self.companionGestureEventType))
        guard (isDockControl || isCompanion), dockTap != nil,
              let view = view, let window = view.window, window.isKeyWindow,
              NSApplication.shared.isActive, window.attachedSheet == nil,
              let token = token else { return false }
        if IsSecureEventInputEnabled() {
            dockSwipe = nil
            return false
        }
        // A DockControl event travels with an ordinary gesture event. Once a
        // remote swipe owns the sequence, keep its companion away from Dock too.
        if isCompanion { return true }
        guard let subtype = Self.dockSubtype, let axisField = Self.dockAxis,
              let phaseField = Self.dockPhase, let progressField = Self.dockProgress,
              event.getIntegerValueField(subtype) == 23 else { return false }
        let axis = event.getIntegerValueField(axisField)
        guard axis == 1 || axis == 2 else { return false }
        switch event.getIntegerValueField(phaseField) {
        case 1:
            dockSwipe = nil
            guard isRemotePoint(window.convertPoint(fromScreen: NSEvent.mouseLocation), view: view) else {
                return false
            }
            dockSwipe = (axis, 0)
        case 2:
            guard dockSwipe?.axis == axis else { return false }
            let progress = event.getDoubleValueField(progressField)
            if progress.isFinite { dockSwipe?.progress = progress }
        case 4:
            guard let stroke = dockSwipe, stroke.axis == axis else { return false }
            dockSwipe = nil
            if abs(stroke.progress) >= 0.12 {
                let positive = stroke.progress > 0
                // On macOS 27.2 the upward trackpad swipe reports negative vertical progress.
                let action = axis == 1 ? (positive ? "space_left" : "space_right")
                    : (positive ? "app_expose" : "mission_control")
                DispatchQueue.main.async { [weak self, weak window] in
                    guard let self = self, self.token == token, let window = window,
                          window.isKeyWindow, self.view?.window === window else { return }
                    self.channel?.invokeMethod("onMacDesktopAction", arguments: ["token": token, "action": action])
                }
            }
        case 8:
            guard dockSwipe?.axis == axis else { return false }
            dockSwipe = nil
        default:
            return false
        }
        return true
    }
}

class MainFlutterWindow: NSWindow {
    private static let fullscreenWorkAreaSizes = NSMapTable<NSWindow, NSValue>(
        keyOptions: [.weakMemory, .objectPointerPersonality],
        valueOptions: .strongMemory
    )
    private static let fullscreenObserver = NotificationCenter.default.addObserver(
        forName: NSWindow.willEnterFullScreenNotification,
        object: nil,
        queue: .main
    ) { notification in
        guard let window = notification.object as? NSWindow,
              let screen = window.screen else {
            return
        }
        fullscreenWorkAreaSizes.setObject(
            NSValue(size: screen.visibleFrame.size),
            forKey: window
        )
    }

    override func awakeFromNib() {
        rustdesk_core_main();
        _ = MainFlutterWindow.fullscreenObserver
        let flutterViewController = FlutterViewController.init()
        let windowFrame = self.frame
        self.contentViewController = flutterViewController
        self.setFrame(windowFrame, display: true)
        // register self method handler
        let registrar = flutterViewController.registrar(forPlugin: "RustDeskPlugin")
        setMethodHandler(registrar: registrar)

        RegisterGeneratedPlugins(registry: flutterViewController)

        FlutterMultiWindowPlugin.setOnWindowCreatedCallback { controller in
            // Register the plugin which you want access from other isolate.
            // DesktopLifecyclePlugin.register(with: controller.registrar(forPlugin: "DesktopLifecyclePlugin"))
            // Note: copy below from above RegisterGeneratedPlugins
            self.setMethodHandler(registrar: controller.registrar(forPlugin: "RustDeskPlugin"))
            DesktopDropPlugin.register(with: controller.registrar(forPlugin: "DesktopDropPlugin"))
            DeviceInfoPlusMacosPlugin.register(with: controller.registrar(forPlugin: "DeviceInfoPlusMacosPlugin"))
            FlutterCustomCursorPlugin.register(with: controller.registrar(forPlugin: "FlutterCustomCursorPlugin"))
            FPPPackageInfoPlusPlugin.register(with: controller.registrar(forPlugin: "FPPPackageInfoPlusPlugin"))
            PathProviderPlugin.register(with: controller.registrar(forPlugin: "PathProviderPlugin"))
            SqflitePlugin.register(with: controller.registrar(forPlugin: "SqflitePlugin"))
            // TrayManagerPlugin.register(with: controller.registrar(forPlugin: "TrayManagerPlugin"))
            UniLinksDesktopPlugin.register(with: controller.registrar(forPlugin: "UniLinksDesktopPlugin"))
            UrlLauncherPlugin.register(with: controller.registrar(forPlugin: "UrlLauncherPlugin"))
            WakelockPlusMacosPlugin.register(with: controller.registrar(forPlugin: "WakelockPlusMacosPlugin"))
            WindowSizePlugin.register(with: controller.registrar(forPlugin: "WindowSizePlugin"))
            TextureRgbaRendererPlugin.register(with: controller.registrar(forPlugin: "TextureRgbaRendererPlugin"))
        }

        super.awakeFromNib()
    }

    override public func order(_ place: NSWindow.OrderingMode, relativeTo otherWin: Int) {
        super.order(place, relativeTo: otherWin)
        hiddenWindowAtLaunch()
    }

    /// Override window theme.
    public func setWindowInterfaceMode(window: NSWindow, themeName: String) {
        window.appearance = NSAppearance(named: themeName == "light" ? .aqua : .darkAqua)
    }

    private func enableNativeRelativeMouseMode(channel: FlutterMethodChannel) -> Bool {
        assert(Thread.isMainThread, "enableNativeRelativeMouseMode must be called on the main thread")
        let state = RelativeMouseState.shared
        if state.enabled {
            // Already enabled: update the channel so this caller receives deltas.
            state.deltaChannel = channel
            return true
        }

        // Dissociate mouse from cursor position - this locks the cursor in place
        // Do this FIRST before setting any state
        let result = CGAssociateMouseAndMouseCursorPosition(0)
        if result != CGError.success {
            NSLog("[RustDesk] Failed to dissociate mouse from cursor position: %d", result.rawValue)
            return false
        }

        // Only set state after CG call succeeds
        state.deltaChannel = channel
        state.accumulatedDeltaX = 0
        state.accumulatedDeltaY = 0

        // Add local event monitor to capture mouse delta.
        // Note: Local event monitors are always called on the main thread,
        // so accessing main-thread-only state is safe here.
        state.eventMonitor = NSEvent.addLocalMonitorForEvents(matching: [.mouseMoved, .leftMouseDragged, .rightMouseDragged, .otherMouseDragged]) { [weak state] event in
            guard let state = state else { return event }
            // Guard against race: mode may be disabled between weak capture and this check.
            guard state.enabled else { return event }
            let deltaX = event.deltaX
            let deltaY = event.deltaY

            if deltaX != 0 || deltaY != 0 {
                // Accumulate delta (main thread only - NSEvent local monitors always run on main thread)
                state.accumulatedDeltaX += deltaX
                state.accumulatedDeltaY += deltaY

                // Only send if we have integer movement
                let intX = Int(state.accumulatedDeltaX)
                let intY = Int(state.accumulatedDeltaY)

                if intX != 0 || intY != 0 {
                    state.accumulatedDeltaX -= CGFloat(intX)
                    state.accumulatedDeltaY -= CGFloat(intY)

                    // Send delta to Flutter (already on main thread)
                    state.deltaChannel?.invokeMethod("onMouseDelta", arguments: ["dx": intX, "dy": intY])
                }
            }

            return event
        }

        // Check if monitor was created successfully
        if state.eventMonitor == nil {
            NSLog("[RustDesk] Failed to create event monitor for relative mouse mode")
            // Re-associate mouse since we failed
            CGAssociateMouseAndMouseCursorPosition(1)
            state.deltaChannel = nil
            return false
        }

        // Set enabled LAST after everything succeeds
        state.enabled = true
        return true
    }

    private func disableNativeRelativeMouseMode() {
        assert(Thread.isMainThread, "disableNativeRelativeMouseMode must be called on the main thread")
        let state = RelativeMouseState.shared
        if !state.enabled { return }

        state.enabled = false

        // Remove event monitor
        if let monitor = state.eventMonitor {
            NSEvent.removeMonitor(monitor)
            state.eventMonitor = nil
        }

        state.deltaChannel = nil
        state.accumulatedDeltaX = 0
        state.accumulatedDeltaY = 0

        // Re-associate mouse with cursor position (non-blocking with async retry)
        let result = CGAssociateMouseAndMouseCursorPosition(1)
        if result != CGError.success {
            NSLog("[RustDesk] Failed to re-associate mouse with cursor position: %d, scheduling retry...", result.rawValue)
            // Non-blocking retry after 50ms
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) {
                let retryResult = CGAssociateMouseAndMouseCursorPosition(1)
                if retryResult != CGError.success {
                    NSLog("[RustDesk] Retry failed to re-associate mouse: %d. Cursor may remain locked.", retryResult.rawValue)
                }
            }
        }
    }

    public func setMethodHandler(registrar: FlutterPluginRegistrar) {
        let phasedScrollChannel = FlutterMethodChannel(
            name: "org.rustdesk.rustdesk/macos-phased-scroll", binaryMessenger: registrar.messenger
        )
        phasedScrollChannel.setMethodCallHandler { call, result in
            switch call.method {
            case "composeDictation":
                guard let window = registrar.view?.window, window.isKeyWindow,
                      window.attachedSheet == nil else { result(nil); return }
                let alert = NSAlert()
                alert.messageText = "音声入力"
                guard #available(macOS 10.15, *) else { result(nil); return }
                let voice = RemoteDictation()
                alert.informativeText = "このMacのマイクを準備しています。"
                let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 380, height: 96))
                field.usesSingleLineMode = false
                field.isEditable = false
                alert.accessoryView = field
                alert.addButton(withTitle: "送信")
                alert.addButton(withTitle: "キャンセル")
                alert.beginSheetModal(for: window) { response in
                    voice.stop()
                    result(response == .alertFirstButtonReturn ? field.stringValue : nil)
                }
                voice.start(alert, field)
            case "enableMacPhasedScroll", "disableMacPhasedScroll":
                result(MacPhasedScrollCapture.shared.configure(call, channel: phasedScrollChannel, view: registrar.view))
            default:
                result(FlutterMethodNotImplemented)
            }
        }
        let channel = FlutterMethodChannel(name: "org.rustdesk.rustdesk/host", binaryMessenger: registrar.messenger)
        channel.setMethodCallHandler({
            (call, result) -> Void in
                switch call.method {
                case "setWindowTheme":
                    let arg = call.arguments as! [String: Any]
                    let themeName = arg["themeName"] as? String
                    guard let window = registrar.view?.window else {
                        result(nil)
                        return
                    }
                    self.setWindowInterfaceMode(window: window,themeName: themeName ?? "light")
                    result(nil)
                    break;
                case "terminate":
                    NSApplication.shared.terminate(self)
                    result(nil)
                case "canRecordAudio":
                    switch AVCaptureDevice.authorizationStatus(for: .audio) {
                    case .authorized:
                        result(1)
                        break
                    case .notDetermined:
                        result(0)
                        break
                    default:
                        result(-1)
                        break
                    }
                case "requestRecordAudio":
                    AVCaptureDevice.requestAccess(for: .audio, completionHandler: { granted in
                        DispatchQueue.main.async {
                            result(granted)
                        }
                    })
                    break
                case "bumpMouse":
                    var dx = 0
                    var dy = 0

                    if let argMap = call.arguments as? [String: Any] {
                        dx = (argMap["dx"] as? Int) ?? 0
                        dy = (argMap["dy"] as? Int) ?? 0
                    }
                    else if let argList = call.arguments as? [Any] {
                        dx = argList.count >= 1 ? (argList[0] as? Int) ?? 0 : 0
                        dy = argList.count >= 2 ? (argList[1] as? Int) ?? 0 : 0
                    }

                    var mouseLoc: CGPoint

                    if let dummyEvent = CGEvent(source: nil) { // can this ever fail?
                        mouseLoc = dummyEvent.location
                    }
                    else if let screenFrame = NSScreen.screens.first?.frame {
                        // NeXTStep: Origin is lower-left of primary screen, positive is up
                        // Cocoa Core Graphics: Origin is upper-left of primary screen, positive is down
                        let nsMouseLoc = NSEvent.mouseLocation

                        mouseLoc = CGPoint(
                            x: nsMouseLoc.x,
                            y: NSHeight(screenFrame) - nsMouseLoc.y)
                    }
                    else {
                        result(false)
                        break
                    }

                    let newLoc = CGPoint(x: mouseLoc.x + CGFloat(dx), y: mouseLoc.y + CGFloat(dy))

                    CGDisplayMoveCursorToPoint(0, newLoc)

                    // By default, Cocoa suppresses mouse events briefly after a call to warp the
                    // cursor to a new location. This is good if you want to draw the user's
                    // attention to the fact that the mouse is now in a particular location, but
                    // it's bad in this case; we get called as part of the handling of edge
                    // scrolling, which means the mouse is typically still in motion, and we want
                    // the cursor to keep moving smoothly uninterrupted.
                    //
                    // This function's main action is to toggle whether the mouse cursor is
                    // associated with the mouse position, but setting it to true when it's
                    // already true has the side-effect of cancelling this motion suppression.
                    //
                    // However, we must NOT call this when relative mouse mode is active,
                    // as it would break the pointer lock established by enableNativeRelativeMouseMode.
                    if !RelativeMouseState.shared.enabled {
                        CGAssociateMouseAndMouseCursorPosition(1 /* true */)
                    }

                    result(true)

                case "enableNativeRelativeMouseMode":
                    let success = self.enableNativeRelativeMouseMode(channel: channel)
                    result(success)

                case "disableNativeRelativeMouseMode":
                    self.disableNativeRelativeMouseMode()
                    result(true)

                case "getMacOSWorkAreaSize":
                    guard Thread.isMainThread,
                          let window = registrar.view?.window,
                          let size = MainFlutterWindow.fullscreenWorkAreaSizes
                            .object(forKey: window)?.sizeValue else {
                        result(nil)
                        break
                    }
                    result([Double(size.width), Double(size.height)])

                default:
                    result(FlutterMethodNotImplemented)
                }
        })
    }
}
