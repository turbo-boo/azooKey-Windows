import KanaKanjiConverterModule
import Foundation
import ffi

@MainActor let converter = KanaKanjiConverter()
@MainActor var composingText = ComposingText()

@MainActor var execURL = URL(filePath: "")
@MainActor var appDataURL = URL(filePath: "")
@MainActor var learningMemoryURL = URL(filePath: "")
@MainActor var lastCandidates: [Candidate] = []
@MainActor var lastCommittedCandidate: Candidate?
@MainActor var lastPredictionCandidates: [PostCompositionPredictionCandidate] = []
/// Parsing the emoji dictionary reads and splits the whole file, so it is
/// done once in Initialize instead of for every conversion request.
@MainActor var textReplacer: TextReplacer = .empty

enum ZenzaiModel: String, CaseIterable {
    case v32Small = "zenz-v3.2-small"
    case v32XSmall = "zenz-v3.2-xsmall"
    case v35XSmall = "zenz-v3.5-xsmall"
    case nagamochi = "nagamochi-v1-stage2"

    static let defaultModel = Self.v35XSmall
    var filename: String { rawValue + ".gguf" }

    static func selected(_ id: String?, in directory: URL) -> URL {
        let model = id.flatMap(Self.init(rawValue:)) ?? defaultModel
        let url = directory.appendingPathComponent(model.filename)
        if model != defaultModel && !FileManager.default.isReadableFile(atPath: url.path) {
            return directory.appendingPathComponent(defaultModel.filename)
        }
        return url
    }
}

@_cdecl("BenchmarkBackend")
public func benchmarkBackend(_ directory: UnsafePointer<CChar>, _ id: UnsafePointer<CChar>) -> UInt64 {
    guard let model = ZenzaiModel(rawValue: String(cString: id)) else { return 0 }
    let path = URL(filePath: String(cString: directory)).appendingPathComponent(model.filename).path
    return benchmarkZenzai(path: path, recurrent: model == .nagamochi)
}

@MainActor var modelURL = URL(filePath: ZenzaiModel.defaultModel.filename)
@MainActor var corrections = NagamochiHistory()
@MainActor private var lastUsedNagamochi = false

@MainActor private var usesNagamochi: Bool {
    config["enable"] as? Bool == true && modelURL.lastPathComponent == ZenzaiModel.nagamochi.filename
}

@MainActor var config: [String : Any] = [
    "enable": false,
    "profile": "",
    "learningMode": "inputAndOutput",
    "personalizationEnabled": false,
    "personalizationDirectory": "",
    "personalizationAlpha": 0.5,
    "predictionEnabled": false,
    "predictionMaxCandidates": 5,
]

@MainActor func getLearningType() -> LearningType {
    switch config["learningMode"] as? String {
    case "onlyOutput":
        return .onlyOutput
    case "nothing":
        return .nothing
    default:
        return .inputAndOutput
    }
}

@MainActor func getPersonalizationMode() -> ConvertRequestOptions.ZenzaiMode.PersonalizationMode? {
    guard config["personalizationEnabled"] as? Bool == true,
          let directory = config["personalizationDirectory"] as? String,
          !directory.isEmpty else {
        return nil
    }

    let requiredSuffixes = [
        "_c_abc.marisa",
        "_r_xbx.marisa",
        "_u_abx.marisa",
        "_u_xbc.marisa",
    ]
    let directoryURL = URL(filePath: directory)
    for prefix in ["original", "lm"] {
        for suffix in requiredSuffixes {
            let path = directoryURL.appendingPathComponent(prefix + suffix).path
            guard FileManager.default.fileExists(atPath: path) else {
                print("Personalization model missing: \(path)")
                return nil
            }
        }
    }

    let alphaValue = config["personalizationAlpha"]
    let alpha: Float
    if let number = alphaValue as? NSNumber {
        alpha = min(1, max(0, number.floatValue))
    } else {
        alpha = 0.5
    }

    return .init(
        baseNgramLanguageModel: directoryURL.appendingPathComponent("original").path,
        personalNgramLanguageModel: directoryURL.appendingPathComponent("lm").path,
        alpha: alpha
    )
}

