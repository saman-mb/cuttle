/**
 * llmcluster router — generic auto-router for Pi.
 *
 * All site-specific policy lives in ~/.pi/agent/llmcluster-router.json,
 * rendered from site.yaml by `llmcluster harness install pi`.
 *
 * Flow: classify with the configured decision model -> pick the first
 * candidate whose preflight passes -> dispatch. Preflight calls the
 * llmcluster controller (`/ensure`) with the tier's wait budget.
 */
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

import type {
  ExtensionAPI,
  ExtensionContext,
  ModelRoute,
  ModelRouteRequest,
} from "@earendil-works/pi-coding-agent";
import type { Api, Message, Model } from "@earendil-works/pi-ai";

interface ChainEntry {
  provider: string;
  id: string;
}

interface RouterConfig {
  controller_url: string;
  fail_open: boolean;
  tier_order: string[];
  tiers: Record<string, ChainEntry[]>;
  preflight: Record<string, "ensure" | "check" | "skip">;
  wait_ms: Record<string, number>;
  classifier?: { provider: string; id: string };
  default_tier: string;
  downgrade_confidence: number;
  context_window: number;
  overflow_tier: string;
  criteria?: Record<string, string>;
}

interface RouterState {
  tier: string;
  index: number;
  context: string;
}

const CONFIG_PATH = join(homedir(), ".pi/agent/llmcluster-router.json");
const CONFIG = JSON.parse(readFileSync(CONFIG_PATH, "utf8")) as RouterConfig;

const DEFAULT_CRITERIA: Record<string, string> = {
  trivial:
    "A fast local model answers fully: simple factual questions, status checks, single commands, mechanical follow-ups.",
  normal:
    "The default local coding tier handles it: routine code edits, running tests, installs, configuration, standard multi-step tasks, ordinary debugging.",
  heavy:
    "A frontier cloud model is justified: multi-file implementation, substantial debugging, design within an existing system, research synthesis.",
  extreme:
    "Only the hardest problems: novel architecture, ambiguous high-stakes judgment, very deep cross-repo debugging, long-horizon planning. Use rarely.",
};

function criteria(): Record<string, string> {
  if (CONFIG.criteria && Object.keys(CONFIG.criteria).length > 0) return CONFIG.criteria;
  const out: Record<string, string> = {};
  for (const tier of CONFIG.tier_order) {
    out[tier] =
      DEFAULT_CRITERIA[tier] ??
      "Pick the smallest tier that can handle this request fully.";
  }
  return out;
}

function userTexts(messages: readonly Message[]): string[] {
  const texts: string[] = [];
  for (const m of messages) {
    if (m.role !== "user") continue;
    const c = m.content as string | { type: string; text?: string }[];
    const t =
      typeof c === "string"
        ? c
        : c
            .filter((b) => b.type === "text")
            .map((b) => b.text ?? "")
            .join("\n");
    if (t.trim().length > 0) texts.push(t);
  }
  return texts;
}

function hasImages(messages: readonly Message[]): boolean {
  return messages.some((m) => {
    const c = m.content;
    return (
      Array.isArray(c) &&
      c.some((b) => b && (b as { type?: string }).type === "image")
    );
  });
}

function approxTokens(messages: readonly Message[]): number {
  return JSON.stringify(messages).length / 4;
}

async function preflight(entry: ChainEntry, tier: string): Promise<boolean> {
  const mode = CONFIG.preflight?.[tier] ?? "skip";
  if (mode === "skip") return true;
  const wait = Number(CONFIG.wait_ms?.[tier] ?? 6000);
  const params = new URLSearchParams({
    model: entry.id,
    wait_ms: String(wait),
  });
  if (mode === "check") params.set("mode", "check");
  const url = `${CONFIG.controller_url.replace(/\/$/, "")}/ensure?${params}`;
  const f = (globalThis as unknown as { fetch?: (u: string, i?: unknown) => Promise<{ ok: boolean }> })
    .fetch;
  if (!f) return true;
  try {
    const timeout = (AbortSignal as unknown as { timeout?: (ms: number) => unknown })
      .timeout;
    const init: Record<string, unknown> = { method: "POST" };
    if (timeout) init.signal = timeout(wait + 2000);
    const res = await f(url, init);
    return res.ok;
  } catch {
    return CONFIG.fail_open !== false;
  }
}

