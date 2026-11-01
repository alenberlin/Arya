#!/usr/bin/env python3
"""Compile the production WAV writer and verify exact synthetic PCM files.

The extracted declarations precede all tap initialization. Tests create files only
under src-tauri/target and never request microphone/system-audio access.
"""
from pathlib import Path
import platform
import subprocess
import tempfile

root = Path(__file__).resolve().parents[2]
target = root / "target"
target.mkdir(exist_ok=True)
source = (Path(__file__).parent / "main.swift").read_text()
source = source.split("// --- argument parsing", 1)[0]
fixture = r'''
let directory = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
for channels: UInt16 in [1, 2] {
    let path = directory.appendingPathComponent("fixture-\(channels).wav").path
    guard let writer = WavFileWriter(path: path, sampleRate: 48000, channels: channels) else { fatalError("create writer") }
    let samples: [Float] = [0.5, -0.5, 0.25, -0.25]
    precondition(samples.withUnsafeBufferPointer { writer.write(samples: $0) })
    precondition(writer.finalize())
    let bytes = try Data(contentsOf: URL(fileURLWithPath: path))
    func u16(_ offset: Int) -> UInt16 { UInt16(bytes[offset]) | UInt16(bytes[offset + 1]) << 8 }
    func u32(_ offset: Int) -> UInt32 { UInt32(u16(offset)) | UInt32(u16(offset + 2)) << 16 }
    precondition(bytes.count == 52)
    precondition(String(data: bytes[0..<4], encoding: .utf8) == "RIFF")
    precondition(String(data: bytes[8..<16], encoding: .utf8) == "WAVEfmt ")
    precondition(String(data: bytes[36..<40], encoding: .utf8) == "data")
    precondition(u32(4) == 44 && u32(16) == 16 && u16(20) == 1)
    precondition(u16(22) == channels && u32(24) == 48000)
    precondition(u32(28) == 48000 * UInt32(channels) * 2)
    precondition(u16(32) == channels * 2 && u16(34) == 16 && u32(40) == 8)
    let expected: [Int16] = [16383, -16383, 8191, -8191]
    for index in 0..<expected.count { precondition(Int16(bitPattern: u16(44 + index * 2)) == expected[index]) }
}
print("production WAV writer: exact mono/stereo headers, lengths and PCM bytes passed")
'''
with tempfile.TemporaryDirectory(prefix="native-writer-", dir=target) as workspace:
    work = Path(workspace)
    harness = work / "main.swift"
    harness.write_text(source + fixture)
    binary = work / "writer-test"
    arch = platform.machine()
    if arch not in ("arm64", "x86_64"):
        raise RuntimeError(f"Unsupported macOS test architecture: {arch}")
    subprocess.run([
        "swiftc", "-O", "-framework", "CoreAudio", "-framework", "AVFoundation",
        "-target", f"{arch}-apple-macosx14.2", "-module-cache-path", str(target / "swift-test-cache"),
        "-warnings-as-errors", "-o", str(binary), str(harness),
    ], check=True, timeout=180)
    subprocess.run([str(binary), str(work)], check=True, timeout=10)

    helper = work / "audio-helper-test"
    subprocess.run([
        "swiftc", "-O", "-framework", "CoreAudio", "-framework", "AVFoundation",
        "-target", f"{arch}-apple-macosx14.2", "-module-cache-path", str(target / "swift-test-cache"),
        "-warnings-as-errors", "-o", str(helper), str(Path(__file__).parent / "main.swift"),
    ], check=True, timeout=180)
    subprocess.run([str(helper), "--self-test"], check=True, timeout=30)
