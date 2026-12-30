#if canImport(llama)
import llama
#else
import llama_mock
#endif
import SwiftUtils
import HeapModule
import Algorithms
import Foundation
import EfficientNGram

struct FixedSizeHeap<Element: Comparable> {
    private var size: Int
    private var heap: Heap<Element>

    init(size: Int) {
        self.size = size
        self.heap = []
    }

    mutating func removeMax() {
        self.heap.removeMax()
    }

    mutating func removeMin() {
        self.heap.removeMin()
    }

    @discardableResult
    mutating func insertIfPossible(_ element: Element) -> Bool {
        if self.heap.count < self.size {
            self.heap.insert(element)
            return true
        } else if let min = self.heap.min, element > min {
            self.heap.replaceMin(with: element)
            return true
        } else {
            return false
        }
    }

    var unordered: [Element] {
        self.heap.unordered
    }

    var max: Element? {
        self.heap.max
    }

    var min: Element? {
        self.heap.min
    }

    var isEmpty: Bool {
        self.heap.isEmpty
    }
}

enum ZenzError: LocalizedError {
    case couldNotLoadModel(path: String)
    case couldNotLoadContext
    case couldNotLoadVocab

    var errorDescription: String? {
        switch self {
        case .couldNotLoadContext: return "failed to load context"
        case .couldNotLoadModel(path: let path): return "could not load model weight at \(path)"
        case .couldNotLoadVocab: return "failed to load vocab"
        }
    }
}

private final class LegacyDecoder: ZenzDecoder {
    private var model: OpaquePointer
    private var context: OpaquePointer
    private var vocab: OpaquePointer
    private var batch: llama_batch
    private var prevInput: [llama_token] = []
    private let cpuThreads: Int32
    private var serialUntil: Int64 = 0

    private init(model: OpaquePointer, context: OpaquePointer, vocab: OpaquePointer, gpu: Bool) {
        self.model = model
        self.context = context
        self.vocab = vocab
        self.batch = llama_batch_init(Int32(llama_n_ctx(context)), 0, 1)
        self.cpuThreads = gpu ? 0 : llama_n_threads_batch(context)
    }

    deinit {
        llama_batch_free(batch)
        llama_free(context)
        llama_model_free(model)
        llama_backend_free()
    }

    private static var ctx_params: llama_context_params {
        let n_threads = max(1, min(4, ProcessInfo.processInfo.activeProcessorCount / 2))
        debug("Using \(n_threads) threads")
        var ctx_params = llama_context_default_params()
        ctx_params.n_ctx = 512
        ctx_params.n_threads       = Int32(n_threads)
        ctx_params.n_threads_batch = Int32(n_threads)
        ctx_params.n_batch = 512
        return ctx_params
    }

