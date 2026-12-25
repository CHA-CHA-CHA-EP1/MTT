import CoreAudio
import Foundation

/// A microphone / input device as seen by CoreAudio. `uid` is stable across reboots and is what we
/// use to pick the device; names can repeat or change.
struct AudioInputInfo {
    let uid: String
    let name: String
    let isDefault: Bool
}

private func globalAddress(_ selector: AudioObjectPropertySelector,
                           scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
}

private func stringProperty(_ id: AudioObjectID, _ selector: AudioObjectPropertySelector) -> String? {
    var addr = globalAddress(selector)
    var ref: Unmanaged<CFString>?
    var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
    let status = withUnsafeMutablePointer(to: &ref) {
        AudioObjectGetPropertyData(id, &addr, 0, nil, &size, $0)
    }
    guard status == noErr, let ref else { return nil }
    return ref.takeRetainedValue() as String
}

private func allDeviceIDs() -> [AudioDeviceID] {
    var addr = globalAddress(kAudioHardwarePropertyDevices)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size) == noErr else { return [] }
    var ids = [AudioDeviceID](repeating: AudioDeviceID(kAudioObjectUnknown), count: Int(size) / MemoryLayout<AudioDeviceID>.size)
    guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &ids) == noErr else { return [] }
    return ids
}

private func inputChannelCount(_ id: AudioDeviceID) -> Int {
    var addr = globalAddress(kAudioDevicePropertyStreamConfiguration, scope: kAudioDevicePropertyScopeInput)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(id, &addr, 0, nil, &size) == noErr, size > 0 else { return 0 }
    let raw = UnsafeMutableRawPointer.allocate(byteCount: Int(size), alignment: MemoryLayout<AudioBufferList>.alignment)
    defer { raw.deallocate() }
    guard AudioObjectGetPropertyData(id, &addr, 0, nil, &size, raw) == noErr else { return 0 }
    let list = UnsafeMutableAudioBufferListPointer(raw.assumingMemoryBound(to: AudioBufferList.self))
    return list.reduce(0) { $0 + Int($1.mNumberChannels) }
}

private func defaultInputDeviceID() -> AudioDeviceID? {
    var addr = globalAddress(kAudioHardwarePropertyDefaultInputDevice)
    var id = AudioDeviceID(kAudioObjectUnknown)
    var size = UInt32(MemoryLayout<AudioDeviceID>.size)
    guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &addr, 0, nil, &size, &id) == noErr,
          id != AudioDeviceID(kAudioObjectUnknown) else { return nil }
    return id
}

/// Every device that can capture audio, default input first.
func audioInputDevices() -> [AudioInputInfo] {
    let defaultID = defaultInputDeviceID()
    var result: [AudioInputInfo] = []
    for id in allDeviceIDs() where inputChannelCount(id) > 0 {
        guard let uid = stringProperty(id, kAudioDevicePropertyDeviceUID) else { continue }
        let name = stringProperty(id, kAudioObjectPropertyName) ?? uid
        result.append(AudioInputInfo(uid: uid, name: name, isDefault: id == defaultID))
    }
    return result.sorted { ($0.isDefault ? 0 : 1, $0.name) < ($1.isDefault ? 0 : 1, $1.name) }
}

/// CoreAudio device id for a UID, if that device is currently connected.
func coreAudioDeviceID(forUID target: String) -> AudioDeviceID? {
    allDeviceIDs().first { stringProperty($0, kAudioDevicePropertyDeviceUID) == target }
}