@MainActor func getOptions(
    context: String = "",
    shouldResetMemory: Bool = false,
    requestRichCandidates: Bool = false
) -> ConvertRequestOptions {
    var mode = ConvertRequestOptions.ZenzaiV3DependentMode(
        profile: config["profile"] as? String, leftSideContext: context
    )
    if usesNagamochi {
        mode.correction = corrections.match(
            normalizeDictionaryReading(composingText.convertTarget),
            learning: getLearningType(), in: learningMemoryURL
        )
    }
    return ConvertRequestOptions(
        // As in azooKey-Desktop: prediction candidates mixed into the
        // conversion results would replace what was typed (と -> とか).
        requireJapanesePrediction: false,
        requireEnglishPrediction: false,
        keyboardLanguage: .ja_JP,
        learningType: getLearningType(),
        shouldResetMemory: shouldResetMemory,
        dictionaryResourceURL: execURL.appendingPathComponent("Dictionary"),
        memoryDirectoryURL: learningMemoryURL,
        sharedContainerURL: appDataURL,
        textReplacer: textReplacer,
        // zenzai
        zenzaiMode: config["enable"] as! Bool ? .on(
            weight: modelURL,
            inferenceLimit: 1,
            requestRichCandidates: requestRichCandidates,
            personalizationMode: getPersonalizationMode(),
            versionDependentMode: .v3(mode)
        ) : .off,
        preloadDictionary: true,
        metadata: .init(versionString: "Azookey for Windows")
    )
}

class SimpleComposingText {
    init(text: String, cursor: Int) {
        self.text = UnsafeMutablePointer<CChar>(mutating: text.utf8String)!
        self.cursor = cursor
    }

    var text: UnsafeMutablePointer<CChar>
    var cursor: Int
}

struct SComposingText {
    var text: UnsafeMutablePointer<CChar>
    var cursor: Int
}

func normalizeDictionaryReading(_ input: String) -> String {
    let result = input.utf16.map { scalar -> UInt16 in
        if 0x3041 <= scalar && scalar <= 0x3096 {
            return scalar + 96
        }
        return scalar
    }
    return String(utf16CodeUnits: result, count: result.count)
}

@MainActor func applyUserDictionary(_ json: [String: Any]) {
    let rawEntries = (json["dictionary"] as? [String: Any])?["entries"] as? [[String: Any]] ?? []
    let entries: [DicdataElement] = rawEntries.compactMap { item in
        guard let rawReading = item["reading"] as? String,
              let rawWord = item["word"] as? String else {
            return nil
        }

        let reading = rawReading.trimmingCharacters(in: .whitespacesAndNewlines)
        let word = rawWord.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !reading.isEmpty, !word.isEmpty else {
            return nil
        }

        return DicdataElement(
            word: word,
            ruby: normalizeDictionaryReading(reading),
            cid: CIDData.固有名詞.cid,
            mid: MIDData.一般.mid,
            value: -10
        )
    }

    converter.sendToDicdataStore(.importDynamicUserDict(entries))
}

func candidateDisplayText(_ candidate: Candidate) -> String {
    // ConversionResult.mainResults is already display-ready. Reconstructing the
    // surface from convertTarget and ruby breaks mixed Roman/Kana input because
    // roman2kana's intermediate target can differ from Candidate.text.
    candidate.text
}

