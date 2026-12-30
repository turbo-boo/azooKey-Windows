#include "azk-engine.h"
#include <llama.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <stdexcept>
#include <string>
#include <vector>

#ifdef _WIN32
#include <windows.h>
#define AZK_EXPORT __declspec(dllexport)
#else
#include <dlfcn.h>
#define AZK_EXPORT __attribute__((visibility("default")))
#endif

namespace {
constexpr int capacity = 512;

struct Engine {
    llama_model *model = nullptr;
    llama_context *context = nullptr;
    const llama_vocab *vocab = nullptr;
    llama_batch batch = llama_batch_init(capacity, 0, 1);
    std::vector<int32_t> cached;

    ~Engine() {
        llama_batch_free(batch);
        if (context) llama_free(context);
        if (model) llama_model_free(model);
    }

    void clear() {
        cached.clear();
#ifdef AZK_rwkv
        llama_memory_clear(llama_get_memory(context), true);
#else
        llama_kv_cache_clear(context);
#endif
    }

    bool run(const int32_t *tokens, int first, int end, int logits, int sequence) {
        batch.n_tokens = end - first;
        for (int i = first; i < end; ++i) {
            const int row = i - first;
            batch.token[row] = tokens[i];
            batch.pos[row] = i;
            batch.n_seq_id[row] = 1;
            batch.seq_id[row][0] = sequence;
            batch.logits[row] = i >= logits;
        }
        if (llama_decode(context, batch) == 0) return true;
        clear();
        return false;
    }

    float *decode(const int32_t *tokens, int count, int logits, int stable) {
        if (count > capacity || count > int(llama_n_ctx(context)) || stable < 0 || stable > logits || logits >= count) return nullptr;
#ifdef AZK_rwkv
        // Recurrent states cannot be truncated. Keep the document prefix on
        // sequence 1 and fork it to sequence 0 for each candidate evaluation.
        auto memory = llama_get_memory(context);
        llama_memory_seq_rm(memory, 0, -1, -1);
        if (cached.size() != size_t(stable) || !std::equal(cached.begin(), cached.end(), tokens)) {
            llama_memory_seq_rm(memory, 1, -1, -1);
            if (stable && !run(tokens, 0, stable, stable, 1)) return nullptr;
            cached.assign(tokens, tokens + stable);
        }
        if (stable) llama_memory_seq_cp(memory, 1, 0, -1, -1);
        const int first = stable;
#else
        int first = 0;
        while (first < logits && size_t(first) < cached.size() && cached[first] == tokens[first]) ++first;
        if (!llama_kv_cache_seq_rm(context, 0, first, -1)) {
            clear();
            first = 0;
        }
        cached.assign(tokens, tokens + count);
#endif
        if (!run(tokens, first, count, logits, 0)) return nullptr;
        return llama_get_logits(context);
    }
};
}

#ifdef AZK_GPU
#define AZK_OPEN azk_gpu_open
#elif defined(AZK_rwkv)
#define AZK_OPEN azk_rwkv_open
#else
#define AZK_OPEN azk_hc4_open
#endif

#ifndef AZK_GPU
using Open = bool (*)(const char *, int32_t, azk_engine *);

// Keep the selected library loaded: its functions own the returned engine.
static Open load_gpu() {
    const char *gpu = std::getenv("AZOOKEY_ZENZAI_GPU");
    if (!gpu || std::strcmp(gpu, "1") != 0) return nullptr;
#ifdef _WIN32
    HMODULE self;
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                            reinterpret_cast<LPCWSTR>(&load_gpu), &self)) return nullptr;
    std::wstring path(32768, L'\0');
    const auto n = GetModuleFileNameW(self, path.data(), DWORD(path.size()));
    if (!n || n >= path.size()) return nullptr;
    path.resize(n);
    const auto extension = path.rfind(L'.');
    if (extension == std::wstring::npos) return nullptr;
    path.replace(extension, std::wstring::npos, L"_vulkan.dll");
    auto module = LoadLibraryW(path.c_str());
    return module ? reinterpret_cast<Open>(GetProcAddress(module, "azk_gpu_open")) : nullptr;
