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
    private var micMuted = false
    private var micDeviceLabel: String = ""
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

    func start(jobId: String, windowId: CGWindowID, chunkDuration: Int, outputDir: String, includeMic: Bool = true, micDeviceLabel: String = "") async {
        self.jobId = jobId
        self.chunkDuration = Double(chunkDuration)
        self.outputDir = URL(fileURLWithPath: outputDir)
        self.chunkIndex = 0
        self.hasVideoOutput = false
        self.videoFilePath = ""
        self.recordingStoppedEmitted = false
        self.micDeviceLabel = micDeviceLabel
        fputs("[swift] start job=\(jobId) windowId=\(windowId)\n", stderr)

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
                await startMicRecording(deviceLabel: micDeviceLabel)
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
        if let s = stream {
            stream = nil
            try? await s.stopCapture()
        }
        stopMicRecording()
        finishChunk(isFinal: true)

        // Wait until recording_stopped is emitted before returning.
        // Without this, Recorder is deallocated before SCRecordingOutput
        // calls its delegate, so the callback never fires.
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

    private func startMicRecording(deviceLabel: String = "") async {
        let granted = await withCheckedContinuation { cont in
            AVCaptureDevice.requestAccess(for: .audio) { g in cont.resume(returning: g) }
        }
        guard granted else {
            fputs("[swift] mic: permission denied\n", stderr)
            emitError(id: jobId, message: "Microphone permission denied — grant access in System Settings → Privacy & Security → Microphone")
            return
        }

        let engine = AVAudioEngine()
        let inputNode = engine.inputNode  // access first to force lazy init before prepare()

        let inputFormat = inputNode.inputFormat(forBus: 0)
        guard inputFormat.channelCount > 0 else {
            fputs("[swift] mic: no input device\n", stderr)
            emitError(id: jobId, message: "No microphone input device found")
            return
        }

        engine.prepare()

        let micPath = outputDir.appendingPathComponent("mic.caf")
        let settings: [String: Any] = [
            AVFormatIDKey: kAudioFormatLinearPCM,
            AVSampleRateKey: inputFormat.sampleRate,
            AVNumberOfChannelsKey: inputFormat.channelCount,
            AVLinearPCMBitDepthKey: 32,
            AVLinearPCMIsFloatKey: true,
            AVLinearPCMIsNonInterleaved: false,
        ]
        do {
            micFile = try AVAudioFile(forWriting: micPath, settings: settings)
        } catch {
            fputs("[swift] mic: AVAudioFile init failed: \(error)\n", stderr)
            return
        }

        let tapBlock: AVAudioNodeTapBlock = { [weak self] buffer, _ in
            guard let self, let file = self.micFile else { return }
            if self.micMuted {
                // Write silence to keep timeline aligned with video
                if let silent = AVAudioPCMBuffer(pcmFormat: buffer.format, frameCapacity: buffer.frameLength) {
                    silent.frameLength = buffer.frameLength
                    // floatChannelData is zeroed by default on init
                    try? file.write(from: silent)
                }
                self.lastMicLevel = 0
                self.emitLevelThrottled()
                return
            }
            let rms = self.computeRMS(buffer)
            self.lastMicLevel = rms
            self.emitLevelThrottled()
            do {
                try file.write(from: buffer)
            } catch {
                fputs("[swift] mic: write error: \(error)\n", stderr)
            }
        }

        let installTap = {
            inputNode.removeTap(onBus: 0)
            inputNode.installTap(onBus: 0, bufferSize: 4096, format: inputFormat, block: tapBlock)
        }
        installTap()

        do {
            try engine.start()
            if !deviceLabel.isEmpty {
                // audioUnit is non-nil now — stop briefly to switch device without disruption
                engine.stop()
                setInputDevice(label: deviceLabel, on: engine)
                // Reinstall tap: stop() may have removed it
                installTap()
                try engine.start()
            }
            micEngine = engine
            fputs("[swift] mic started (rate=\(inputFormat.sampleRate) ch=\(inputFormat.channelCount))\n", stderr)
        } catch {
            fputs("[swift] mic: engine start failed: \(error)\n", stderr)
            inputNode.removeTap(onBus: 0)
            micFile = nil
        }
    }

    // MARK: - Voice-only recording (no screen capture)

    func startMicOnly(jobId: String, chunkDuration: Int, outputDir: String, micDeviceLabel: String) async {
        self.jobId = jobId
        self.chunkDuration = Double(chunkDuration)
        self.outputDir = URL(fileURLWithPath: outputDir)
        self.chunkIndex = 0
        self.micOnly = true
        self.hasVideoOutput = false
        self.recordingStoppedEmitted = false
        self.micDeviceLabel = micDeviceLabel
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
                                            channels: 1, interleaved: false),
              let converter = AVAudioConverter(from: inputFormat, to: outFormat) else {
            emitError(id: jobId, message: "Could not set up audio conversion")
            return
        }
        micOutFormat = outFormat
        micConverter = converter
        engine.prepare()

        let tap: AVAudioNodeTapBlock = { [weak self] buffer, _ in self?.micOnlyIngest(buffer) }
        let installTap = {
            inputNode.removeTap(onBus: 0)
            inputNode.installTap(onBus: 0, bufferSize: 4096, format: inputFormat, block: tap)
        }
        installTap()

        isActive = true
        do {
            try engine.start()
            if !micDeviceLabel.isEmpty {
                engine.stop()
                setInputDevice(label: micDeviceLabel, on: engine)
                installTap()
                try engine.start()
            }
            micEngine = engine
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
        guard isActive, let conv = micConverter, let fmt = micOutFormat else { return }
        let ratio = fmt.sampleRate / buffer.format.sampleRate
        let cap = AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 64
        guard let out = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: cap) else { return }

        var supplied = false
        var err: NSError?
        conv.convert(to: out, error: &err) { _, status in
            if supplied { status.pointee = .noDataNow; return nil }
            supplied = true
            status.pointee = .haveData
            return buffer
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
                await startMicRecording(deviceLabel: micDeviceLabel)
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

    /// Finds the CoreAudio AudioDeviceID for a given AVCaptureDevice UID by
    /// enumerating all CoreAudio devices (avoids the broken CFString qualifier path).
    private func coreAudioDeviceID(forUID targetUID: String) -> AudioDeviceID? {
        var propAddr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        var propSize: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject),
                                             &propAddr, 0, nil, &propSize) == noErr else { return nil }
        let count = Int(propSize) / MemoryLayout<AudioDeviceID>.size
        var ids = [AudioDeviceID](repeating: AudioDeviceID(kAudioObjectUnknown), count: count)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject),
                                         &propAddr, 0, nil, &propSize, &ids) == noErr else { return nil }

        var uidAddr = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyDeviceUID,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        for id in ids {
            var uid: CFString? = nil
            var sz = UInt32(MemoryLayout<CFString?>.size)
            if AudioObjectGetPropertyData(id, &uidAddr, 0, nil, &sz, &uid) == noErr,
               let uid, (uid as String) == targetUID {
                return id
            }
        }
        return nil
    }

    private func setInputDevice(label: String, on engine: AVAudioEngine) {
        guard !label.isEmpty else { return }
        guard let captureDevice = AVCaptureDevice.devices(for: .audio)
            .first(where: { $0.localizedName == label }) else {
            fputs("[swift] mic: device '\(label)' not found, using default\n", stderr)
            return
        }
        guard let deviceID = coreAudioDeviceID(forUID: captureDevice.uniqueID) else {
            fputs("[swift] mic: CoreAudio lookup failed for '\(label)'\n", stderr)
            return
        }
        guard let unit = engine.inputNode.audioUnit else {
            fputs("[swift] mic: audioUnit nil, cannot set device '\(label)'\n", stderr)
            return
        }
        var id = deviceID
        AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice,
                             kAudioUnitScope_Global, 0,
                             &id, UInt32(MemoryLayout<AudioDeviceID>.size))
    }

    private func stopMicRecording() {
        guard let engine = micEngine else { return }
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        micEngine = nil
        // nil-ing micFile calls AVAudioFile.deinit which flushes + closes the file.
        // engine.stop() is synchronous so all tap callbacks have finished by this point.
        micFile = nil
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
