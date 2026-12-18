//! Harness-config re-sync shared by `cuttle apply` and `cuttle harness sync`.
/// Re-point detected harness configs to the current gateway (issue #69).
/// User model choices are never touched: the per-harness installers merge
/// only their managed keys/sections, and pi is called with set_default=false
/// so an existing default model survives. Byte-compare before/after decides
/// the honest one-liner.
pub(crate) fn harness_sync(site: &crate::schema::Site, dry_run: bool) -> i32 {
    use crate::harness;
    let mut code = 0;
    let home = crate::proc::home_dir();
    let sentinels: Vec<(&str, std::path::PathBuf)> = vec![
        ("pi", home.join(".pi/agent/cuttle-router.json")),
        (
            "opencode",
            harness::opencode::config_path(),
        ),
        ("claude", home.join(".claude/settings.json")),
        ("codex", home.join(".codex/config.toml")),
    ];
    for (name, path) in &sentinels {
        let present = match *name {
            "pi" => home.join(".pi/agent").exists(),
            "opencode" => harness::opencode::detected(),
            "claude" => harness::claude::detected(),
            _ => harness::codex::detected(),
        };
        if !present {
            println!("{name:<9} not detected, skipped");
            continue;
        }
        let before = std::fs::read(path).ok();
        let res = match *name {
            "pi" => harness::pi::sync_pi(site, &home.join(".pi/agent"), dry_run).map(|r| (r.actions, r.backups.iter().map(std::path::PathBuf::from).collect())),
            "opencode" => harness::opencode::install(site, None, dry_run).map(|r| (r.actions, r.backups)),
            "claude" => harness::claude::install(site, None, dry_run).map(|r| (r.actions, r.backups)),
            _ => harness::codex::install(site, None, dry_run).map(|r| (r.actions, r.backups)),
        };
        match res {
            Ok((actions, _backups)) => {
                let after = std::fs::read(path).ok();
                let drifted = if *name=="pi" && actions.iter().any(|a| a.starts_with("write ") && (a.ends_with("cuttle-swarm.ts") || a.ends_with(".md"))) {
                    true
                } else if dry_run {
                    actions.iter().any(|a| a.starts_with("wrote") || a.starts_with("replace"))
                } else {
                    before != after
                };
                if drifted {
                    println!("{name:<9} re-synced ({} action(s))", actions.len());
                    for a in actions.iter().filter(|a| !a.starts_with("backup")) {
                        println!("          {a}");
                    }
                } else {
                    println!("{name:<9} in sync");
                }
            }
            Err(e) => {
                eprintln!("{name:<9} error: {e}");
                code = 1;
            }
        }
    }
    code
}
