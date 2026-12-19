use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sysinfo::System;
use tokio::io::AsyncWriteExt;

static SYS_CACHE: OnceLock<Mutex<System>> = OnceLock::new();

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NodeVitals {
    pub host: String,
    pub os: String,
    pub chip: Option<String>,
    pub online: bool,
    pub source: String,
    pub cpu_pct: Option<f64>,
    pub cpu_cores: Option<u32>,
    pub load_1m: Option<f64>,
    pub mem_used_gb: Option<f64>,
    pub mem_total_gb: Option<f64>,
    pub swap_used_gb: Option<f64>,
    pub swap_total_gb: Option<f64>,
    pub mem_pressure: Option<String>,
    pub gpu_name: Option<String>,
    pub gpu_util_pct: Option<f64>,
    pub gpu_mem_used_gb: Option<f64>,
    pub gpu_mem_total_gb: Option<f64>,
    pub gpu_temp_c: Option<f64>,
    pub gpu_power_w: Option<f64>,
    pub uptime_s: Option<u64>,
    pub ts: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClusterVitals {
    pub nodes_total: usize,
    pub nodes_online: usize,
    pub mem_used_gb: f64,
    pub mem_total_gb: f64,
    pub gpu_mem_used_gb: f64,
    pub gpu_mem_total_gb: f64,
    pub avg_cpu_pct: Option<f64>,
    pub avg_gpu_pct: Option<f64>,
    pub max_gpu_pct: Option<f64>,
    pub total_gpu_power_w: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MacGpuSample {
    pub model: Option<String>,
    pub util_pct: Option<f64>,
    pub mem_used_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinuxGpuSample {
    pub name: Option<String>,
    pub util_pct: Option<f64>,
    pub mem_used_bytes: Option<u64>,
    pub mem_total_bytes: Option<u64>,
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
}

// ---------------------------------------------------------------------------
// Memory pressure & admission (issue #135)
//
// Every memory-pressure spelling is normalized onto one canonical form; an
// explicitly unknown level never counts as healthy, and a host whose measured
// OS memory is unknown never green-lights a new load.
// ---------------------------------------------------------------------------

pub const MEM_PRESSURE_OK: &str = "ok";
pub const MEM_PRESSURE_WARN: &str = "warn";
pub const MEM_PRESSURE_CRITICAL: &str = "critical";
pub const MEM_PRESSURE_UNKNOWN: &str = "unknown";

/// Normalize every memory-pressure spelling onto one canonical form:
/// `ok` / `warn` / `critical` / `unknown`. Covers macOS
/// `kern.memorystatus_vm_pressure_level` values (1=normal, 2=warn,
/// 4=critical), common words in any casing, and free-form remote probe
/// strings. Absent or unrecognized input is `unknown` — never silently `ok`.
pub fn normalize_mem_pressure(raw: Option<&str>) -> &'static str {
    let s = match raw {
        None => return MEM_PRESSURE_UNKNOWN,
        Some(s) => s.trim().to_ascii_lowercase(),
    };
    match s.as_str() {
        "ok" | "normal" | "low" | "green" | "none" | "0" | "1" => MEM_PRESSURE_OK,
        "warn" | "warning" | "medium" | "moderate" | "elevated" | "yellow" | "2"
        | "advisory" => MEM_PRESSURE_WARN,
        "critical" | "urgent" | "high" | "red" | "3" | "4" | "full" => MEM_PRESSURE_CRITICAL,
        _ => MEM_PRESSURE_UNKNOWN,
    }
}

/// Canonical "is this host under memory pressure" check (issue #135).
/// Absent data stays neutral; `ok` is the only non-stressed level. A
/// measured-but-unrecognized level normalizes to `unknown` and counts as
/// stressed, so an explicit unknown never admits a load.
pub fn mem_pressure_stressed(raw: Option<&str>) -> bool {
    match raw {
        None => false,
        Some(s) => normalize_mem_pressure(Some(s)) != MEM_PRESSURE_OK,
    }
}

/// Fail-closed admission gate (issue #135). Returns `Some(reason)` when a
/// host must be excluded from a NEW load because its measured OS memory is
/// unknown — an unmeasured remote, config-only vitals, or a zero/absent
/// total. Known usage (including 0) against a positive total is measured.
pub fn unknown_memory_admission_block(host: &str, nv: &NodeVitals) -> Option<String> {
    let measured = nv.mem_used_gb.is_some() && nv.mem_total_gb.is_some_and(|t| t > 0.0);
    if measured {
        None
    } else {
        Some(format!(
            "host '{host}' has no measured OS memory (unknown or stale vitals); admission fails closed"
        ))
    }
}

/// Issue #135: a cached vitals generation is only trusted when it covers
/// exactly the current host set. A host added or removed since the cache
/// was built makes it stale — the caller must recompute.
pub fn vitals_cache_covers(
    cached: &HashMap<String, NodeVitals>,
    hosts: &HashMap<String, Value>,
) -> bool {
    let same_host_set = |keys: &mut Vec<&str>| keys.sort_unstable();
    let mut a: Vec<&str> = cached.keys().map(String::as_str).collect();
    let mut b: Vec<&str> = hosts.keys().map(String::as_str).collect();
    same_host_set(&mut a);
    same_host_set(&mut b);
    a == b
}

/// Order-independent fingerprint of a config generation. Used to detect
/// config changes that must invalidate cached vitals (issue #135). Object
/// keys are hashed in sorted order, so key reordering alone does not change
/// the fingerprint; array order is significant.
pub fn vitals_config_fingerprint(config: &Value) -> String {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hash_json_value(config, &mut hasher);
    format!("{:016x}", hasher.finish())
}

fn hash_json_value(v: &Value, h: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => (1u8, b).hash(h),
        Value::Number(n) => (2u8, n.to_string()).hash(h),
        Value::String(s) => (3u8, s).hash(h),
        Value::Array(items) => {
            (4u8, items.len()).hash(h);
            for it in items {
                hash_json_value(it, h);
            }
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            (5u8, keys.len()).hash(h);
            for k in keys {
                k.hash(h);
                if let Some(v) = map.get(k) {
                    hash_json_value(v, h);
                }
            }
        }
    }
}

pub fn parse_macos_ioaccelerator(text: &str) -> MacGpuSample {
    let mut out = MacGpuSample::default();
    if let Ok(re) = Regex::new(r#""model"\s*=\s*"([^"]+)""#) {
        if let Some(cap) = re.captures(text) {
            out.model = Some(cap[1].trim().to_string());
        }
    }
    for key in ["Device Utilization %", "Renderer Utilization %"] {
        let pat = format!(r#""{}"\s*=\s*(\d+)"#, regex::escape(key));
        if let Ok(re) = Regex::new(&pat) {
            if let Some(cap) = re.captures(text) {
                if let Ok(v) = cap[1].parse::<f64>() {
                    out.util_pct = Some(v);
                    break;
                }
            }
        }
    }
    for key in ["In use system memory", "Alloc system memory"] {
        let pat = format!(r#""{}"\s*=\s*(\d+)"#, regex::escape(key));
        if let Ok(re) = Regex::new(&pat) {
            if let Some(cap) = re.captures(text) {
                if let Ok(v) = cap[1].parse::<u64>() {
                    out.mem_used_bytes = Some(v);
                    break;
                }
            }
        }
    }
    out
}

pub fn parse_nvidia_smi(text: &str) -> Option<LinuxGpuSample> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let parts: Vec<&str> = line.split(',').map(str::trim).collect();
    if parts.len() < 4 {
        return None;
    }
    let parse_opt = |s: &str| s.parse::<f64>().ok();
    Some(LinuxGpuSample {
        name: Some(parts[0].to_string()).filter(|s| !s.is_empty()),
        util_pct: parse_opt(parts[1]),
        mem_used_bytes: parse_opt(parts[2]).map(|mib| (mib * 1024.0 * 1024.0) as u64),
        mem_total_bytes: parse_opt(parts[3]).map(|mib| (mib * 1024.0 * 1024.0) as u64),
        temp_c: parts.get(4).and_then(|s| parse_opt(s)),
        power_w: parts.get(5).and_then(|s| parse_opt(s)),
    })
}

pub fn parse_remote_kv_vitals(host: &str, text: &str) -> NodeVitals {
    let mut kv: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            let val = v.trim();
            if !val.is_empty() {
                kv.insert(k.trim().to_string(), val.to_string());
            }
        }
    }
    let get_f = |k: &str| kv.get(k).and_then(|s| s.parse::<f64>().ok());
    let get_u = |k: &str| kv.get(k).and_then(|s| s.parse::<u64>().ok());

    let mem_total_gb = get_u("MEM_TOTAL_KB").map(kb_to_gb);
    let mem_avail_gb = get_u("MEM_AVAIL_KB").map(kb_to_gb);
    let mem_used_gb = match (mem_total_gb, mem_avail_gb) {
        (Some(tot), Some(avail)) => Some(round1((tot - avail).max(0.0))),
        _ => None,
    };
    let swap_total_gb = get_u("SWAP_TOTAL_KB").map(kb_to_gb);
    let swap_free_gb = get_u("SWAP_FREE_KB").map(kb_to_gb);
    let swap_used_gb = match (swap_total_gb, swap_free_gb) {
        (Some(tot), Some(free)) => Some(round1((tot - free).max(0.0))),
        _ => None,
    };

    let vram_used = get_u("VRAM_USED");
    let vram_total = get_u("VRAM_TOTAL");
    let gtt_used = get_u("GTT_USED");
    let gtt_total = get_u("GTT_TOTAL");
    let (gpu_mem_used_gb, gpu_mem_total_gb) = match (vram_used, vram_total, gtt_used, gtt_total) {
        (Some(vu), Some(vt), Some(gu), Some(gt)) if vt > 0 && gt > vt.saturating_mul(4) => {
            (Some(bytes_to_gb(vu + gu)), Some(bytes_to_gb(vt + gt)))
        }
        (Some(vu), Some(vt), _, _) if vt > 0 => (Some(bytes_to_gb(vu)), Some(bytes_to_gb(vt))),
        _ => match (get_f("NV_MEM_USED_MIB"), get_f("NV_MEM_TOTAL_MIB")) {
            (Some(u), Some(t)) if t > 0.0 => (Some(round1(u / 1024.0)), Some(round1(t / 1024.0))),
            _ => (None, None),
        },
    };

    let pressure = match kv.get("PRESSURE") {
        // Issue #135: remote pressure strings normalize onto one canonical
        // form; anything unrecognized becomes an explicit unknown.
        Some(raw) => Some(normalize_mem_pressure(Some(raw.as_str())).to_string()),
        None => mem_used_gb.zip(mem_total_gb.filter(|&x| x > 0.0)).map(|(u, t)| {
            let pct = u / t;
            let level = if pct >= 0.92 {
                MEM_PRESSURE_CRITICAL
            } else if pct >= 0.80 {
                MEM_PRESSURE_WARN
            } else {
                MEM_PRESSURE_OK
            };
            level.to_string()
        }),
    };

    NodeVitals {
        host: host.to_string(),
        os: kv
            .get("OS")
            .cloned()
            .unwrap_or_else(|| "linux".to_string()),
        chip: kv.get("CHIP").cloned(),
        online: !kv.is_empty(),
        source: "ssh".to_string(),
        cpu_pct: get_f("CPU_PCT").map(round1),
        cpu_cores: get_u("CPU_CORES").map(|n| n as u32),
        load_1m: get_f("LOAD_1M").map(round2),
        mem_used_gb,
        mem_total_gb,
        swap_used_gb,
        swap_total_gb,
        mem_pressure: pressure,
        gpu_name: kv.get("GPU_NAME").cloned(),
        gpu_util_pct: get_f("GPU_PCT").map(round1),
        gpu_mem_used_gb,
        gpu_mem_total_gb,
        gpu_temp_c: get_f("TEMP_MC")
            .map(|mc| round1(mc / 1000.0))
            .or_else(|| get_f("NV_TEMP_C").map(round1)),
        gpu_power_w: get_f("PWR_UW")
            .map(|uw| round1(uw / 1_000_000.0))
            .or_else(|| get_f("NV_PWR_W").map(round1)),
        uptime_s: get_u("UPTIME_S"),
        ts: now_ts(),
    }
}

