import AVFoundation
import ScreenCaptureKit
import CoreMedia
import CoreAudio
import Accelerate

@available(macOS 13.0, *)
final class Recorder: NSObject {
    private let lock = NSLock()
    private var stream: SCStream?
    private var videoHandler: VideoHandler?
    private var audioHandler: AudioHandler?

    // SCRecordingOutput (macOS 15+) — stored as AnyObject to avoid @available on property
    private var recordingOutput: AnyObject?
    private var videoFilePath = ""
    private var hasVideoOutput = false

    // microphone capture
    private var micEngine: AVAudioEngine?
    private var micFile: AVAudioFile?
    // mic state is touched from the audio tap thread and from the command loop:
    //  - muteLock guards the mute flag
    //  - micLock guards micFile / resampler / first-sample timestamp (tap vs. stop)
    private let muteLock = NSLock()
    private var _micMuted = false
    private var micMuted: Bool {
        get { muteLock.lock(); defer { muteLock.unlock() }; return _micMuted }
        set { muteLock.lock(); _micMuted = newValue; muteLock.unlock() }
    }
    private let micLock = NSLock()
    private var micResampler: AVAudioConverter?
    private var micFirstHostSeconds: Double?      // host-clock time of the first mic sample (micLock)
    private var firstVideoSeconds: Double?       // host-clock PTS of first video / system-audio sample (lock)
    private var firstSystemAudioSeconds: Double?
    private var configObserver: NSObjectProtocol?
    /// The mic is always written as mono 48 kHz float32, whatever the device delivers, so a device
    /// change mid-recording can never produce an unreadable file.
    private static let micRate: Double = 48_000
    private var micDeviceUid: String = ""
    private var micInstall: (() -> Bool)?        // re-attaches the tap to the current input format
    private var micWrittenFrames: Int64 = 0       // frames written to mic.caf (micLock)
    private var lastSystemLevel: Float = 0
    private var lastMicLevel: Float = 0
    private var lastLevelEmitTime: Date = .distantPast

    // voice-only mode: chunks are cut by sample count from the mic tap
    private var micOnly = false
    private var micConverter: AVAudioConverter?
    private var micOutFormat: AVAudioFormat?
    private var micChunkFile: AVAudioFile?
    private var micChunkFrames: Int64 = 0
    private var micChunkTarget: Int64 = 0
    private var micTotalFrames: Int64 = 0
    private static let micOnlyRate: Double = 32_000

    // audio chunk writer state (guarded by lock)
    private var writer: AVAssetWriter?
    private var audioInput: AVAssetWriterInput?
    private var chunkStartPTS: CMTime = .invalid
    private var sessionStarted = false
    private var recordingStoppedEmitted = false
    private var stopContinuation: CheckedContinuation<Void, Never>?

    // job state
    private(set) var isActive = false
    private var jobId = ""
    private var outputDir = URL(fileURLWithPath: "/tmp")
    private var chunkDuration: Double = 30
    private var chunkIndex = 0

