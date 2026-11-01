// Arya system-audio helper.
//
// Captures system audio output via a CoreAudio process tap (macOS 14.2+)
// into a WAV file, out of process so a capture crash can never take down the
// app. Control protocol:
//   args:    --output <wav path> --status <status json path>
//   signals: SIGUSR1 pause, SIGUSR2 resume, SIGTERM finalize + exit
//   status:  one JSON object per line appended to the status file:
//            {"event":"ready"} | {"event":"level","value":0.42}
//            {"event":"error","message":"..."} | {"event":"stopped"}
//
// The WAV header is finalized on clean shutdown; after a crash the parent
// repairs the header from file length (same rule as the mic recorder).

import AVFoundation
import CoreAudio
import Foundation
import Darwin

final class StatusWriter {
    private let handle: FileHandle?
    private let lock = NSLock()

    init(path: String) {
        FileManager.default.createFile(atPath: path, contents: nil)
        handle = FileHandle(forWritingAtPath: path)
    }

    func emit(_ object: [String: Any]) {
        lock.lock(); defer { lock.unlock() }
        guard let handle,
              let data = try? JSONSerialization.data(withJSONObject: object)
        else { return }
        do {
            try handle.seekToEnd()
            try handle.write(contentsOf: data)
            try handle.write(contentsOf: Data("\n".utf8))
        } catch { /* Parent also monitors process exit if the status disk fails. */ }
    }
}

final class WavFileWriter {
    private let handle: FileHandle
    private var dataBytes: UInt64 = 0
    private let sampleRate: UInt32
    private let channels: UInt16

    init?(path: String, sampleRate: UInt32, channels: UInt16) {
        self.sampleRate = sampleRate
        self.channels = channels
        FileManager.default.createFile(atPath: path, contents: nil)
        guard let handle = FileHandle(forWritingAtPath: path) else { return nil }
        self.handle = handle
        guard writeHeader(dataLength: 0) else { return nil }
    }

    private func writeHeader(dataLength: UInt32) -> Bool {
        var header = Data()
        func append(_ string: String) { header.append(Data(string.utf8)) }
        func append32(_ value: UInt32) { withUnsafeBytes(of: value.littleEndian) { header.append(contentsOf: $0) } }
        func append16(_ value: UInt16) { withUnsafeBytes(of: value.littleEndian) { header.append(contentsOf: $0) } }
        let byteRate = sampleRate * UInt32(channels) * 2
        append("RIFF"); append32(36 &+ dataLength); append("WAVE")
        append("fmt "); append32(16); append16(1); append16(channels)
        append32(sampleRate); append32(byteRate); append16(UInt16(channels * 2)); append16(16)
        append("data"); append32(dataLength)
        do { try handle.seek(toOffset: 0); try handle.write(contentsOf: header); return true } catch { return false }
    }

    func write(samples: UnsafeBufferPointer<Float>) -> Bool {
        guard dataBytes + UInt64(samples.count) * 2 <= UInt64(UInt32.max) - 36 else { return false }
        var pcm = Data(capacity: samples.count * 2)
        for sample in samples {
            let clamped = max(-1.0, min(1.0, sample))
            var value = Int16(clamped * Float(Int16.max)).littleEndian
            withUnsafeBytes(of: &value) { pcm.append(contentsOf: $0) }
        }
        do { try handle.seekToEnd(); try handle.write(contentsOf: pcm) } catch { return false }
        dataBytes += UInt64(pcm.count)
        return true
    }

    func finalize() -> Bool {
        let headerOK = writeHeader(dataLength: UInt32(dataBytes))
        do { try handle.synchronize(); try handle.close(); return headerOK } catch { return false }
    }
}

// Single producer (CoreAudio), single consumer (writer queue). Fixed storage
// prevents callback allocation and bounded capacity prevents a stalled disk
// from growing memory. Darwin atomics support our macOS 14.2 deployment target.
final class CaptureRing {
    private let capacity: Int32
    private let samples: UnsafeMutablePointer<Float>
    private let readIndex = UnsafeMutablePointer<Int32>.allocate(capacity: 1)
    private let writeIndex = UnsafeMutablePointer<Int32>.allocate(capacity: 1)
    private let pauseFlag = UnsafeMutablePointer<Int32>.allocate(capacity: 1)
    private let dropped = UnsafeMutablePointer<Int32>.allocate(capacity: 1)
    private let invalid = UnsafeMutablePointer<Int32>.allocate(capacity: 1)

