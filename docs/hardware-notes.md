# Hardware notes

Measured/observed facts behind the defaults. Treat as guidance, not gospel;
record sources and dates when adding rows.

## Runtime picks by hardware

| Hardware | Preferred runtime | Why |
|---|---|---|
| Apple Silicon | oMLX (MLX) for MLX models; llama.cpp for GGUF | MLX is the native fast path; oMLX adds fused kernels, MTP, LRU |
| AMD Strix Halo (gfx1151) | llama.cpp + Vulkan RADV | Measured ~30% faster than LM Studio's packaged runtime; Vulkan beat ROCm by ~14% generation on MoE |
| NVIDIA | llama.cpp CUDA or vLLM | vLLM for throughput; llama.cpp for single-user simplicity |
| CPU | llama.cpp | small models only |

## Memory ceilings (critical)

| Platform | Ceiling | Note |
|---|---|---|
| Strix Halo 128 GB | **~110 GB GPU-addressable** | Hard hangs above this in community tests; set `ceiling_gb: 110` in cluster.yaml |
| macOS | ~75% of RAM by default for GPU | Raise with `sysctl iogpu.wired_limit_mb=…`; document per machine |
| oMLX | configurable memory guard | Soft/hard thresholds; LRU eviction |
| MTPLX | one model per server | No admin API; cuttle supervises the process |

## Model lifecycle

- Prefer runtimes with an admin load/unload API. oMLX exposes one; llama-swap
  swaps on demand; MTPLX does not.
- Never unload a model with active requests.
- Keep 8 GB headroom on unified-memory boxes: the OS and KV cache need it.
- Idle timeout of 15 min balances reload thrash against memory reclamation.

## Quantization notes

- 4-bit is the practical default for 100B-class MoE on 128–256 GB boxes.
- Q8 is near-lossless; Q4 is the speed/size default; below 3-bit only when the
  model would otherwise not fit, and expect degradation.
- Speculative decoding (MTP/DSpark) changes the speed math; measure it.

## Windows hosts

- Backends that work natively on Windows: Ollama, LM Studio, and
  llama.cpp / llama-swap (builds and prebuilt binaries both run on Windows).
  vLLM does not run natively — use it inside WSL2 with GPU passthrough.
- oMLX and MTPLX are macOS-only. Do not schedule them on a Windows host;
  `probe` will still list Windows-local backends and RAM/CPU normally.

## Known traps

- `llama.cpp` router mode has open race-condition issues around `--models-max`.
- oMLX may require per-model `trust_remote_code: true` for some checkpoints.
- LM Studio's packaged runtime is measurably slower on Strix Halo than an
  upstream Vulkan build.
- macOS launchd jobs can be blocked from the LAN by Local Network privacy;
  Docker Desktop containers are not. cuttle detects this signature (launchd
  context + LAN peer failing before ARP) and names the remedy: enable cuttle
  in System Settings → Privacy & Security → Local Network, then
  `cuttle down && cuttle up`. `cuttle netcheck` and `cuttle status` surface it.
