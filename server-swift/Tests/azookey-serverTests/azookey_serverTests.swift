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

private let modelDirectory = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent()
    .appendingPathComponent("../../..")
    .standardizedFileURL
private let modelPath = modelDirectory.appendingPathComponent(ZenzaiModel.defaultModel.filename).path
private let dictionary = modelDirectory.appendingPathComponent("server-swift/azooKey_dictionary_storage/Dictionary")

@Test func retiredMissingAndUnknownModelsUseV35() {
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    for id in [nil, "zenz-v3-small", "../other.gguf", "zenz-v3.2-small"] {
        #expect(ZenzaiModel.selected(id, in: directory) == directory.appendingPathComponent("zenz-v3.5-xsmall.gguf"))
    }
}

@Test(.enabled(if: FileManager.default.fileExists(atPath: dictionary.path) &&
                  ZenzaiModel.allCases.allSatisfy { FileManager.default.fileExists(atPath: modelDirectory.appendingPathComponent($0.filename).path) }))
@MainActor func switchingModelsConvertsWithTheSelectedWeights() throws {
    let previous = (config, modelURL)
    defer { (config, modelURL) = previous }
    config["enable"] = true
    config["learningMode"] = "nothing"
    let engine = KanaKanjiConverter()
    var input = ComposingText()
    input.insertAtCursorPosition("toukyou", inputStyle: .roman2kana)
    for model in ZenzaiModel.allCases + [.defaultModel] {
        modelURL = ZenzaiModel.selected(model.rawValue, in: modelDirectory)
        var options = getOptions(context: "新幹線で")
        options.dictionaryResourceURL = dictionary
        let result = engine.requestCandidates(input, options: options)
        #expect(engine.zenzStatus == "load \(modelDirectory.appendingPathComponent(model.filename).absoluteString)")
        #expect(result.mainResults.contains { $0.text == "東京" })
        engine.stopComposition()
    }
}

@Test(.enabled(if: FileManager.default.fileExists(atPath: modelPath)))
@MainActor func cachedPromptMatchesFreshDecodingAfterEditsAndReset() throws {
    for model in ZenzaiModel.allCases {
        let path = modelDirectory.appendingPathComponent(model.filename).path
        guard FileManager.default.fileExists(atPath: path) else { continue }
        try checkCachedPrompt(path: path)
    }
}

@Test @MainActor func candidateRetriesMatchFreshEvaluation() throws {
    for model in [ZenzaiModel.v32Small, .v32XSmall, .v35XSmall] {
        let path = modelDirectory.appendingPathComponent(model.filename).path
        guard FileManager.default.fileExists(atPath: path) else { continue }
        let context = try ZenzContext.createContext(path: path)
        func evaluate(_ input: String, _ text: String) -> ZenzContext.CandidateEvaluationResult {
            let candidate = Candidate(text: text, value: 0, correspondingCount: input.count, lastMid: 0, data: [])
            return context.evaluate_candidate(input: input, candidate: candidate, requestRichCandidates: false,
                personalizationMode: nil, versionDependentConfig: .v3(.init(leftSideContext: "新幹線で")))
        }
        let cases = [("トウキョウ", "東"), ("トウキョウ", "東京"), ("トウキョウ", "東亰"),
                     ("トウキョウ", "東京"), ("カンジ", "感じ"), ("カンジ", "漢字")]
        let fresh = cases.map { input, text in
            context.reset_context()
            return evaluate(input, text)
        }
        context.reset_context()
        for ((input, text), expected) in zip(cases, fresh) {
            let actual = evaluate(input, text)
            #expect(expected != .error)
            if case .pass(let score, _) = actual, case .pass(let reference, _) = expected {
                #expect(abs(score - reference) < 0.05)
            } else {
                #expect(actual == expected)
            }
        }
    }
}

private func checkCachedPrompt(path: String) throws {
    let context = try ZenzContext.createContext(path: path)
    let prompts = ["トウキョウ", "トウキョウト", "トウキョウ", "トウキョウ", "キョウ"].map {
        "\u{EE02}新幹線で\u{EE00}\($0)\u{EE01}"
    }
    let fresh = prompts.map { prompt in
        context.reset_context()
        return context.pure_greedy_decoding(leftSideContext: prompt, maxCount: 3)
    }
    #expect(fresh[0].hasPrefix("東京"))
    context.reset_context()
    for (prompt, expected) in zip(prompts, fresh) {
        #expect(context.pure_greedy_decoding(leftSideContext: prompt, maxCount: 3) == expected)
    }
}