    static func createContext(path: String) throws -> LegacyDecoder {
        llama_backend_init()
        if ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_GPU"] == "1" {
            do {
                return try load(path: path, gpu: true)
            } catch {
                debug("GPU initialization failed, using CPU:", error)
            }
        }
        do {
            return try load(path: path, gpu: false)
        } catch {
            llama_backend_free()
            throw error
        }
    }

    private static func load(path: String, gpu: Bool) throws -> LegacyDecoder {
        var params = llama_model_default_params()
        if gpu {
            // b4846 defaults to zero layers on Windows. Keep this small
            // model on one device rather than transferring between GPUs.
            params.n_gpu_layers = Int32.max
            params.split_mode = LLAMA_SPLIT_MODE_NONE
        }
        guard let model = llama_model_load_from_file(path, params) else {
            throw ZenzError.couldNotLoadModel(path: path)
        }
        guard let vocab = llama_model_get_vocab(model) else {
            llama_model_free(model)
            throw ZenzError.couldNotLoadVocab
        }
        guard let context = llama_init_from_model(model, ctx_params) else {
            llama_model_free(model)
            throw ZenzError.couldNotLoadContext
        }
        return LegacyDecoder(model: model, context: context, vocab: vocab, gpu: gpu)
    }

    func reset_context() {
        prevInput = []
        llama_kv_cache_seq_rm(context, -1, -1, -1)
    }

    // Under contention each graph node waits for the slowest CPU worker.
    // A long parallel decode switches this burst of typing to one worker.
    private func decode() -> Bool {
        if cpuThreads <= 1 {
            return llama_decode(context, batch) == 0
        }
        let now = llama_time_us()
        if now >= serialUntil {
            if serialUntil != 0 {
                llama_set_n_threads(context, cpuThreads, cpuThreads)
                serialUntil = 0
            }
            let status = decodeInParallel(start: now)
            // b4846 restores the batch's KV slots on callback abort (status 2).
            guard status == 2 else { return status == 0 }
            llama_set_n_threads(context, 1, 1)
        }
        let success = llama_decode(context, batch) == 0
        // Try parallel work again after a pause, never in the middle of typing.
        serialUntil = llama_time_us() + 2_000_000
        return success
    }

    private func decodeInParallel(start: Int64) -> Int32 {
        var deadline = start + max(75_000, 3_000 * Int64(batch.n_tokens))
        return withUnsafeMutablePointer(to: &deadline) { pointer in
            llama_set_abort_callback(context, { data in
                llama_time_us() >= data!.load(as: Int64.self)
            }, pointer)
            defer { llama_set_abort_callback(context, nil, nil) }
            return llama_decode(context, batch)
        }
    }

    var vocabSize: Int32 { llama_vocab_n_tokens(vocab) }
    var eos: Int32 { llama_vocab_eos(vocab) }
    var bos: Int32 { llama_vocab_bos(vocab) }

    func tokenize(_ text: String, _ bytes: Int32, _ tokens: UnsafeMutablePointer<Int32>, _ capacity: Int32, _ addBos: Bool) -> Int32 {
        llama_tokenize(vocab, text, bytes, tokens, capacity, addBos, false)
    }

    func piece(_ token: Int32, _ result: UnsafeMutablePointer<CChar>, _ capacity: Int32) -> Int32 {
        llama_token_to_piece(vocab, token, result, capacity, 0, false)
    }

    func logits(_ tokens: [Int32], _ logits_start_index: Int, stablePrefix: Int) -> UnsafeMutablePointer<Float>? {
        let n_ctx = Int(llama_n_ctx(context))
        guard tokens.indices.contains(logits_start_index), tokens.count <= n_ctx else {
            debug("error: \(tokens.count) tokens do not fit the context of \(n_ctx)")
            return nil
        }

        // Only this decode's logits are returned. Re-evaluate the first
        // requested row even if the entire prompt is unchanged.
        var prefix = 0
        let limit = min(prevInput.count, logits_start_index)
        while prefix < limit && prevInput[prefix] == tokens[prefix] {
            prefix += 1
        }
        if prefix < prevInput.count && !llama_kv_cache_seq_rm(context, 0, llama_pos(prefix), -1) {
            reset_context()
            prefix = 0
        }

        batch.n_tokens = Int32(tokens.count - prefix)
        for i in prefix..<tokens.count {
            let row = i - prefix
            batch.token[row] = tokens[i]
            batch.pos[row] = llama_pos(i)
            batch.n_seq_id[row] = 1
            batch.seq_id[row]![0] = 0
            batch.logits[row] = i >= logits_start_index ? 1 : 0
        }
        guard decode() else {
            reset_context()
            debug("llama_decode() failed")
            return nil
        }
        prevInput = tokens
        return llama_get_logits(context)
    }
}

public func benchmarkZenzai(path: String, recurrent: Bool) -> UInt64 {
    let context: ZenzContext
    if ProcessInfo.processInfo.environment["AZOOKEY_ZENZAI_GPU"] == "1" {
        // A CPU fallback must not be reported as a Vulkan measurement.
        guard let decoder = NativeDecoder.openVulkan(path: path, recurrent: recurrent) else { return 0 }
        context = ZenzContext(decoder: decoder, recurrent: recurrent)
    } else {
        guard let cpu = try? ZenzContext.createContext(path: path) else { return 0 }
        context = cpu
    }
    let cases = [("トウキョウ", "東京"), ("カンジ", "漢字"), ("ヘンカン", "変換"), ("ニホンゴ", "日本語")]
    let options = ConvertRequestOptions.ZenzaiVersionDependentMode.v3(.init(leftSideContext: "新幹線で"))
    var samples = [UInt64]()
    for round in 0...5 {
        var elapsed: UInt64 = 0
        for (input, text) in cases {
            let candidate = Candidate(text: text, value: 0, correspondingCount: input.count, lastMid: 0, data: [])
            let start = DispatchTime.now().uptimeNanoseconds
            let result = context.evaluate_candidate(input: input, candidate: candidate, requestRichCandidates: false,
                personalizationMode: nil, versionDependentConfig: options)
            elapsed += DispatchTime.now().uptimeNanoseconds - start
            if case .error = result { return 0 }
        }
        if round > 0 { samples.append(elapsed) }
    }
    samples.sort()
    return samples[samples.count / 2] / UInt64(cases.count) / 1000
}

