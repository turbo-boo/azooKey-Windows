import Foundation
import KanaKanjiConverterModule

struct NagamochiHistory {
    typealias Correction = ConvertRequestOptions.ZenzaiV3DependentMode.Correction
    private static let limit = 256
    private var saved: [Correction]?
    private var pending: [Correction] = []
    var hasChanges: Bool { !pending.isEmpty }

    private func file(in directory: URL) -> URL {
        directory.appendingPathComponent("nagamochi-corrections.json")
    }

    private static func valid(_ text: String) -> Bool {
        !text.isEmpty && text.utf8.count <= 192 && !text.unicodeScalars.contains {
            (0xEE00...0xEE08).contains($0.value) || $0.value < 32
        }
    }

    mutating func record(reading: String, surface: String, learning: LearningType) {
        guard learning == .inputAndOutput, Self.valid(reading), Self.valid(surface) else { return }
        pending.removeAll { $0.reading == reading }
        pending.append(Correction(reading: reading, surface: surface))
        if pending.count > Self.limit { pending.removeFirst() }
    }

    private func load(in directory: URL) throws -> [Correction] {
        let url = file(in: directory)
        guard FileManager.default.fileExists(atPath: url.path) else { return [] }
        let records = try JSONDecoder().decode([Correction].self, from: Data(contentsOf: url))
        return records.suffix(Self.limit).filter { Self.valid($0.reading) && Self.valid($0.surface) }
    }

    mutating func match(_ input: String, learning: LearningType, in directory: URL) -> Correction? {
        guard learning != .nothing, !input.isEmpty else { return nil }
        if saved == nil { saved = (try? load(in: directory)) ?? [] }
        return pending.last { input.contains($0.reading) } ?? saved?.last { input.contains($0.reading) }
    }

    mutating func reload() { saved = nil }

    // FlushLearning and ResetLearning run under the server's cross-session lock.
    mutating func flush(in directory: URL) throws {
        guard hasChanges else { return }
        let replaced = Set(pending.map(\.reading))
        var records = try load(in: directory).filter { !replaced.contains($0.reading) }
        records.append(contentsOf: pending)
        let latest = Array(records.suffix(Self.limit))
        try JSONEncoder().encode(latest).write(to: file(in: directory), options: .atomic)
        saved = latest
        pending.removeAll()
    }

    mutating func reset(in directory: URL) throws {
        self = Self()
        let url = file(in: directory)
        if FileManager.default.fileExists(atPath: url.path) { try FileManager.default.removeItem(at: url) }
    }
}