    init(capacity: Int32 = 1 << 20) {
        self.capacity = capacity
        samples = .allocate(capacity: Int(capacity))
        samples.initialize(repeating: 0, count: Int(capacity))
        for p in [readIndex, writeIndex, pauseFlag, dropped, invalid] { p.initialize(to: 0) }
    }
    deinit {
        samples.deinitialize(count: Int(capacity)); samples.deallocate()
        for p in [readIndex, writeIndex, pauseFlag, dropped, invalid] { p.deinitialize(count: 1); p.deallocate() }
    }
    private func load(_ pointer: UnsafeMutablePointer<Int32>) -> Int32 { OSAtomicAdd32Barrier(0, pointer) }
    func pause(_ value: Bool) {
        let target: Int32 = value ? 1 : 0
        while true { let old = load(pauseFlag); if OSAtomicCompareAndSwap32Barrier(old, target, pauseFlag) { return } }
    }
    var droppedFrames: Int32 { load(dropped) }
    var invalidBuffers: Int32 { load(invalid) }

    func enqueue(_ list: UnsafePointer<AudioBufferList>, channels: Int, planar: Bool) {
        if load(pauseFlag) != 0 { return }
        let buffers = UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: list))
        guard channels > 0, buffers.count == (planar ? channels : 1),
              buffers.allSatisfy({ $0.mData != nil && Int($0.mNumberChannels) == (planar ? 1 : channels) }) else {
            OSAtomicIncrement32Barrier(invalid); return
        }
        let frameBytes = MemoryLayout<Float>.size * (planar ? 1 : channels)
        let byteCount = Int(buffers[0].mDataByteSize)
        guard byteCount % frameBytes == 0, buffers.allSatisfy({ Int($0.mDataByteSize) == byteCount }) else {
            OSAtomicIncrement32Barrier(invalid); return
        }
        let frames = byteCount / frameBytes
        let count = frames * channels
        let write = load(writeIndex), read = load(readIndex)
        let free = Int((read - write - 1 + capacity) % capacity)
        guard count <= free else { OSAtomicAdd32Barrier(Int32(clamping: frames), dropped); return }
        var index = write
        for frame in 0..<frames {
            for channel in 0..<channels {
                let buffer = buffers[planar ? channel : 0]
                let input = buffer.mData!.assumingMemoryBound(to: Float.self)
                let value = input[planar ? frame : frame * channels + channel]
                samples[Int(index)] = value.isFinite ? value : 0
                index = (index + 1) % capacity
            }
        }
        // Publish only after the entire frame sequence is copied.
        _ = OSAtomicCompareAndSwap32Barrier(write, index, writeIndex)
    }

    func drain(into output: UnsafeMutableBufferPointer<Float>, channels: Int) -> Int {
        let read = load(readIndex), write = load(writeIndex)
        let available = Int((write - read + capacity) % capacity)
        let count = min(available, output.count) / channels * channels
        var index = read
        for i in 0..<count { output[i] = samples[Int(index)]; index = (index + 1) % capacity }
        _ = OSAtomicCompareAndSwap32Barrier(read, index, readIndex)
        return count
    }
}

func supportedFormat(_ format: AudioStreamBasicDescription) -> Bool {
    let planar = format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0
    return format.mFormatID == kAudioFormatLinearPCM
        && format.mFormatFlags & kAudioFormatFlagIsFloat != 0
        && format.mFormatFlags & kAudioFormatFlagIsBigEndian == 0
        && format.mBitsPerChannel == 32 && format.mChannelsPerFrame > 0 && format.mChannelsPerFrame <= 8
        && format.mBytesPerFrame == 4 * (planar ? 1 : format.mChannelsPerFrame)
        && format.mSampleRate.isFinite && format.mSampleRate >= 8000 && format.mSampleRate <= 192000
}

