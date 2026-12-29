import Foundation
import Testing
@testable import KanaKanjiConverterModule
@testable import azookey_server

@Test func dictionaryReadingNormalizesHiraganaOnly() {
    #expect(normalizeDictionaryReading("あずーきーABC123") == "アズーキーABC123")
}

@Test @MainActor func predictionLimitIsClamped() {
    let previous = config["predictionMaxCandidates"]
    defer {
        if let previous {
            config["predictionMaxCandidates"] = previous
        } else {
            config.removeValue(forKey: "predictionMaxCandidates")
        }
    }

    config["predictionMaxCandidates"] = 0
    #expect(predictionLimit() == 1)

    config["predictionMaxCandidates"] = 7
    #expect(predictionLimit() == 7)

    config["predictionMaxCandidates"] = 100
    #expect(predictionLimit() == 10)
}


@Test func candidateDisplayTextPreservesMixedRomanSurface() {
    let candidate = Candidate(
        text: "Shift",
        value: -10,
        correspondingCount: 5,
        lastMid: 0,
        data: []
    )

    #expect(candidateDisplayText(candidate) == "Shift")
}

@Test func partialCandidatesUseInputUnitsAndKeepIndependentSuffixes() {
    var input = ComposingText()
    input.insertAtCursorPosition("kyouhatenki", inputStyle: .roman2kana)
    var suffixes = CandidateSuffixes(input)
    #expect(suffixes.suffix(after: 4) == "はてんき")
    #expect(suffixes.suffix(after: 6) == "てんき")
    #expect(suffixes.suffix(after: 11).isEmpty)
    #expect(suffixes.suffix(after: 4) == "はてんき")
    #expect(input.convertTarget == "きょうはてんき")
}

private let modelPath = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent()
    .appendingPathComponent("../../../zenz.gguf")
    .standardizedFileURL.path

@Test(.enabled(if: FileManager.default.fileExists(atPath: modelPath)))
func cachedPromptMatchesFreshDecodingAfterEditsAndReset() throws {
    let context = try ZenzContext.createContext(path: modelPath)
    let prompts = ["トウキョウ", "トウキョウト", "トウキョウ", "トウキョウ", "キョウ"].map {
        "\u{EE02}新幹線で\u{EE00}\($0)\u{EE01}"
    }
    let fresh = prompts.map { prompt in
        context.reset_context()
        return context.pure_greedy_decoding(leftSideContext: prompt, maxCount: 3)
    }
    #expect(!fresh[0].isEmpty)
    context.reset_context()
    for (prompt, expected) in zip(prompts, fresh) {
        #expect(context.pure_greedy_decoding(leftSideContext: prompt, maxCount: 3) == expected)
    }
}