pub fn aggregate_cluster_vitals(nodes: &[NodeVitals]) -> ClusterVitals {
    let nodes_total = nodes.len();
    let online_nodes: Vec<&NodeVitals> = nodes.iter().filter(|n| n.online).collect();
    let nodes_online = online_nodes.len();

    let mut mem_used = 0.0_f64;
    let mut mem_total = 0.0_f64;
    let mut gpu_used = 0.0_f64;
    let mut gpu_total = 0.0_f64;
    let mut cpu_sum = 0.0_f64;
    let mut cpu_cnt = 0_usize;
    let mut gpu_sum = 0.0_f64;
    let mut gpu_cnt = 0_usize;
    let mut max_gpu: Option<f64> = None;
    let mut pwr_sum = 0.0_f64;
    let mut pwr_cnt = 0_usize;

    for n in &online_nodes {
        mem_used += n.mem_used_gb.unwrap_or(0.0);
        mem_total += n.mem_total_gb.unwrap_or(0.0);
        gpu_used += n.gpu_mem_used_gb.unwrap_or(0.0);
        gpu_total += n.gpu_mem_total_gb.unwrap_or(0.0);
        if let Some(c) = n.cpu_pct {
            cpu_sum += c;
            cpu_cnt += 1;
        }
        if let Some(g) = n.gpu_util_pct {
            gpu_sum += g;
            gpu_cnt += 1;
            max_gpu = Some(max_gpu.map_or(g, |m| m.max(g)));
        }
        if let Some(w) = n.gpu_power_w {
            pwr_sum += w;
            pwr_cnt += 1;
        }
    }

    if nodes_online == 0 {
        mem_total = nodes.iter().filter_map(|n| n.mem_total_gb).sum();
    }

    ClusterVitals {
        nodes_total,
        nodes_online,
        mem_used_gb: round1(mem_used),
        mem_total_gb: round1(mem_total),
        gpu_mem_used_gb: round1(gpu_used),
        gpu_mem_total_gb: round1(gpu_total),
        avg_cpu_pct: (cpu_cnt > 0).then(|| round1(cpu_sum / cpu_cnt as f64)),
        avg_gpu_pct: (gpu_cnt > 0).then(|| round1(gpu_sum / gpu_cnt as f64)),
        max_gpu_pct: max_gpu.map(round1),
        total_gpu_power_w: (pwr_cnt > 0).then(|| round1(pwr_sum)),
    }
}

