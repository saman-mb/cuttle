use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDef {
    pub name: &'static str,
    pub description: &'static str,
}

pub const COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "load",
        description: "ensure the selected model is loaded (preflight)",
    },
    CommandDef {
        name: "unload",
        description: "unload the selected model (busy-guarded)",
    },
    CommandDef {
        name: "force-unload",
        description: "force unload selected model (bypasses live-connection guard) [U]",
    },
    CommandDef {
        name: "sweep",
        description: "run the idle sweep now",
    },
    CommandDef {
        name: "unload-all",
        description: "unload every evictable model (confirms)",
    },
    CommandDef {
        name: "probe",
        description: "re-probe backends & refresh health now",
    },
    CommandDef {
        name: "reload",
        description: "reload cluster.yaml into the controller",
    },
    CommandDef {
        name: "inspector",
        description: "switch drawer to model inspector [1]",
    },
    CommandDef {
        name: "decisions",
        description: "switch drawer to live routing decisions [2]",
    },
    CommandDef {
        name: "events",
        description: "switch drawer to transition event log [3]",
    },
    CommandDef {
        name: "live",
        description: "switch drawer to live traffic & recent requests [4]",
    },
    CommandDef {
        name: "nodes",
        description: "switch drawer to node & cluster vitals [5]",
    },
    CommandDef {
        name: "bench",
        description: "run a streaming tok/s & TTFT probe on selected model [b]",
    },
    CommandDef {
        name: "route",
        description: "dry-run auto-routing prompt test [t]",
    },
    CommandDef {
        name: "discover",
        description: "discover untracked engine models & author cluster.yaml [D]",
    },
    CommandDef {
        name: "author",
        description: "edit cluster.yaml tiers & policies [a]",
    },
    CommandDef {
        name: "browse",
        description: "search Hugging Face models with llmfit auto-pick [f]",
    },
    CommandDef {
        name: "get",
        description: "browse & install model from Hugging Face [H]",
    },
    CommandDef {
        name: "metrics",
        description: "toggle fullscreen live metrics cockpit [m]",
    },
    CommandDef {
        name: "dashboard",
        description: "open the cuttle web dashboard in your browser",
    },
    CommandDef {
        name: "gateway",
        description: "open gateway OpenAPI /docs in your browser",
    },
    CommandDef {
        name: "mode-speed",
        description: "Switch local workers to speed mode",
    },
    CommandDef {
        name: "mode-intelligence",
        description: "Switch local workers to intelligence mode",
    },
    CommandDef {
        name: "local-toggle",
        description: "toggle local-only mode (disable/enable cloud) [O]",
    },
    CommandDef {
        name: "local-on",
        description: "enable local-only mode (disable cloud models)",
    },
    CommandDef {
        name: "local-off",
        description: "disable local-only mode (enable cloud models)",
    },
    CommandDef {
        name: "help",
        description: "show keyboard & mouse shortcuts",
    },
    CommandDef {
        name: "quit",
        description: "leave the TUI",
    },
];

pub fn fuzzy(query: &str) -> Vec<&'static CommandDef> {
    let q = query.trim();
    if q.is_empty() {
        return COMMANDS.iter().collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pat = Pattern::parse(q, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize, &'static CommandDef)> = COMMANDS
        .iter()
        .enumerate()
        .filter_map(|(idx, cmd)| {
            let hay = Utf32Str::new(cmd.name, &mut buf);
            let score = pat.score(hay, &mut matcher)?;
            Some((score, idx, cmd))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, cmd)| cmd).collect()
}