func ringSelfTest() {
    let ring = CaptureRing(capacity: 16)
    let left: [Float] = [0.1, 0.2, 0.3], right: [Float] = [-0.1, -0.2, -0.3]
    let list = AudioBufferList.allocate(maximumBuffers: 2)
    defer { free(list.unsafeMutablePointer) }
    left.withUnsafeBufferPointer { l in right.withUnsafeBufferPointer { r in
        list[0] = AudioBuffer(mNumberChannels: 1, mDataByteSize: 12, mData: UnsafeMutableRawPointer(mutating: l.baseAddress))
        list[1] = AudioBuffer(mNumberChannels: 1, mDataByteSize: 12, mData: UnsafeMutableRawPointer(mutating: r.baseAddress))
        ring.enqueue(UnsafePointer(list.unsafeMutablePointer), channels: 2, planar: true)
        ring.enqueue(UnsafePointer(list.unsafeMutablePointer), channels: 2, planar: true)
        ring.enqueue(UnsafePointer(list.unsafeMutablePointer), channels: 2, planar: true)
        precondition(ring.droppedFrames == 3)
    } }
    var out = [Float](repeating: 0, count: 16)
    let count = out.withUnsafeMutableBufferPointer { ring.drain(into: $0, channels: 2) }
    precondition(count == 12 && Array(out.prefix(6)) == [0.1, -0.1, 0.2, -0.2, 0.3, -0.3])
    ring.pause(true)
    left.withUnsafeBufferPointer { l in
        list[0] = AudioBuffer(mNumberChannels: 2, mDataByteSize: 8, mData: UnsafeMutableRawPointer(mutating: l.baseAddress))
        ring.enqueue(UnsafePointer(list.unsafeMutablePointer), channels: 2, planar: false)
    }
    precondition(out.withUnsafeMutableBufferPointer { ring.drain(into: $0, channels: 2) } == 0)
    ring.pause(false)
    let single = AudioBufferList.allocate(maximumBuffers: 1)
    defer { free(single.unsafeMutablePointer) }
    let interleaved: [Float] = [0.2, -0.2, 0.4, -0.4]
    interleaved.withUnsafeBufferPointer { input in
        single[0] = AudioBuffer(mNumberChannels: 2, mDataByteSize: 16, mData: UnsafeMutableRawPointer(mutating: input.baseAddress))
        ring.enqueue(UnsafePointer(single.unsafeMutablePointer), channels: 2, planar: false)
        precondition(out.withUnsafeMutableBufferPointer { ring.drain(into: $0, channels: 2) } == 4)
        precondition(Array(out.prefix(4)) == interleaved)
        single[0].mNumberChannels = 1
        ring.enqueue(UnsafePointer(single.unsafeMutablePointer), channels: 1, planar: false)
        precondition(out.withUnsafeMutableBufferPointer { ring.drain(into: $0, channels: 1) } == 4)
        single[0].mDataByteSize = 3
        ring.enqueue(UnsafePointer(single.unsafeMutablePointer), channels: 1, planar: false)
        precondition(ring.invalidBuffers == 1)
    }
    // Stress producer/consumer publication and concurrent pause controls. Stereo
    // pairs must never tear even when a deliberately tiny queue overflows.
    let stress = CaptureRing(capacity: 64)
    let group = DispatchGroup()
    group.enter()
    DispatchQueue.global().async {
        let buffers = AudioBufferList.allocate(maximumBuffers: 1)
        defer { free(buffers.unsafeMutablePointer); group.leave() }
        let pair: [Float] = [0.75, -0.75]
        pair.withUnsafeBufferPointer { input in
            buffers[0] = AudioBuffer(mNumberChannels: 2, mDataByteSize: 8, mData: UnsafeMutableRawPointer(mutating: input.baseAddress))
            for _ in 0..<100000 { stress.enqueue(UnsafePointer(buffers.unsafeMutablePointer), channels: 2, planar: false) }
        }
    }
    var received = [Float](repeating: 0, count: 64)
    repeat {
        let count = received.withUnsafeMutableBufferPointer { stress.drain(into: $0, channels: 2) }
        for i in stride(from: 0, to: count, by: 2) { precondition(received[i] == 0.75 && received[i + 1] == -0.75) }
        stress.pause(true); stress.pause(false)
    } while group.wait(timeout: .now()) == .timedOut
    group.wait()
    var format = AudioStreamBasicDescription(mSampleRate: 48000, mFormatID: kAudioFormatLinearPCM, mFormatFlags: kAudioFormatFlagIsFloat, mBytesPerPacket: 8, mFramesPerPacket: 1, mBytesPerFrame: 8, mChannelsPerFrame: 2, mBitsPerChannel: 32, mReserved: 0)
    precondition(supportedFormat(format)); format.mBitsPerChannel = 16; precondition(!supportedFormat(format))
    print("capture ring: planar/interleaved stereo, mono, overflow, invalid format and concurrent pause/publication tests passed")
}
if CommandLine.arguments == [CommandLine.arguments[0], "--self-test"] { ringSelfTest(); exit(0) }