pub fn collect_local_vitals(host: &str, cfg_chip: Option<&str>, cfg_mem_gb: Option<f64>) -> NodeVitals {
    let mutex = SYS_CACHE.get_or_init(|| {
        let mut s = System::new();
        s.refresh_memory();
        s.refresh_cpu_usage();
        Mutex::new(s)
    });

    let (cpu_pct, cpu_cores, mem_used_gb, mem_total_gb, swap_used_gb, swap_total_gb) = {
        let mut sys = mutex.lock().unwrap();
        sys.refresh_memory();
        sys.refresh_cpu_usage();
        let cpu_pct = Some(round1(sys.global_cpu_usage() as f64));
        let cores = sys.cpus().len();
        let cpu_cores = (cores > 0).then_some(cores as u32);
        let mt = sys.total_memory();
        let mu = sys.used_memory();
        let st = sys.total_swap();
        let su = sys.used_swap();
        (
            cpu_pct,
            cpu_cores,
            (mt > 0).then(|| bytes_to_gb(mu)),
            (mt > 0).then(|| bytes_to_gb(mt)).or(cfg_mem_gb),
            (st > 0).then(|| bytes_to_gb(su)),
            (st > 0).then(|| bytes_to_gb(st)),
        )
    };

    let load_1m = Some(round2(System::load_average().one));
    let uptime_s = Some(System::uptime());

    let mut vitals = NodeVitals {
        host: host.to_string(),
        os: std::env::consts::OS.to_string(),
        chip: cfg_chip.map(ToString::to_string),
        online: true,
        source: "local".to_string(),
        cpu_pct,
        cpu_cores,
        load_1m,
        mem_used_gb,
        mem_total_gb,
        swap_used_gb,
        swap_total_gb,
        mem_pressure: None,
        gpu_name: cfg_chip.map(ToString::to_string),
        gpu_util_pct: None,
        gpu_mem_used_gb: None,
        gpu_mem_total_gb: None,
        gpu_temp_c: None,
        gpu_power_w: None,
        uptime_s,
        ts: now_ts(),
    };

    #[cfg(target_os = "macos")]
    {
        let ioreg_bin = if std::path::Path::new("/usr/sbin/ioreg").exists() {
            "/usr/sbin/ioreg"
        } else {
            "ioreg"
        };
        if let Ok(out) = std::process::Command::new(ioreg_bin)
            .args(["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"])
            .output()
        {
            if out.status.success() {
                let sample = parse_macos_ioaccelerator(&String::from_utf8_lossy(&out.stdout));
                if let Some(m) = sample.model {
                    vitals.chip.get_or_insert_with(|| m.clone());
                    vitals.gpu_name = Some(m);
                }
                vitals.gpu_util_pct = sample.util_pct;
                vitals.gpu_mem_used_gb = sample.mem_used_bytes.map(bytes_to_gb);
                vitals.gpu_mem_total_gb = vitals.mem_total_gb;
            }
        }
        let sysctl_bin = if std::path::Path::new("/usr/sbin/sysctl").exists() {
            "/usr/sbin/sysctl"
        } else {
            "sysctl"
        };
        if let Ok(out) = std::process::Command::new(sysctl_bin)
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
        {
            if out.status.success() {
                let level = String::from_utf8_lossy(&out.stdout).trim().to_string();
                // Issue #135: an unrecognized pressure level is an explicit
                // unknown — never silently treated as healthy. (macOS levels:
                // 1=normal→ok, 2=warn, 4=critical.)
                vitals.mem_pressure =
                    Some(normalize_mem_pressure(Some(level.as_str())).to_string());
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(gpu) = probe_local_linux_gpu() {
            if gpu.name.is_some() {
                vitals.gpu_name = gpu.name;
            }
            vitals.gpu_util_pct = gpu.util_pct;
            vitals.gpu_mem_used_gb = gpu.mem_used_bytes.map(bytes_to_gb);
            vitals.gpu_mem_total_gb = gpu.mem_total_bytes.map(bytes_to_gb);
            vitals.gpu_temp_c = gpu.temp_c;
            vitals.gpu_power_w = gpu.power_w;
        }
        if vitals.mem_pressure.is_none() {
            if let (Some(u), Some(t)) = (vitals.mem_used_gb, vitals.mem_total_gb.filter(|&x| x > 0.0))
            {
                let pct = u / t;
                vitals.mem_pressure = Some(if pct >= 0.92 {
                    MEM_PRESSURE_CRITICAL.into()
                } else if pct >= 0.80 {
                    MEM_PRESSURE_WARN.into()
                } else {
                    MEM_PRESSURE_OK.into()
                });
            }
        }
    }

    vitals
}

#[cfg(target_os = "linux")]
fn probe_local_linux_gpu() -> Option<LinuxGpuSample> {
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if !s.starts_with("card") || s.contains('-') {
                continue;
            }
            let dev = entry.path().join("device");
            let busy_p = dev.join("gpu_busy_percent");
            if !busy_p.exists() {
                continue;
            }
            let read_u64 = |p: std::path::PathBuf| {
                std::fs::read_to_string(p)
                    .ok()
                    .and_then(|x| x.trim().parse::<u64>().ok())
            };
            let util_pct = read_u64(busy_p).map(|v| v as f64);
            let vu = read_u64(dev.join("mem_info_vram_used"));
            let vt = read_u64(dev.join("mem_info_vram_total"));
            let gu = read_u64(dev.join("mem_info_gtt_used"));
            let gt = read_u64(dev.join("mem_info_gtt_total"));
            let (mem_used_bytes, mem_total_bytes) = match (vu, vt, gu, gt) {
                (Some(vu), Some(vt), Some(gu), Some(gt)) if vt > 0 && gt > vt.saturating_mul(4) => {
                    (Some(vu + gu), Some(vt + gt))
                }
                (vu, vt, _, _) => (vu, vt),
            };
            let mut temp_c = None;
            let mut power_w = None;
            if let Ok(hwmons) = std::fs::read_dir(dev.join("hwmon")) {
                for hw in hwmons.flatten() {
                    if temp_c.is_none() {
                        temp_c = read_u64(hw.path().join("temp1_input")).map(|m| round1(m as f64 / 1000.0));
                    }
                    if power_w.is_none() {
                        power_w = read_u64(hw.path().join("power1_average"))
                            .or_else(|| read_u64(hw.path().join("power1_input")))
                            .map(|uw| round1(uw as f64 / 1_000_000.0));
                    }
                }
            }
            return Some(LinuxGpuSample {
                name: None,
                util_pct,
                mem_used_bytes,
                mem_total_bytes,
                temp_c,
                power_w,
            });
        }
    }
    if let Ok(out) = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
        ])
        .output()
    {
        if out.status.success() {
            return parse_nvidia_smi(&String::from_utf8_lossy(&out.stdout));
        }
    }
    None
}

