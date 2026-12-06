use serde_yaml_ng::Value as YamlValue;
use std::time::Duration;

use crate::schema::Site;

#[derive(Debug, Clone)]
pub struct DoctorRow {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

async fn check_status(
    client: &reqwest::Client,
    url: &str,
    auth_bearer: Option<&str>,
) -> (bool, String) {
    let mut req = client.get(url).timeout(Duration::from_secs(2));
    if let Some(key) = auth_bearer {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.map(|b| b.len()).unwrap_or(0);
            if (200..400).contains(&status) {
                (true, format!("HTTP {status} ({bytes} bytes)"))
            } else {
                (false, format!("HTTP {status} ({bytes} bytes)"))
            }
        }
        Err(e) => (false, e.to_string()),
    }
}

fn candidates(url: &str) -> Vec<String> {
    let mut out = vec![url.to_string()];
    let replaced = url.replace("host.docker.internal", "127.0.0.1");
    if replaced != url {
        out.push(replaced);
    }
    out
}

pub async fn run_doctor(site: &Site) -> (Vec<DoctorRow>, bool) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("doctor client");

    let gateway = site.gateway_map();
    let port = gateway
        .and_then(|g| g.get(YamlValue::from("port")))
        .and_then(|v| v.as_u64())
        .unwrap_or(4000);
    let key = gateway
        .and_then(|g| g.get(YamlValue::from("master_key")))
        .and_then(|v| v.as_str())
        .unwrap_or("sk-local-gateway")
        .to_string();

    let mut rows = Vec::new();
    let mut ok = false;
    let mut detail = String::new();
    for url in candidates(&format!("http://127.0.0.1:{port}/v1/models")) {
        let (s, d) = check_status(&client, &url, Some(&key)).await;
        ok = s;
        detail = d;
        if ok {
            break;
        }
    }
    rows.push(DoctorRow {
        name: format!("gateway :{port}"),
        ok,
        detail,
    });

    if let Some(hosts) = site.hosts_map() {
        for (h_key, h_val) in hosts {
            let Some(host) = h_key.as_str() else { continue };
            let Some(backends) = h_val
                .as_mapping()
                .and_then(|m| m.get(YamlValue::from("backend")))
                .and_then(|v| v.as_mapping())
            else {
                continue;
            };
            for (b_key, b_val) in backends {
                let Some(backend) = b_key.as_str() else { continue };
                let Some(params) = b_val.as_mapping() else {
                    continue;
                };
                let url = params
                    .get(YamlValue::from("control_url"))
                    .or_else(|| params.get(YamlValue::from("gateway_url")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let suffix = match backend {
                    "omlx" => "/admin/api/models",
                    "llama_swap" => "/running",
                    _ => "/v1/models",
                };

                let mut b_ok = false;
                let mut b_detail = String::new();
                for base in candidates(url.trim_end_matches('/')) {
                    let (s, d) = check_status(&client, &format!("{base}{suffix}"), None).await;
                    b_ok = s;
                    b_detail = d;
                    if b_ok {
                        break;
                    }
                }
                let is_sup = params.get(YamlValue::from("kind")).and_then(|v| v.as_str())
                    == Some("supervised");
                if !b_ok && is_sup {
                    rows.push(DoctorRow {
                        name: format!("{host}/{backend}"),
                        ok: true,
                        detail: "supervised, starts on demand".to_string(),
                    });
                    continue;
                }
                rows.push(DoctorRow {
                    name: format!("{host}/{backend}"),
                    ok: b_ok,
                    detail: b_detail,
                });
            }
        }
    }

    let all_ok = rows.iter().all(|r| r.ok);
    (rows, all_ok)
}

pub fn print_report(rows: &[DoctorRow]) {
    let width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0) + 2;
    for r in rows {
        let mark = if r.ok { "OK" } else { "FAIL" };
        println!("{mark:<4} {:<width$} {}", r.name, r.detail);
    }
}