func fail(_ status: StatusWriter, _ message: String) -> Never {
    status.emit(["event": "error", "message": message])
    status.emit(["event": "stopped"])
    exit(1)
}

// --- argument parsing ---------------------------------------------------
var outputPath: String?
var statusPath: String?
var arguments = CommandLine.arguments.dropFirst().makeIterator()
while let argument = arguments.next() {
    switch argument {
    case "--output": outputPath = arguments.next()
    case "--status": statusPath = arguments.next()
    default: break
    }
}
guard let outputPath, let statusPath else {
    FileHandle.standardError.write(Data("usage: --output <wav> --status <json>\n".utf8))
    exit(2)
}
let status = StatusWriter(path: statusPath)

guard #available(macOS 14.2, *) else {
    fail(status, "system audio capture requires macOS 14.2 or later")
}

// --- create the process tap ---------------------------------------------
let tapDescription = CATapDescription(stereoGlobalTapButExcludeProcesses: [])
tapDescription.isPrivate = true
tapDescription.muteBehavior = .unmuted

var tapID = AudioObjectID(kAudioObjectUnknown)
var err = AudioHardwareCreateProcessTap(tapDescription, &tapID)
guard err == noErr, tapID != kAudioObjectUnknown else {
    fail(status, "AudioHardwareCreateProcessTap failed (\(err)) - system audio permission may be missing")
}

// Read the tap's stream format so the writer matches reality.
var format = AudioStreamBasicDescription()
var formatSize = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
var formatAddress = AudioObjectPropertyAddress(
    mSelector: kAudioTapPropertyFormat,
    mScope: kAudioObjectPropertyScopeGlobal,
    mElement: kAudioObjectPropertyElementMain
)
err = AudioObjectGetPropertyData(tapID, &formatAddress, 0, nil, &formatSize, &format)
guard err == noErr else {
    AudioHardwareDestroyProcessTap(tapID)
    fail(status, "failed to read tap format (\(err))")
}
guard supportedFormat(format) else {
    AudioHardwareDestroyProcessTap(tapID)
    fail(status, "unsupported tap format: requires native Float32 PCM with 1–8 channels")
}
let planar = format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0
let sampleRate = UInt32(format.mSampleRate)
let channels = UInt16(max(1, format.mChannelsPerFrame))

// --- aggregate device wrapping the tap ------------------------------------
let aggregateUID = UUID().uuidString
let description: [String: Any] = [
    kAudioAggregateDeviceUIDKey: aggregateUID,
    kAudioAggregateDeviceNameKey: "Arya system tap",
    kAudioAggregateDeviceIsPrivateKey: true,
    kAudioAggregateDeviceTapAutoStartKey: true,
    kAudioAggregateDeviceTapListKey: [
        [kAudioSubTapUIDKey: tapDescription.uuid.uuidString]
    ],
]
var aggregateID = AudioObjectID(kAudioObjectUnknown)
err = AudioHardwareCreateAggregateDevice(description as CFDictionary, &aggregateID)
guard err == noErr, aggregateID != kAudioObjectUnknown else {
    AudioHardwareDestroyProcessTap(tapID)
    fail(status, "AudioHardwareCreateAggregateDevice failed (\(err))")
}

guard let writer = WavFileWriter(path: outputPath, sampleRate: sampleRate, channels: channels) else {
    fail(status, "cannot open output wav at \(outputPath)")
}