const REMOTE_PROBE_SCRIPT: &str = r#"
echo "OS=$(uname -s | tr A-Z a-z)"
echo "CPU_CORES=$(nproc 2>/dev/null || echo 1)"
awk '{print "LOAD_1M="$1}' /proc/loadavg 2>/dev/null
awk '{print "UPTIME_S="int($1)}' /proc/uptime 2>/dev/null
awk '/^MemTotal:/{t=$2} /^MemAvailable:/{a=$2} /^SwapTotal:/{st=$2} /^SwapFree:/{sf=$2} END{if(t)print "MEM_TOTAL_KB="t;if(a)print "MEM_AVAIL_KB="a;if(st)print "SWAP_TOTAL_KB="st;if(sf)print "SWAP_FREE_KB="sf}' /proc/meminfo 2>/dev/null
s1=$(awk '/^cpu /{print $2+$3+$4,$5;exit}' /proc/stat 2>/dev/null)
if [ -n "$s1" ]; then
  sleep 0.1 2>/dev/null || true
  s2=$(awk '/^cpu /{print $2+$3+$4,$5;exit}' /proc/stat 2>/dev/null)
  awk -v a="$s1" -v b="$s2" 'BEGIN{split(a,x," ");split(b,y," ");da=y[1]-x[1];di=y[2]-x[2];dt=da+di;if(dt>0)printf "CPU_PCT=%.1f\n",(da*100.0)/dt}'
