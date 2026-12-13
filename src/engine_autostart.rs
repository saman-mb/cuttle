//! Login autostart for non-supervised local engines (issue #37 follow-up).
//!
//! `cuttle engine autostart <host/backend>` installs the per-user login item
//! (macOS LaunchAgent plist / Linux systemd user unit) that brings an engine
//! back at login. Supervised backends are refused: `cuttle up` already starts
//! them (issue #38), so a login item would double-boot them.
//!
//! Rendering is pure string work so tests never touch the real login items.

use std::path::PathBuf;

use serde_yaml_ng::Value as YamlValue;

use crate::schema::Site;

/// Per-engine login commands used when cluster.yaml declares no `command` for
/// the backend. Documented defaults, kept here so `--remove` and doctor stay
/// consistent about what "the item this command manages" means.
pub fn fallback_command(backend: &str) -> Option<&'static str> {
    match backend {
        "omlx" => Some("open -a oMLX"),
        "lmstudio" => Some("open -a \"LM Studio\""),
        "llama_swap" => Some("llama-swap"),
        "mtplx" => Some("mtplx serve"),
        _ => None,
    }
}

/// Quote-aware split of a shell-style command into ProgramArguments/ExecStart
/// pieces. Honors `'single'` and `"double"` quotes; no shell expansion.
pub fn tokenize_command(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1}'..='\u{1}' => {}
            ' ' | '\t' => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            '\'' | '"' => {
                started = true;
                let quote = c;
                for nc in chars.by_ref() {
                    if nc == quote {
                        break;
                    }
                    cur.push(nc);
                }
            }
            other => {
                cur.push(other);
                started = true;
            }
        }
    }
    if started || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// LaunchAgent plist for one engine. Label is `com.cuttle.engine.<backend>`;
/// the command becomes ProgramArguments. RunAtLoad only — engine apps are not
/// KeepAlive daemons, and launchd must not restart them when they exit.
pub fn render_agent_plist(backend: &str, command: &str) -> String {
    let label = format!("com.cuttle.engine.{backend}");
    let args: String = tokenize_command(command)
        .iter()
        .map(|a| format!("        <string>{}</string>\n", xml_escape(a)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>RunAtLoad</key><true/>
</dict>
</plist>
"#,
        label = label,
        args = args
    )
}

/// systemd `--user` unit for one engine. WantedBy=default.target so it runs
/// in the user session like the LaunchAgent does on macOS.
pub fn render_user_unit(backend: &str, command: &str) -> String {
    // systemd splits ExecStart itself; tokens with spaces need double quotes.
    let exec: Vec<String> = tokenize_command(command)
        .into_iter()
        .map(|t| {
            if t.contains(char::is_whitespace) {
                format!("\"{t}\"")
            } else {
                t
            }
        })
        .collect();
    format!(
        r#"[Unit]
Description=cuttle-engine-{backend} login autostart

[Service]
Type=simple
ExecStart={exec}
Restart=no

[Install]
WantedBy=default.target
"#,
        backend = backend,
        exec = exec.join(" ")
    )
}

/// The path `cuttle engine autostart` manages for a backend, on this machine.
pub fn managed_path(backend: &str) -> PathBuf {
    let home = crate::proc::home_dir();
    if cfg!(target_os = "macos") {
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("com.cuttle.engine.{backend}.plist"))
    } else {
        home.join(".config")
            .join("systemd")
            .join("user")
            .join(format!("cuttle-engine-{backend}.service"))
    }
}

/// "host/backend" pairs declared in cluster.yaml, sorted, for error messages.
pub fn valid_pairs(site: &Site) -> Vec<String> {
    let mut out = Vec::new();
    let Some(hosts) = site.hosts_map() else {
        return out;
    };
    for (h_key, h_val) in hosts {
        let host = h_key.as_str().unwrap_or("?");
        let Some(backends) = h_val
            .as_mapping()
            .and_then(|m| m.get(YamlValue::from("backend")))
            .and_then(|v| v.as_mapping())
        else {
            continue;
        };
        for (b_key, _b_val) in backends {
            out.push(format!("{host}/{}", b_key.as_str().unwrap_or("?")));
        }
    }
    out.sort();
    out
}

