import Foundation
import llama

protocol ZenzDecoder: AnyObject {
    var vocabSize: Int32 { get }
    var bos: Int32 { get }
    var eos: Int32 { get }
    func reset_context()
    func tokenize(_ text: String, _ bytes: Int32, _ tokens: UnsafeMutablePointer<Int32>, _ capacity: Int32, _ addBos: Bool) -> Int32
    func piece(_ token: Int32, _ result: UnsafeMutablePointer<CChar>, _ capacity: Int32) -> Int32
    func logits(_ tokens: [Int32], _ start: Int, stablePrefix: Int) -> UnsafeMutablePointer<Float>?
}

final class NativeDecoder: ZenzDecoder {
    private let engine: azk_engine
    var vocabSize: Int32 { engine.vocab_size }
    var bos: Int32 { engine.bos }
    var eos: Int32 { engine.eos }

    private init(engine: azk_engine) {
        self.engine = engine
    }

    static func openVulkan(path: String, recurrent: Bool = false) -> NativeDecoder? {
        var engine = azk_engine()
        let loaded = recurrent ? azk_rwkv_gpu_open(path, 2, &engine) : azk_zenz_gpu_open(path, 2, &engine)
        guard loaded else { return nil }
        return NativeDecoder(engine: engine)
    }

    init(path: String, recurrent: Bool) throws {
        var engine = azk_engine()
        let threads = Int32(max(1, min(2, ProcessInfo.processInfo.activeProcessorCount / 2)))
        let loaded = recurrent ? azk_rwkv_open(path, threads, &engine) : azk_hc4_open(path, threads, &engine)
        guard loaded else { throw ZenzError.couldNotLoadModel(path: path) }
        self.engine = engine
    }

    deinit { engine.destroy(engine.state) }

    func reset_context() {
        engine.clear(engine.state)
    }

    func tokenize(_ text: String, _ bytes: Int32, _ tokens: UnsafeMutablePointer<Int32>, _ capacity: Int32, _ addBos: Bool) -> Int32 {
        engine.tokenize(engine.state, text, bytes, tokens, capacity, addBos)
    }

    func piece(_ token: Int32, _ result: UnsafeMutablePointer<CChar>, _ capacity: Int32) -> Int32 {
        engine.piece(engine.state, token, result, capacity)
    }

    func logits(_ tokens: [Int32], _ start: Int, stablePrefix: Int) -> UnsafeMutablePointer<Float>? {
        engine.decode(engine.state, tokens, Int32(tokens.count), Int32(start), Int32(stablePrefix))
    }
}