fi
for d in /sys/class/drm/card[0-9]/device; do
  [ -f "$d/gpu_busy_percent" ] || continue
  echo "GPU_PCT=$(cat "$d/gpu_busy_percent" 2>/dev/null)"
  echo "VRAM_USED=$(cat "$d/mem_info_vram_used" 2>/dev/null)"
  echo "VRAM_TOTAL=$(cat "$d/mem_info_vram_total" 2>/dev/null)"
  echo "GTT_USED=$(cat "$d/mem_info_gtt_used" 2>/dev/null)"
  echo "GTT_TOTAL=$(cat "$d/mem_info_gtt_total" 2>/dev/null)"
  for h in "$d"/hwmon/hwmon*; do
    [ -d "$h" ] || continue
    echo "TEMP_MC=$(cat "$h/temp1_input" 2>/dev/null)"
    echo "PWR_UW=$(cat "$h/power1_average" 2>/dev/null || cat "$h/power1_input" 2>/dev/null)"
    break
  done
  break
done
if command -v nvidia-smi >/dev/null 2>&1; then
  nv=$(nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw --format=csv,noheader,nounits 2>/dev/null | head -n 1)
  if [ -n "$nv" ]; then
    echo "$nv" | awk -F',' '{gsub(/^ +| +$/,"",$1);gsub(/ /,"",$2);gsub(/ /,"",$3);gsub(/ /,"",$4);gsub(/ /,"",$5);gsub(/ /,"",$6);print "GPU_NAME="$1"\nGPU_PCT="$2"\nNV_MEM_USED_MIB="$3"\nNV_MEM_TOTAL_MIB="$4"\nNV_TEMP_C="$5"\nNV_PWR_W="$6}'
  fi