final class ZenzContext {
    private let decoder: any ZenzDecoder
    private let recurrent: Bool
    private var lastEvaluation: (tokens: [Int32], start: Int, logits: UnsafeMutablePointer<Float>)?

    fileprivate init(decoder: any ZenzDecoder, recurrent: Bool = false) {
        self.decoder = decoder
        self.recurrent = recurrent
    }

    static func createContext(path: String) throws -> ZenzContext {
        switch URL(fileURLWithPath: path).lastPathComponent {
        case "zenz-v3.2-small.gguf", "zenz-v3.2-xsmall.gguf":
            if let decoder = NativeDecoder.openVulkan(path: path) {
                return ZenzContext(decoder: decoder)
            }
            return try ZenzContext(decoder: LegacyDecoder.createContext(path: path))
        case "zenz-v3.5-xsmall.gguf":
            return try ZenzContext(decoder: NativeDecoder(path: path, recurrent: false))
        case "nagamochi-v1-stage2.gguf":
            return try ZenzContext(decoder: NativeDecoder(path: path, recurrent: true), recurrent: true)
        default:
            return try ZenzContext(decoder: LegacyDecoder.createContext(path: path))
        }
    }

    func reset_context() {
        lastEvaluation = nil
        decoder.reset_context()
    }

    private func get_logits(tokens: [Int32], logits_start_index: Int = 0, stablePrefix: Int = 0) -> UnsafeMutablePointer<Float>? {
        // The decoder owns the rows until the next decode or reset.
        lastEvaluation = nil
        return decoder.logits(tokens, logits_start_index, stablePrefix: stablePrefix)
    }

    func evaluate(text: String, ignorePrompt: String = "") -> Float {
        let tokens_list = self.tokenize(text: text, add_bos: true, add_eos: true)
        guard let logits = self.get_logits(tokens: tokens_list) else {
            debug("logits unavailable")
            return .nan
        }
        let tokenizedPromptCount = ignorePrompt.isEmpty ? 1 : tokenize(text: ignorePrompt, add_bos: true, add_eos: false).count
        let n_vocab = decoder.vocabSize

        var sum: Float = 0
        // 最初のプロンプト部分は無視する
        for (i, token_id) in tokens_list.indexed().dropFirst(tokenizedPromptCount) {
            // FIXME: there can be more efficient implementations, poossibly using Accelerate or other frameworks.
            var log_prob: Float = 0
            for index in ((i - 1) * Int(n_vocab)) ..< (i * Int(n_vocab)) {
                log_prob += expf(logits[index])
            }
            log_prob = logf(log_prob)
            log_prob = logits[Int((i - 1) * Int(n_vocab) + Int(token_id))] - log_prob
            sum += log_prob
        }
        return sum
    }

    enum CandidateEvaluationResult: Sendable, Equatable, Hashable {
        case error
        case pass(score: Float, alternativeConstraints: [AlternativeConstraint])
        case fixRequired(prefixConstraint: [UInt8])
        case wholeResult(String)

        struct AlternativeConstraint: Sendable, Equatable, Hashable {
            var probabilityRatio: Float
            var prefixConstraint: [UInt8]
        }
    }

    func getLearningPriority(data: DicdataElement) -> Float {
        // 文字数の長い候補ほど優先的に適用されるようにする
        // 積極的な複合語化の効果を期待
        return if 1 <= data.ruby.count && data.ruby.count <= 4 {
            Float(data.ruby.count + 2)
        } else if 5 <= data.ruby.count && data.ruby.count <= 15 {
            Float(data.ruby.count * 2)
        } else {
            30
        }
    }

