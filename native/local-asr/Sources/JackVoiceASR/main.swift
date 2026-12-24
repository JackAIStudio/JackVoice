// Single-client helper. No audio device, server, credentials or network dependency.
import CoreML
import Foundation
import MLX
import Qwen3ASR

struct Request: Decodable {
    let op: String
    let id: String
    let words: [String]
    let pcm: Data
}

struct Answer: Encodable {
    var text = ""
    var error: String?
}

enum Failure: Error { case invalidInput, vad, uncertain }

/// Silero v6, 32 ms at 16 kHz, with 64 samples of left context and recurrent state.
final class VoiceDetector {
    let model: MLModel
    init(_ directory: URL) throws {
        let config = MLModelConfiguration()
        config.computeUnits = .cpuOnly
        model = try MLModel(contentsOf: directory.appendingPathComponent("silero-vad-unified-v6.0.0.mlmodelc"),
                            configuration: config)
    }

    func hasSpeech(_ samples: [Float]) throws -> Bool {
        let buffer = try MLMultiArray(shape: [1, 576], dataType: .float32)
        let zero = try MLMultiArray(shape: [1, 128], dataType: .float32)
        memset(zero.dataPointer, 0, 128 * 4)
        var h = zero, c = zero
        var run = 0
        for offset in stride(from: 0, to: samples.count, by: 512) {
            let score: Float = try autoreleasepool {
                let start = max(offset - 64, 0)
                let end = min(offset + 512, samples.count)
                memset(buffer.dataPointer, 0, 576 * 4)
                samples.withUnsafeBufferPointer { source in
                    buffer.dataPointer.assumingMemoryBound(to: Float.self)
                        .advanced(by: offset == 0 ? 64 : 0)
                        .update(from: source.baseAddress! + start, count: end - start)
                }
                let input = try MLDictionaryFeatureProvider(dictionary: [
                    "audio_input": buffer, "hidden_state": h, "cell_state": c
                ])
                let y = try model.prediction(from: input)
                guard let value = y.featureValue(for: "vad_output")?.multiArrayValue,
                      let hidden = y.featureValue(for: "new_hidden_state")?.multiArrayValue,
                      let cell = y.featureValue(for: "new_cell_state")?.multiArrayValue else { throw Failure.vad }
                h = hidden
                c = cell
                return value[0].floatValue
            }
            run = score > 0.5 ? run + 1 : 0
            if run >= 9 { return true }
        }
        return false
    }
}

final class Recognizer {
    let model: Qwen3ASRModel
    let detector: VoiceDetector
    var stream: R2T2Stream?
    var streamID = ""
    var pending = [Float]()
    var warm = false

    init(_ directory: URL) async throws {
        Memory.cacheLimit = 256 * 1024 * 1024
        detector = try VoiceDetector(directory)
        model = try Qwen3ASRModel.load(directory: directory)
        try await model.loadTokenizer(directory: directory)
    }

    func respond(_ request: Request) throws -> Answer {
        if request.op == "warm" {
            if !warm {
                _ = model.transcribe(samples: [Float](repeating: 0, count: 12_800),
                                     language: "Chinese", maxNewTokens: 2)
                warm = true
            }
            return Answer()
        }
        guard request.pcm.count <= 32_000 * 31, request.pcm.count % 2 == 0 else {
            throw Failure.invalidInput
        }
        let samples = request.pcm.withUnsafeBytes { buf in
            buf.bindMemory(to: Int16.self).map { Float($0) / 32_768 }
        }
        let words = request.words.filter { !$0.contains("<") && !$0.contains(">") && !$0.contains("|") }
        let hint = words.joined(separator: ", ")
        if streamID != request.id || request.op != "preview" {
            stream = nil
            pending.removeAll()
            streamID = request.id
        }
        if request.op == "preview" {
            if stream == nil {
                pending += samples
                if pending.count > 48_000 { pending = Array(pending.suffix(48_000)) }
                guard try detector.hasSpeech(pending) else { return Answer() }
                var options = R2T2Stream.Options()
                options.chunkSeconds = 0.48
                stream = R2T2Stream(model: model, language: "Chinese", context: hint, options: options)
                _ = stream?.push(pending)
                pending.removeAll()
            } else {
                _ = stream?.push(samples)
            }
            return Answer(text: stream?.committedText ?? "")
        }
        guard request.op == "final" || request.op == "manual" else { throw Failure.invalidInput }
        defer { Memory.clearCache() }
        let speech = try detector.hasSpeech(samples)
        if !speech && request.op != "manual" { return Answer() }
        let audio = samples + [Float](repeating: 0, count: 8000)
        // Low-confidence manual retries never get a vocabulary prompt. A repeated
        // or truncated decode is retried once without forced language or hints.
        for pass in (speech ? 0 : 1)...1 {
            let t = model.transcribe(samples: audio, language: pass == 0 ? "Chinese" : nil,
                                     context: pass == 0 ? hint : "", maxNewTokens: 392)
            let text = String(t.text.prefix(while: { $0 != "|" })).trimmingCharacters(in: .whitespacesAndNewlines)
            let listEcho = words.count >= 4 &&
                words.filter { text.localizedCaseInsensitiveContains($0) }.count >= min(words.count, 6)
            if t.tokenIDs.count < 392 && !listEcho && !R2T2Text.detectHallucination(text).0 {
                return Answer(text: text.applyingTransform(StringTransform("Traditional-Simplified"),
                                                           reverse: false) ?? text)
            }
        }
        throw Failure.uncertain
    }
}

func send(_ a: Answer) throws {
    var bytes = try JSONEncoder().encode(a)
    bytes.append(10)
    try FileHandle.standardOutput.write(contentsOf: bytes)
}

// Rust also owns a kill-on-drop handle. Release pressure between requests,
// never in the middle of a decode.
final class Pressure {
    private let lock = NSLock()
    private var busy = true
    private var pending = false
    private let source = DispatchSource.makeMemoryPressureSource(eventMask: [.warning, .critical],
                                                                  queue: .global())
    init() {
        source.setEventHandler { [weak self] in
            guard let self else { return }
            lock.lock()
            pending = true
            if !busy { exit(0) }
            lock.unlock()
        }
        source.resume()
    }
    func active(_ value: Bool) {
        lock.lock()
        busy = value
        if !value && pending { exit(0) }
        lock.unlock()
    }
}

do {
    guard CommandLine.arguments.count == 2 else { throw Failure.invalidInput }
    let pressure = Pressure()
    let engine = try await Recognizer(URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true))
    pressure.active(false)
    while let line = readLine() {
        pressure.active(true)
        let answer: Answer = autoreleasepool {
            do {
                let request = try JSONDecoder().decode(Request.self, from: Data(line.utf8))
                return try engine.respond(request)
            } catch Failure.uncertain {
                return Answer(error: "本地识别结果不稳定，录音已保留")
            } catch {
                return Answer(error: "本地识别未完成")
            }
        }
        try send(answer)
        pressure.active(false)
    }
} catch {
    try? send(Answer(error: "无法加载本地模型，请检查模型文件"))
    exit(1)
}
