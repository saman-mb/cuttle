# Cuttle launch post

Platform: LinkedIn (upload the video as the post attachment; do not paste a link where the video should be).

Video: [`docs/assets/tui-demo-v0.4-metrics.mp4`](assets/tui-demo-v0.4-metrics.mp4) — 43s, 1638×962, H.264, no audio.

Copy the post below as plain text.

```text
Got a couple of computers at home and a growing pile of local models? Actually putting them to work together — networking the machines, splitting the models, keeping track of what's loaded — sounds like a weekend of yak-shaving. Most home labs stop at the first port conflict.

I built Cuttle to make that the easy part.

What it does
Cuttle is a local LLM orchestrator. It turns the model servers you already run — Ollama, LM Studio, llama.cpp, vLLM, oMLX, MTPLX, or anything that speaks the OpenAI API — into one address your apps can point at.

Send model:"auto" in a request and it picks a model that fits the prompt, runs it on the machine with enough room, wakes it up if it's asleep, and tells you which model answered. No silent substitutions.

Why it exists
Local models are messy. Every engine has its own format, its own way of loading models, and its own idea of how much memory it can use. A model that runs on your Mac may not run on your Linux box, so you end up running several engines — each with its own port and none of them talking to each other.

Cuttle is the coordination layer: load a model when it's needed, free it when it's idle, and keep one address that never changes. The goal isn't another engine — it's the layer that makes the engines you already have feel like one machine. You shouldn't need a Kubernetes cluster in your closet to run a few models.

How it works
One Rust binary that runs as a normal background service — launchd on macOS, systemd on Linux. No Docker, no root. It works with engines that are already running, starts and stops the ones that can't manage themselves, and adds routing, model lifecycle, live metrics, and a full-screen TUI.

It also ships instructions that teach coding agents to install, run, and fix the cluster.

  cargo install cuttle-local-llm
  cuttle up --init

Repo: github.com/saman-mb/cuttle

Demo
The 43 seconds below are cuttle top on my own cluster: two requests running in parallel, one dial showing the total tokens per second across every live request, a five-minute graph, per-machine health, and live traffic. Press [m] for the full-screen cockpit.

#LocalLLM #Rust #AIInfra #OpenSource
```