async function pickModel(
  ctx: ExtensionContext,
  startTier: string,
  startIndex: number,
): Promise<{ model: Model<Api>; tier: string; index: number }> {
  const order = CONFIG.tier_order;
  const start = Math.max(0, order.indexOf(startTier));
  for (let t = start; t < order.length; t++) {
    const tier = order[t];
    const chain = CONFIG.tiers[tier] ?? [];
    for (let i = t === start ? startIndex : 0; i < chain.length; i++) {
      const entry = chain[i];
      const model = ctx.modelRegistry.find(entry.provider, entry.id);
      if (!model) continue;
      if (await preflight(entry, tier)) return { model, tier, index: i };
    }
  }
  throw new Error(`llmcluster/auto: no model available from tier '${startTier}' up`);
}

async function routeTo(
  request: ModelRouteRequest<RouterState>,
  ctx: ExtensionContext,
  tier: string,
  index: number,
  context: string,
): Promise<ModelRoute<RouterState>> {
  const picked = await pickModel(ctx, tier, index);
  return {
    model: picked.model,
    thinkingLevel: request.thinkingLevel,
    state: { tier: picked.tier, index: picked.index, context },
  };
}

async function classifyTier(
  request: ModelRouteRequest<RouterState>,
  ctx: ExtensionContext,
  state: RouterState,
): Promise<{ tier: string; probabilities: Record<string, number> } | null> {
  const classifier = CONFIG.classifier;
  if (!classifier) return null;
  const kev = ctx.modelRegistry.findOfType(
    "classifier",
    classifier.provider,
    classifier.id,
  );
  if (!kev) {
    console.error("[llmcluster] no classifier:", classifier.provider, classifier.id);
    return null;
  }

  const current = userTexts(request.messages).at(-1) ?? "";
  const prompt = `Recent task context: ${state.context.slice(0, 1400)}\n\nUser request: ${current.slice(0, 1600)}`;
  try {
    const result = await ctx.modelRegistry.classify(
      kev,
      {
        state: prompt,
        questions: {
          tier: {
            type: "choice",
            instructions:
              "You are routing a coding-assistant request to a model tier. Pick the smallest tier that can handle it fully.",
            criteria: criteria(),
          },
        },
      },
      { signal: request.signal },
    );
    const answer = result.stopReason === "stop" ? result.answers.tier : undefined;
    if (answer?.type !== "choice" || !CONFIG.tier_order.includes(answer.choice)) {
      return null;
    }
    return {
      tier: answer.choice,
      probabilities: answer.probabilities ?? {},
    };
  } catch (err) {
    console.error(
      "[llmcluster] classify failed:",
      err instanceof Error ? err.message : String(err),
    );
    return null;
  }
}

export default (pi: ExtensionAPI): void => {
  pi.registerVirtualModel<RouterState>({
    provider: "llmcluster",
    id: "auto",
    name: "Auto (llmcluster)",
    thinkingLevels: ["low", "medium", "high"],
    contextWindow: CONFIG.context_window,
    input: ["text", "image"],

    async route(request, ctx): Promise<ModelRoute<RouterState>> {
      // Tool follow-ups stay on the previous dispatch (prompt cache).
      if (request.reason === "continuation" && request.previous) {
        return {
          model: request.previous.model,
          thinkingLevel: request.previous.thinkingLevel,
          state: request.state,
        };
      }

      const state = request.state ?? {
        tier: CONFIG.default_tier,
        index: 0,
        context: "",
      };

      if (request.reason === "retry") {
        const overflow = /context|window|overflow|too long/i.test(
          request.failed?.message.errorMessage ?? "",
        );
        const current = (userTexts(request.messages).at(-1) ?? state.context).slice(
          0,
          1400,
        );
        return overflow
          ? routeTo(request, ctx, CONFIG.overflow_tier, 0, current)
          : routeTo(request, ctx, state.tier, state.index + 1, current);
      }

      const currentText = userTexts(request.messages).at(-1) ?? "";
      const snippet = currentText.slice(0, 1400);

      if (hasImages(request.messages)) {
        return routeTo(
          request,
          ctx,
          state.tier === "trivial" ? "normal" : state.tier,
          0,
          snippet,
        );
      }
      if (approxTokens(request.messages) > CONFIG.context_window * 0.85) {
        return routeTo(request, ctx, CONFIG.overflow_tier, 0, snippet);
      }

      const verdict = await classifyTier(request, ctx, state);
      let tier = verdict?.tier ?? state.tier;

      const curIdx = CONFIG.tier_order.indexOf(state.tier);
      const newIdx = CONFIG.tier_order.indexOf(tier);
      if (curIdx > newIdx && verdict) {
        const p = verdict.probabilities[tier] ?? 0;
        if (p < CONFIG.downgrade_confidence) tier = state.tier;
      }

      const index = tier === state.tier ? state.index : 0;
      return routeTo(request, ctx, tier, index, snippet);
    },
  });
};
