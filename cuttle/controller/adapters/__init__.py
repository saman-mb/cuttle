from . import generic, llama_swap, lmstudio, mtplx, ollama, omlx, supervised, vllm

ADAPTERS = {
    "omlx": omlx,
    "llama_swap": llama_swap,
    "mtplx": mtplx,
    "ollama": ollama,
    "lmstudio": lmstudio,
    "vllm": vllm,
    "supervised": supervised,
    "generic": generic,
}