    func start(jobId: String, windowId: CGWindowID, chunkDuration: Int, outputDir: String, includeMic: Bool = true, micDeviceUid: String = "") async {
        self.jobId = jobId
        self.chunkDuration = Double(chunkDuration)
        self.outputDir = URL(fileURLWithPath: outputDir)
        self.chunkIndex = 0
        self.hasVideoOutput = false
        self.videoFilePath = ""
        self.recordingStoppedEmitted = false
        self.micDeviceUid = micDeviceUid
        fputs("[swift] start job=\(jobId) windowId=\(windowId)\n", stderr)
        self.micFirstHostSeconds = nil
        self.firstVideoSeconds = nil
        self.firstSystemAudioSeconds = nil
        try? FileManager.default.removeItem(at: self.outputDir.appendingPathComponent("mic.json"))
        // Ask for mic permission up front so the system prompt appears before capture starts.
        // (Later requests return immediately once the user has answered.)
        if includeMic { _ = await requestMicAccess() }

        do {
            try FileManager.default.createDirectory(
                at: self.outputDir, withIntermediateDirectories: true, attributes: nil)

            let content = try await SCShareableContent.excludingDesktopWindows(
                false, onScreenWindowsOnly: true)
            guard let window = content.windows.first(where: { $0.windowID == windowId }) else {
                emitError(id: jobId, message: "Window \(windowId) not found")
                return
            }
            fputs("[swift] window found: \(window.title ?? "(no title)")\n", stderr)

            guard !Task.isCancelled else { return }

            let config = SCStreamConfiguration()
            config.minimumFrameInterval = CMTime(value: 1, timescale: 30)
            config.capturesAudio = true
            config.sampleRate = 48_000
            config.channelCount = 2
            config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange

            // Capture at window's native resolution
            let windowCenter = CGPoint(x: window.frame.midX, y: window.frame.midY)
            let display = content.displays.first(where: { $0.frame.contains(windowCenter) })
                ?? content.displays.first
            let scale = display.map { Double($0.width) / Double($0.frame.width) } ?? 2.0
            config.width  = min(3840, max(640, Int(window.frame.width  * scale) & ~1))
            config.height = min(2160, max(360, Int(window.frame.height * scale) & ~1))

            let filter = SCContentFilter(desktopIndependentWindow: window)
            let captureStream = SCStream(filter: filter, configuration: config, delegate: nil)

            let vh = VideoHandler(recorder: self)
            let ah = AudioHandler(recorder: self)
            videoHandler = vh
            audioHandler = ah

            try captureStream.addStreamOutput(vh, type: .screen,
                sampleHandlerQueue: DispatchQueue(label: "mtt.video"))
            try captureStream.addStreamOutput(ah, type: .audio,
                sampleHandlerQueue: DispatchQueue(label: "mtt.audio"))

            // macOS 15+: SCRecordingOutput produces a complete video+audio file
            if #available(macOS 15.0, *) {
                let videoFile = self.outputDir.appendingPathComponent("recording.mp4")
                videoFilePath = videoFile.path
                let recConfig = SCRecordingOutputConfiguration()
                recConfig.outputURL = videoFile
                recConfig.outputFileType = .mp4
                let ro = SCRecordingOutput(configuration: recConfig, delegate: self)
                try captureStream.addRecordingOutput(ro)
                recordingOutput = ro
                hasVideoOutput = true
                fputs("[swift] SCRecordingOutput → \(videoFilePath)\n", stderr)
            }

            self.stream = captureStream
            isActive = true
            startChunk()
            if includeMic {
                await startMicRecording(deviceUid: micDeviceUid)
            }
            try await captureStream.startCapture()
            fputs("[swift] capture started\n", stderr)
        } catch {
            fputs("[swift] start error: \(error)\n", stderr)
            emitError(id: jobId, message: "start: \(error.localizedDescription)")
        }
    }

    func stop(id: String) async {
        if micOnly {
            guard isActive else { emitStoppedIfNeeded(filePath: "", duration: 0); return }
            isActive = false
            stopMicRecording()   // synchronous: tap callbacks have finished after this
            closeMicChunk(final: true)
            emitStoppedIfNeeded(filePath: "", duration: Double(micTotalFrames) / Recorder.micOnlyRate)
            return
        }
        guard isActive else {
            emitStoppedIfNeeded(filePath: "", duration: 0)
            return
        }
        isActive = false
        // Close the mic file and write mic.json BEFORE stopping the stream: stopping it makes
        // SCRecordingOutput fire its finish callback, which emits recording_stopped and lets the
        // app start mixing. The mic files must be complete by then.
        stopMicRecording()
        writeMicMeta()
        if let s = stream {
            stream = nil
            try? await s.stopCapture()
        }
        finishChunk(isFinal: true)

        // Wait until recording_stopped is emitted before returning.
        // Without this, Recorder is deallocated before SCRecordingOutput
        // calls its delegate, so the callback never fires.
        // If the callback never comes (SCRecordingOutput failure), give up after a while and
        // report whatever file is on disk instead of hanging the Stop forever.
        let fallbackPath = videoFilePath
        DispatchQueue.global().asyncAfter(deadline: .now() + 30) { [weak self] in
            guard let self else { return }
            self.lock.lock(); let done = self.recordingStoppedEmitted; self.lock.unlock()
            if done { return }
            fputs("[swift] stop: no finish callback after 30s, reporting what is on disk\n", stderr)
            let exists = !fallbackPath.isEmpty && FileManager.default.fileExists(atPath: fallbackPath)
            self.emitStoppedIfNeeded(filePath: exists ? fallbackPath : "", duration: 0)
        }
        if !recordingStoppedEmitted {
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                lock.lock()
                if recordingStoppedEmitted {
                    lock.unlock()
                    cont.resume()
                } else {
                    stopContinuation = cont
                    lock.unlock()
                }
            }
        }
    }

    // MARK: - Audio chunk writer

    private func startChunk() {
        lock.lock()
        defer { lock.unlock() }

        let path = outputDir.appendingPathComponent("chunk_\(chunkIndex).m4a")
        guard let w = try? AVAssetWriter(url: path, fileType: .m4a) else {
            fputs("[swift] AVAssetWriter init failed for chunk \(chunkIndex)\n", stderr)
            return
        }

        let ai = AVAssetWriterInput(mediaType: .audio, outputSettings: [
            AVFormatIDKey: kAudioFormatMPEG4AAC,
            AVSampleRateKey: 48_000,
            AVNumberOfChannelsKey: 2,
            AVEncoderBitRateKey: 192_000,
        ])
        ai.expectsMediaDataInRealTime = true
        if w.canAdd(ai) { w.add(ai) }

        guard w.startWriting() else {
            fputs("[swift] startWriting failed for chunk \(chunkIndex): \(w.error?.localizedDescription ?? "?")\n", stderr)
            return
        }

        writer = w
        audioInput = ai
        chunkStartPTS = .invalid
        sessionStarted = false
    }

    private func finishChunk(isFinal: Bool) {
        lock.lock()
        guard let w = writer, sessionStarted else {
            lock.unlock()
            if isFinal && !hasVideoOutput { emitStoppedIfNeeded(filePath: "", duration: Double(chunkIndex) * chunkDuration) }
            return
        }

        let idx = chunkIndex
        let offset = Double(idx) * chunkDuration
        let path = w.outputURL.path

        audioInput?.markAsFinished()
        writer = nil
        audioInput = nil
        sessionStarted = false
        if !isFinal { chunkIndex += 1 }
        lock.unlock()

        w.finishWriting { [weak self] in
            guard let self else { return }
            if w.status == .completed {
                emitChunkReady(id: self.jobId, path: path, offset: offset, index: idx)
            } else {
                fputs("[swift] chunk \(idx) write failed: \(w.error?.localizedDescription ?? "?")\n", stderr)
            }
            if !isFinal {
                self.startChunk()   // always restart, even after failure
            } else if !self.hasVideoOutput {
                self.emitStoppedIfNeeded(filePath: "", duration: offset + self.chunkDuration)
            }
        }
    }

    // MARK: - Sample buffer handlers

    func handleVideo(_ buffer: CMSampleBuffer) {
        guard isActive, CMSampleBufferDataIsReady(buffer) else { return }
        lock.lock()
        guard let w = writer else { lock.unlock(); return }

        let pts = CMSampleBufferGetPresentationTimeStamp(buffer)
        if firstVideoSeconds == nil { firstVideoSeconds = CMTimeGetSeconds(pts) }
        if !sessionStarted {
            w.startSession(atSourceTime: pts)
            chunkStartPTS = pts
            sessionStarted = true
        }

        let elapsed = CMTimeGetSeconds(CMTimeSubtract(pts, chunkStartPTS))
        lock.unlock()

        if elapsed >= chunkDuration {
            finishChunk(isFinal: false)
        }
    }

    func handleAudio(_ buffer: CMSampleBuffer) {
        guard isActive, CMSampleBufferDataIsReady(buffer) else { return }
        lock.lock()
        if firstSystemAudioSeconds == nil {
            firstSystemAudioSeconds = CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(buffer))
        }
        if sessionStarted, audioInput?.isReadyForMoreMediaData == true {
            let audioPTS = CMSampleBufferGetPresentationTimeStamp(buffer)
            if CMTimeCompare(audioPTS, chunkStartPTS) >= 0 {
                audioInput?.append(buffer)
            }
        }
        lock.unlock()

        // Update system audio level for indicator
        let rms = computeRMS(buffer)
        lastSystemLevel = rms
        emitLevelThrottled()
    }

    // MARK: - Microphone capture

    private func requestMicAccess() async -> Bool {
        await withCheckedContinuation { cont in
            AVCaptureDevice.requestAccess(for: .audio) { g in cont.resume(returning: g) }
        }
    }

    private func startMicRecording(deviceUid: String = "") async {
        guard await requestMicAccess() else {
            fputs("[swift] mic: permission denied\n", stderr)
            emitError(id: jobId, message: "Microphone permission denied — grant access in System Settings → Privacy & Security → Microphone")
            return
        }

        let engine = AVAudioEngine()
        let inputNode = engine.inputNode  // access first to force lazy init before prepare()
        guard inputNode.inputFormat(forBus: 0).channelCount > 0 else {
            fputs("[swift] mic: no input device\n", stderr)
            emitError(id: jobId, message: "No microphone input device found")
            return
        }
        engine.prepare()

        // Fixed output format: mono, 48 kHz, float32 — independent of whatever the device delivers.
        let micPath = outputDir.appendingPathComponent("mic.caf")
        let settings: [String: Any] = [
            AVFormatIDKey: kAudioFormatLinearPCM,
            AVSampleRateKey: Recorder.micRate,
            AVNumberOfChannelsKey: 1,
            AVLinearPCMBitDepthKey: 32,
            AVLinearPCMIsFloatKey: true,
            AVLinearPCMIsNonInterleaved: false,
        ]
        let file: AVAudioFile
        do {
            file = try AVAudioFile(forWriting: micPath, settings: settings)
        } catch {
            fputs("[swift] mic: AVAudioFile init failed: \(error)\n", stderr)
            emitError(id: jobId, message: "Cannot create microphone file: \(error.localizedDescription)")
            return
        }
        setMicFile(file)

        guard installMicTap(on: engine) else {
            setMicFile(nil)
            return
        }

        do {
            try engine.start()
            if !deviceUid.isEmpty {
                // audioUnit is non-nil now — stop briefly to switch device without disruption
                engine.stop()
                setInputDevice(uid: deviceUid, on: engine)
                // The new device may have a different format: reinstall the tap against it.
                guard installMicTap(on: engine) else { throw NSError(domain: "mtt.mic", code: 1) }
                try engine.start()
            }
            micEngine = engine
            micInstall = { [weak self] in self?.installMicTap(on: engine) ?? false }
            observeConfigChange(engine, install: { [weak self] in self?.micInstall?() ?? false })
            fputs("[swift] mic started (rate=\(engine.inputNode.inputFormat(forBus: 0).sampleRate) ch=\(engine.inputNode.inputFormat(forBus: 0).channelCount))\n", stderr)
        } catch {
            fputs("[swift] mic: engine start failed: \(error)\n", stderr)
            emitError(id: jobId, message: "Microphone failed to start: \(error.localizedDescription)")
            engine.inputNode.removeTap(onBus: 0)
            setMicFile(nil)
        }
    }

    /// Sync helper so the lock is never held across an `await`.
    private func setMicFile(_ file: AVAudioFile?) {
        micLock.lock()
        micFile = file
        micResampler = nil
        if file != nil { micFirstHostSeconds = nil; micWrittenFrames = 0 }
        micLock.unlock()
    }

    /// (Re)installs the mic tap using the input node's *current* format.
    private func installMicTap(on engine: AVAudioEngine) -> Bool {
        let node = engine.inputNode
        node.removeTap(onBus: 0)
        let fmt = node.inputFormat(forBus: 0)
        guard fmt.channelCount > 0, fmt.sampleRate > 0 else {
            fputs("[swift] mic: input format invalid after change\n", stderr)
            return false
        }
        node.installTap(onBus: 0, bufferSize: 4096, format: fmt) { [weak self] buffer, when in
            self?.micTap(buffer, when)
        }
        return true
    }

    /// Re-attaches the tap when the audio hardware configuration changes mid-recording
    /// (Bluetooth connect/disconnect, USB mic unplugged, sample-rate change). Without this the
    /// engine stops and the rest of the recording has no mic.
    private func observeConfigChange(_ engine: AVAudioEngine, install: @escaping () -> Bool) {
        if let o = configObserver { NotificationCenter.default.removeObserver(o) }
        configObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil
        ) { [weak self] _ in
            guard let self, self.isActive, self.micEngine === engine else { return }
            fputs("[swift] mic: audio configuration changed, re-attaching\n", stderr)
            engine.stop()
            if !self.micDeviceUid.isEmpty { self.setInputDevice(uid: self.micDeviceUid, on: engine) }
            guard install() else {
                emitError(id: self.jobId, message: "Microphone lost after an audio device change")
                return
            }
            do { try engine.start() }
            catch {
                fputs("[swift] mic: restart after config change failed: \(error)\n", stderr)
                emitError(id: self.jobId, message: "Microphone lost after an audio device change")
            }
        }
    }

    /// Audio-thread tap: downmix → fixed 48 kHz mono → (mute → zeros) → file.
    private func micTap(_ buffer: AVAudioPCMBuffer, _ when: AVAudioTime) {
        micLock.lock()
        defer { micLock.unlock() }
        guard let file = micFile, let mono = downmixToMono(buffer) else { return }

        var out = mono
        if mono.format.sampleRate != Recorder.micRate {
            guard let r = resampleToMicRate(mono) else { return }
            out = r
        }
        guard out.frameLength > 0 else { return }

        let bufferHost: Double? = when.isHostTimeValid ? AVAudioTime.seconds(forHostTime: when.hostTime) : nil
        if micFirstHostSeconds == nil {
            // Host-clock time of the first sample: same timebase as ScreenCaptureKit's PTS, which
            // lets the mix place the mic exactly where it belongs in the recording.
            micFirstHostSeconds = bufferHost
                ?? CMTimeGetSeconds(CMClockGetTime(CMClockGetHostTimeClock()))
                    - Double(buffer.frameLength) / buffer.format.sampleRate
        } else if let first = micFirstHostSeconds, let host = bufferHost {
            // The engine was stopped for a moment (device switch, route change) or dropped audio:
            // pad the gap with silence so the file stays aligned with the video.
            let gap = Int64((host - first) * Recorder.micRate) - micWrittenFrames
            if gap > Int64(0.25 * Recorder.micRate), gap < Int64(600 * Recorder.micRate) {
                writeMicSilence(frames: gap, to: file)
            }
        }

        if micMuted {
            // Keep the timeline aligned with the video: write silence, never skip.
            if let d = out.floatChannelData?[0] { memset(d, 0, Int(out.frameLength) * MemoryLayout<Float>.size) }
            lastMicLevel = 0
        } else {
            lastMicLevel = computeRMS(out)
        }
        emitLevelThrottled()
        do { try file.write(from: out); micWrittenFrames += Int64(out.frameLength) }
        catch { fputs("[swift] mic: write error: \(error)\n", stderr) }
    }

    /// Called with micLock held.
    private func writeMicSilence(frames: Int64, to file: AVAudioFile) {
        guard let fmt = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: Recorder.micRate,
                                      channels: 1, interleaved: false) else { return }
        var left = frames
        let step = Int64(Recorder.micRate * 5)
        while left > 0 {
            let n = min(left, step)
            guard let b = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: AVAudioFrameCount(n)),
                  let d = b.floatChannelData?[0] else { return }
            b.frameLength = AVAudioFrameCount(n)
            memset(d, 0, Int(n) * MemoryLayout<Float>.size)
            do { try file.write(from: b); micWrittenFrames += n } catch { return }
            left -= n
        }
        fputs("[swift] mic: padded \(Double(frames) / Recorder.micRate)s gap with silence\n", stderr)
    }

    /// Averages all channels into one (devices can deliver 1, 2, 3+ channels).
    private func downmixToMono(_ buf: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        guard let src = buf.floatChannelData else { return nil }
        let n = Int(buf.frameLength), ch = Int(buf.format.channelCount)
        guard n > 0, ch > 0,
              let fmt = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: buf.format.sampleRate,
                                      channels: 1, interleaved: false),
              let out = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: buf.frameLength),
              let dst = out.floatChannelData?[0] else { return nil }
        out.frameLength = buf.frameLength
        let len = vDSP_Length(n)
        if buf.format.isInterleaved {
            let stride = vDSP_Stride(buf.stride)
            memset(dst, 0, n * MemoryLayout<Float>.size)
            for c in 0..<ch { vDSP_vadd(dst, 1, src[0] + c, stride, dst, 1, len) }
        } else {
            memcpy(dst, src[0], n * MemoryLayout<Float>.size)
            if ch > 1 { for c in 1..<ch { vDSP_vadd(dst, 1, src[c], 1, dst, 1, len) } }
        }
        if ch > 1 { var k = 1 / Float(ch); vDSP_vsmul(dst, 1, &k, dst, 1, len) }
        return out
    }

    /// Called with micLock held.
    private func resampleToMicRate(_ buf: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        guard let outFmt = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: Recorder.micRate,
                                         channels: 1, interleaved: false) else { return nil }
        if micResampler == nil || micResampler?.inputFormat.sampleRate != buf.format.sampleRate {
            micResampler = AVAudioConverter(from: buf.format, to: outFmt)
        }
        guard let conv = micResampler else { return nil }
        let cap = AVAudioFrameCount(Double(buf.frameLength) * Recorder.micRate / buf.format.sampleRate) + 64
        guard let out = AVAudioPCMBuffer(pcmFormat: outFmt, frameCapacity: cap) else { return nil }
        var supplied = false
        var err: NSError?
        conv.convert(to: out, error: &err) { _, status in
            if supplied { status.pointee = .noDataNow; return nil }
            supplied = true
            status.pointee = .haveData
            return buf
        }
        return err == nil ? out : nil
    }

    /// Writes mic.json: where the mic starts relative to the start of recording.mp4 (seconds, can be
    /// negative if the mic came up first). The mixer uses this instead of guessing from file lengths.
    private func writeMicMeta() {
        micLock.lock(); let micStart = micFirstHostSeconds; micLock.unlock()
        lock.lock()
        let refs = [firstVideoSeconds, firstSystemAudioSeconds].compactMap { $0 }
        lock.unlock()
        guard let micStart, let ref = refs.min() else { return }
        let meta: [String: Any] = ["start_offset": micStart - ref, "sample_rate": Recorder.micRate, "channels": 1]
        guard let data = try? JSONSerialization.data(withJSONObject: meta) else { return }
        try? data.write(to: outputDir.appendingPathComponent("mic.json"), options: .atomic)
        fputs("[swift] mic offset = \(micStart - ref)s\n", stderr)
    }

    // MARK: - Voice-only recording (no screen capture)

    func startMicOnly(jobId: String, chunkDuration: Int, outputDir: String, micDeviceUid: String) async {
        self.jobId = jobId
        self.chunkDuration = Double(chunkDuration)
        self.outputDir = URL(fileURLWithPath: outputDir)
        self.chunkIndex = 0
        self.micOnly = true
        self.hasVideoOutput = false
        self.recordingStoppedEmitted = false
        self.micDeviceUid = micDeviceUid
        self.micChunkTarget = Int64(Double(chunkDuration) * Recorder.micOnlyRate)
        fputs("[swift] start voice-only job=\(jobId)\n", stderr)

        do {
            try FileManager.default.createDirectory(
                at: self.outputDir, withIntermediateDirectories: true, attributes: nil)
        } catch {
            emitError(id: jobId, message: "start: \(error.localizedDescription)")
            return
        }

        let granted = await withCheckedContinuation { cont in
            AVCaptureDevice.requestAccess(for: .audio) { g in cont.resume(returning: g) }
        }
        guard granted else {
            emitError(id: jobId, message: "Microphone permission denied — grant access in System Settings → Privacy & Security → Microphone")
            return
        }

        let engine = AVAudioEngine()
        let inputNode = engine.inputNode
        let inputFormat = inputNode.inputFormat(forBus: 0)
        guard inputFormat.channelCount > 0, inputFormat.sampleRate > 0 else {
            emitError(id: jobId, message: "No microphone input device found")
            return
        }
        guard let outFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: Recorder.micOnlyRate,
                                            channels: 1, interleaved: false) else {
            emitError(id: jobId, message: "Could not set up audio conversion")
            return
        }
        micOutFormat = outFormat
        micConverter = nil   // built lazily from the downmixed (mono) input, rebuilt if the rate changes
        engine.prepare()

        // Installs the tap against the input node's *current* format (it changes with the device).
        let installTap: () -> Bool = { [weak self] in
            inputNode.removeTap(onBus: 0)
            let fmt = inputNode.inputFormat(forBus: 0)
            guard fmt.channelCount > 0, fmt.sampleRate > 0 else { return false }
            inputNode.installTap(onBus: 0, bufferSize: 4096, format: fmt) { buffer, _ in self?.micOnlyIngest(buffer) }
            return true
        }
        _ = installTap()

        isActive = true
        do {
            try engine.start()
            if !micDeviceUid.isEmpty {
                engine.stop()
                setInputDevice(uid: micDeviceUid, on: engine)
                _ = installTap()
                try engine.start()
            }
            micEngine = engine
            micInstall = installTap
            observeConfigChange(engine, install: { [weak self] in self?.micInstall?() ?? false })
            fputs("[swift] voice-only started (rate=\(inputFormat.sampleRate) ch=\(inputFormat.channelCount))\n", stderr)
        } catch {
            isActive = false
            inputNode.removeTap(onBus: 0)
            emitError(id: jobId, message: "start: \(error.localizedDescription)")
        }
    }

    /// Runs on the audio tap thread. Converts to mono 32 kHz and writes into fixed-length chunks,
    /// splitting buffers exactly at the boundary so chunk N always starts at N × chunkDuration.
    private func micOnlyIngest(_ buffer: AVAudioPCMBuffer) {
        guard isActive, let fmt = micOutFormat, let mono = downmixToMono(buffer) else { return }
        if micConverter == nil || micConverter?.inputFormat.sampleRate != mono.format.sampleRate {
            micConverter = AVAudioConverter(from: mono.format, to: fmt)
        }
        guard let conv = micConverter else { return }
        let ratio = fmt.sampleRate / mono.format.sampleRate
        let cap = AVAudioFrameCount(Double(mono.frameLength) * ratio) + 64
        guard let out = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: cap) else { return }

        var supplied = false
        var err: NSError?
        conv.convert(to: out, error: &err) { _, status in
            if supplied { status.pointee = .noDataNow; return nil }
            supplied = true
            status.pointee = .haveData
            return mono
        }
        if err != nil || out.frameLength == 0 { return }

        let frames = Int(out.frameLength)
        guard let data = out.floatChannelData?[0] else { return }
        if micMuted {
            // keep the timeline aligned: write silence
            memset(data, 0, frames * MemoryLayout<Float>.size)
            lastMicLevel = 0
        } else {
            lastMicLevel = computeRMS(out)
        }
        lastSystemLevel = 0
        emitLevelThrottled()

        var offset = 0
        while offset < frames {
            if micChunkFile == nil && !openMicChunk() { return }
            let room = Int(micChunkTarget - micChunkFrames)
            let n = min(frames - offset, room)
            guard let slice = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: AVAudioFrameCount(n)),
                  let dst = slice.floatChannelData?[0] else { return }
            memcpy(dst, data + offset, n * MemoryLayout<Float>.size)
            slice.frameLength = AVAudioFrameCount(n)
            do { try micChunkFile?.write(from: slice) }
            catch { fputs("[swift] voice-only write error: \(error)\n", stderr) }
            micChunkFrames += Int64(n)
            micTotalFrames += Int64(n)
            offset += n
            if micChunkFrames >= micChunkTarget { closeMicChunk(final: false) }
        }
    }

    private func openMicChunk() -> Bool {
        let path = outputDir.appendingPathComponent("chunk_\(chunkIndex).m4a")
        let settings: [String: Any] = [
            AVFormatIDKey: kAudioFormatMPEG4AAC,
            AVSampleRateKey: Recorder.micOnlyRate,
            AVNumberOfChannelsKey: 1,
            AVEncoderBitRateKey: 64_000,
        ]
        do {
            micChunkFile = try AVAudioFile(forWriting: path, settings: settings)
            micChunkFrames = 0
            return true
        } catch {
            fputs("[swift] voice-only: cannot open chunk \(chunkIndex): \(error)\n", stderr)
            emitError(id: jobId, message: "Cannot write audio: \(error.localizedDescription)")
            return false
        }
    }

    private func closeMicChunk(final: Bool) {
        guard let file = micChunkFile else { return }
        let path = file.url.path
        micChunkFile = nil   // dealloc finalizes the m4a
        let idx = chunkIndex
        chunkIndex += 1
        micChunkFrames = 0
        emitChunkReady(id: jobId, path: path, offset: Double(idx) * chunkDuration, index: idx)
    }

    func toggleMic(enabled: Bool) async {
        if micOnly { micMuted = !enabled; return }
        if enabled {
            if micEngine != nil {
                // Engine already running — just unmute
                micMuted = false
            } else {
                micMuted = false
                await startMicRecording(deviceUid: micDeviceUid)
            }
        } else {
            micMuted = true
        }
    }

    private func emitLevelThrottled() {
        let now = Date()
        guard now.timeIntervalSince(lastLevelEmitTime) >= 0.1 else { return }
        lastLevelEmitTime = now
        emitAudioLevel(id: jobId, systemLevel: lastSystemLevel, micLevel: lastMicLevel)
    }

    private func computeRMS(_ buffer: CMSampleBuffer) -> Float {
        guard let blockBuffer = CMSampleBufferGetDataBuffer(buffer) else { return 0 }
        var totalLength = 0
        var dataPointer: UnsafeMutablePointer<Int8>?
        guard CMBlockBufferGetDataPointer(blockBuffer, atOffset: 0, lengthAtOffsetOut: nil,
                                          totalLengthOut: &totalLength, dataPointerOut: &dataPointer) == noErr,
              let ptr = dataPointer, totalLength > 0 else { return 0 }
        let samples = vDSP_Length(totalLength / MemoryLayout<Float32>.size)
        guard samples > 0 else { return 0 }
        var rms: Float = 0
        vDSP_rmsqv(UnsafeRawPointer(ptr).assumingMemoryBound(to: Float32.self), 1, &rms, samples)
        return min(rms, 1.0)
    }

    private func computeRMS(_ buffer: AVAudioPCMBuffer) -> Float {
        guard let channelData = buffer.floatChannelData else { return 0 }
        let frameCount = vDSP_Length(buffer.frameLength)
        guard frameCount > 0 else { return 0 }
        var rms: Float = 0
        vDSP_rmsqv(channelData[0], 1, &rms, frameCount)
        return min(rms, 1.0)
    }

    /// Points the engine's input at the device with this CoreAudio UID. Empty UID = system default.
    /// Returns false (and tells the UI) if the device is not connected; the default is used then.
    @discardableResult
    private func setInputDevice(uid: String, on engine: AVAudioEngine) -> Bool {
        guard !uid.isEmpty else { return true }
        guard let deviceID = coreAudioDeviceID(forUID: uid) else {
            fputs("[swift] mic: device '\(uid)' not connected, using default\n", stderr)
            emitError(id: jobId, message: "Selected microphone is not connected — using the system default")
            return false
        }
        guard let unit = engine.inputNode.audioUnit else {
            fputs("[swift] mic: audioUnit nil, cannot set device '\(uid)'\n", stderr)
            return false
        }
        var id = deviceID
        let status = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice,
                                          kAudioUnitScope_Global, 0,
                                          &id, UInt32(MemoryLayout<AudioDeviceID>.size))
        if status != noErr { fputs("[swift] mic: set device failed (\(status))\n", stderr) }
        return status == noErr
    }

    /// Switches microphone while recording (or remembers the choice if the mic is not running yet).
    func setMicDevice(uid: String) async {
        micDeviceUid = uid
        guard isActive, let engine = micEngine, let install = micInstall else { return }
        engine.stop()
        setInputDevice(uid: uid, on: engine)
        guard install() else {
            emitError(id: jobId, message: "Could not switch microphone")
            return
        }
        do {
            try engine.start()
            fputs("[swift] mic: switched to \(uid.isEmpty ? "system default" : uid)\n", stderr)
        } catch {
            fputs("[swift] mic: restart after switch failed: \(error)\n", stderr)
            emitError(id: jobId, message: "Could not switch microphone: \(error.localizedDescription)")
        }
    }

    private func stopMicRecording() {
        if let o = configObserver { NotificationCenter.default.removeObserver(o); configObserver = nil }
        guard let engine = micEngine else { return }
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        micEngine = nil
        micInstall = nil
        // Take micLock so a tap callback still in flight finishes its write first, then nil the
        // file: AVAudioFile.deinit flushes + closes it.
        micLock.lock()
        micFile = nil
        micResampler = nil
        micLock.unlock()
        fputs("[swift] mic stopped\n", stderr)
    }

    // MARK: - Helpers

    func emitStoppedIfNeeded(filePath: String, duration: Double) {
        lock.lock()
        guard !recordingStoppedEmitted else { lock.unlock(); return }
        recordingStoppedEmitted = true
        let cont = stopContinuation
        stopContinuation = nil
        lock.unlock()
        emitRecordingStopped(id: jobId, filePath: filePath, duration: duration)
        cont?.resume()
    }
}

