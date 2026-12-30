import Foundation
import Testing
@testable import KanaKanjiConverterModule
@testable import azookey_server

@Test func correctionHistoryFollowsLearningModeAndReset() throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: dir) }
    var first = NagamochiHistory()
    var second = NagamochiHistory()
    first.record(reading: "カンジ", surface: "感じ", learning: .onlyOutput)
    first.record(reading: "カンジ", surface: "感じ", learning: .nothing)
    first.record(reading: "カンジ", surface: "\u{EE00}不正", learning: .inputAndOutput)
    #expect(!first.hasChanges)
    first.record(reading: "カンジ", surface: "漢字", learning: .inputAndOutput)
    #expect(first.match("カンジデ", learning: .inputAndOutput, in: dir)?.surface == "漢字")
    #expect(first.match("カンジ", learning: .nothing, in: dir) == nil)
    #expect(first.match("カンタン", learning: .inputAndOutput, in: dir) == nil)
    second.record(reading: "キョウ", surface: "今日", learning: .inputAndOutput)
    try second.flush(in: dir)
    try first.flush(in: dir)
    second.reload()
    #expect(second.match("カンジ", learning: .onlyOutput, in: dir)?.surface == "漢字")
    #expect(second.match("キョウ", learning: .onlyOutput, in: dir)?.surface == "今日")
    second.record(reading: "カンジ", surface: "幹事", learning: .inputAndOutput)
    try second.flush(in: dir)
    first.reload()
    #expect(first.match("カンジ", learning: .onlyOutput, in: dir)?.surface == "幹事")
    try first.reset(in: dir)
    second.reload()
    #expect(second.match("カンジ", learning: .onlyOutput, in: dir) == nil)
}

private let nagamochiPath = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
    .appendingPathComponent("../../../nagamochi-v1-stage2.gguf").standardizedFileURL.path

@Test(.enabled(if: FileManager.default.fileExists(atPath: nagamochiPath)))
@MainActor func recurrentEvaluationRestoresTheCorrectPrefixAfterEdits() throws {
    let context = try ZenzContext.createContext(path: nagamochiPath)
    var mode = ConvertRequestOptions.ZenzaiV3DependentMode(leftSideContext: String(repeating: "日本語の入力です。", count: 30))
    mode.correction = .init(reading: "カンジ", surface: "幹事")
    func evaluate(_ input: String, _ surface: String) -> ZenzContext.CandidateEvaluationResult {
        let candidate = Candidate(text: surface, value: 0, correspondingCount: input.count, lastMid: 0, data: [])
        return context.evaluate_candidate(input: input, candidate: candidate, requestRichCandidates: false,
                                          personalizationMode: nil, versionDependentConfig: .v3(mode))
    }
    // A long document can keep 漢字 first even when its score changes.
    let first = evaluate("カンジ", "漢字")
    #expect(first != .error)
    #expect(evaluate("カンジノ", "幹事の") != .error)
    #expect(evaluate("カンジ", "漢字") == first)
    mode.correction = nil
    let withoutHistory = evaluate("カンジ", "漢字")
    context.reset_context()
    #expect(withoutHistory == evaluate("カンジ", "漢字"))
    #expect(withoutHistory != first)

    mode.leftSideContext = nil
    #expect(evaluate("カンジ", "幹事") == .fixRequired(prefixConstraint: Array("漢".utf8)))
    mode.correction = .init(reading: "カンジ", surface: "幹事")
    #expect(evaluate("カンジ", "漢字") == .fixRequired(prefixConstraint: Array("幹".utf8)))
}
