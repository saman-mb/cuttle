# Cuttle launch post

Platform: LinkedIn (upload the video as the post attachment; do not paste a link where the video should be).

Video: [`docs/assets/tui-demo-v0.4-metrics.mp4`](assets/tui-demo-v0.4-metrics.mp4) — 43s, 1638×962, H.264, no audio.

Copy the post below as plain text.

```text
Do you have a few computers at home and a pile of local models you'd like to actually use? Networking the machines, spreading the models across them, and keeping track of what's loaded can feel like a project in itself. Most home labs never get past setup.

I built Cuttle so that part stops being the hard part.

What it does
Cuttle is a local LLM orchestrator. It turns the model servers you already run — Ollama, LM Studio, llama.cpp, vLLM, oMLX, MTPLX, or anything that speaks the same API as OpenAI — into one address your apps can point at.

Ask for "auto" and it picks a model that fits the prompt, runs it on the machine with enough room, wakes it up if it's asleep, and tells you which model answered. No silent substitutions.

Why it exists
Local models are messy. Every engine has its own format, its own way of loading models, and its own idea of how much memory it can use. A model that runs on your Mac may not run on your Linux box, so you end up running several engines — each with its own port and none of them talking to each other.

Cuttle is the coordination layer: it loads a model when it's needed, frees it when it's idle, and keeps one address that never changes. The goal isn't another engine — it's the layer that makes the engines you already have feel like one machine. You shouldn't need a Kubernetes cluster in your closet to run a few models.

How it works
One Rust binary that runs as a normal background service on macOS or Linux. No Docker, no root. It works with engines that are already running, starts and stops the ones that can't manage themselves, and adds routing, model lifecycle, live metrics, and a full-screen TUI.

It also ships instructions that teach coding agents to install, run, and fix the cluster. Setup is a single install and one command; after that, everything is managed from the terminal or the TUI.

Repo: github.com/saman-mb/cuttle

Demo
The 43 seconds below are cuttle top on my own cluster: two requests running in parallel, one dial showing the total tokens per second across every live request, a five-minute graph, per-machine health, and live traffic. Press m for the full-screen cockpit.

#LocalLLM #Rust #AIInfra #OpenSource
```