    /// ピュアな貪欲法による生成を行って返す
    func pure_greedy_decoding(leftSideContext: String, maxCount: Int = .max) -> String {
        var prompt_tokens = self.tokenize(text: leftSideContext, add_bos: false)
        let initial_count = prompt_tokens.count
        let eos_token = decoder.eos
        while prompt_tokens.count - initial_count < maxCount {
            let startOffset = prompt_tokens.count - 1
            guard let logits = self.get_logits(tokens: prompt_tokens, logits_start_index: startOffset) else {
                debug("logits unavailable")
                return ""
            }
            let n_vocab = decoder.vocabSize
            let startIndex = (prompt_tokens.count - 1 - startOffset) * Int(n_vocab)
            let endIndex = (prompt_tokens.count - startOffset) * Int(n_vocab)
            // Min-Heapを使用してn-bestを計算
            var max_token: llama_token = -1
            var max_value: Float = Float.infinity * -1
            for index in startIndex..<endIndex {
                let token = llama_token(index - startIndex)
                if max_value < logits[index] {
                    max_token = token
                    max_value = logits[index]
                }
            }
            if max_token == eos_token {
                break
            } else {
                prompt_tokens.append(max_token)
            }
        }

        // Heapからソートして結果を取り出す
        let cchars: [CChar] = prompt_tokens.dropFirst(initial_count).flatMap(self.token_to_piece) + [0]
        return String(cString: cchars)
    }

    func predict_next_character(leftSideContext: String, count: Int) -> [(character: Character, value: Float)] {
        struct NextCharacterCandidate: Comparable {
            static func < (lhs: NextCharacterCandidate, rhs: NextCharacterCandidate) -> Bool {
                lhs.value < rhs.value
            }
            var character: Character
            var value: Float
        }

        // 文末を目指して生成するためのプロンプト
        // \u{EE01}を停止トークンとみなせる
        let prompt_tokens = self.tokenize(text: "\u{EE00}。\u{EE02}\(leftSideContext)", add_bos: false)
        let startOffset = prompt_tokens.count - 1

        guard let logits = self.get_logits(tokens: prompt_tokens, logits_start_index: startOffset) else {
            debug("logits unavailable")
            return []
        }

        let n_vocab = decoder.vocabSize
        var exp_sum: Float = 0
        let startIndex = (prompt_tokens.count - 1 - startOffset) * Int(n_vocab)
        let endIndex = (prompt_tokens.count - startOffset) * Int(n_vocab)

        // Min-Heapを使用してn-bestを計算
        var minHeap: FixedSizeHeap<NextCharacterCandidate> = .init(size: count)
        let token_to_penalty_weight: [llama_token: Float] = prompt_tokens.indexed().reduce(into: [:]) { dict, item in
            let (index, token) = item
            // 現在位置から遠いほど減衰させる
            dict[token, default: 0] += 2 / Float(prompt_tokens.count - index)
        }

        for index in startIndex..<endIndex {
            let token = llama_token(index - startIndex)
            let repeat_penalty = Float(1.0 + token_to_penalty_weight[token, default: 0])
            let v = expf(logits[index] / repeat_penalty)
            exp_sum += v

            let tokenPieceData = Data((token_to_piece(token: token)).map(UInt8.init))
            let character: Character
            if let validCharacter = String(data: tokenPieceData, encoding: .utf8), let c = validCharacter.first {
                character = c
            } else {
                continue
            }
            minHeap.insertIfPossible(NextCharacterCandidate(character: character, value: v))
        }

        // Heapからソートして結果を取り出す
        return minHeap.unordered.sorted { $0.value > $1.value }.map { ($0.character, $0.value / exp_sum) }
    }