// The callback copies into preallocated memory only. All conversion, file I/O,
// metering and JSON status work runs on the dedicated serial writer queue.
let ring = CaptureRing()
let writerQueue = DispatchQueue(label: "arya.system-audio.writer")
let scratch = UnsafeMutableBufferPointer<Float>.allocate(capacity: 65536)
let formatListener: AudioObjectPropertyListenerBlock = { _, _ in
    var current = AudioStreamBasicDescription()
    var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
    var address = AudioObjectPropertyAddress(mSelector: kAudioTapPropertyFormat, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
    let result = AudioObjectGetPropertyData(tapID, &address, 0, nil, &size, &current)
    if result != noErr || !supportedFormat(current) || current.mSampleRate != format.mSampleRate
        || current.mChannelsPerFrame != format.mChannelsPerFrame || current.mFormatFlags != format.mFormatFlags {
        ring.pause(true)
        status.emit(["event": "error", "message": "System audio format changed. Finish this recording and start another to capture the new format."])
    }
}
AudioObjectAddPropertyListenerBlock(tapID, &formatAddress, writerQueue, formatListener)

var previousDropped: Int32 = 0
var previousInvalid: Int32 = 0
var writeFailed = false
func drainAudio() {
    var energy: Double = 0, total = 0
    while true {
        let count = ring.drain(into: scratch, channels: Int(channels))
        if count == 0 { break }
        let samples = UnsafeBufferPointer(start: scratch.baseAddress, count: count)
        if !writeFailed && !writer.write(samples: samples) {
            writeFailed = true
            ring.pause(true)
            status.emit(["event": "error", "message": "System audio could not be saved (disk error or WAV size limit). Finish this recording; previously saved audio is recoverable."])
        }
        for sample in samples { energy += Double(sample * sample) }
        total += count
    }
    if total > 0 { status.emit(["event": "level", "value": min(1, sqrt(energy / Double(total)))]) }
    let dropped = ring.droppedFrames, invalid = ring.invalidBuffers
    if dropped != previousDropped || invalid != previousInvalid {
        status.emit(["event": "error", "message": "System audio was interrupted: dropped \(dropped) frames; \(invalid) invalid buffers. Saved audio remains available."])
        previousDropped = dropped; previousInvalid = invalid
    }
}
let drainTimer = DispatchSource.makeTimerSource(queue: writerQueue)
drainTimer.schedule(deadline: .now(), repeating: .milliseconds(50))
drainTimer.setEventHandler { drainAudio() }
var procID: AudioDeviceIOProcID?
err = AudioDeviceCreateIOProcIDWithBlock(&procID, aggregateID, nil) { _, inInputData, _, _, _ in
    ring.enqueue(inInputData, channels: Int(channels), planar: planar)
}
guard err == noErr, let procID else {
    fail(status, "AudioDeviceCreateIOProcIDWithBlock failed (\(err))")
}
err = AudioDeviceStart(aggregateID, procID)
guard err == noErr else {
    fail(status, "AudioDeviceStart failed (\(err))")
}

status.emit(["event": "ready", "sampleRate": Int(sampleRate), "channels": Int(channels)])
drainTimer.resume()

// --- signal handling ------------------------------------------------------
let pauseSource = DispatchSource.makeSignalSource(signal: SIGUSR1, queue: .main)
signal(SIGUSR1, SIG_IGN)
pauseSource.setEventHandler { ring.pause(true) }
pauseSource.resume()

let resumeSource = DispatchSource.makeSignalSource(signal: SIGUSR2, queue: .main)
signal(SIGUSR2, SIG_IGN)
resumeSource.setEventHandler { ring.pause(false) }
resumeSource.resume()

let termSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
signal(SIGTERM, SIG_IGN)
termSource.setEventHandler {
    AudioDeviceStop(aggregateID, procID)
    AudioDeviceDestroyIOProcID(aggregateID, procID)
    AudioHardwareDestroyAggregateDevice(aggregateID)
    AudioObjectRemovePropertyListenerBlock(tapID, &formatAddress, writerQueue, formatListener)
    AudioHardwareDestroyProcessTap(tapID)
    drainTimer.cancel()
    writerQueue.sync {
        drainAudio()
        if !writer.finalize() { status.emit(["event": "error", "message": "Could not finalize system audio. Saved bytes will be repaired during recovery."]) }
        status.emit(["event": "stopped"])
    }
    scratch.deallocate()
    exit(0)
}
termSource.resume()

RunLoop.main.run()
