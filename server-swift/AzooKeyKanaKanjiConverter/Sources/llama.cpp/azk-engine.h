#pragma once
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

// Only plain tokens and logits cross the boundary between llama.cpp revisions.
typedef struct azk_engine {
    void *state;
    int32_t vocab_size, bos, eos;
    void (*destroy)(void *);
    void (*clear)(void *);
    int32_t (*tokenize)(void *, const char *, int32_t, int32_t *, int32_t, bool);
    int32_t (*piece)(void *, int32_t, char *, int32_t);
    float *(*decode)(void *, const int32_t *, int32_t count, int32_t logits_start, int32_t stable_prefix);
} azk_engine;

#if defined(_WIN32) && defined(AZK_hc4) && !defined(AZK_GPU)
#define AZK_HC4_API __declspec(dllexport)
#else
#define AZK_HC4_API
#endif
#if defined(_WIN32) && defined(AZK_rwkv) && !defined(AZK_GPU)
#define AZK_RWKV_API __declspec(dllexport)
#else
#define AZK_RWKV_API
#endif

AZK_HC4_API bool azk_hc4_open(const char *path, int32_t threads, azk_engine *out);
AZK_HC4_API bool azk_zenz_gpu_open(const char *path, int32_t threads, azk_engine *out);
AZK_RWKV_API bool azk_rwkv_open(const char *path, int32_t threads, azk_engine *out);
AZK_RWKV_API bool azk_rwkv_gpu_open(const char *path, int32_t threads, azk_engine *out);

#undef AZK_HC4_API
#undef AZK_RWKV_API

#ifdef __cplusplus
}
#endif