@_silgen_name("LoadConfig")
@MainActor public func load_config() {
    if let appDataPath = ProcessInfo.processInfo.environment["APPDATA"] {
        let settingsPath = URL(filePath: appDataPath).appendingPathComponent("Azookey/settings.json")
        
        do {
            let data = try Data(contentsOf: settingsPath)
            if let json = try JSONSerialization.jsonObject(with: data) as? [String: Any] {
                let zenzai = json["zenzai"] as? [String: Any]
                modelURL = ZenzaiModel.selected(zenzai?["model"] as? String, in: execURL)
                if let zenzaiDict = zenzai {
                    if let enableValue = zenzaiDict["enable"] as? Bool {
                        config["enable"] = enableValue
                    }

                    if let profileValue = zenzaiDict["profile"] as? String {
                        config["profile"] = profileValue
                    }
                }

                if let learningDict = json["learning"] as? [String: Any],
                   let mode = learningDict["mode"] as? String {
                    config["learningMode"] = mode
                }

                if let personalization = json["personalization"] as? [String: Any] {
                    config["personalizationEnabled"] = personalization["enabled"] as? Bool ?? false
                    config["personalizationDirectory"] = personalization["tuner_directory"] as? String ?? ""
                    config["personalizationAlpha"] = personalization["alpha"] as? NSNumber ?? 0.5
                }

                if let prediction = json["prediction"] as? [String: Any] {
                    config["predictionEnabled"] = prediction["enabled"] as? Bool ?? false
                    config["predictionMaxCandidates"] = prediction["max_candidates"] as? NSNumber ?? 5
                }

                applyUserDictionary(json)
                // The converter reuses the lattice of an unchanged input,
                // which was looked up in the previous dictionary.
                converter.stopComposition()
                // the model files may have been replaced in the same directory
                converter.reloadPersonalizationModel()
                // Learning (CommitCandidate, FlushLearning) follows the
                // options the converter last received with a conversion
                // request; hand over the new learning mode right away.
                converter.sendToDicdataStore(
                    .setRequestOptions(getOptions(context: (config["context"] as? String) ?? ""))
                )
            }
        } catch {
            print("Failed to read settings: \(error)")
        }
    }
}

@_silgen_name("Initialize")
@MainActor public func initialize(
    path: UnsafePointer<CChar>,
    use_zenzai: Bool
) {
    let path = String(cString: path)
    execURL = URL(filePath: path)
    modelURL = ZenzaiModel.selected(nil, in: execURL)

    if let appDataPath = ProcessInfo.processInfo.environment["APPDATA"] {
        appDataURL = URL(filePath: appDataPath).appendingPathComponent("Azookey", isDirectory: true)
    } else {
        appDataURL = execURL.appendingPathComponent("UserData", isDirectory: true)
    }
    learningMemoryURL = appDataURL.appendingPathComponent("LearningMemory", isDirectory: true)
    textReplacer = TextReplacer {
        execURL.appendingPathComponent("EmojiDictionary").appendingPathComponent("emoji_all_E15.1.txt")
    }

    do {
        try FileManager.default.createDirectory(
            at: learningMemoryURL,
            withIntermediateDirectories: true
        )
    } catch {
        print("Failed to create learning memory directory: \(error)")
    }

    load_config()

    composingText.insertAtCursorPosition("a", inputStyle: .roman2kana)
    converter.requestCandidates(composingText, options: getOptions())
    composingText = ComposingText()
}

/// Directory of the learning data, which the servers of all of the user's
/// sessions share; the caller serializes saves across them.
@_silgen_name("GetLearningMemoryDirectory")
@MainActor public func get_learning_memory_directory() -> UnsafeMutablePointer<CChar> {
    return learningMemoryURL.withUnsafeFileSystemRepresentation { _strdup($0!) }!
}

@MainActor func predictionLimit() -> Int {
    let raw = (config["predictionMaxCandidates"] as? NSNumber)?.intValue ?? 5
    return min(10, max(1, raw))
}

@MainActor func clearPostCompositionPredictionState() {
    lastCommittedCandidate = nil
    lastPredictionCandidates = []
}

@MainActor func updatePostCompositionPredictions(candidate: Candidate) {
    guard config["predictionEnabled"] as? Bool == true else {
        clearPostCompositionPredictionState()
        return
    }

    lastCommittedCandidate = candidate
    let predictions = converter.requestPostCompositionPredictionCandidates(
        leftSideCandidate: candidate,
        options: getOptions()
    )
    lastPredictionCandidates = Array(predictions.prefix(predictionLimit()))
}

