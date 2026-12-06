# Cuttle launch post

Platform: LinkedIn (upload the video as the post attachment; do not paste a link where the video should be).

Video: [`docs/assets/tui-demo-v0.4-metrics.mp4`](assets/tui-demo-v0.4-metrics.mp4) — 43s, 1638×962, H.264, no audio.

Copy the post below as plain text.

```text
I have three inference engines, two machines, and one GPU budget. Every client still had to know which engine was awake.

So I built Cuttle.

WHAT
Cuttle is a local LLM orchestrator: one OpenAI-compatible address for every model server you already run — oMLX, llama.cpp / llama-swap, MTPLX, Ollama, LM Studio, vLLM, or any OpenAI-compatible URL.

Send model:"auto" and it routes by difficulty, places the request on a machine with room, and signs the response with x-served-model so there is never a silent substitute.

WHY
Local models are fragmented on purpose: MLX builds for Apple Silicon, GGUF for llama.cpp, safetensors for vLLM. No engine serves everything, so you end up running several. Each has its own port, model directory, memory budget, and load/unload rules — and none coordinate.

The gap was never another inference engine. It was the coordination layer: load a model when a request needs it, sweep it when it doesn't, and keep one URL that never changes.

HOW
One Rust binary and a native daemon (launchd / systemd). No Docker, no root. It adopts engines that are already running, supervises the ones without admin APIs, and adds routing, lifecycle, telemetry, and a full-screen TUI.

It also ships skills that teach coding agents to install, operate, and repair the cluster.

  cargo install cuttle-local-llm
  cuttle up --init

Repo: github.com/saman-mb/cuttle

DEMO
The 43-second clip below is cuttle top against my live cluster: two requests streaming in parallel, one dial aggregating every in-flight token/s, a 5-minute waveform, per-node vitals, and live traffic. Press [m] for the cockpit.

#LocalLLM #Rust #AIInfra #OpenSource
```