    func evaluate_candidate(
        input: String,
        candidate: Candidate,
        requestRichCandidates: Bool,
        personalizationMode: (mode: ConvertRequestOptions.ZenzaiMode.PersonalizationMode, base: EfficientNGram, personal: EfficientNGram)?,
        versionDependentConfig: ConvertRequestOptions.ZenzaiVersionDependentMode
    ) -> CandidateEvaluationResult {
        debug("Evaluate", candidate)
        // For zenz-v1 model, \u{EE00} is a token used for 'start query', and \u{EE01} is a token used for 'start answer'
        // We assume \u{EE01}\(candidate) is always splitted into \u{EE01}_\(candidate) by zenz-v1 tokenizer
        var userDictionaryPrompt: String = ""
        for item in candidate.data where item.metadata.contains(.isFromUserDictionary) {
            userDictionaryPrompt += "\(item.word)(\(item.ruby.toHiragana()))"
        }
        var conditions: [String] = []
        // ユーザ辞書の内容がある場合はこれを条件に追加
        if !userDictionaryPrompt.isEmpty {
            conditions.append("辞書:\(userDictionaryPrompt)")
        }
        // プロフィールがある場合はこれを条件に追加
        switch versionDependentConfig {
        case .v1: break
        case .v2(let mode):
            if let profile = mode.profile, !profile.isEmpty {
                let pf = profile.suffix(25)
                conditions.append("プロフィール:\(pf)")
            }
        case .v3(let mode):
            if let profile = mode.profile, !profile.isEmpty {
                let pf = profile.suffix(25)
                conditions.append("\u{EE03}\(pf)")
            }
            if let topic = mode.topic, !topic.isEmpty {
                let tp = topic.suffix(25)
                conditions.append("\u{EE04}\(tp)")
            }
            if let style = mode.style, !style.isEmpty {
                let st = style.suffix(25)
                conditions.append("\u{EE05}\(st)")
            }
            if let preference = mode.preference, !preference.isEmpty {
                let pr = preference.suffix(25)
                conditions.append("\u{EE06}\(pr)")
            }
        }
        // 左文脈を取得
        let leftSideContext: String = switch versionDependentConfig {
        case .v1: ""
        case .v2(let mode):
            if let leftSideContext = mode.leftSideContext {
                String(leftSideContext.suffix(40))
            } else {
                ""
            }
        case .v3(let mode):
            String((mode.leftSideContext ?? "").suffix(recurrent ? 256 : 40))
        }
        let inputTag = "\u{EE00}"
        let outputTag = "\u{EE01}"
        let contextTag = "\u{EE02}"
        // プロンプトを作成
        var prompt: String = switch versionDependentConfig {
        case .v1:
            inputTag + input + outputTag
        case .v2:
            if !conditions.isEmpty {
                // 条件がemptyでない場合は「・」でつなぎ、「発言:」を末尾に追加
                inputTag + input + contextTag + conditions.joined(separator: "・") + "・発言:\(leftSideContext)" + outputTag
            } else if !leftSideContext.isEmpty {
                // 条件がemptyの場合、単にleftSideContextを追加
                inputTag + input + contextTag + leftSideContext + outputTag
            } else {
                // そのまま
                inputTag + input + outputTag
            }
        case .v3:
            if !leftSideContext.isEmpty {
                // leftSideContextがEmptyでなければ下記の通り処理
                // contextがinputに前置されるように変更された(KV-cachingの効率化のため)
                conditions.joined(separator: "") + contextTag + leftSideContext + inputTag + input + outputTag
            } else {
                // そのまま
                conditions.joined(separator: "") + inputTag + input + outputTag
            }
        }
        // プロンプトの前処理を適用
        prompt = self.preprocessText(text: prompt)
        // Therefore, tokens = prompt_tokens + candidate_tokens is an appropriate operation.
        let candidate_tokens = self.tokenize(text: self.preprocessText(text: candidate.text), add_bos: false)
        var prompt_tokens = self.tokenize(text: prompt, add_bos: true)
        var stablePrefix = 0
        if recurrent, case .v3(let mode) = versionDependentConfig {
            if let correction = mode.correction {
                let record = inputTag + correction.reading + outputTag + correction.surface
                let history = tokenize(text: preprocessText(text: record), add_bos: false, add_eos: true)
                if history.count + prompt_tokens.count + candidate_tokens.count <= 512 {
                    prompt_tokens.insert(contentsOf: history, at: 0)
                }
            }
            let query = tokenize(text: preprocessText(text: inputTag + input + outputTag), add_bos: false)
            if prompt_tokens.suffix(query.count).elementsEqual(query) {
                stablePrefix = prompt_tokens.count - query.count
            }
        }
        let startOffset = prompt_tokens.count - 1
        // Row i predicts token i+1. A retry can reuse rows through the first changed token.
        var reusable = 0
        if let previous = lastEvaluation, previous.start == startOffset, previous.tokens.starts(with: prompt_tokens) {
            reusable = 1
            while reusable < candidate_tokens.count && startOffset + reusable < previous.tokens.count
                && previous.tokens[startOffset + reusable] == candidate_tokens[reusable - 1] {
                reusable += 1
            }
        }
        var rows = lastEvaluation?.logits
        let n_vocab = decoder.vocabSize
        let hasLearnedWords = candidate.data.contains { $0.metadata.contains(.isLearned) }
        let learnedTokens: [(isLearned: Bool, priority: Float)] = hasLearnedWords ? candidate.data.flatMap {
            Array(repeating: ($0.metadata.contains(.isLearned), logf(getLearningPriority(data: $0))), count: self.tokenize(text: $0.word, add_bos: false).count)
        } : []

        var score: Float = 0

        struct AlternativeHighProbToken: Comparable {
            static func < (lhs: AlternativeHighProbToken, rhs: AlternativeHighProbToken) -> Bool {
                lhs.probabilityRatioToMaxProb < rhs.probabilityRatioToMaxProb
            }

            var token: llama_token
            var constraint: [UInt8]
            // 最大probabilityに対しての割合
            var probabilityRatioToMaxProb: Float
        }

        var altTokens = FixedSizeHeap<AlternativeHighProbToken>(size: requestRichCandidates ? 5 : 0)
        for (index, token_id) in candidate_tokens.enumerated() {
            if index == reusable {
                let tokens = prompt_tokens + candidate_tokens.dropLast(recurrent ? 0 : 1)
                rows = get_logits(tokens: tokens, logits_start_index: startOffset + index, stablePrefix: stablePrefix)
                if index == 0 && !recurrent, let rows {
                    lastEvaluation = (tokens, startOffset, rows)
                }
            }
            guard let logits = rows else { return .error }
            // それぞれのトークンが、一つ前の予測において最も確率の高いトークンであるかをチェックする
            // softmaxはmaxなので、単にlogitsの中で最も大きいものを選べば良い
            // 一方実用的にはlog_probも得ておきたい。このため、ここでは明示的にsoftmaxも計算している
            struct TokenAndLogprob: Comparable {
                static func < (lhs: TokenAndLogprob, rhs: TokenAndLogprob) -> Bool {
                    lhs.logprob < rhs.logprob
                }
                var token: llama_token
                var logprob: Float
            }
            var sumexp: Float = 0
            let startIndex = (index < reusable ? index : index - reusable) * Int(n_vocab)
            let endIndex = startIndex + Int(n_vocab)
            var tokenHeap = FixedSizeHeap<TokenAndLogprob>(size: requestRichCandidates ? 3 : 1)
            for index in startIndex ..< endIndex {
                sumexp += expf(logits[index])
            }
            let logsumexp = logf(sumexp)

            if let (mode, baseLM, personalLM) = personalizationMode, mode.alpha > 0, index > 0 {
                let prefix = candidate_tokens.prefix(index).map(Int.init)
                let baseProb = baseLM.bulkPredict(prefix)
                let personalProb = personalLM.bulkPredict(prefix)
                // p = probabilityBuffer / exp_sum
                // p' = p / p_b * p_p
                for (i, (lpb, lpp)) in zip(0 ..< Int(n_vocab), zip(baseProb, personalProb)) {
                    let logp = logits[startIndex + i] - logsumexp
                    let adjustment = logf(Float(lpp) + 1e-7) - logf(Float(lpb) + 1e-7)
                    tokenHeap.insertIfPossible(TokenAndLogprob(token: llama_token(i), logprob: logp + mode.alpha * adjustment))
                }
            } else if !requestRichCandidates {
                var best = TokenAndLogprob(token: 0, logprob: logits[startIndex] - logsumexp)
                for index in (startIndex + 1)..<endIndex {
                    let logprob = logits[index] - logsumexp
                    if logprob > best.logprob {
                        best = TokenAndLogprob(token: llama_token(index - startIndex), logprob: logprob)
                    }
                }
                tokenHeap.insertIfPossible(best)
            } else {
                // p = probabilityBuffer / exp_sum
                for i in startIndex ..< endIndex {
                    let logp = logits[i] - logsumexp
                    tokenHeap.insertIfPossible(TokenAndLogprob(token: llama_token(i - startIndex), logprob: logp))
                }
            }

            guard let maxItem = tokenHeap.max else {
                debug("Max Item could not be found for unknown reason")
                return .error
            }
            // ここで最も良い候補であったかをチェックする
            if maxItem.token != token_id {
                if maxItem.token == decoder.eos {
                    var cchars = candidate_tokens.prefix(index).reduce(into: []) {
                        $0.append(contentsOf: token_to_piece(token: $1))
                    }
                    // adding "\0"
                    cchars.append(0)
                    let string = String(cString: cchars)
                    // 要求するべき制約を記述する
                    return .wholeResult(string)
                } else {
                    let actual_logp: Float = logits[startIndex + Int(token_id)] - logsumexp
                    // 学習されたトークンであり、なおかつactual_expのある程度大きければ、学習されたトークンを優先する
                    let preferLearnedToken = learnedTokens.indices.contains(index) && learnedTokens[index].isLearned
                        && actual_logp + learnedTokens[index].priority > maxItem.logprob
                    if !preferLearnedToken {
                        let cchars = candidate_tokens.prefix(index).reduce(into: []) {
                            $0.append(contentsOf: token_to_piece(token: $1))
                        } + token_to_piece(token: maxItem.token)
                        return .fixRequired(prefixConstraint: cchars.map(UInt8.init(bitPattern:)))
                    }
                }
            } else if requestRichCandidates {
                tokenHeap.removeMax()
                let prefix = candidate_tokens.prefix(index).reduce(into: []) {
                    $0.append(contentsOf: token_to_piece(token: $1))
                }

                for item in tokenHeap.unordered {
                    altTokens.insertIfPossible(
                        AlternativeHighProbToken(
                            token: item.token,
                            constraint: prefix.map(UInt8.init(bitPattern:)) + token_to_piece(token: item.token).map(UInt8.init(bitPattern:)),
                            probabilityRatioToMaxProb: expf(item.logprob - maxItem.logprob)
                        )
                    )
                }
            }
            score += maxItem.logprob
        }
        return .pass(score: score, alternativeConstraints: altTokens.unordered.sorted(by: >).map {.init(probabilityRatio: $0.probabilityRatioToMaxProb, prefixConstraint: $0.constraint)})
    }