@_silgen_name("AppendText")
@MainActor public func append_text(
    input: UnsafePointer<CChar>,
    cursorPtr: UnsafeMutablePointer<Int32>
) -> UnsafeMutablePointer<CChar> {
    clearPostCompositionPredictionState()
    let inputString = String(cString: input)
    composingText.insertAtCursorPosition(inputString, inputStyle: .roman2kana)

    cursorPtr.pointee = Int32(composingText.convertTargetCursorPosition)    
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("RemoveText")
@MainActor public func remove_text(
    cursorPtr: UnsafeMutablePointer<Int32>
) -> UnsafeMutablePointer<CChar> {
    composingText.deleteBackwardFromCursorPosition(count: 1)

    cursorPtr.pointee = Int32(composingText.convertTargetCursorPosition)
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("MoveCursor")
@MainActor public func move_cursor(
    offset: Int32,
    cursorPtr: UnsafeMutablePointer<Int32>
) -> UnsafeMutablePointer<CChar> {
    let previousCursor = composingText.convertTargetCursorPosition
    let cursor = composingText.moveCursorFromCursorPosition(count: Int(offset))
    print("offset: \(offset), cursor: \(cursor)")

    cursorPtr.pointee = Int32(cursor)
    return _strdup(composingText.convertTarget)!
}

@_silgen_name("ClearText")
@MainActor public func clear_text() {
    composingText = ComposingText()
    lastCandidates = []
    // Otherwise typing the same input again reuses the old lattice.
    converter.stopComposition()
}

@_silgen_name("CommitCandidate")
@MainActor public func commit_candidate(candidateIndex: Int32) {
    let index = Int(candidateIndex)
    guard lastCandidates.indices.contains(index) else {
        print("CommitCandidate: invalid candidate index \(candidateIndex)")
        return
    }

    let candidate = lastCandidates[index]
    if lastUsedNagamochi, usesNagamochi, index != 0, candidate.text != lastCandidates[0].text {
        let reading = candidate.data.map(\.ruby).joined()
        corrections.record(
            reading: normalizeDictionaryReading(reading), surface: candidate.text, learning: getLearningType()
        )
    }
    converter.updateLearningData(candidate)

    var remainingText = composingText
    remainingText.prefixComplete(correspondingCount: candidate.correspondingCount)
    if remainingText.convertTarget.isEmpty {
        converter.stopComposition()
        updatePostCompositionPredictions(candidate: candidate)
    } else {
        clearPostCompositionPredictionState()
        converter.setCompletedData(candidate)
    }
}

@_silgen_name("FlushLearning")
@MainActor public func flush_learning() {
    converter.sendToDicdataStore(.closeKeyboard)
    do {
        try corrections.flush(in: learningMemoryURL)
    } catch {
        print("Cannot save correction history: \(error)")
    }
}

/// Whether FlushLearning has anything to save.
@_silgen_name("HasUnsavedLearning")
@MainActor public func has_unsaved_learning() -> Bool {
    return corrections.hasChanges || converter.hasUnsavedLearning
}

/// Drops the cached index of the saved learning data, which another
/// session's server has replaced; it is read again on the next lookup.
@_silgen_name("ReloadLearningMemory")
@MainActor public func reload_learning_memory() {
    corrections.reload()
    converter.sendToDicdataStore(.reloadMemory)
}

@_silgen_name("ResetLearning")
@MainActor public func reset_learning() {
    do {
        try corrections.reset(in: learningMemoryURL)
    } catch {
        print("Cannot clear correction history: \(error)")
    }
    converter.sendToDicdataStore(
        .setRequestOptions(getOptions(shouldResetMemory: true))
    )
    // the cached lattice still carries the learned values
    converter.stopComposition()
}

@_silgen_name("GetPostCompositionPredictions")
@MainActor public func get_post_composition_predictions(
    lengthPtr: UnsafeMutablePointer<Int32>
) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    lengthPtr.pointee = Int32(lastPredictionCandidates.count)
    return candidateList(count: lastPredictionCandidates.count) { index in
        FFICandidate(
            text: strdup(lastPredictionCandidates[index].text),
            subtext: strdup(""),
            hiragana: nil,
            correspondingCount: 0,
            candidateIndex: Int32(index)
        )
    }
}

@_silgen_name("CommitPrediction")
@MainActor public func commit_prediction(predictionIndex: Int32) {
    let index = Int(predictionIndex)
    guard let committedCandidate = lastCommittedCandidate,
          lastPredictionCandidates.indices.contains(index) else {
        clearPostCompositionPredictionState()
        return
    }

    let prediction = lastPredictionCandidates[index]
    if prediction.isTerminal {
        clearPostCompositionPredictionState()
        return
    }

    converter.updateLearningData(committedCandidate, with: prediction)
    let newCandidate = prediction.join(to: committedCandidate)
    updatePostCompositionPredictions(candidate: newCandidate)
}

@_silgen_name("ClearPostCompositionPredictions")
@MainActor public func clear_post_composition_predictions() {
    clearPostCompositionPredictionState()
}

private func candidateList(
    count: Int, make: (Int) -> FFICandidate
) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    let pointer = UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?>.allocate(capacity: count)
    for i in 0..<count {
        let item = UnsafeMutablePointer<FFICandidate>.allocate(capacity: 1)
        item.initialize(to: make(i))
        pointer.advanced(by: i).initialize(to: item)
    }
    return pointer
}