// MARK: - SCRecordingOutputDelegate (macOS 15+)

@available(macOS 15.0, *)
extension Recorder: SCRecordingOutputDelegate {
    func recordingOutputDidStartRecording(_ recordingOutput: SCRecordingOutput) {
        fputs("[swift] SCRecordingOutput started\n", stderr)
    }

    func recordingOutputDidFinishRecording(_ recordingOutput: SCRecordingOutput) {
        let duration = CMTimeGetSeconds(recordingOutput.recordedDuration)
        fputs("[swift] SCRecordingOutput finished → \(videoFilePath) (\(duration)s)\n", stderr)
        self.recordingOutput = nil
        hasVideoOutput = false
        emitStoppedIfNeeded(filePath: videoFilePath, duration: duration)
    }

    func recordingOutput(_ recordingOutput: SCRecordingOutput, didFailWithError error: any Error) {
        fputs("[swift] SCRecordingOutput error: \(error)\n", stderr)
        hasVideoOutput = false
        self.recordingOutput = nil
        // finishChunk(isFinal:true) will emit recording_stopped as fallback
    }
}

// MARK: - Stream output handlers

@available(macOS 13.0, *)
private final class VideoHandler: NSObject, SCStreamOutput {
    weak var recorder: Recorder?
    init(recorder: Recorder) { self.recorder = recorder }
    func stream(_ s: SCStream, didOutputSampleBuffer buf: CMSampleBuffer, of t: SCStreamOutputType) {
        recorder?.handleVideo(buf)
    }
}

@available(macOS 13.0, *)
private final class AudioHandler: NSObject, SCStreamOutput {
    weak var recorder: Recorder?
    init(recorder: Recorder) { self.recorder = recorder }
    func stream(_ s: SCStream, didOutputSampleBuffer buf: CMSampleBuffer, of t: SCStreamOutputType) {
        recorder?.handleAudio(buf)
    }
}