fi
"#;

/// Collect vitals for a remote host. `allow_ssh` is the caller's hot-path
/// policy: when false, SSH probing is skipped entirely even if the host
/// config would allow it, so an unreachable node cannot block the caller.
pub async fn collect_remote_vitals(
    client: &reqwest::Client,
    host: &str,
    cfg: &Value,
    allow_ssh: bool,
) -> NodeVitals {
    let cfg_os = cfg
        .get("os")
        .and_then(|v| v.as_str())
        .unwrap_or("linux")
        .to_string();
    let cfg_chip = cfg
        .get("chip")
        .or_else(|| cfg.get("gpu"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let cfg_mem_gb = cfg.get("memory_gb").and_then(|v| v.as_f64());

    let mut agent_candidates = Vec::new();
    if let Some(u) = cfg.get("agent_url").and_then(|v| v.as_str()) {
        agent_candidates.push(u.trim_end_matches('/').to_string());
    }
    if let Some(addr) = cfg.get("address").and_then(|v| v.as_str()) {
        if !addr.is_empty() && addr != "127.0.0.1" && addr != "localhost" {
            agent_candidates.push(format!("http://{addr}:8100"));
        }
    }
    for base in agent_candidates {
        let url = format!("{base}/vitals");
        if let Ok(resp) = client
            .get(&url)
            .timeout(Duration::from_millis(1200))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(mut v) = resp.json::<NodeVitals>().await {
                    v.host = host.to_string();
                    v.source = "agent".to_string();
                    if let Some(p) = v.mem_pressure.as_deref() {
                        // Issue #135: an older agent may report pressure in
                        // any spelling; canonicalize before it is trusted.
                        v.mem_pressure = Some(normalize_mem_pressure(Some(p)).to_string());
                    }
                    if v.chip.is_none() {
                        v.chip = cfg_chip.clone();
                    }
                    if v.gpu_name.is_none() {
                        v.gpu_name = cfg_chip.clone();
                    }
                    return v;
                }
            }
        }
    }

    let disable_ssh = !allow_ssh
        || std::env::var("CUTTLE_DISABLE_SSH_VITALS")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        || cfg.get("allow_ssh").and_then(|v| v.as_bool()) == Some(false)
        || cfg
            .get("address")
            .and_then(|v| v.as_str())
            .is_some_and(|a| a.contains("docker.internal") || a.contains("example."));
    if !disable_ssh {
        let mut targets = vec![host.to_string()];
        if let Some(addr) = cfg.get("address").and_then(|v| v.as_str()) {
            if !addr.is_empty() && addr != host {
                targets.push(addr.to_string());
            }
        }
        for target in targets {
            if let Some(mut v) = ssh_probe_vitals(host, &target).await {
                if v.chip.is_none() {
                    v.chip = cfg_chip.clone();
                }
                if v.gpu_name.is_none() {
                    v.gpu_name = cfg_chip.clone();
                }
                if v.mem_total_gb.is_none() {
                    v.mem_total_gb = cfg_mem_gb;
                }
                return v;
            }
        }
    }

    NodeVitals {
        host: host.to_string(),
        os: cfg_os,
        chip: cfg_chip.clone(),
        online: false,
        source: "config".to_string(),
        mem_total_gb: cfg_mem_gb,
        gpu_name: cfg_chip,
        ts: now_ts(),
        ..Default::default()
    }
}

