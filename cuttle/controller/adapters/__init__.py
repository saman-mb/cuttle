from . import generic, llama_swap, mtplx, omlx, supervised

ADAPTERS = {
    "omlx": omlx,
    "llama_swap": llama_swap,
    "mtplx": mtplx,
    "supervised": supervised,
    "generic": generic,
}