#else
    auto module = dlopen(AZK_LIBRARY "_vulkan.so", RTLD_NOW | RTLD_LOCAL);
    return module ? reinterpret_cast<Open>(dlsym(module, "azk_gpu_open")) : nullptr;
#endif
}

static bool try_gpu(const char *path, int32_t threads, azk_engine *out) {
    static const Open gpu = load_gpu();
    if (gpu) {
        try {
            if (gpu(path, threads, out)) return true;
        } catch (const std::runtime_error &error) {
            std::fprintf(stderr, "Vulkan initialization failed: %s\n", error.what());
        }
    }
    return false;
}

#ifdef AZK_hc4
extern "C" AZK_EXPORT bool azk_zenz_gpu_open(const char *path, int32_t threads, azk_engine *out) {
#else
extern "C" AZK_EXPORT bool azk_rwkv_gpu_open(const char *path, int32_t threads, azk_engine *out) {
#endif
    return try_gpu(path, threads, out);
}
#endif

extern "C" AZK_EXPORT bool AZK_OPEN(const char *path, int32_t threads, azk_engine *out) {
#ifndef AZK_GPU
    if (try_gpu(path, threads, out)) return true;
#endif
    static const bool initialized = (llama_backend_init(), true);
    (void) initialized;
    auto e = std::make_unique<Engine>();
    auto params = llama_model_default_params();
#ifdef AZK_GPU
    auto device = ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_GPU);
#ifdef AZK_rwkv
    if (!device) device = ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_IGPU);
#endif
    if (!device) return false;
    ggml_backend_dev_t devices[] = {device, nullptr};
    params.devices = devices;
    params.n_gpu_layers = 999;
#else
    params.n_gpu_layers = 0;
#endif
    e->model = llama_model_load_from_file(path, params);
    if (!e->model) return false;
    e->vocab = llama_model_get_vocab(e->model);
    if (!e->vocab) return false;
    auto ctx = llama_context_default_params();
    ctx.n_threads = ctx.n_threads_batch = threads;
    ctx.n_batch = capacity;
    ctx.n_ubatch = 256;
    ctx.offload_kqv = params.n_gpu_layers > 0;
#ifdef AZK_rwkv
    if (!llama_model_is_recurrent(e->model)) return false;
    ctx.n_seq_max = 2;
    ctx.flash_attn_type = LLAMA_FLASH_ATTN_TYPE_DISABLED;
#endif
#ifdef AZK_rwkv
    ctx.n_ctx = capacity * ctx.n_seq_max;
#else
    ctx.n_ctx = (std::min)(capacity, llama_model_n_ctx_train(e->model));
    ctx.n_batch = ctx.n_ubatch = ctx.n_ctx;
#endif
    e->context = llama_init_from_model(e->model, ctx);
    if (!e->context) return false;
    e->cached.reserve(capacity);
    out->vocab_size = llama_vocab_n_tokens(e->vocab);
    out->bos = llama_vocab_bos(e->vocab);
    out->eos = llama_vocab_eos(e->vocab);
    out->destroy = [](void *p) { delete static_cast<Engine *>(p); };
    out->clear = [](void *p) { static_cast<Engine *>(p)->clear(); };
    out->tokenize = [](void *p, const char *s, int32_t n, int32_t *tokens, int32_t cap, bool bos) {
        return llama_tokenize(static_cast<Engine *>(p)->vocab, s, n, tokens, cap, bos, false);
    };
    out->piece = [](void *p, int32_t token, char *s, int32_t n) {
        return llama_token_to_piece(static_cast<Engine *>(p)->vocab, token, s, n, 0, false);
    };
    out->decode = [](void *p, const int32_t *tokens, int32_t n, int32_t start, int32_t stable) {
        return static_cast<Engine *>(p)->decode(tokens, n, start, stable);
    };
    out->state = e.release();
    return true;
}