// Every string and candidate list returned across the FFI is owned by the
// caller and must be released with these functions.
@_silgen_name("FreeString")
public func free_string(ptr: UnsafeMutablePointer<CChar>?) {
    free(ptr)
}

@_silgen_name("FreeCandidates")
public func free_candidates(
    list: UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?>?,
    length: Int32
) {
    guard let list else { return }
    for i in 0..<Int(length) {
        guard let item = list[i] else { continue }
        free(item.pointee.text)
        free(item.pointee.subtext)
        free(item.pointee.hiragana)
        item.deallocate()
    }
    list.deallocate()
}

/// Candidates consuming the same input units leave the same suffix.
struct CandidateSuffixes {
    let original: ComposingText
    private var partial: [Int: String] = [:]

    init(_ original: ComposingText) {
        self.original = original
    }

    mutating func suffix(after count: Int) -> String {
        if count >= original.input.count { return "" }
        if let cached = partial[count] { return cached }
        var remainder = original
        remainder.prefixComplete(correspondingCount: count)
        partial[count] = remainder.convertTarget
        return remainder.convertTarget
    }
}

@_silgen_name("GetComposedText")
@MainActor public func get_composed_text(
    lengthPtr: UnsafeMutablePointer<Int32>,
    requestRichCandidates: Bool
) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    let contextString = (config["context"] as? String) ?? ""
    let options = getOptions(context: contextString, requestRichCandidates: requestRichCandidates)
    lastCandidates = converter.requestCandidates(composingText, options: options).mainResults
    lastUsedNagamochi = usesNagamochi
    var suffixes = CandidateSuffixes(composingText)
    lengthPtr.pointee = Int32(lastCandidates.count)
    return candidateList(count: lastCandidates.count) { i in
        let candidate = lastCandidates[i]
        return FFICandidate(
            text: strdup(candidateDisplayText(candidate)),
            subtext: strdup(suffixes.suffix(after: candidate.correspondingCount)),
            hiragana: nil, // Already returned once for the composition; keep the ABI slot.
            correspondingCount: Int32(candidate.correspondingCount),
            candidateIndex: Int32(i)
        )
    }
}

@_silgen_name("ShrinkText")
@MainActor public func shrink_text(
    offset: Int32
) -> UnsafeMutablePointer<CChar>  {
    var afterComposingText = composingText
    // prefixComplete clamps the upper bound only; a negative count traps.
    afterComposingText.prefixComplete(correspondingCount: max(0, Int(offset)))
    composingText = afterComposingText

    return _strdup(composingText.convertTarget)!
}

/// Input units in the composition. Candidates' correspondingCount and
/// ShrinkText count in these units, not in characters of convertTarget.
@_silgen_name("GetInputCount")
@MainActor public func get_input_count() -> Int32 {
    return Int32(composingText.input.count)
}

/// The input units themselves, one character each (GetInputCount of them).
/// After a deletion the converter may have rewritten romaji into kana
/// ("sha" -> "し"), so this is the only reliable record of the input.
@_silgen_name("GetInputText")
@MainActor public func get_input_text() -> UnsafeMutablePointer<CChar> {
    return _strdup(String(composingText.input.map(\.character)))!
}

@_silgen_name("SetContext")
@MainActor public func set_context(
    context: UnsafePointer<CChar>
) {
    let contextString = String(cString: context)
    config["context"] = contextString
}