async fn ssh_probe_vitals(host: &str, target: &str) -> Option<NodeVitals> {
    let mut child = tokio::process::Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=2",
            "-o",
            "StrictHostKeyChecking=accept-new",
            target,
            "sh -s",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(REMOTE_PROBE_SCRIPT.as_bytes()).await;
    }

    let output = tokio::time::timeout(Duration::from_secs(3), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let vitals = parse_remote_kv_vitals(host, &stdout);
    vitals.online.then_some(vitals)
}

fn kb_to_gb(kb: u64) -> f64 {
    round1((kb as f64) / (1024.0 * 1024.0))
}

fn bytes_to_gb(b: u64) -> f64 {
    round1((b as f64) / 1024_f64.powi(3))
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // A host whose config would allow SSH must still fall back to honest
    // config-only vitals when the caller forbids SSH (ensure hot path).
    #[tokio::test]
    async fn remote_vitals_forbid_ssh_returns_config_source() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cfg = json!({
            "address": "192.0.2.1",
            "allow_ssh": true,
            "memory_gb": 32.0
        });
        let v = tokio::time::timeout(
            Duration::from_millis(2500),
            collect_remote_vitals(&client, "deadbox", &cfg, false),
        )
        .await
        .expect("forbidden-SSH collection must not fall through to ssh probing");
        assert_eq!(v.source, "config");
        assert!(!v.online);
        assert_eq!(v.host, "deadbox");
        assert_eq!(v.mem_total_gb, Some(32.0));
    }

    // Issue #135: pressure spellings from every source normalize onto one
    // canonical form; unrecognized input becomes an explicit unknown.
    #[test]
    fn vitals_pressure_strings_normalize_to_one_form() {
        assert_eq!(normalize_mem_pressure(Some(" Normal ")), MEM_PRESSURE_OK);
        // macOS kern.memorystatus_vm_pressure_level values.
        assert_eq!(normalize_mem_pressure(Some("1")), MEM_PRESSURE_OK);
        assert_eq!(normalize_mem_pressure(Some("2")), MEM_PRESSURE_WARN);
        assert_eq!(normalize_mem_pressure(Some("4")), MEM_PRESSURE_CRITICAL);
        assert_eq!(normalize_mem_pressure(Some("WARN")), MEM_PRESSURE_WARN);
        assert_eq!(normalize_mem_pressure(Some("Urgent")), MEM_PRESSURE_CRITICAL);
        assert_eq!(normalize_mem_pressure(Some("banana")), MEM_PRESSURE_UNKNOWN);
        assert_eq!(normalize_mem_pressure(None), MEM_PRESSURE_UNKNOWN);

        // Remote probe ingest normalizes instead of storing garbage raw.
        let v = parse_remote_kv_vitals(
            "h",
            "MEM_TOTAL_KB=67108864\nMEM_AVAIL_KB=33554432\nPRESSURE=Something Weird\n",
        );
        assert_eq!(v.mem_pressure.as_deref(), Some(MEM_PRESSURE_UNKNOWN));
        let v = parse_remote_kv_vitals("h", "PRESSURE=warn\n");
        assert_eq!(v.mem_pressure.as_deref(), Some(MEM_PRESSURE_WARN));
        // No PRESSURE key: derived from usage, still canonical.
        let v = parse_remote_kv_vitals("h", "MEM_TOTAL_KB=67108864\nMEM_AVAIL_KB=1000000\n");
        assert_eq!(v.mem_pressure.as_deref(), Some(MEM_PRESSURE_CRITICAL));
    }

    // Issue #135: an explicit unknown (or garbage) pressure level is
    // stressed; absent data stays neutral; `ok` is the only free pass.
    #[test]
    fn vitals_unknown_pressure_never_reads_as_healthy() {
        assert!(mem_pressure_stressed(Some("unknown")));
        assert!(mem_pressure_stressed(Some("banana")));
        assert!(mem_pressure_stressed(Some("URGENT")));
        assert!(mem_pressure_stressed(Some("warn")));
        assert!(!mem_pressure_stressed(Some("ok")));
        assert!(!mem_pressure_stressed(Some("1")));
        assert!(!mem_pressure_stressed(None));
    }

    // Issue #135: unknown measured memory never green-lights a load.
    #[test]
    fn vitals_unknown_memory_fails_closed_for_admission() {
        let measured = NodeVitals {
            mem_used_gb: Some(10.0),
            mem_total_gb: Some(64.0),
            ..Default::default()
        };
        assert!(unknown_memory_admission_block("h", &measured).is_none());
        // Known-zero usage against a positive total is measured, not unknown.
        let idle = NodeVitals {
            mem_used_gb: Some(0.0),
            mem_total_gb: Some(64.0),
            ..Default::default()
        };
        assert!(unknown_memory_admission_block("h", &idle).is_none());
        // Config-only vitals: a declared total but no measured usage.
        let unmeasured = NodeVitals {
            mem_total_gb: Some(64.0),
            ..Default::default()
        };
        let reason = unknown_memory_admission_block("h", &unmeasured);
        assert!(reason.is_some(), "unknown usage must block admission");
        assert!(reason.unwrap().contains("fails closed"));
        // Usage known but no usable total.
        let no_total = NodeVitals {
            mem_used_gb: Some(10.0),
            ..Default::default()
        };
        assert!(unknown_memory_admission_block("h", &no_total).is_some());
        let zero_total = NodeVitals {
            mem_used_gb: Some(10.0),
            mem_total_gb: Some(0.0),
            ..Default::default()
        };
        assert!(unknown_memory_admission_block("h", &zero_total).is_some());
    }

    // Issue #135: a cached vitals generation is only trusted for the exact
    // host set it was collected for.
    #[test]
    fn vitals_cache_trust_follows_the_host_set() {
        let hosts_ab: HashMap<String, Value> =
            serde_json::from_value(json!({"a": {}, "b": {}})).unwrap();
        let hosts_a: HashMap<String, Value> =
            serde_json::from_value(json!({"a": {}})).unwrap();
        let cached_ab: HashMap<String, NodeVitals> = HashMap::from([
            ("a".to_string(), NodeVitals::default()),
            ("b".to_string(), NodeVitals::default()),
        ]);
        assert!(vitals_cache_covers(&cached_ab, &hosts_ab));
        assert!(
            !vitals_cache_covers(&cached_ab, &hosts_a),
            "a stale cache for the old host set must not be trusted"
        );
    }

    // Issue #135: the config fingerprint detects generation changes and
    // ignores pure key reordering.
    #[test]
    fn vitals_config_fingerprint_tracks_generations() {
        let base = json!({"hosts": {"x": {"memory_gb": 32}, "y": {"memory_gb": 64}}});
        let reordered = json!({"hosts": {"y": {"memory_gb": 64}, "x": {"memory_gb": 32}}});
        assert_eq!(
            vitals_config_fingerprint(&base),
            vitals_config_fingerprint(&reordered)
        );
        let changed = json!({"hosts": {"x": {"memory_gb": 16}, "y": {"memory_gb": 64}}});
        assert_ne!(
            vitals_config_fingerprint(&base),
            vitals_config_fingerprint(&changed)
        );
        let added = json!({"hosts": {"x": {"memory_gb": 32}, "y": {"memory_gb": 64}, "z": {}}});
        assert_ne!(
            vitals_config_fingerprint(&base),
            vitals_config_fingerprint(&added)
        );
    }
}