/// Supervised backends are started by `cuttle up`, so a login item would be
/// redundant. Returns Some(message) when the pair is supervised.
pub fn supervised_refusal(site: &Site, host: &str, backend: &str) -> Option<String> {
    let supervised = site
        .host_backend(host, backend)
        .and_then(|m| m.get(YamlValue::from("kind")))
        .and_then(|v| v.as_str())
        == Some("supervised");
    supervised.then(|| {
        format!(
            "{host}/{backend} is supervised: `cuttle up` already starts it on every boot, \
             so no login item is needed (and one would double-start the engine)."
        )
    })
}

/// Resolve a `host/backend` or bare `backend` target against the site.
/// A bare name means the local host. Errors list the valid pairs.
pub fn parse_target(site: &Site, target: &str) -> Result<(String, String), String> {
    let pairs = valid_pairs(site);
    let err_unknown = || format!("error: '{target}' is not a declared host/backend pair.\n  valid pairs:\n    {}", pairs.join("\n    "));
    // When any host declares is_local, the flag is authoritative; when no host
    // does (older cluster.yaml), every host counts as local (lenient).
    let any_local = site
        .hosts_map()
        .map(|m| {
            m.iter().any(|(_, v)| {
                v.as_mapping()
                    .and_then(|mm| mm.get(YamlValue::from("is_local")))
                    .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    let (host, backend) = match target.split_once('/') {
        Some((h, b)) => (Some(h.to_string()), b.to_string()),
        None => (None, target.to_string()),
    };
    if pairs.is_empty() {
        return Err(format!("error: no hosts declared in cluster.yaml; cannot resolve '{target}'"));
    }
    let host = match host {
        Some(h) => {
            if site.host_backend(&h, &backend).is_none() {
                return Err(err_unknown());
            }
            h
        }
        None => {
            // Bare backend name: the local host that declares it.
            let local = site
                .hosts_map()
                .into_iter()
                .flatten()
                .find(|(h_key, h_val)| {
                    let b = h_key.as_str().unwrap_or("?");
                    site.host_backend(b, &backend).is_some() && host_is_local_entry(h_val, any_local)
                })
                .map(|(h_key, _)| h_key.as_str().unwrap_or("?").to_string());
            match local {
                Some(h) => h,
                None => return Err(err_unknown()),
            }
        }
    };
    // A login item only makes sense on this machine; remote hosts run their
    // own engines there (same notion doctor's autostart check uses).
    if let Some(h_val) = site
        .hosts_map()
        .and_then(|m| m.get(YamlValue::from(host.as_str())))
    {
        if !host_is_local_entry(h_val, any_local) {
            return Err(format!(
                "error: {host}/{backend} is not the local host; login autostart installs \
                 on this machine only. Run this on {host} itself, or manage {backend} there."
            ));
        }
    }
    Ok((host, backend))
}

fn host_is_local_entry(h_val: &YamlValue, any_local: bool) -> bool {
    // With any_local, the flag is authoritative; without it, lenient (true).
    match h_val
        .as_mapping()
        .and_then(|m| m.get(YamlValue::from("is_local")))
    {
        None => !any_local,
        Some(v) => v
            .as_bool()
            .or_else(|| v.as_str().map(|s| s == "true"))
            .unwrap_or(!any_local),
    }
}

/// The launch command for the pair: cluster.yaml's `command` when present,
/// otherwise the documented per-engine fallback.
pub fn resolve_command(site: &Site, host: &str, backend: &str) -> Result<String, String> {
    if let Some(cmd) = site
        .host_backend(host, backend)
        .and_then(|m| m.get(YamlValue::from("command")))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(cmd.to_string());
    }
    fallback_command(backend).map(str::to_string).ok_or_else(|| {
        format!(
            "error: no 'command' for {host}/{backend} in cluster.yaml and no known login \
             command for '{backend}'. Known engines: omlx, lmstudio, llama_swap, mtplx."
        )
    })
}

/// Write (idempotently) and load the login item for this backend.
pub fn install(backend: &str, command: &str) -> Result<PathBuf, String> {
    let path = managed_path(backend);
    let content = if cfg!(target_os = "macos") {
        render_agent_plist(backend, command)
    } else {
        render_user_unit(backend, command)
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("error creating {}: {e}", parent.display()))?;
    }
    std::fs::write(&path, content)
        .map_err(|e| format!("error writing {}: {e}", path.display()))?;

    if cfg!(target_os = "macos") {
        #[cfg(unix)]
        let uid = nix::unistd::getuid().as_raw();
        #[cfg(not(unix))]
        let _ = 0u32;
        #[cfg(unix)]
        {
            let pstr = path.to_string_lossy().into_owned();
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}"), &pstr])
                .output();
            let out = std::process::Command::new("launchctl")
                .args(["bootstrap", &format!("gui/{uid}")])
                .output()
                .map_err(|e| format!("launchctl bootstrap failed: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "launchctl bootstrap: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
    } else {
        let unit = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
        let out = std::process::Command::new("systemctl")
            .args(["--user", "enable", "--now", &unit])
            .output()
            .map_err(|e| format!("systemctl --user enable failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "systemctl --user enable: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    Ok(path)
}

pub fn remove(backend: &str) -> Result<bool, String> {
    let path = managed_path(backend);
    if !path.exists() {
        return Ok(false);
    }
    if cfg!(target_os = "macos") {
        #[cfg(unix)]
        {
            let uid = nix::unistd::getuid().as_raw();
            let pstr = path.to_string_lossy().into_owned();
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}"), &pstr])
                .output();
        }
    } else {
        let unit = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", &unit])
            .output();
    }
    std::fs::remove_file(&path)
        .map_err(|e| format!("error removing {}: {e}", path.display()))?;
    Ok(true)
}

pub fn run(target: &str, do_remove: bool, explicit: Option<&std::path::Path>) -> i32 {
    let Some(cpath) = explicit.map(PathBuf::from).or_else(crate::daemon::resolve_cluster_path)
    else {
        eprintln!(
            "error: no cluster.yaml here and none recorded — run from your cluster directory."
        );
        return 1;
    };
    let site = match crate::schema::load_site(&cpath) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let (host, backend) = match parse_target(&site, target) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    if let Some(msg) = supervised_refusal(&site, &host, &backend) {
        println!("{msg}");
        return 0;
    }
    let command = match resolve_command(&site, &host, &backend) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let path = managed_path(&backend);
    println!("{host}/{backend}");
    println!("  command: {command}");
    println!("  file:    {}", path.display());
    if do_remove {
        match remove(&backend) {
            Ok(true) => {
                println!("removed {}", path.display());
                0
            }
            Ok(false) => {
                println!("not installed: {}", path.display());
                0
            }
            Err(msg) => {
                eprintln!("{msg}");
                1
            }
        }
    } else {
        match install(&backend, &command) {
            Ok(p) => {
                println!("installed {}", p.display());
                0
            }
            Err(msg) => {
                eprintln!("{msg}");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site_with_local() -> Site {
        let raw: YamlValue = serde_yaml_ng::from_str(
            r#"
version: 2
gateway:
  port: 4000
  master_key: sk-test
hosts:
  studio:
    os: macos
    memory_gb: 64
    is_local: true
    backend:
      omlx:
        gateway_url: http://127.0.0.1:8000/v1
      supervised_thing:
        kind: supervised
        command: "llama-server --model {model_id} --port {port}"
        port: 8090
      remote_only:
        command: "/opt/bin/custom-engine"
  framework:
    os: linux
    memory_gb: 124
    backend:
      llama_swap:
        gateway_url: http://10.0.0.50:8080/v1
models:
  m:
    memory_gb: 1
    placements:
      - host: studio
        backend: omlx
        model_id: test
"#,
        )
        .unwrap();
        Site::from_value("test-cluster.yaml", raw).unwrap()
    }

    #[test]
    fn plist_has_label_and_program_arguments() {
        let p = render_agent_plist("omlx", "open -a oMLX");
        assert!(p.contains("<key>Label</key>"), "missing Label key");
        assert!(p.contains("com.cuttle.engine.omlx"), "missing label value");
        assert!(p.contains("<key>ProgramArguments</key>"), "missing args");
        assert!(p.contains("<string>open</string>"), "missing token: open");
        assert!(p.contains("<string>-a</string>"), "missing token: -a");
        assert!(p.contains("<string>oMLX</string>"), "missing token: oMLX");
        assert!(p.contains("<key>RunAtLoad</key><true/>"));
        assert!(!p.contains("<key>KeepAlive</key>"), "apps must not KeepAlive");
        // Idempotent: same inputs render the same file.
        assert_eq!(p, render_agent_plist("omlx", "open -a oMLX"));
    }

    #[test]
    fn plist_escapes_xml_specials() {
        let p = render_agent_plist("x", "echo a&b");
        assert!(p.contains("a&amp;b"), "ampersand must be escaped");
    }

    #[test]
    fn unit_has_exec_start_and_user_install_section() {
        let u = render_user_unit("mtplx", "mtplx serve");
        assert!(u.contains("ExecStart=mtplx serve"), "missing ExecStart");
        assert!(u.contains("[Install]"), "missing [Install]");
        assert!(
            u.contains("WantedBy=default.target"),
            "missing WantedBy=default.target"
        );
        assert!(u.contains("cuttle-engine-mtplx"), "missing unit identity");
    }

    #[test]
    fn unit_quotes_tokens_with_spaces() {
        let u = render_user_unit("x", "some-app --flag \"two words\"");
        assert!(
            u.contains("ExecStart=some-app --flag \"two words\""),
            "spaced token must be double-quoted for systemd: {u}"
        );
    }

    #[test]
    fn tokenize_handles_quotes() {
        assert_eq!(tokenize_command("open -a \"LM Studio\""), vec!["open", "-a", "LM Studio"]);
        assert_eq!(tokenize_command("llama-swap"), vec!["llama-swap"]);
        assert_eq!(tokenize_command("echo 'a b'  c"), vec!["echo", "a b", "c"]);
    }

    #[test]
    fn supervised_pair_is_refused_with_cuttle_up_message() {
        let site = site_with_local();
        let msg = supervised_refusal(&site, "studio", "supervised_thing");
        let msg = msg.expect("supervised backend must be refused");
        assert!(msg.contains("cuttle up"), "message must name cuttle up: {msg}");
        assert!(supervised_refusal(&site, "studio", "omlx").is_none());
        assert!(supervised_refusal(&site, "framework", "llama_swap").is_none());
    }

    #[test]
    fn bare_backend_target_resolves_to_local_host() {
        let site = site_with_local();
        let (host, backend) = parse_target(&site, "omlx").expect("bare local backend");
        assert_eq!(host, "studio");
        assert_eq!(backend, "omlx");
        let (host, backend) = parse_target(&site, "studio/omlx").unwrap();
        assert_eq!(host, "studio");
        assert_eq!(backend, "omlx");
    }

    #[test]
    fn unknown_pair_errors_and_lists_valid_pairs() {
        let site = site_with_local();
        let err = parse_target(&site, "studio/nope").expect_err("unknown backend");
        assert!(err.contains("studio/omlx"), "error must list valid pairs: {err}");
        assert!(err.contains("framework/llama_swap"), "error must list all pairs: {err}");
        let err = parse_target(&site, "nowhere/omlx").expect_err("unknown host");
        assert!(err.contains("studio/omlx"));
    }

    #[test]
    fn non_local_host_is_refused() {
        let site = site_with_local();
        let err = parse_target(&site, "framework/llama_swap").expect_err("remote host");
        assert!(err.contains("framework/llama_swap"), "{err}");
        assert!(err.to_ascii_lowercase().contains("local"), "{err}");
    }

    #[test]
    fn command_resolution_prefers_cluster_then_fallback() {
        let site = site_with_local();
        let cmd = resolve_command(&site, "studio", "remote_only").unwrap();
        assert_eq!(cmd, "/opt/bin/custom-engine");
        // omlx has no command in cluster.yaml -> documented fallback.
        let cmd = resolve_command(&site, "studio", "omlx").unwrap();
        assert!(!cmd.is_empty());
        assert!(cmd.to_ascii_lowercase().contains("omlx"));
        let err = resolve_command(&site, "studio", "mystery").expect_err("no command known");
        assert!(err.contains("mystery"));
    }

    #[test]
    fn fallback_commands_cover_known_engines() {
        assert!(fallback_command("omlx").is_some());
        assert!(fallback_command("lmstudio").is_some());
        assert!(fallback_command("llama_swap").is_some());
        assert!(fallback_command("mtplx").is_some());
        assert!(fallback_command("mystery").is_none());
    }

    #[test]
    fn managed_paths_use_the_documented_locations() {
        let p = managed_path("omlx");
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        #[cfg(target_os = "macos")]
        {
            assert_eq!(name, "com.cuttle.engine.omlx.plist");
            assert!(p.to_string_lossy().contains("LaunchAgents"));
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(name, "cuttle-engine-omlx.service");
            assert!(p.to_string_lossy().contains("systemd/user"));
        }
    }
}