    private func preprocessText(text: String) -> String {
        // replace space into ideographic space (\u3000) for zenz tokenizer
        // replace newline into null for zenz tokenizer
        return text.replacingOccurrences(of: " ", with: "\u{3000}").replacingOccurrences(of: "\n", with: "")
    }
    private func tokenize(text: String, add_bos: Bool, add_eos: Bool = false) -> [llama_token] {
        let utf8Count = text.utf8.count
        let n_tokens = utf8Count + (add_bos ? 1 : 0)
        let tokens = UnsafeMutablePointer<llama_token>.allocate(capacity: n_tokens)
        let tokenCount = decoder.tokenize(text, Int32(utf8Count), tokens, Int32(n_tokens), add_bos)
        var swiftTokens: [llama_token] = if tokenCount < 0 {
            [decoder.bos]
        } else {
            (0..<tokenCount).map {tokens[Int($0)]}
        }
        tokens.deallocate()
        if add_eos {
            swiftTokens.append(decoder.eos)
        }
        return swiftTokens
    }

    /// - note: The result does not contain null-terminator
    private func token_to_piece(token: llama_token) -> [CChar] {
        let result = UnsafeMutablePointer<Int8>.allocate(capacity: 8)
        result.initialize(repeating: Int8(0), count: 8)
        defer {
            result.deallocate()
        }
        let nTokens = decoder.piece(token, result, 8)

        if nTokens < 0 {
            let newResult = UnsafeMutablePointer<Int8>.allocate(capacity: Int(-nTokens))
            newResult.initialize(repeating: Int8(0), count: Int(-nTokens))
            defer {
                newResult.deallocate()
            }
            let nNewTokens = decoder.piece(token, newResult, Int32(-nTokens))
            let bufferPointer: UnsafeBufferPointer<Int8> = UnsafeBufferPointer(start: newResult, count: Int(nNewTokens))
            return Array(bufferPointer)
        } else {
            let bufferPointer: UnsafeBufferPointer<Int8> = UnsafeBufferPointer(start: result, count: Int(nTokens))
            return Array(bufferPointer)
        }
    }
}
