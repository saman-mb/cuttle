use anyhow::{anyhow, Result};
use futures_util::future::join_all;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};
use ratatui::Frame;
use serde_json::Value as JsonValue;
use serde_yaml_ng::{Mapping, Value as YamlValue};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cluster_edit::set_host_memory_from_value;
use crate::cluster_edit::{
    add_backend_from_value, add_pool_model_from_value, add_tier_model_from_value,
    create_host_from_value, create_pool_from_value, delete_backend_from_value,
    delete_host_from_value, delete_pool_from_value, ghost_model_names,
    move_tier_model_from_value, prune_placement_from_value, remove_model_from_value,
    remove_pool_model_from_value, remove_tier_model_from_value, remove_warm_standby_model_from_value,
    set_backend_field_from_value, set_decisioning_from_value, set_host_ceiling_from_value,
    set_policy_knob_from_value, set_warm_standby_minutes_from_value, set_wait_ms_from_value,
    validate_yaml_value, wait_ms_rows, warm_standby_rows, POLICY_KNOBS,
};
use crate::controller::adapters::{adapter_for, BackendModel};
use crate::probe::DEFAULT_BACKENDS;
use crate::schema::{load_site, Site};
use crate::tui::state::{llmfit_data_dir, yaml_from_view, ViewState};
use crate::tui::theme::{color_or_reset, ColorDepth, Token};

#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredModel {
    pub host: String,
    pub backend: String,
    pub model_id: String,
    pub suggested_alias: String,
    pub memory_gb: f64,
    pub memory_estimated: bool,
    pub context: Option<u64>,
    pub model_file: Option<String>,
    pub loaded: bool,
    pub staged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorFocus {
    Discovered,
    Tiers,
    Policy,
    /// Declared-but-undiscovered ("ghost") model audit (#111).
    Ghosts,
    /// Routing pools — create/delete a pool, edit membership (#112).
    Pools,
    /// The `decisioning` classifier model + base_url (#112).
    Decisioning,
    /// Hosts and their backends — CRUD with placement guards, plus generated
    /// `cuttle node probe/remove` command lines (#113).
    Hosts,
    /// Routing-policy knobs (#114): `routing.policy` scalars, warm_standby
    /// windows, and per-model/tier `wait_ms`.
    PolicyEditor,
}

/// Hosts-pane navigation region (#113).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostsRegion {
    /// Walking host rows.
    #[default]
    Hosts,
    /// Walking the selected host's backend rows.
    Backends,
    /// Walking the selected backend's scalar field rows.
    Fields,
}

/// Which text field the inline prompt is collecting (#112/#113).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextInputKind {
    PoolName,
    DecisioningBaseUrl,
    /// Host create chain: name → os → memory_gb (#113).
    HostName,
    HostOs,
    HostMemoryGb,
    /// Backend create chain: name → engine URL (#113).
    BackendName,
    BackendUrl,
    /// Backend scalar edit: gateway_url/control_url/api_key/max_parallel/
    /// exclusive_group (#113).
    BackendField,
    /// Host scalar edit: memory_gb or ceiling_gb (#113).
    HostMemory,
    HostCeiling,
    /// One `routing.policy` scalar knob (#114); empty text removes the key.
    PolicyKnob,
    /// Warm-standby minutes for one model (#114).
    WarmStandbyMinutes,
    /// `routing.policy.wait_ms` value for one model/tier/`default` row (#114).
    WaitMs,
    /// wait_ms row name step of the add chain (#114): 'default', a tier, or
    /// a declared model.
    WaitMsName,
}

/// Policy-editor pane navigation region (#114): knob rows → warm-standby
/// rows → wait_ms rows, moved with ↑/↓ and descended with Enter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyEditorRegion {
    Knobs,
    WarmStandby,
    WaitMs,
}

/// Backend scalars the hosts pane edits in place (#113). Order is the row
/// order rendered in the backend detail; the yaml key matches the field name.
pub const BACKEND_FIELDS: [&str; 5] = [
    "gateway_url",
    "control_url",
    "api_key",
    "max_parallel",
    "exclusive_group",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorStage {
    Workspace,
    DiffPreview,
    Applying,
    Saved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierOption {
    pub slot: &'static str,
    pub yaml_key: String,
    pub display: String,
    pub checked: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PolicyRow {
    IdleMinutes(f64),
    HeadroomGb(f64),
    HostCeiling {
        host: String,
        ceiling_gb: f64,
        memory_gb: f64,
        explicit: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Hunk,
    Context,
    Removed,
    Added,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct AuthorApplyOutcome {
    pub path: PathBuf,
    pub backup: Option<PathBuf>,
    pub summary: String,
    pub reloaded_controller: bool,
    pub reloaded_router: bool,
    pub litellm_changed: bool,
    pub litellm_restarted: bool,
    /// Stopped the owned LiteLLM child and start failed; proxy may be down.
    pub litellm_restart_failed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthorDraft {
    pub revision: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum AuthorCommand {
    RefreshDiscovery,
    SaveAndApply {
        cluster_path: PathBuf,
        draft_value: AuthorDraft,
        summary: String,
    },
    Close,
}

#[derive(Debug, Clone)]
pub struct AuthorState {
    pub cluster_path: Option<PathBuf>,
    pub original_yaml: String,
    pub draft_value: YamlValue,
    pub discovered: Vec<DiscoveredModel>,
    pub discovered_selected: usize,
    pub active_model: Option<String>,
    pub model_names: Vec<String>,
    pub tier_options: Vec<TierOption>,
    pub tier_selected: usize,
    pub policy_selected: usize,
    /// Selected placement (host/backend row) of the active model, for [w]
    /// placement pruning (#111).
    pub placement_selected: usize,
    /// Selected row in the ghost-model audit pane (#111).
    pub ghost_selected: usize,
    /// Selected model row inside the focused tier's member list (#112).
    pub tier_member_selected: usize,
    /// Selected routing pool row (#112).
    pub pool_selected: usize,
    /// Selected row inside the focused pool's membership list (#112).
    pub pool_member_selected: usize,
    /// Selected decisioning row: 0 = model, 1 = base_url (#112).
    pub decisioning_selected: usize,
    /// Selected host row in the hosts pane (#113).
    pub host_selected: usize,
    /// Selected backend row of the focused host (#113).
    pub backend_selected: usize,
    /// Selected scalar field row of the focused backend (#113); only
    /// meaningful while `hosts_region` is `HostsRegion::Fields`.
    pub backend_field_selected: usize,
    /// Hosts-pane navigation region (#113): host rows → backend rows →
    /// backend field rows, moved with ↑/↓.
    pub hosts_region: HostsRegion,
    /// Policy-editor navigation region (#114): knob rows → warm-standby
    /// rows → wait_ms rows.
    pub policy_editor_region: PolicyEditorRegion,
    /// Selected row within the current policy-editor region (#114).
    pub policy_editor_selected: usize,
    /// Multi-step prompt chains carry context between steps: hosts pane
    /// actions stash (host, backend, field) here while the text prompt runs
    /// (#113). `None` when no chain is active.
    pub prompt_context: Option<(String, String, String)>,
    /// Node-lifecycle command lines generated for display (#113) — the TUI
    /// never runs control-plane calls; the user copies these to a shell.
    pub lifecycle_command: Option<String>,
    /// Inline text prompt buffer; `None` when not collecting text (#112).
    pub text_input: Option<(TextInputKind, String)>,
    pub focus: AuthorFocus,
    pub stage: AuthorStage,
    pub diff_scroll: usize,
    pub validation_errors: Vec<String>,
    /// Fit-preflight findings (e.g. TooTight) — capacity advice, not schema
    /// errors. Kept separate so the header never labels them "schema err" (#46).
    pub preflight_findings: Vec<String>,
    pub loading_discovery: bool,
    pub status_msg: Option<String>,
    pub save_error: Option<String>,
    pub apply_outcome: Option<AuthorApplyOutcome>,
}

impl AuthorState {
    pub fn open(
        cluster_path: Option<PathBuf>,
        view: &ViewState,
        selected_model: Option<&str>,
        initial_focus: AuthorFocus,
    ) -> Self {
        let (original_yaml, draft_value) = if let Some(path) = cluster_path.as_ref().filter(|p| p.exists()) {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let parsed = serde_yaml_ng::from_str::<YamlValue>(&text)
                .ok()
                .filter(|v| v.is_mapping())
                .unwrap_or_else(|| yaml_from_view(view));
            let baseline = if text.is_empty() {
                serde_yaml_ng::to_string(&parsed).unwrap_or_default()
            } else {
                text
            };
            (baseline, parsed)
        } else {
            let v = yaml_from_view(view);
            let s = serde_yaml_ng::to_string(&v).unwrap_or_default();
            (s, v)
        };

        let mut state = Self {
            cluster_path,
            original_yaml,
            draft_value,
            discovered: Vec::new(),
            discovered_selected: 0,
            active_model: selected_model.map(ToString::to_string),
            model_names: Vec::new(),
            tier_options: Vec::new(),
            tier_selected: 0,
            policy_selected: 0,
            placement_selected: 0,
            ghost_selected: 0,
            tier_member_selected: 0,
            pool_selected: 0,
            pool_member_selected: 0,
            decisioning_selected: 0,
            host_selected: 0,
            backend_selected: 0,
            backend_field_selected: 0,
            hosts_region: HostsRegion::Hosts,
            policy_editor_region: PolicyEditorRegion::Knobs,
            policy_editor_selected: 0,
            prompt_context: None,
            lifecycle_command: None,
            text_input: None,
            focus: initial_focus,
            stage: AuthorStage::Workspace,
            diff_scroll: 0,
            validation_errors: Vec::new(),
            preflight_findings: Vec::new(),
            loading_discovery: false,
            status_msg: None,
            save_error: None,
            apply_outcome: None,
        };
        state.refresh_derived();
        state
    }

    pub fn set_discovered(&mut self, mut items: Vec<DiscoveredModel>) {
        let existing_keys: HashSet<String> = self.model_names.iter().cloned().collect();
        let mut used = existing_keys;
        for item in &mut items {
            item.suggested_alias = unique_alias(&item.suggested_alias, &used);
            used.insert(item.suggested_alias.clone());
            item.staged = self.is_placement_tracked(&item.host, &item.backend, &item.model_id);
        }
        self.discovered = items;
        if self.discovered.is_empty() {
            self.discovered_selected = 0;
        } else {
            self.discovered_selected = self.discovered_selected.min(self.discovered.len() - 1);
        }
        self.loading_discovery = false;
    }

    fn is_placement_tracked(&self, host: &str, backend: &str, model_id: &str) -> bool {
        placement_tracked_in_yaml(&self.draft_value, host, backend, model_id)
    }

    pub fn refresh_derived(&mut self) {
        self.model_names = self
            .draft_value
            .get("models")
            .and_then(|v| v.as_mapping())
            .map(|m| {
                m.keys()
                    .filter_map(|k| k.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();

        if let Some(ref active) = self.active_model {
            if !self.model_names.contains(active) {
                self.active_model = self.model_names.first().cloned();
            }
        } else if self.focus != AuthorFocus::Discovered {
            self.active_model = self.model_names.first().cloned();
        }

        let tiers_map = self
            .draft_value
            .get("routing")
            .and_then(|r| r.get("tiers"))
            .and_then(|t| t.as_mapping());

        let has_key = |k: &str| tiers_map.is_some_and(|m| m.contains_key(YamlValue::from(k)));
        let use_legacy_names =
            (has_key("trivial") || has_key("normal")) && !has_key("fast") && !has_key("mid");

        let slots: [(&'static str, String, String); 3] = if use_legacy_names {
            [
                ("fast", "trivial".to_string(), "fast/trivial".to_string()),
                ("mid", "normal".to_string(), "mid/normal".to_string()),
                ("heavy", "heavy".to_string(), "heavy".to_string()),
            ]
        } else {
            [
                ("fast", "fast".to_string(), "fast".to_string()),
                ("mid", "mid".to_string(), "mid".to_string()),
                ("heavy", "heavy".to_string(), "heavy".to_string()),
            ]
        };

        let prev_checks: HashMap<&str, bool> = self
            .tier_options
            .iter()
            .map(|t| (t.slot, t.checked))
            .collect();

        self.tier_options = slots
            .into_iter()
            .map(|(slot, yaml_key, display)| {
                let checked = if let Some(active) = &self.active_model {
                    tiers_map
                        .and_then(|m| m.get(YamlValue::from(yaml_key.as_str())))
                        .and_then(|v| v.as_sequence())
                        .is_some_and(|seq| seq.iter().any(|x| x.as_str() == Some(active.as_str())))
                } else {
                    prev_checks.get(slot).copied().unwrap_or(false)
                };
                TierOption {
                    slot,
                    yaml_key,
                    display,
                    checked,
                }
            })
            .collect();

        self.validate_draft();
    }

    pub fn validate_draft(&mut self) {
        let path = self
            .cluster_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("cluster.yaml"));
        self.preflight_findings.clear();
        match validate_yaml_value(&path, &self.draft_value) {
            Ok(()) => {
                self.validation_errors.clear();
                if let Ok(site) = Site::from_value(path, self.draft_value.clone()) {
                    let report = crate::fit::preflight_check_site(&site, None);
                    if !report.ok {
                        self.preflight_findings = report.errors;
                    }
                }
            }
            Err(e) => {
                self.validation_errors = e
                    .to_string()
                    .lines()
                    .skip(1)
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                if self.validation_errors.is_empty() {
                    self.validation_errors.push(e.to_string());
                }
            }
        }
        let placement_len = self.placement_rows().len();
        if placement_len > 0 {
            self.placement_selected = self.placement_selected.min(placement_len - 1);
        }
        let ghost_len = self.ghost_models().len();
        if ghost_len > 0 {
            self.ghost_selected = self.ghost_selected.min(ghost_len - 1);
        }
        let members = self.tier_members().len();
        if members > 0 {
            self.tier_member_selected = self.tier_member_selected.min(members - 1);
        }
        let pools = self.pool_rows().len();
        if pools > 0 {
            self.pool_selected = self.pool_selected.min(pools - 1);
        }
        let pool_members = self.pool_members().len();
        if pool_members > 0 {
            self.pool_member_selected = self.pool_member_selected.min(pool_members - 1);
        }
        let hosts = self.host_rows().len();
        if hosts > 0 {
            self.host_selected = self.host_selected.min(hosts - 1);
        }
        let backends = self.host_backend_names().len();
        if backends > 0 {
            self.backend_selected = self.backend_selected.min(backends - 1);
        }
    }

    pub fn policy_rows(&self) -> Vec<PolicyRow> {
        let policy = self
            .draft_value
            .get("routing")
            .and_then(|r| r.get("policy"))
            .and_then(|p| p.as_mapping());
        let idle = policy
            .and_then(|p| p.get(YamlValue::from("idle_minutes")))
            .and_then(|v| v.as_f64())
            .unwrap_or(15.0);
        let headroom = policy
            .and_then(|p| p.get(YamlValue::from("headroom_gb")))
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0);
        let mut rows = vec![PolicyRow::IdleMinutes(idle), PolicyRow::HeadroomGb(headroom)];
        if let Some(hosts) = self.draft_value.get("hosts").and_then(|h| h.as_mapping()) {
            for (hk, hv) in hosts {
                let Some(host) = hk.as_str() else { continue };
                let Some(hmap) = hv.as_mapping() else {
                    continue;
                };
                let mem = hmap
                    .get(YamlValue::from("memory_gb"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(64.0);
                let explicit = hmap.get(YamlValue::from("ceiling_gb")).and_then(|v| v.as_f64());
                rows.push(PolicyRow::HostCeiling {
                    host: host.to_string(),
                    ceiling_gb: explicit.unwrap_or(mem),
                    memory_gb: mem,
                    explicit: explicit.is_some(),
                });
            }
        }
        rows
    }

    pub fn stage_discovered_selected(&mut self) -> bool {
        let Some(item) = self.discovered.get(self.discovered_selected).cloned() else {
            self.status_msg = Some("No untracked model selected".into());
            return false;
        };

        let existing_keys: HashSet<String> = self.model_names.iter().cloned().collect();
        let alias = if item.staged {
            item.suggested_alias.clone()
        } else {
            unique_alias(&item.suggested_alias, &existing_keys)
        };

        let Ok(root) = ensure_mapping(&mut self.draft_value) else {
            return false;
        };
        let hosts = ensure_map_entry(root, "hosts");
        let host_entry = ensure_map_entry(hosts, &item.host);
        if !host_entry.contains_key(YamlValue::from("os")) {
            host_entry.insert(YamlValue::from("os"), YamlValue::from(std::env::consts::OS));
        }
        if !host_entry.contains_key(YamlValue::from("memory_gb")) {
            host_entry.insert(YamlValue::from("memory_gb"), YamlValue::from(64.0));
        }
        let host_backends = ensure_map_entry(host_entry, "backend");
        if !host_backends.contains_key(YamlValue::from(item.backend.as_str())) {
            let mut bm = Mapping::new();
            bm.insert(
                YamlValue::from("gateway_url"),
                YamlValue::from(default_gateway_for_backend(&item.backend)),
            );
            if item.backend == "llama_swap" {
                bm.insert(YamlValue::from("launcher"), YamlValue::from("llama-server"));
            }
            host_backends.insert(YamlValue::from(item.backend.as_str()), YamlValue::Mapping(bm));
        }

        let models = ensure_map_entry(root, "models");
        let mut model_map = Mapping::new();
        model_map.insert(YamlValue::from("memory_gb"), YamlValue::from(item.memory_gb));

        let mut placement = Mapping::new();
        placement.insert(YamlValue::from("host"), YamlValue::from(item.host.as_str()));
        placement.insert(
            YamlValue::from("backend"),
            YamlValue::from(item.backend.as_str()),
        );
        placement.insert(
            YamlValue::from("model_id"),
            YamlValue::from(item.model_id.as_str()),
        );
        if let Some(ctx) = item.context {
            placement.insert(YamlValue::from("context"), YamlValue::from(ctx));
        }
        if let Some(ref mf) = item.model_file {
            placement.insert(YamlValue::from("model_file"), YamlValue::from(mf.as_str()));
        } else if item.backend == "llama_swap" {
            let tail = item.model_id.rsplit('/').next().unwrap_or(&item.model_id);
            placement.insert(
                YamlValue::from("model_file"),
                YamlValue::from(format!("/models/{tail}.gguf")),
            );
        }
        model_map.insert(
            YamlValue::from("placements"),
            YamlValue::Sequence(vec![YamlValue::Mapping(placement)]),
        );
        models.insert(YamlValue::from(alias.as_str()), YamlValue::Mapping(model_map));

        // Carry over any checked tier boxes before setting active_model
        let checked_keys: Vec<String> = self
            .tier_options
            .iter()
            .filter(|t| t.checked)
            .map(|t| t.yaml_key.clone())
            .collect();
        if !checked_keys.is_empty() {
            let routing = ensure_map_entry(root, "routing");
            let tiers = ensure_map_entry(routing, "tiers");
            for tk in checked_keys {
                let seq = ensure_seq_entry(tiers, &tk);
                if !seq.iter().any(|v| v.as_str() == Some(alias.as_str())) {
                    seq.push(YamlValue::from(alias.as_str()));
                }
            }
        }

        if let Some(slot) = self.discovered.get_mut(self.discovered_selected) {
            slot.staged = true;
            slot.suggested_alias = alias.clone();
        }
        self.active_model = Some(alias.clone());
        let ctx_txt = item
            .context
            .map(|c| format!(" · ctx {c}"))
            .unwrap_or_default();
        self.status_msg = Some(format!(
            "Staged {alias} ({:.1} GB{ctx_txt}) — press [p] to preview diff",
            item.memory_gb
        ));
        self.refresh_derived();
        true
    }

    pub fn toggle_tier(&mut self, idx: usize) {
        let Some(opt) = self.tier_options.get_mut(idx) else {
            return;
        };
        opt.checked = !opt.checked;
        let yaml_key = opt.yaml_key.clone();
        let checked = opt.checked;

        if let Some(active) = self.active_model.clone() {
            if let Ok(root) = ensure_mapping(&mut self.draft_value) {
                let routing = ensure_map_entry(root, "routing");
                let tiers = ensure_map_entry(routing, "tiers");
                let seq = ensure_seq_entry(tiers, &yaml_key);
                seq.retain(|v| v.as_str() != Some(active.as_str()));
                if checked {
                    seq.push(YamlValue::from(active.as_str()));
                }
            }
            self.status_msg = Some(format!(
                "{} {} tier {}",
                active,
                if checked { "added to" } else { "removed from" },
                yaml_key
            ));
        } else {
            self.status_msg = Some(format!(
                "Default tier {} {}",
                yaml_key,
                if checked { "enabled" } else { "disabled" }
            ));
        }
        self.validate_draft();
    }

    pub fn cycle_active_model(&mut self, delta: isize) {
        if self.model_names.is_empty() {
            return;
        }
        let cur = self
            .active_model
            .as_ref()
            .and_then(|a| self.model_names.iter().position(|n| n == a))
            .unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(self.model_names.len() as isize) as usize;
        self.active_model = Some(self.model_names[next].clone());
        self.placement_selected = 0;
        self.refresh_derived();
    }

    /// (host, backend, model_id) for each placement of the active model —
    /// the rows the [w] placement prune targets (#111).
    pub fn placement_rows(&self) -> Vec<(String, String, String)> {
        let Some(active) = self.active_model.as_deref() else {
            return Vec::new();
        };
        let Some(models) = self.draft_value.get("models").and_then(|v| v.as_mapping()) else {
            return Vec::new();
        };
        let Some(model) = models.get(YamlValue::from(active)).and_then(|v| v.as_mapping())
        else {
            return Vec::new();
        };
        let Some(placements) = model.get(YamlValue::from("placements")).and_then(|v| v.as_sequence())
        else {
            return Vec::new();
        };
        placements
            .iter()
            .map(|p| {
                let field = |k: &str| {
                    p.get(YamlValue::from(k))
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string()
                };
                (field("host"), field("backend"), field("model_id"))
            })
            .collect()
    }

    /// Prune the selected placement (host/backend) of the active model from
    /// the pending edit. Pure edit lives in cluster_edit (#111).
    pub fn prune_selected_placement(&mut self) {
        let Some(active) = self.active_model.clone() else {
            self.status_msg = Some("No active model to prune placements from".into());
            return;
        };
        let rows = self.placement_rows();
        let Some((host, backend, _)) = rows.get(self.placement_selected) else {
            self.status_msg = Some(format!(
                "Model {active} has no selected placement"
            ));
            return;
        };
        match prune_placement_from_value(&mut self.draft_value, &active, host, backend) {
            Ok(()) => {
                self.placement_selected = 0;
                self.status_msg = Some(format!(
                    "Pruned {active} placement {host}/{backend} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Remove the active model (entry + placements + routing refs) from the
    /// pending edit. Pure edit lives in cluster_edit (#111).
    pub fn remove_active_model(&mut self) {
        let Some(active) = self.active_model.clone() else {
            self.status_msg = Some("No model selected to remove".into());
            return;
        };
        match remove_model_from_value(&mut self.draft_value, &active) {
            Ok(()) => {
                self.status_msg = Some(format!(
                    "Removed model {active} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Declared models whose placement `model_id`s are all absent from the
    /// discovered list — ghost/stale audit (#111). Pure data comparison.
    pub fn ghost_models(&self) -> Vec<String> {
        let ids: HashSet<String> = self.discovered.iter().map(|d| d.model_id.clone()).collect();
        ghost_model_names(&self.draft_value, &ids)
    }

    /// Remove the ghost model selected in the audit pane from the pending edit.
    pub fn remove_selected_ghost(&mut self) {
        let ghosts = self.ghost_models();
        let Some(name) = ghosts.get(self.ghost_selected).cloned() else {
            self.status_msg = Some("No ghost model selected".into());
            return;
        };
        match remove_model_from_value(&mut self.draft_value, &name) {
            Ok(()) => {
                self.ghost_selected = 0;
                self.status_msg = Some(format!(
                    "Removed ghost model {name} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// YAML key of the tier slot currently selected in the tier pane —
    /// `fast`/`mid`/`heavy` or the legacy `trivial`/`normal` spelling (#112).
    pub fn selected_tier_key(&self) -> Option<String> {
        self.tier_options
            .get(self.tier_selected)
            .map(|t| t.yaml_key.clone())
    }

    /// Model names in the selected tier, in priority (= fallback) order (#112).
    pub fn tier_members(&self) -> Vec<String> {
        let Some(tier_key) = self.selected_tier_key() else {
            return Vec::new();
        };
        self.draft_value
            .get("routing")
            .and_then(|r| r.get("tiers"))
            .and_then(|t| t.get(YamlValue::from(tier_key.as_str())))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// (name, model count ) per declared routing pool, sorted (#112).
    pub fn pool_rows(&self) -> Vec<(String, usize)> {
        let Some(pools) = self
            .draft_value
            .get("routing")
            .and_then(|r| r.get("pools"))
            .and_then(|p| p.as_mapping())
        else {
            return Vec::new();
        };
        let mut rows: Vec<(String, usize)> = pools
            .iter()
            .filter_map(|(k, v)| {
                let name = k.as_str()?.to_string();
                let count = v
                    .get(YamlValue::from("models"))
                    .and_then(|m| m.as_sequence())
                    .map(|s| s.len())
                    .unwrap_or(0);
                Some((name,count))
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// Model names in the pool selected in the pools pane, in list order (#112).
    pub fn pool_members(&self) -> Vec<String> {
        let rows = self.pool_rows();
        let Some((name, _)) = rows.get(self.pool_selected) else {
            return Vec::new();
        };
        self.draft_value
            .get("routing")
            .and_then(|r| r.get("pools"))
            .and_then(|p| p.get(YamlValue::from(name.as_str())))
            .and_then(|v| v.get(YamlValue::from("models")))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Current `decisioning` mapping: (model, base_url) (#112).
    pub fn decisioning(&self) -> (Option<String>, Option<String>) {
        let dec = self.draft_value.get("decisioning");
        let field = |k: &str| {
            dec.and_then(|d| d.get(YamlValue::from(k)))
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
        };
        (field("model"), field("base_url"))
    }

    /// gateway_url of the active model's first placement — the suggested
    /// decisioning base_url when the user picks a model (#112).
    fn active_model_gateway(&self) -> Option<String> {
        let active = self.active_model.as_deref()?;
        let models = self.draft_value.get("models").and_then(|v| v.as_mapping())?;
        let placements = models
            .get(YamlValue::from(active))?
            .get(YamlValue::from("placements"))
            .and_then(|v| v.as_sequence())?;
        // Resolve through the first placement: an inline gateway_url wins,
        // otherwise look the host/backend up in the hosts table.
        let p = placements.first()?;
        if let Some(url) = p
            .get(YamlValue::from("gateway_url"))
            .and_then(|v| v.as_str())
        {
            return Some(url.to_string());
        }
        let host = p.get(YamlValue::from("host")).and_then(|v| v.as_str())?;
        let backend = p.get(YamlValue::from("backend")).and_then(|v| v.as_str())?;
        self.draft_value
            .get("hosts")
            .and_then(|h| h.get(YamlValue::from(host)))
            .and_then(|h| h.get(YamlValue::from("backend")))
            .and_then(|b| b.get(YamlValue::from(backend)))
            .and_then(|b| b.get(YamlValue::from("gateway_url")))
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
    }

    /// Pick the active model as the decisioning model; base_url is suggested
    /// from its gateway URL. Pure edit lives in cluster_edit (#112).
    pub fn set_decisioning_model(&mut self) {
        let Some(active) = self.active_model.clone() else {
            self.status_msg = Some("No active model to set for decisioning".into());
            return;
        };
        let base_url = self.active_model_gateway();
        match set_decisioning_from_value(
            &mut self.draft_value,
            Some(active.as_str()),
            base_url.as_deref(),
        ) {
            Ok(()) => {
                self.decisioning_selected = 0;
                self.status_msg = Some(format!(
                    "decisioning model → {active} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Clear `decisioning` entirely — routing falls back to the heuristic
    ///  classifier (#112).
    pub fn clear_decisioning(&mut self) {
        match set_decisioning_from_value(&mut self.draft_value, None, None) {
            Ok(()) => {
                self.status_msg =
                    Some("decisioning cleared — heuristic routing only".to_string());
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Add or remove the active model in the focused tier's member list
    /// (#112). Pure edits live in cluster_edit.
    pub fn toggle_tier_member(&mut self) {
        let Some(tier_key) = self.selected_tier_key() else {
            return;
        };
        let Some(active) = self.active_model.clone() else {
            self.status_msg = Some("No active model for the tier edit".into());
            return;
        };
        let members = self.tier_members();
        let result = if members.contains(&active) {
            remove_tier_model_from_value(&mut self.draft_value, &tier_key, &active)
        } else {
            add_tier_model_from_value(&mut self.draft_value, &tier_key, &active)
        };
        match result {
            Ok(()) => self.status_msg = Some(format!(
                "{active} {} tier {tier_key} — press [p] to preview diff",
                if members.contains(&active) { "removed from" } else { "added to" }
            )),
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Move the selected member of the focused tier up/down the priority
    /// order (= fallback chain) (#112).
    pub fn move_tier_member(&mut self, up: bool) {
        let Some(tier_key) = self.selected_tier_key() else {
            return;
        };
        let members = self.tier_members();
        let Some(model) = members.get(self.tier_member_selected).cloned() else {
            self.status_msg = Some(format!("Tier {tier_key} has no models to reorder"));
            return;
        };
        match move_tier_model_from_value(&mut self.draft_value, &tier_key, &model, up) {
            Ok(()) => {
                self.tier_member_selected = self.tier_member_selected.saturating_add(if up { 0 } else { 1 });
                self.status_msg = Some(format!(
                    "tier {tier_key}: {model} moved {}",
                    if up { "up" } else { "down" }
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Remove the selected member from the focused tier (#112).
    pub fn remove_tier_member(&mut self) {
        let Some(tier_key) = self.selected_tier_key() else {
            return;
        };
        let members = self.tier_members();
        let Some(model) = members.get(self.tier_member_selected).cloned() else {
            self.status_msg = Some(format!("Tier {tier_key} has no models to remove"));
            return;
        };
        match remove_tier_model_from_value(&mut self.draft_value, &tier_key, &model) {
            Ok(()) => {
                self.tier_member_selected = self.tier_member_selected.min(members.len() - 2);
                self.status_msg = Some(format!(
                    "tier {tier_key}: removed {model} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Start the inline prompt for a new routing pool name (#112).
    pub fn begin_pool_create(&mut self) {
        self.text_input = Some((TextInputKind::PoolName, String::new()));
        self.status_msg = Some("New pool name (Enter applies, Esc cancels)".into());
    }

    /// Start the inline prompt for `decisioning.base_url`; empty clears the
    /// whole decisioning block (#112).
    pub fn begin_base_url_edit(&mut self) {
        let (_, base_url) = self.decisioning();
        self.text_input = Some((TextInputKind::DecisioningBaseUrl, base_url.unwrap_or_default()));
        self.status_msg =
            Some("decisioning base_url — http(s) URL, empty clears (Enter/Esc)".into());
    }

    /// Apply the inline text prompt (#112/#113). Pool names validate non-empty /
    /// whitespace-free; base_url validates as http(s) or clears when empty.
    /// Host/backend creates are multi-step chains: each step stashes its
    /// answer in `prompt_context` and re-opens the prompt for the next field.
    pub fn finish_text_input(&mut self, commit: bool) {
        let Some((kind, buffer)) = self.text_input.take() else {
            return;
        };
        if !commit {
            self.prompt_context = None;
            self.status_msg = Some("Input cancelled".into());
            return;
        }
        let text = buffer.trim().to_string();
        let result = match kind {
            TextInputKind::PoolName => {
                if text.is_empty() {
                    Err(anyhow!("pool name must not be empty"))
                } else {
                    create_pool_from_value(&mut self.draft_value, &text)
                }
            }
            TextInputKind::DecisioningBaseUrl => {
                let (model, _) = self.decisioning();
                if text.is_empty() {
                    // Empty base_url clears decisioning back to heuristic-only.
                    set_decisioning_from_value(&mut self.draft_value, None, None)
                } else {
                    let Some(model) = model else {
                        return self.set_status_err(
                            "set a decisioning model first ([Enter] on a model row)",
                        );
                    };
                    set_decisioning_from_value(
                        &mut self.draft_value,
                        Some(model.as_str()),
                        Some(text.as_str()),
                    )
                }
            }
            TextInputKind::HostName => {
                if text.is_empty() {
                    Err(anyhow!("host name must not be empty"))
                } else {
                    self.prompt_context = Some((text, String::new(), String::new()));
                    self.text_input = Some((TextInputKind::HostOs, String::new()));
                    self.status_msg =
                        Some("Host os (e.g. macos, linux) — Enter next, Esc cancels".into());
                    return;
                }
            }
            TextInputKind::HostOs => {
                let Some((name, _, _)) = self.prompt_context.take() else {
                    return;
                };
                if text.is_empty() {
                    self.prompt_context = Some((name, String::new(), String::new()));
                    self.text_input = Some((TextInputKind::HostOs, String::new()));
                    self.status_msg = Some("Host os must not be empty — retry or Esc".into());
                    return;
                }
                self.prompt_context = Some((name, text, String::new()));
                self.text_input = Some((TextInputKind::HostMemoryGb, String::new()));
                self.status_msg =
                    Some("Host memory_gb (GB, > 0) — Enter applies, Esc cancels".into());
                return;
            }
            TextInputKind::HostMemoryGb => {
                let Some((name, os, _)) = self.prompt_context.take() else {
                    return;
                };
                let parsed: Result<f64, _> = text.parse();
                match parsed {
                    Ok(mem) => create_host_from_value(&mut self.draft_value, &name, &os, mem),
                    Err(_) => Err(anyhow!(
                        "host '{name}' memory_gb must be a number (GB), got '{text}'"
                    )),
                }
            }
            TextInputKind::BackendName => {
                let Some((host, _, _)) = self.prompt_context.as_ref() else {
                    return;
                };
                if text.is_empty() {
                    Err(anyhow!("backend name must not be empty"))
                } else if text.chars().any(char::is_whitespace) {
                    Err(anyhow!(
                        "backend name '{text}' on host '{host}' must not contain whitespace"
                    ))
                } else {
                    self.prompt_context = Some((host.clone(), text, String::new()));
                    self.text_input = Some((TextInputKind::BackendUrl, String::new()));
                    self.status_msg = Some(
                        "Engine URL (http(s), e.g. http://127.0.0.1:8000) — Enter applies, Esc cancels"
                            .into(),
                    );
                    return;
                }
            }
            TextInputKind::BackendUrl => {
                let Some((host, backend, _)) = self.prompt_context.take() else {
                    return;
                };
                add_backend_from_value(&mut self.draft_value, &host, &backend, &text)
            }
            TextInputKind::BackendField => {
                let Some((host, backend, field)) = self.prompt_context.take() else {
                    return;
                };
                set_backend_field_from_value(&mut self.draft_value, &host, &backend, &field, &text)
            }
            TextInputKind::HostMemory => {
                let Some((host, _, _)) = self.prompt_context.take() else {
                    return;
                };
                let parsed: Result<f64, _> = text.parse();
                match parsed {
                    Ok(mem) => set_host_memory_from_value(&mut self.draft_value, &host, mem),
                    Err(_) => Err(anyhow!(
                        "host '{host}' memory_gb must be a number (GB), got '{text}'"
                    )),
                }
            }
            TextInputKind::HostCeiling => {
                let Some((host, _, _)) = self.prompt_context.take() else {
                    return;
                };
                if text.is_empty() {
                    set_host_ceiling_from_value(&mut self.draft_value, &host, None)
                } else {
                    match text.parse::<f64>() {
                        Ok(c) => set_host_ceiling_from_value(&mut self.draft_value, &host, Some(c)),
                        Err(_) => Err(anyhow!(
                            "host '{host}' ceiling_gb must be a number (GB) or empty, got '{text}'"
                        )),
                    }
                }
            }
            // Policy knobs (#114): empty text removes the key so the schema
            // default applies again; the pure fn validates the range/type.
            TextInputKind::PolicyKnob => {
                let Some((key, _, _)) = self.prompt_context.take() else {
                    return;
                };
                set_policy_knob_from_value(&mut self.draft_value, &key, &text)
            }
            // Warm-standby minutes (#114): empty removes the entry; any
            // applied value normalizes the policy to `{model: minutes}`.
            TextInputKind::WarmStandbyMinutes => {
                let Some((model, _, _)) = self.prompt_context.take() else {
                    return;
                };
                if text.is_empty() {
                    remove_warm_standby_model_from_value(&mut self.draft_value, &model)
                } else {
                    match text.parse::<f64>() {
                        Ok(m) => {
                            set_warm_standby_minutes_from_value(&mut self.draft_value, &model, m)
                        }
                        Err(_) => Err(anyhow!(
                            "warm_standby {model}: minutes must be a number or empty, got '{text}'"
                        )),
                    }
                }
            }
            // wait_ms value step (#114): empty removes the entry.
            TextInputKind::WaitMs => {
                let Some((name, _, _)) = self.prompt_context.take() else {
                    return;
                };
                set_wait_ms_from_value(&mut self.draft_value, &name, &text)
            }
            // wait_ms name step (#114): validates the row exists as a tier
            // or declared model before the value prompt opens; the pure fn
            // re-validates on apply.
            TextInputKind::WaitMsName => {
                if text.is_empty() {
                    Err(anyhow!("wait_ms name must not be empty"))
                } else if text.chars().any(char::is_whitespace) {
                    Err(anyhow!("wait_ms name '{text}' must not contain whitespace"))
                } else if text != "default"
                    && !crate::cluster_edit::TIER_SLOTS.contains(&text.as_str())
                    && !self.model_names.contains(&text)
                {
                    Err(anyhow!(
                        "wait_ms '{text}' must be 'default', a tier ({}), or a declared model",
                        crate::cluster_edit::TIER_SLOTS.join(", ")
                    ))
                } else {
                    self.prompt_context = Some((text, String::new(), String::new()));
                    self.text_input = Some((TextInputKind::WaitMs, String::new()));
                    self.status_msg = Some(
                        "wait_ms value (positive ms; empty removes) — Enter applies, Esc cancels"
                            .into(),
                    );
                    return;
                }
            }
        };
        match result {
            Ok(()) => self.status_msg = Some(format!(
                "{kind:?} applied: {text} — press [p] to preview diff"
            )),
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    fn set_status_err(&mut self, msg: &str) {
        self.text_input = None;
        self.status_msg = Some(msg.to_string());
    }

    /// Delete the pool selected in the pools pane (#112).
    pub fn delete_selected_pool(&mut self) {
        let rows = self.pool_rows();
        let Some((name, _)) = rows.get(self.pool_selected) else {
            self.status_msg = Some("No routing pool selected".into());
            return;
        };
        match delete_pool_from_value(&mut self.draft_value, name) {
            Ok(()) => {
                self.pool_selected = self.pool_selected.min(rows.len().saturating_sub(2));
                self.pool_member_selected = 0;
                self.status_msg = Some(format!(
                    "Deleted routing pool {name} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Add or remove the active model in the selected pool (#112).
    pub fn toggle_pool_member(&mut self) {
        let rows = self.pool_rows();
        let Some((name, _)) = rows.get(self.pool_selected) else {
            self.status_msg = Some("No routing pool selected".into());
            return;
        };
        let Some(active) = self.active_model.clone() else {
            self.status_msg = Some("No active model for the pool edit".into());
            return;
        };
        let members = self.pool_members();
        let contained = members.contains(&active);
        let result = if contained {
            remove_pool_model_from_value(&mut self.draft_value, name, &active)
        } else {
            add_pool_model_from_value(&mut self.draft_value, name, &active)
        };
        match result {
            Ok(()) => self.status_msg = Some(format!(
                "{active} {} pool {name} — press [p] to preview diff",
                if contained { "removed from" } else { "added to" }
            )),
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Remove the selected member row from the selected pool (#112).
    pub fn remove_pool_member(&mut self) {
        let rows = self.pool_rows();
        let Some((name, _)) = rows.get(self.pool_selected) else {
            self.status_msg = Some("No routing pool selected".into());
            return;
        };
        let members = self.pool_members();
        let Some(model) = members.get(self.pool_member_selected).cloned() else {
            self.status_msg = Some(format!("Pool {name} has no members to remove"));
            return;
        };
        match remove_pool_model_from_value(&mut self.draft_value, name, &model) {
            Ok(()) => {
                self.pool_member_selected = self.pool_member_selected.min(members.len().saturating_sub(2));
                self.status_msg = Some(format!(
                    "pool {name}: removed {model} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// (name, os, memory_gb) per configured host, in draft order (#113).
    pub fn host_rows(&self) -> Vec<(String, String, f64)> {
        let Some(hosts) = self.draft_value.get("hosts").and_then(|h| h.as_mapping()) else {
            return Vec::new();
        };
        hosts
            .iter()
            .filter_map(|(k, v)| {
                let name = k.as_str()?.to_string();
                let hmap = v.as_mapping()?;
                let os = hmap
                    .get(YamlValue::from("os"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string();
                let mem = hmap
                    .get(YamlValue::from("memory_gb"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                Some((name, os, mem))
            })
            .collect()
    }

    /// Selected host name in the hosts pane (#113).
    pub fn selected_host(&self) -> Option<String> {
        self.host_rows().get(self.host_selected).map(|(n, _, _)| n.clone())
    }

    /// (backend, gateway_url, control_url) rows of the selected host (#113).
    pub fn host_backend_rows(&self) -> Vec<(String, String, String)> {
        let Some(host) = self.selected_host() else {
            return Vec::new();
        };
        let Some(backends) = self
            .draft_value
            .get("hosts")
            .and_then(|h| h.get(YamlValue::from(host.as_str())))
            .and_then(|h| h.get(YamlValue::from("backend")))
            .and_then(|v| v.as_mapping())
        else {
            return Vec::new();
        };
        backends
            .iter()
            .filter_map(|(k, v)| {
                let name = k.as_str()?.to_string();
                let bmap = v.as_mapping()?;
                let field = |key: &str| {
                    bmap.get(YamlValue::from(key))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                Some((name, field("gateway_url"), field("control_url")))
            })
            .collect()
    }

    /// Backend names of the selected host (#113).
    pub fn host_backend_names(&self) -> Vec<String> {
        self.host_backend_rows()
            .into_iter()
            .map(|(n, _, _)| n)
            .collect()
    }

    /// Selected backend name of the focused host (#113).
    pub fn selected_backend(&self) -> Option<String> {
        self.host_backend_rows()
            .get(self.backend_selected)
            .map(|(n, _, _)| n.clone())
    }

    /// Current value of one backend scalar field, for prompt pre-fill (#113).
    pub fn backend_field_value(&self, field: &str) -> String {
        let (Some(host), Some(backend)) = (self.selected_host(), self.selected_backend()) else {
            return String::new();
        };
        self.draft_value
            .get("hosts")
            .and_then(|h| h.get(YamlValue::from(host.as_str())))
            .and_then(|h| h.get(YamlValue::from("backend")))
            .and_then(|b| b.get(YamlValue::from(backend.as_str())))
            .and_then(|v| v.get(YamlValue::from(field)))
            .map(|v| match v {
                YamlValue::String(s) => s.clone(),
                other => serde_yaml_ng::to_string(other)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            })
            .unwrap_or_default()
    }

    /// Generate the CLI command line for a node-lifecycle action on `host`
    /// (#113). The TUI displays these for the user to copy — it never makes
    /// control-plane calls itself.
    pub fn node_lifecycle_command(action: &str, host: &str) -> String {
        format!("cuttle node {action} {host}")
    }

    /// Show the generated `cuttle node probe` line for the selected host (#113).
    pub fn show_node_probe_command(&mut self) {
        let Some(host) = self.selected_host() else {
            self.status_msg = Some("No host selected".into());
            return;
        };
        let cmd = Self::node_lifecycle_command("probe", &host);
        self.lifecycle_command = Some(cmd.clone());
        self.status_msg = Some(cmd);
    }

    /// Show the generated `cuttle node remove` line for the selected host (#113).
    pub fn show_node_remove_command(&mut self) {
        let Some(host) = self.selected_host() else {
            self.status_msg = Some("No host selected".into());
            return;
        };
        let cmd = Self::node_lifecycle_command("remove", &host);
        self.lifecycle_command = Some(cmd.clone());
        self.status_msg = Some(cmd);
    }

    /// Start the host-create prompt chain: name → os → memory_gb (#113).
    pub fn begin_host_create(&mut self) {
        self.prompt_context = None;
        self.text_input = Some((TextInputKind::HostName, String::new()));
        self.status_msg =
            Some("New host name (Enter next, Esc cancels)".into());
    }

    /// Start the backend-create prompt chain: name → engine URL (#113).
    /// Backend names are free-form (the schema accepts any name); known
    /// kinds: omlx, vllm, ollama, lmstudio, llama_swap, mtplx, supervised.
    pub fn begin_backend_create(&mut self) {
        let Some(host) = self.selected_host() else {
            self.status_msg = Some("No host selected".into());
            return;
        };
        self.prompt_context = Some((host, String::new(), String::new()));
        self.text_input = Some((TextInputKind::BackendName, String::new()));
        self.status_msg = Some("New backend name on host (Enter next, Esc cancels)".into());
    }

    /// Start the edit prompt for one backend scalar field (#113).
    pub fn begin_backend_field_edit(&mut self, field: &str) {
        let (Some(host), Some(backend)) = (self.selected_host(), self.selected_backend()) else {
            self.status_msg = Some("No backend selected".into());
            return;
        };
        let current = self.backend_field_value(field);
        let label = format!("{host}/{backend}.{field}");
        self.prompt_context = Some((host, backend.to_string(), field.to_string()));
        self.text_input = Some((TextInputKind::BackendField, current));
        self.status_msg = Some(format!(
            "{label} — Enter applies, empty clears where allowed, Esc cancels"
        ));
    }

    /// Start the host memory_gb edit prompt (#113).
    pub fn begin_host_memory_edit(&mut self) {
        let Some(host) = self.selected_host() else {
            self.status_msg = Some("No host selected".into());
            return;
        };
        let current = self
            .host_rows()
            .get(self.host_selected)
            .map(|(_, _, mem)| format!("{mem}"))
            .unwrap_or_default();
        self.prompt_context = Some((host, String::new(), String::new()));
        self.text_input = Some((TextInputKind::HostMemory, current));
        self.status_msg =
            Some("host memory_gb (GB, > 0) — Enter applies, Esc cancels".into());
    }

    /// Start the host ceiling_gb edit prompt; empty clears the ceiling (#113).
    pub fn begin_host_ceiling_edit(&mut self) {
        let Some(host) = self.selected_host() else {
            self.status_msg = Some("No host selected".into());
            return;
        };
        let current = self
            .draft_value
            .get("hosts")
            .and_then(|h| h.get(YamlValue::from(host.as_str())))
            .and_then(|h| h.get(YamlValue::from("ceiling_gb")))
            .map(|v| {
                serde_yaml_ng::to_string(v)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        self.prompt_context = Some((host, String::new(), String::new()));
        self.text_input = Some((TextInputKind::HostCeiling, current));
        self.status_msg =
            Some("host ceiling_gb (GB; empty clears) — Enter applies, Esc cancels".into());
    }

    // ---- policy editor pane (#114) ----

    /// Rows of the current policy-editor region (#114): knob rows are the
    /// fixed `POLICY_KNOBS` list; warm-standby and wait_ms rows come from
    /// the draft tree.
    pub fn policy_editor_rows(&self) -> usize {
        match self.policy_editor_region {
            PolicyEditorRegion::Knobs => POLICY_KNOBS.len(),
            PolicyEditorRegion::WarmStandby => warm_standby_rows(&self.draft_value).1.len(),
            PolicyEditorRegion::WaitMs => wait_ms_rows(&self.draft_value).len(),
        }
    }

    /// Current `routing.policy` scalar value rendered for the prompt
    /// prefill (#114). Missing keys prefill empty: submitting empty keeps
    /// the key absent (schema default).
    pub fn policy_knob_value(&self, key: &str) -> String {
        self.draft_value
            .get("routing")
            .and_then(|r| r.get("policy"))
            .and_then(|p| p.get(YamlValue::from(key)))
            .map(|v| match v {
                YamlValue::Bool(b) => b.to_string(),
                other => serde_yaml_ng::to_string(other)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            })
            .unwrap_or_default()
    }

    /// Start editing the selected policy knob (#114). Bool knobs toggle in
    /// place; the rest open a text prompt where empty removes the key.
    pub fn begin_policy_knob_edit(&mut self) {
        let Some(&key) = POLICY_KNOBS.get(self.policy_editor_selected) else {
            self.status_msg = Some("No policy knob selected".into());
            return;
        };
        if matches!(key, "direct_local_proxy" | "fail_open") {
            self.toggle_policy_bool_knob(key);
            return;
        }
        let current = self.policy_knob_value(key);
        self.prompt_context = Some((key.to_string(), String::new(), String::new()));
        self.text_input = Some((TextInputKind::PolicyKnob, current));
        self.status_msg = Some(format!(
            "{key} (empty removes the key) — Enter applies, Esc cancels"
        ));
    }

    /// Flip a bool policy knob in place (#114): absent defaults to false,
    /// so the first toggle always writes `true`.
    fn toggle_policy_bool_knob(&mut self, key: &str) {
        let next = !matches!(
            self.draft_value
                .get("routing")
                .and_then(|r| r.get("policy"))
                .and_then(|p| p.get(YamlValue::from(key))),
            Some(YamlValue::Bool(true))
        );
        let text = if next { "true" } else { "false" };
        match set_policy_knob_from_value(&mut self.draft_value, key, text) {
            Ok(()) => {
                self.status_msg = Some(format!("{key} = {text} — press [p] to preview diff"));
                self.refresh_derived();
            }
            Err(e) => self.set_status_err(&e.to_string()),
        }
    }

    /// Warm-standby rows of the draft (#114): (model, minutes) plus the yaml
    /// key they live under. List/`{models: [...]}` forms carry no explicit
    /// minutes until edited.
    pub fn warm_standby_editor_rows(&self) -> (Option<String>, Vec<(String, Option<f64>)>) {
        warm_standby_rows(&self.draft_value)
    }

    /// Wait_ms rows of the draft (#114), `default` first.
    pub fn wait_ms_editor_rows(&self) -> Vec<(String, u64)> {
        wait_ms_rows(&self.draft_value)
    }

    /// Edit the selected warm-standby window (#114): prefill the current
    /// minutes (or the default window for list-form rows) and normalize to
    /// the `{model: minutes}` mapping on apply.
    pub fn begin_warm_standby_edit(&mut self) {
        let (_, rows) = self.warm_standby_editor_rows();
        let Some((model, minutes)) = rows.get(self.policy_editor_selected).cloned() else {
            self.status_msg = Some("No warm-standby row selected".into());
            return;
        };
        let current = minutes
            .map(|m| m.to_string())
            .unwrap_or_else(|| crate::cluster_edit::WARM_STANDBY_DEFAULT_MINUTES.to_string());
        self.prompt_context = Some((model, String::new(), String::new()));
        self.text_input = Some((TextInputKind::WarmStandbyMinutes, current));
        self.status_msg = Some(
            "warm-standby minutes (empty removes the entry) — Enter applies, Esc cancels".into(),
        );
    }

    /// Remove the selected warm-standby entry (#114); removing the last
    /// entry removes the whole key.
    pub fn remove_warm_standby_selected(&mut self) {
        let (_, rows) = self.warm_standby_editor_rows();
        let Some((model, _)) = rows.get(self.policy_editor_selected).cloned() else {
            self.status_msg = Some("No warm-standby row selected".into());
            return;
        };
        match remove_warm_standby_model_from_value(&mut self.draft_value, &model) {
            Ok(()) => {
                let (_, rows) = self.warm_standby_editor_rows();
                self.policy_editor_selected =
                    self.policy_editor_selected.min(rows.len().saturating_sub(1));
                self.status_msg = Some(format!(
                    "warm_standby {model} removed — press [p] to preview diff"
                ));
                self.refresh_derived();
            }
            Err(e) => self.set_status_err(&e.to_string()),
        }
    }

    /// Edit the selected wait_ms entry (#114): prefill the current ms; empty
    /// removes the entry.
    pub fn begin_wait_ms_edit(&mut self) {
        let rows = self.wait_ms_editor_rows();
        let Some((name, ms)) = rows.get(self.policy_editor_selected).cloned() else {
            self.status_msg = Some("No wait_ms row selected".into());
            return;
        };
        self.prompt_context = Some((name, String::new(), String::new()));
        self.text_input = Some((TextInputKind::WaitMs, ms.to_string()));
        self.status_msg = Some(
            "wait_ms (positive ms; empty removes the entry) — Enter applies, Esc cancels".into(),
        );
    }

    /// Remove the selected wait_ms entry (#114); removing the last entry
    /// removes the whole `wait_ms` key.
    pub fn remove_wait_ms_selected(&mut self) {
        let rows = self.wait_ms_editor_rows();
        let Some((name, _)) = rows.get(self.policy_editor_selected).cloned() else {
            self.status_msg = Some("No wait_ms row selected".into());
            return;
        };
        match set_wait_ms_from_value(&mut self.draft_value, &name, "") {
            Ok(()) => {
                let rows = self.wait_ms_editor_rows();
                self.policy_editor_selected =
                    self.policy_editor_selected.min(rows.len().saturating_sub(1));
                self.status_msg = Some(format!(
                    "wait_ms {name} removed — press [p] to preview diff"
                ));
                self.refresh_derived();
            }
            Err(e) => self.set_status_err(&e.to_string()),
        }
    }

    /// Add a wait_ms entry for a model/tier/`default` name (#114): two-step
    /// chain, name → positive ms. Unknown names are refused by the pure fn.
    pub fn begin_wait_ms_create(&mut self) {
        self.prompt_context = Some((String::new(), String::new(), String::new()));
        self.text_input = Some((TextInputKind::WaitMsName, String::new()));
        self.status_msg = Some(
            "wait_ms name ('default', a tier, or a model) — Enter, Esc cancels".into(),
        );
    }

    /// Delete the host selected in the hosts pane; refused while placements
    /// still pin/select it (#113). Pure edit lives in cluster_edit.
    pub fn delete_selected_host(&mut self) {
        let Some(name) = self.selected_host() else {
            self.status_msg = Some("No host selected".into());
            return;
        };
        match delete_host_from_value(&mut self.draft_value, &name) {
            Ok(()) => {
                self.host_selected = self.host_selected.min(self.host_rows().len().saturating_sub(1));
                self.backend_selected = 0;
                self.backend_field_selected = 0;
                self.hosts_region = HostsRegion::Hosts;
                self.status_msg = Some(format!(
                    "Deleted host {name} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    /// Delete the backend selected under the focused host; refused while any
    /// placement references the host+backend pair (#113).
    pub fn delete_selected_backend(&mut self) {
        let (Some(host), Some(backend)) = (self.selected_host(), self.selected_backend()) else {
            self.status_msg = Some("No backend selected".into());
            return;
        };
        match delete_backend_from_value(&mut self.draft_value, &host, &backend) {
            Ok(()) => {
                self.backend_selected =
                    self.backend_selected.min(self.host_backend_names().len().saturating_sub(1));
                self.backend_field_selected = 0;
                self.hosts_region = HostsRegion::Hosts;
                self.status_msg = Some(format!(
                    "Deleted backend {host}/{backend} — press [p] to preview diff"
                ));
            }
            Err(e) => self.status_msg = Some(e.to_string()),
        }
        self.refresh_derived();
    }

    pub fn step_policy(&mut self, delta_sign: isize) {
        let rows = self.policy_rows();
        let Some(row) = rows.get(self.policy_selected).cloned() else {
            return;
        };
        let Ok(root) = ensure_mapping(&mut self.draft_value) else {
            return;
        };
        match row {
            PolicyRow::IdleMinutes(cur) => {
                let step = if delta_sign >= 0 { 5.0 } else { -5.0 };
                let next = (cur + step).clamp(1.0, 240.0);
                let routing = ensure_map_entry(root, "routing");
                let policy = ensure_map_entry(routing, "policy");
                policy.insert(YamlValue::from("idle_minutes"), YamlValue::from(next as i64));
                self.status_msg = Some(format!("idle_minutes -> {:.0}m", next));
            }
            PolicyRow::HeadroomGb(cur) => {
                let step = if delta_sign >= 0 { 2.0 } else { -2.0 };
                let next = (cur + step).clamp(0.0, 128.0);
                let routing = ensure_map_entry(root, "routing");
                let policy = ensure_map_entry(routing, "policy");
                policy.insert(YamlValue::from("headroom_gb"), YamlValue::from(next as i64));
                self.status_msg = Some(format!("headroom_gb -> {:.0} GB", next));
            }
            PolicyRow::HostCeiling {
                host,
                ceiling_gb,
                memory_gb,
                ..
            } => {
                let step = if delta_sign >= 0 { 4.0 } else { -4.0 };
                let next = (ceiling_gb + step).clamp(4.0, memory_gb.max(4.0));
                let hosts = ensure_map_entry(root, "hosts");
                let hmap = ensure_map_entry(hosts, &host);
                hmap.insert(YamlValue::from("ceiling_gb"), YamlValue::from(next));
                self.status_msg = Some(format!("{host}.ceiling_gb -> {next:.0} GB"));
            }
        }
        self.validate_draft();
    }

    pub fn reset_draft(&mut self) {
        if let Ok(parsed) = serde_yaml_ng::from_str::<YamlValue>(&self.original_yaml) {
            self.draft_value = parsed;
            for d in &mut self.discovered {
                d.staged =
                    placement_tracked_in_yaml(&self.draft_value, &d.host, &d.backend, &d.model_id);
            }
            self.status_msg = Some("Draft reset to disk cluster.yaml".into());
            self.save_error = None;
            self.refresh_derived();
        }
    }

    pub fn draft_yaml(&self) -> String {
        crate::cluster_edit::edited_text(&self.original_yaml, &self.draft_value)
            .unwrap_or_else(|_| serde_yaml_ng::to_string(&self.draft_value).unwrap_or_default())
    }

    pub fn has_pending_changes(&self) -> bool {
        self.original_yaml.trim() != self.draft_yaml().trim()
    }

    pub fn compute_diff(&self) -> Vec<DiffLine> {
        let draft = self.draft_yaml();
        unified_line_diff(&self.original_yaml, &draft, 3)
    }

    pub fn open_diff_preview(&mut self) {
        self.validate_draft();
        self.diff_scroll = 0;
        self.save_error = None;
        self.stage = AuthorStage::DiffPreview;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<AuthorCommand> {
        // Inline text prompt (#112) swallows every key while open.
        if matches!(self.stage, AuthorStage::Workspace) && self.text_input.is_some() {
            match key.code {
                KeyCode::Esc => self.finish_text_input(false),
                KeyCode::Enter => self.finish_text_input(true),
                KeyCode::Backspace => {
                    if let Some((_, buf)) = self.text_input.as_mut() {
                        buf.pop();
                    }
                }
                KeyCode::Char(c) => {
                    if let Some((_, buf)) = self.text_input.as_mut() {
                        buf.push(c);
                    }
                }
                _ => {}
            }
            return None;
        }
        match self.stage {
            AuthorStage::Applying => {
                if key.code == KeyCode::Esc {
                    return Some(AuthorCommand::Close);
                }
                None
            }
            AuthorStage::Saved => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => Some(AuthorCommand::Close),
                _ => None,
            },
            AuthorStage::DiffPreview => match key.code {
                KeyCode::Esc | KeyCode::Char('b') => {
                    self.stage = AuthorStage::Workspace;
                    None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.diff_scroll = self.diff_scroll.saturating_sub(1);
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max_scroll = self.compute_diff().len().saturating_sub(1);
                    self.diff_scroll = (self.diff_scroll + 1).min(max_scroll);
                    None
                }
                KeyCode::PageUp => {
                    self.diff_scroll = self.diff_scroll.saturating_sub(10);
                    None
                }
                KeyCode::PageDown => {
                    let max_scroll = self.compute_diff().len().saturating_sub(1);
                    self.diff_scroll = (self.diff_scroll + 10).min(max_scroll);
                    None
                }
                KeyCode::Enter | KeyCode::Char('y') => {
                    self.validate_draft();
                    if !self.validation_errors.is_empty() {
                        self.save_error = Some("Fix validation errors before saving".into());
                        return None;
                    }
                    if !self.preflight_findings.is_empty() {
                        self.save_error = Some(
                            "Resolve fit warnings (preflight failed) before saving".into(),
                        );
                        return None;
                    }
                    let Some(path) = self.cluster_path.clone() else {
                        self.save_error =
                            Some("No cluster.yaml path attached (demo/view-only mode)".into());
                        return None;
                    };
                    self.stage = AuthorStage::Applying;
                    self.save_error = None;
                    Some(AuthorCommand::SaveAndApply {
                        cluster_path: path,
                        draft_value: AuthorDraft {
                            revision: crate::cluster_edit::revision(&self.original_yaml),
                            text: self.draft_yaml(),
                        },
                        summary: "tui authoring update".to_string(),
                    })
                }
                _ => None,
            },
            AuthorStage::Workspace => match key.code {
                KeyCode::Esc => {
                    match self.focus {
                        // Ghosts/Pools/Decisioning/Hosts/PolicyEditor are
                        // inspection panes: Esc backs out instead of closing
                        // the modal (#111/#112/#113/#114).
                        AuthorFocus::Ghosts
                        | AuthorFocus::Pools
                        | AuthorFocus::Decisioning
                        | AuthorFocus::Hosts
                        | AuthorFocus::PolicyEditor => {
                            self.focus = AuthorFocus::Tiers;
                        }
                        _ => return Some(AuthorCommand::Close),
                    }
                    None
                }
                KeyCode::Char('d') => {
                    self.focus = AuthorFocus::Discovered;
                    self.loading_discovery = true;
                    Some(AuthorCommand::RefreshDiscovery)
                }
                KeyCode::Char('p') => {
                    self.open_diff_preview();
                    None
                }
                KeyCode::Char('r') => {
                    self.reset_draft();
                    None
                }
                KeyCode::Tab => {
                    self.focus = match self.focus {
                        AuthorFocus::Discovered => AuthorFocus::Tiers,
                        AuthorFocus::Tiers => AuthorFocus::Policy,
                        AuthorFocus::Policy => AuthorFocus::Ghosts,
                        AuthorFocus::Ghosts => AuthorFocus::Pools,
                        AuthorFocus::Pools => AuthorFocus::Decisioning,
                        AuthorFocus::Decisioning => AuthorFocus::Hosts,
                        AuthorFocus::Hosts => AuthorFocus::PolicyEditor,
                        AuthorFocus::PolicyEditor => AuthorFocus::Discovered,
                    };
                    None
                }
                KeyCode::BackTab => {
                    self.focus = match self.focus {
                        AuthorFocus::Discovered => AuthorFocus::PolicyEditor,
                        AuthorFocus::Tiers => AuthorFocus::Discovered,
                        AuthorFocus::Policy => AuthorFocus::Tiers,
                        AuthorFocus::Ghosts => AuthorFocus::Policy,
                        AuthorFocus::Pools => AuthorFocus::Ghosts,
                        AuthorFocus::Decisioning => AuthorFocus::Pools,
                        AuthorFocus::Hosts => AuthorFocus::Decisioning,
                        AuthorFocus::PolicyEditor => AuthorFocus::Hosts,
                    };
                    None
                }
                KeyCode::Char('1') => {
                    self.toggle_tier(0);
                    None
                }
                KeyCode::Char('2') => {
                    self.toggle_tier(1);
                    None
                }
                KeyCode::Char('3') => {
                    self.toggle_tier(2);
                    None
                }
                KeyCode::Char('[') => {
                    self.cycle_active_model(-1);
                    None
                }
                KeyCode::Char(']') => {
                    self.cycle_active_model(1);
                    None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    match self.focus {
                        AuthorFocus::Discovered => {
                            self.discovered_selected = self.discovered_selected.saturating_sub(1);
                        }
                        AuthorFocus::Tiers => {
                            self.tier_selected = self.tier_selected.saturating_sub(1);
                        }
                        AuthorFocus::Policy => {
                            self.policy_selected = self.policy_selected.saturating_sub(1);
                        }
                        AuthorFocus::Ghosts => {
                            self.ghost_selected = self.ghost_selected.saturating_sub(1);
                        }
                        AuthorFocus::Pools => {
                            // Pools pane: ↓ enters the member list; ↑ backs out
                            // to the pool rows (#112).
                            if self.pool_member_selected > 0 {
                                self.pool_member_selected -= 1;
                            }
                        }
                        AuthorFocus::Decisioning => {
                            self.decisioning_selected = self.decisioning_selected.saturating_sub(1);
                        }
                        AuthorFocus::Hosts => {
                            // Hosts pane: ↑ climbs field rows → backend rows
                            // → host rows (#113).
                            match self.hosts_region {
                                HostsRegion::Fields if self.backend_field_selected > 0 => {
                                    self.backend_field_selected -= 1;
                                }
                                HostsRegion::Backends if self.backend_selected > 0 => {
                                    self.backend_selected -= 1;
                                }
                                HostsRegion::Hosts if self.host_selected > 0 => {
                                    self.host_selected -= 1;
                                }
                                _ => {}
                            }
                        }
                        AuthorFocus::PolicyEditor => {
                            // Policy editor: ↑ walks rows within the current
                            // region (#114).
                            self.policy_editor_selected =
                                self.policy_editor_selected.saturating_sub(1);
                        }
                    }
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    match self.focus {
                        AuthorFocus::Discovered => {
                            if !self.discovered.is_empty() {
                                self.discovered_selected =
                                    (self.discovered_selected + 1).min(self.discovered.len() - 1);
                            }
                        }
                        AuthorFocus::Tiers => {
                            if !self.tier_options.is_empty() {
                                self.tier_selected =
                                    (self.tier_selected + 1).min(self.tier_options.len() - 1);
                            }
                        }
                        AuthorFocus::Policy => {
                            let len = self.policy_rows().len();
                            if len > 0 {
                                self.policy_selected = (self.policy_selected + 1).min(len - 1);
                            }
                        }
                        AuthorFocus::Ghosts => {
                            let len = self.ghost_models().len();
                            if len > 0 {
                                self.ghost_selected = (self.ghost_selected + 1).min(len - 1);
                            }
                        }
                        AuthorFocus::Pools => {
                            // Pools pane: ↓ walks pool rows, then descends into
                            // the selected pool's member list (#112).
                            let pools = self.pool_rows().len();
                            if self.pool_selected + 1 < pools {
                                self.pool_selected += 1;
                                self.pool_member_selected = 0;
                            } else {
                                let members = self.pool_members().len();
                                if members > 0 {
                                    self.pool_member_selected =
                                        (self.pool_member_selected + 1).min(members - 1);
                                }
                            }
                        }
                        AuthorFocus::Decisioning => {
                            self.decisioning_selected =
                                (self.decisioning_selected + 1).min(1);
                        }
                        AuthorFocus::Hosts => {
                            // Hosts pane: ↓ walks host rows, then descends
                            // into the selected host's backend rows, then
                            // into the selected backend's field rows (#113).
                            // Hosts pane: ↓/↑ move within the current region;
                            // → descends Hosts → Backends → Fields and ←
                            // climbs back (#113).
                            match self.hosts_region {
                                HostsRegion::Hosts => {
                                    let hosts = self.host_rows().len();
                                    self.host_selected =
                                        (self.host_selected + 1).min(hosts.saturating_sub(1));
                                }
                                HostsRegion::Backends => {
                                    let backends = self.host_backend_names().len();
                                    self.backend_selected =
                                        (self.backend_selected + 1).min(backends.saturating_sub(1));
                                }
                                HostsRegion::Fields => {
                                    self.backend_field_selected = (self
                                        .backend_field_selected
                                        + 1)
                                        .min(BACKEND_FIELDS.len());
                                }
                            }
                        }
                        AuthorFocus::PolicyEditor => {
                            // Policy editor: ↓ walks rows within the current
                            // region (#114).
                            let len = self.policy_editor_rows();
                            if len > 0 {
                                self.policy_editor_selected =
                                    (self.policy_editor_selected + 1).min(len - 1);
                            }
                        }
                    }
                    None
                }
                KeyCode::Left | KeyCode::Char('-') => {
                    match self.focus {
                        AuthorFocus::Policy => self.step_policy(-1),
                        AuthorFocus::Tiers => {
                            let len = self.placement_rows().len();
                            if len > 0 {
                                self.placement_selected =
                                    (self.placement_selected + len - 1) % len;
                            }
                        }
                        // Hosts pane: ← climbs field rows → backend rows →
                        // host rows (#113).
                        AuthorFocus::Hosts => {
                            self.hosts_region = match self.hosts_region {
                                HostsRegion::Fields => HostsRegion::Backends,
                                HostsRegion::Backends => HostsRegion::Hosts,
                                HostsRegion::Hosts => HostsRegion::Hosts,
                            };
                        }
                        // Policy editor: ← climbs wait_ms → warm-standby →
                        // knob rows (#114).
                        AuthorFocus::PolicyEditor => {
                            self.policy_editor_region = match self.policy_editor_region {
                                PolicyEditorRegion::WaitMs => PolicyEditorRegion::WarmStandby,
                                PolicyEditorRegion::WarmStandby => PolicyEditorRegion::Knobs,
                                PolicyEditorRegion::Knobs => PolicyEditorRegion::Knobs,
                            };
                            self.policy_editor_selected = 0;
                        }
                        _ => {}
                    }
                    None
                }
                KeyCode::Right | KeyCode::Char('+') | KeyCode::Char('=') => {
                    match self.focus {
                        AuthorFocus::Policy => self.step_policy(1),
                        AuthorFocus::Tiers => {
                            let len = self.placement_rows().len();
                            if len > 0 {
                                self.placement_selected = (self.placement_selected + 1) % len;
                            }
                        }
                        // Hosts pane: → descends host rows → backend rows →
                        // field rows (#113).
                        AuthorFocus::Hosts => match self.hosts_region {
                            HostsRegion::Hosts => {
                                if !self.host_backend_names().is_empty() {
                                    self.hosts_region = HostsRegion::Backends;
                                    self.backend_selected = 0;
                                    self.backend_field_selected = 0;
                                }
                            }
                            HostsRegion::Backends => {
                                self.hosts_region = HostsRegion::Fields;
                                self.backend_field_selected = 0;
                            }
                            HostsRegion::Fields => {}
                        },
                        // Policy editor: → descends knob → warm-standby →
                        // wait_ms regions (#114).
                        AuthorFocus::PolicyEditor => {
                            self.policy_editor_region = match self.policy_editor_region {
                                PolicyEditorRegion::Knobs => PolicyEditorRegion::WarmStandby,
                                PolicyEditorRegion::WarmStandby => PolicyEditorRegion::WaitMs,
                                PolicyEditorRegion::WaitMs => PolicyEditorRegion::WaitMs,
                            };
                            self.policy_editor_selected = 0;
                        }
                        _ => {}
                    }
                    None
                }
                KeyCode::Char(' ') => {
                    match self.focus {
                        AuthorFocus::Tiers => self.toggle_tier(self.tier_selected),
                        AuthorFocus::Discovered => {
                            self.stage_discovered_selected();
                        }
                        AuthorFocus::Policy => self.step_policy(1),
                        AuthorFocus::Ghosts => {
                            self.remove_selected_ghost();
                        }
                        AuthorFocus::Pools => self.toggle_pool_member(),
                        AuthorFocus::Decisioning => {
                            if self.decisioning_selected == 0 {
                                self.set_decisioning_model();
                            } else {
                                self.begin_base_url_edit();
                            }
                        }
                        // Hosts pane: Enter/Space on a backend field row edits
                        // that scalar (#113). Field row 0 is the backend itself.
                        // Hosts pane: ↓/↑ walk the active region; Enter/Space
                        // descends Hosts → Backends and edits a field row
                        // once inside Fields (#113).
                        AuthorFocus::Hosts => match self.hosts_region {
                            HostsRegion::Hosts => {
                                if !self.host_backend_names().is_empty() {
                                    self.hosts_region = HostsRegion::Backends;
                                    self.backend_selected = 0;
                                    self.backend_field_selected = 0;
                                }
                            }
                            HostsRegion::Backends => {
                                self.hosts_region = HostsRegion::Fields;
                                self.backend_field_selected = 0;
                            }
                            HostsRegion::Fields => {
                                if self.backend_field_selected < BACKEND_FIELDS.len() {
                                    let field = BACKEND_FIELDS[self.backend_field_selected];
                                    self.begin_backend_field_edit(field);
                                }
                            }
                        },
                        // Policy editor: Enter/Space edits the selected row
                        // (#114): a knob opens its prompt (bools toggle), a
                        // warm-standby row opens the minutes prompt, a
                        // wait_ms row opens the ms prompt.
                        AuthorFocus::PolicyEditor => match self.policy_editor_region {
                            PolicyEditorRegion::Knobs => self.begin_policy_knob_edit(),
                            PolicyEditorRegion::WarmStandby => self.begin_warm_standby_edit(),
                            PolicyEditorRegion::WaitMs => self.begin_wait_ms_edit(),
                        },
                    }
                    None
                }
                KeyCode::Enter => {
                    match self.focus {
                        AuthorFocus::Discovered => {
                            self.stage_discovered_selected();
                        }
                        AuthorFocus::Tiers => self.toggle_tier(self.tier_selected),
                        AuthorFocus::Policy => self.step_policy(1),
                        AuthorFocus::Ghosts => {
                            self.remove_selected_ghost();
                        }
                        AuthorFocus::Pools => self.toggle_pool_member(),
                        AuthorFocus::Decisioning => {
                            if self.decisioning_selected == 0 {
                                self.set_decisioning_model();
                            } else {
                                self.begin_base_url_edit();
                            }
                        }
                        // Hosts pane: ↓/↑ walk the active region; Enter/Space
                        // descends Hosts → Backends and edits a field row
                        // once inside Fields (#113).
                        AuthorFocus::Hosts => match self.hosts_region {
                            HostsRegion::Hosts => {
                                if !self.host_backend_names().is_empty() {
                                    self.hosts_region = HostsRegion::Backends;
                                    self.backend_selected = 0;
                                    self.backend_field_selected = 0;
                                }
                            }
                            HostsRegion::Backends => {
                                self.hosts_region = HostsRegion::Fields;
                                self.backend_field_selected = 0;
                            }
                            HostsRegion::Fields => {
                                if self.backend_field_selected < BACKEND_FIELDS.len() {
                                    let field = BACKEND_FIELDS[self.backend_field_selected];
                                    self.begin_backend_field_edit(field);
                                }
                            }
                        },
                        // Policy editor: Enter/Space edits the selected row
                        // (#114): a knob opens its prompt (bools toggle), a
                        // warm-standby row opens the minutes prompt, a
                        // wait_ms row opens the ms prompt.
                        AuthorFocus::PolicyEditor => match self.policy_editor_region {
                            PolicyEditorRegion::Knobs => self.begin_policy_knob_edit(),
                            PolicyEditorRegion::WarmStandby => self.begin_warm_standby_edit(),
                            PolicyEditorRegion::WaitMs => self.begin_wait_ms_edit(),
                        },
                    }
                    None
                }
                // #111: remove the active declared model (or selected ghost) from the pending edit.
                KeyCode::Char('x') => {
                    match self.focus {
                        AuthorFocus::Discovered => self.remove_active_model(),
                        AuthorFocus::Ghosts => self.remove_selected_ghost(),
                        AuthorFocus::Hosts => self.delete_selected_backend(),
                        // Policy editor: [x] removes the selected warm-standby
                        // or wait_ms row (#114); knob rows are removed by
                        // submitting an empty prompt instead.
                        AuthorFocus::PolicyEditor => match self.policy_editor_region {
                            PolicyEditorRegion::WarmStandby => self.remove_warm_standby_selected(),
                            PolicyEditorRegion::WaitMs => self.remove_wait_ms_selected(),
                            PolicyEditorRegion::Knobs => {
                                self.status_msg = Some(
                                    "[x] removes warm-standby/wait_ms rows — knobs are removed by submitting an empty value"
                                        .into(),
                                );
                            }
                        },
                        _ => {
                            self.status_msg = Some(
                                "[x] removes the active model — press [d] (Discover pane) first"
                                    .into(),
                            );
                        }
                    }
                    None
                }
                // #111: prune the selected placement (host/backend) of the active model.
                KeyCode::Char('w') => {
                    self.prune_selected_placement();
                    None
                }
                // #112: tier member reorder / remove — operate on the selected
                // member row of the focused tier, not the tier checkbox.
                KeyCode::Char('K') | KeyCode::Char('J') => {
                    if self.focus == AuthorFocus::Tiers {
                        self.move_tier_member(key.code == KeyCode::Char('K'));
                    }
                    None
                }
                KeyCode::Char('R') => {
                    if self.focus == AuthorFocus::Tiers {
                        self.remove_tier_member();
                    } else if self.focus == AuthorFocus::Pools {
                        self.remove_pool_member();
                    }
                    None
                }
                // #112: routing pools — create via inline prompt, delete selected.
                KeyCode::Char('n') => {
                    match self.focus {
                        AuthorFocus::Pools => self.begin_pool_create(),
                        AuthorFocus::Hosts => self.begin_host_create(),
                        // Policy editor: [n] adds a wait_ms row (#114) — name
                        // then value prompt chain.
                        AuthorFocus::PolicyEditor => self.begin_wait_ms_create(),
                        _ => {}
                    }
                    None
                }
                KeyCode::Char('D') => {
                    match self.focus {
                        AuthorFocus::Pools => self.delete_selected_pool(),
                        AuthorFocus::Hosts => self.delete_selected_host(),
                        _ => {}
                    }
                    None
                }
                // #112: cycle the selected member row of the focused tier.
                KeyCode::Char('m') => {
                    if self.focus == AuthorFocus::Tiers {
                        let len = self.tier_members().len();
                        if len > 0 {
                            self.tier_member_selected = (self.tier_member_selected + 1) % len;
                        }
                    }
                    None
                }
                // #112: clear the decisioning block back to heuristic-only.
                KeyCode::Char('C') => {
                    if self.focus == AuthorFocus::Decisioning {
                        self.clear_decisioning();
                    }
                    None
                }
                // #113: hosts pane — backend CRUD + generated node commands.
                KeyCode::Char('b') => {
                    if self.focus == AuthorFocus::Hosts {
                        self.begin_backend_create();
                    }
                    None
                }
                KeyCode::Char('e') => {
                    match self.focus {
                        AuthorFocus::Hosts
                        if self.hosts_region == HostsRegion::Fields
                            && self.backend_field_selected < BACKEND_FIELDS.len()
                        => {
                        let field = BACKEND_FIELDS[self.backend_field_selected];
                        self.begin_backend_field_edit(field);
                    }
                        AuthorFocus::Hosts => self.begin_host_memory_edit(),
                        _ => {}
                    }
                    None
                }
                KeyCode::Char('l') => {
                    if self.focus == AuthorFocus::Hosts {
                        self.begin_host_ceiling_edit();
                    }
                    None
                }
                // #113: node lifecycle — generate (never execute) the CLI lines.
                KeyCode::Char('o') => {
                    if self.focus == AuthorFocus::Hosts {
                        self.show_node_probe_command();
                    }
                    None
                }
                KeyCode::Char('O') => {
                    if self.focus == AuthorFocus::Hosts {
                        self.show_node_remove_command();
                    }
                    None
                }
                _ => None,
            },
        }
    }
}

fn placement_tracked_in_yaml(
    draft_value: &YamlValue,
    host: &str,
    backend: &str,
    model_id: &str,
) -> bool {
    let Some(models) = draft_value.get("models").and_then(|v| v.as_mapping()) else {
        return false;
    };
    models.values().any(|mv| {
        mv.get("placements")
            .and_then(|p| p.as_sequence())
            .is_some_and(|seq| {
                seq.iter().any(|p| {
                    p.get("host").and_then(|v| v.as_str()) == Some(host)
                        && p.get("backend").and_then(|v| v.as_str()) == Some(backend)
                        && p.get("model_id").and_then(|v| v.as_str()) == Some(model_id)
                })
            })
    })
}

fn ensure_mapping(val: &mut YamlValue) -> Result<&mut Mapping> {
    if !val.is_mapping() {
        *val = YamlValue::Mapping(Mapping::new());
    }
    val.as_mapping_mut()
        .ok_or_else(|| anyhow!("expected YAML mapping"))
}

fn ensure_map_entry<'a>(map: &'a mut Mapping, key: &str) -> &'a mut Mapping {
    let val = map
        .entry(YamlValue::from(key))
        .or_insert_with(|| YamlValue::Mapping(Mapping::new()));
    if !val.is_mapping() {
        *val = YamlValue::Mapping(Mapping::new());
    }
    val.as_mapping_mut().expect("mapping inserted")
}

fn ensure_seq_entry<'a>(map: &'a mut Mapping, key: &str) -> &'a mut Vec<YamlValue> {
    let val = map
        .entry(YamlValue::from(key))
        .or_insert_with(|| YamlValue::Sequence(Vec::new()));
    if !val.is_sequence() {
        *val = YamlValue::Sequence(Vec::new());
    }
    val.as_sequence_mut().expect("sequence inserted")
}

fn default_gateway_for_backend(backend: &str) -> &'static str {
    match backend {
        "omlx" | "vllm" => "http://127.0.0.1:8000/v1",
        "ollama" => "http://127.0.0.1:11434/v1",
        "lmstudio" => "http://127.0.0.1:1234/v1",
        "llama_swap" => "http://127.0.0.1:8080/v1",
        "mtplx" => "http://127.0.0.1:8004/v1",
        _ => "http://127.0.0.1:8000/v1",
    }
}

pub fn sanitize_alias(model_id: &str) -> String {
    let tail = model_id.rsplit('/').next().unwrap_or(model_id);
    let mut out = String::new();
    for ch in tail.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':') {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() || !trimmed.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        format!("model-{trimmed}")
    } else {
        crate::model_get::precision_label(&trimmed, &[tail])
    }
}

fn unique_alias(base: &str, used: &HashSet<String>) -> String {
    let clean = sanitize_alias(base);
    if !used.contains(&clean) {
        return clean;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{clean}-{n}");
        if !used.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

#[derive(Debug, Clone, Default)]
struct CachedModelMeta {
    memory_gb: Option<f64>,
    context: Option<u64>,
}

fn load_llmfit_cache_lookup() -> HashMap<String, CachedModelMeta> {
    let mut out = HashMap::new();
    let cache_path = llmfit_data_dir().join("hf_models_cache.json");
    let Ok(text) = std::fs::read_to_string(&cache_path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<JsonValue>(&text) else {
        return out;
    };
    let Some(models) = val.get("models").and_then(|v| v.as_array()) else {
        return out;
    };
    for m in models {
        let Some(name) = m.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let mem = m
            .get("min_vram_gb")
            .or_else(|| m.get("recommended_ram_gb"))
            .or_else(|| m.get("min_ram_gb"))
            .and_then(|v| v.as_f64())
            .map(|g| (g * 10.0).round() / 10.0);
        let ctx = m.get("context_length").and_then(|v| v.as_u64());
        let meta = CachedModelMeta {
            memory_gb: mem,
            context: ctx,
        };
        out.insert(name.to_lowercase(), meta.clone());
        if let Some(tail) = name.rsplit('/').next() {
            out.entry(tail.to_lowercase()).or_insert(meta);
        }
    }
    out
}

fn infer_memory_from_name(model_id: &str) -> f64 {
    let lower = model_id.to_lowercase();
    let mut best_b: Option<f64> = None;
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if let Some(num) = token.strip_suffix('b') {
            if let Ok(b) = num.parse::<f64>() {
                if (0.5..=1000.0).contains(&b) {
                    best_b = Some(best_b.map_or(b, |prev| prev.max(b)));
                }
            }
        }
    }
    let Some(b) = best_b else {
        return 8.0;
    };
    let bytes_per_param = if lower.contains("8bit") || lower.contains("q8") {
        1.05
    } else if lower.contains("6bit") || lower.contains("q6") {
        0.82
    } else if lower.contains("bf16") || lower.contains("fp16") || lower.contains("f16") {
        2.05
    } else {
        0.58
    };
    ((b * bytes_per_param * 1.12 * 10.0).round() / 10.0).max(0.5)
}

fn extract_memory_and_context(
    bm: &BackendModel,
    cache: &HashMap<String, CachedModelMeta>,
) -> (f64, bool, Option<u64>, Option<String>) {
    let size_bytes = if bm.size_bytes > 0 {
        Some(bm.size_bytes)
    } else {
        bm.raw
            .get("actual_size")
            .or_else(|| bm.raw.get("estimated_size"))
            .or_else(|| bm.raw.get("size"))
            .and_then(|v| v.as_u64())
            .filter(|&b| b > 100_000)
    };

    let explicit_gb = bm
        .raw
        .get("memory_gb")
        .or_else(|| bm.raw.get("size_gb"))
        .or_else(|| bm.raw.get("vram_gb"))
        .and_then(|v| v.as_f64())
        .filter(|&g| g > 0.0);

    let cache_hit = cache
        .get(&bm.id.to_lowercase())
        .or_else(|| {
            bm.id
                .rsplit('/')
                .next()
                .and_then(|tail| cache.get(&tail.to_lowercase()))
        });

    let (memory_gb, estimated) = if let Some(gb) = explicit_gb {
        (((gb * 10.0).round() / 10.0).max(0.1), false)
    } else if let Some(bytes) = size_bytes {
        let gb = ((bytes as f64 / 1024_f64.powi(3)) * 100.0).round() / 100.0;
        (gb.max(0.1), false)
    } else if let Some(hit_gb) = cache_hit.and_then(|c| c.memory_gb) {
        (hit_gb.max(0.1), true)
    } else {
        (infer_memory_from_name(&bm.id), true)
    };

    let context = bm
        .raw
        .get("max_context_window")
        .or_else(|| bm.raw.get("max_context_length"))
        .or_else(|| bm.raw.get("loaded_context_length"))
        .or_else(|| bm.raw.get("context_length"))
        .or_else(|| bm.raw.get("n_ctx"))
        .or_else(|| bm.raw.get("num_ctx"))
        .or_else(|| bm.raw.get("max_position_embeddings"))
        .and_then(|v| v.as_u64())
        .or_else(|| cache_hit.and_then(|c| c.context));

    let model_file = bm
        .raw
        .get("model_file")
        .or_else(|| bm.raw.get("path"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    (memory_gb, estimated, context, model_file)
}

pub async fn discover_untracked_models(
    cluster_path: Option<&Path>,
    view: &ViewState,
    client: &reqwest::Client,
) -> Vec<DiscoveredModel> {
    let site = cluster_path.and_then(|p| load_site(p).ok());
    let mut known: HashSet<(String, String, String)> = HashSet::new();
    let mut endpoints: Vec<(String, String, String)> = Vec::new();
    let mut seen_endpoints: HashSet<(String, String)> = HashSet::new();

    if let Some(ref s) = site {
        if let Some(models) = s.models_map() {
            for (k, _) in models {
                let Some(name) = k.as_str() else { continue };
                for p in s.placements(name) {
                    let h = p
                        .get(YamlValue::from("host"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let b = p
                        .get(YamlValue::from("backend"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let mid = p
                        .get(YamlValue::from("model_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    known.insert((h, b, mid));
                }
            }
        }
        if let Some(hosts) = s.hosts_map() {
            for (hk, hv) in hosts {
                let Some(host) = hk.as_str() else { continue };
                let Some(backends) = hv
                    .get(YamlValue::from("backend"))
                    .and_then(|v| v.as_mapping())
                else {
                    continue;
                };
                for (bk, bv) in backends {
                    let Some(backend) = bk.as_str() else { continue };
                    let base = bv
                        .get(YamlValue::from("control_url"))
                        .or_else(|| bv.get(YamlValue::from("gateway_url")))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !base.is_empty() && seen_endpoints.insert((host.to_string(), backend.to_string())) {
                        endpoints.push((host.to_string(), backend.to_string(), base));
                    }
                }
            }
        }
    } else {
        for m in &view.models {
            known.insert((m.host.clone(), m.backend.clone(), m.model_id.clone()));
        }
    }

    if endpoints.is_empty() {
        for &(name, base, _) in DEFAULT_BACKENDS {
            endpoints.push(("local".to_string(), name.to_string(), base.to_string()));
        }
    }

    let cache = load_llmfit_cache_lookup();
    let futs = endpoints.into_iter().map(|(host, backend, base)| {
        let c = client.clone();
        async move {
            let adapter = adapter_for(&backend);
            let res = adapter.models(&c, &base).await;
            (host, backend, res)
        }
    });

    let results = join_all(futs).await;
    let mut found = Vec::new();
    let mut seen_found: HashSet<(String, String, String)> = HashSet::new();

    for (host, backend, res) in results {
        let Ok(models) = res else {
            continue;
        };
        for bm in models {
            if bm.id.is_empty()
                || known.contains(&(host.clone(), backend.clone(), bm.id.clone()))
                || !seen_found.insert((host.clone(), backend.clone(), bm.id.clone()))
            {
                continue;
            }
            let (memory_gb, memory_estimated, context, model_file) =
                extract_memory_and_context(&bm, &cache);
            found.push(DiscoveredModel {
                host: host.clone(),
                backend: backend.clone(),
                suggested_alias: sanitize_alias(&bm.id),
                model_id: bm.id,
                memory_gb,
                memory_estimated,
                context,
                model_file,
                loaded: bm.loaded,
                staged: false,
            });
        }
    }

    found.sort_by(|a, b| {
        a.host
            .cmp(&b.host)
            .then_with(|| a.backend.cmp(&b.backend))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });
    found
}

pub fn execute_save_to_disk(
    cluster_path: &Path,
    draft_value: AuthorDraft,
    summary: &str,
) -> Result<(PathBuf, Option<PathBuf>, String)> {
    let (backup, _, _) = crate::apply::save_draft(
        cluster_path, &draft_value.revision, &draft_value.text, false,
    )?;
    Ok((cluster_path.to_owned(), backup, summary.to_owned()))
}

pub async fn reload_cluster_services(
    client: &reqwest::Client,
    host: &str,
    controller_port: u16,
    router_port: u16,
) -> (bool, bool) {
    let ctl_ok = client
        .post(format!("http://{host}:{controller_port}/reload"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success());
    let rtr_ok = client
        .post(format!("http://{host}:{router_port}/reload"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success());
    (ctl_ok, rtr_ok)
}

#[derive(Clone, Copy)]
enum DiffOp<'a> {
    Eq(&'a str),
    Del(&'a str),
    Add(&'a str),
}

pub fn unified_line_diff(before: &str, after: &str, context_lines: usize) -> Vec<DiffLine> {
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = after.lines().collect();
    let n = old.len();
    let m = new.len();

    if n.saturating_mul(m) > 2_000_000 {
        let mut out = vec![DiffLine {
            kind: DiffLineKind::Hunk,
            text: "@@ summary diff (large file) @@".to_string(),
        }];
        for line in &old {
            if !new.contains(line) {
                out.push(DiffLine {
                    kind: DiffLineKind::Removed,
                    text: format!("- {line}"),
                });
            }
        }
        for line in &new {
            if !old.contains(line) {
                out.push(DiffLine {
                    kind: DiffLineKind::Added,
                    text: format!("+ {line}"),
                });
            }
        }
        if out.len() == 1 {
            return vec![DiffLine {
                kind: DiffLineKind::Info,
                text: "No changes to cluster.yaml yet.".to_string(),
            }];
        }
        return out;
    }

    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push(DiffOp::Eq(old[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(DiffOp::Del(old[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Add(new[j]));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Del(old[i]));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Add(new[j]));
        j += 1;
    }

    let mut keep = vec![false; ops.len()];
    for (idx, op) in ops.iter().enumerate() {
        if !matches!(op, DiffOp::Eq(_)) {
            let start = idx.saturating_sub(context_lines);
            let end = (idx + context_lines + 1).min(ops.len());
            for k in &mut keep[start..end] {
                *k = true;
            }
        }
    }

    let mut out = Vec::new();
    let mut in_hunk = false;
    let mut old_ln = 1usize;
    let mut new_ln = 1usize;
    for (idx, op) in ops.iter().enumerate() {
        if keep[idx] {
            if !in_hunk {
                out.push(DiffLine {
                    kind: DiffLineKind::Hunk,
                    text: format!("@@ -{old_ln}, +{new_ln} @@"),
                });
                in_hunk = true;
            }
            match op {
                DiffOp::Eq(s) => {
                    out.push(DiffLine {
                        kind: DiffLineKind::Context,
                        text: format!("  {s}"),
                    });
                    old_ln += 1;
                    new_ln += 1;
                }
                DiffOp::Del(s) => {
                    out.push(DiffLine {
                        kind: DiffLineKind::Removed,
                        text: format!("- {s}"),
                    });
                    old_ln += 1;
                }
                DiffOp::Add(s) => {
                    out.push(DiffLine {
                        kind: DiffLineKind::Added,
                        text: format!("+ {s}"),
                    });
                    new_ln += 1;
                }
            }
        } else {
            in_hunk = false;
            if matches!(op, DiffOp::Eq(_)) {
                old_ln += 1;
                new_ln += 1;
            }
        }
    }

    if out.is_empty() {
        out.push(DiffLine {
            kind: DiffLineKind::Info,
            text: "No changes to cluster.yaml yet.".to_string(),
        });
    }
    out
}

pub fn render_author_modal(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let w = area.width.saturating_sub(4).clamp(40.min(area.width), 108);
    let h = area.height.saturating_sub(2).clamp(16.min(area.height), 34);
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let title_state = match state.stage {
        AuthorStage::Workspace => " Author cluster.yaml · Workspace ",
        AuthorStage::DiffPreview => " Author cluster.yaml · Diff Preview ",
        AuthorStage::Applying => " Author cluster.yaml · Applying ",
        AuthorStage::Saved => " Author cluster.yaml · Saved ",
    };
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Biolume, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            title_state,
            Style::default()
                .fg(color_or_reset(Token::Biolume, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    if inner.height < 6 || inner.width < 20 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(4),
            Constraint::Length(2),
        ])
        .split(inner);

    // Header bar
    let dirty_span = if state.has_pending_changes() {
        Span::styled(
            " ● modified ",
            Style::default()
                .fg(color_or_reset(Token::Gold, depth))
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            " clean ",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )
    };
    let valid_span = if state.validation_errors.is_empty() {
        Span::styled(
            " ✓ schema valid ",
            Style::default().fg(color_or_reset(Token::Chroma, depth)),
        )
    } else {
        Span::styled(
            format!(" ✕ {} schema err ", state.validation_errors.len()),
            Style::default()
                .fg(color_or_reset(Token::Magma, depth))
                .add_modifier(Modifier::BOLD),
        )
    };
    let fit_span = if state.preflight_findings.is_empty() {
        Span::raw("")
    } else {
        Span::styled(
            format!(" ⚠ {} fit warn ", state.preflight_findings.len()),
            Style::default().fg(color_or_reset(Token::Gold, depth)),
        )
    };
    let path_str = state
        .cluster_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "in-memory cluster.yaml".to_string());
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!(" {path_str} "),
                Style::default().fg(color_or_reset(Token::Text, depth)),
            ),
            dirty_span,
            valid_span,
            fit_span,
        ])),
        chunks[0],
    );

    match state.stage {
        AuthorStage::Workspace => {
            render_workspace(state, frame, chunks[1], depth);
            if state.focus == AuthorFocus::Ghosts {
                render_ghost_overlay(state, frame, chunks[1], depth);
            }
            // #112 panes render over the workspace like the ghost audit does.
            if state.focus == AuthorFocus::Pools {
                render_pools_overlay(state, frame, chunks[1], depth);
            }
            if state.focus == AuthorFocus::Decisioning {
                render_decisioning_overlay(state, frame, chunks[1], depth);
            }
            // Hosts pane (#113) renders over the workspace like the others.
            if state.focus == AuthorFocus::Hosts {
                render_hosts_overlay(state, frame, chunks[1], depth);
            }
            // Policy editor (#114) renders over the workspace like the others.
            if state.focus == AuthorFocus::PolicyEditor {
                render_policy_editor_overlay(state, frame, chunks[1], depth);
            }
            if let Some(cmd) = &state.lifecycle_command {
                render_command_overlay(cmd, frame, chunks[1], depth);
            }
            if let Some((kind, buf)) = &state.text_input {
                render_text_input_overlay(kind, buf, frame, chunks[1], depth);
            }
        }
        AuthorStage::DiffPreview => render_diff_preview(state, frame, chunks[1], depth),
        AuthorStage::Applying => {
            frame.render_widget(
                Paragraph::new(vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "  ◐ Validating, backing up, writing cluster.yaml, and reloading controller + router...",
                        Style::default()
                            .fg(color_or_reset(Token::Gold, depth))
                            .add_modifier(Modifier::BOLD),
                    )),
                ]),
                chunks[1],
            );
        }
        AuthorStage::Saved => render_saved_outcome(state, frame, chunks[1], depth),
    }

    // Footer bar inside modal
    let status_line = if let Some(err) = &state.save_error {
        Line::from(Span::styled(
            format!(" ✕ {err}"),
            Style::default()
                .fg(color_or_reset(Token::Magma, depth))
                .add_modifier(Modifier::BOLD),
        ))
    } else if !state.validation_errors.is_empty() {
        Line::from(Span::styled(
            format!(" ✕ {}", state.validation_errors[0]),
            Style::default().fg(color_or_reset(Token::Magma, depth)),
        ))
    } else if let Some(finding) = state.preflight_findings.first() {
        Line::from(Span::styled(
            format!(" ⚠ {finding}"),
            Style::default().fg(color_or_reset(Token::Gold, depth)),
        ))
    } else if let Some(msg) = &state.status_msg {
        Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(color_or_reset(Token::Chroma, depth)),
        ))
    } else {
        Line::from("")
    };

    let help_text = match state.stage {
        AuthorStage::Workspace => {
            if inner.width >= 108 {
                " [d] Discover  [Enter] Add  [x] Remove model  [w] Prune placement  [K/J] Tier order  [1/2/3] Tiers  [Tab] Panes: pools+decisioning  [p] Diff & Save  [r] Reset  [Esc] Close"
            } else {
                " [d] Disc [Enter] Add [x] del [w] prune [K/J] order [Tab] panes/pools [p] Diff [Esc] Close"
            }
        }
        AuthorStage::DiffPreview => {
            if inner.width >= 90 {
                " [y/Enter] Confirm (Validate -> Backup -> Write -> Apply)  [↑/↓] Scroll  [Esc/b] Back"
            } else {
                " [y/Enter] Save & Apply  [↑/↓] Scroll  [Esc/b] Back"
            }
        }
        AuthorStage::Applying => " Applying changes...",
        AuthorStage::Saved => " [Enter/Esc] Done",
    };

    frame.render_widget(
        Paragraph::new(vec![
            status_line,
            Line::from(Span::styled(
                help_text,
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )),
        ]),
        chunks[2],
    );
}

fn render_workspace(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    // Left: Discovered untracked models
    let disc_border = if state.focus == AuthorFocus::Discovered {
        Token::BorderFocus
    } else {
        Token::BorderDim
    };
    let disc_title = if state.loading_discovery {
        " Discovered Models (scanning…) ".to_string()
    } else {
        format!(" Discovered Untracked ({}) [d] ", state.discovered.len())
    };
    let disc_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(disc_border, depth)))
        .title(Span::styled(
            disc_title,
            Style::default()
                .fg(color_or_reset(Token::Text, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let disc_inner = disc_block.inner(cols[0]);
    frame.render_widget(disc_block, cols[0]);

    if state.discovered.is_empty() {
        let msg = if state.loading_discovery {
            "  Scanning local & fleet backends for untracked models..."
        } else {
            "  No untracked models found on configured backends.\n  Press [d] to rescan engines."
        };
        frame.render_widget(
            Paragraph::new(msg)
                .style(Style::default().fg(color_or_reset(Token::Muted, depth)))
                .wrap(Wrap { trim: false }),
            disc_inner,
        );
    } else {
        let items: Vec<ListItem> = state
            .discovered
            .iter()
            .map(|m| {
                let badge = if m.staged {
                    Span::styled(
                        " [staged]",
                        Style::default()
                            .fg(color_or_reset(Token::Chroma, depth))
                            .add_modifier(Modifier::BOLD),
                    )
                } else if m.loaded {
                    Span::styled(
                        " ●",
                        Style::default().fg(color_or_reset(Token::Chroma, depth)),
                    )
                } else {
                    Span::raw("")
                };
                let mem_lbl = if m.memory_estimated {
                    format!("~{:.1}G", m.memory_gb)
                } else {
                    format!("{:.1}G", m.memory_gb)
                };
                let ctx_lbl = m
                    .context
                    .map(|c| format!(" {}k", c / 1024))
                    .unwrap_or_default();
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{}/{} ", m.host, m.backend),
                        Style::default().fg(color_or_reset(Token::Biolume, depth)),
                    ),
                    Span::styled(
                        m.model_id.clone(),
                        Style::default().fg(color_or_reset(Token::Text, depth)),
                    ),
                    Span::styled(
                        format!("  {mem_lbl}{ctx_lbl}"),
                        Style::default().fg(color_or_reset(Token::Muted, depth)),
                    ),
                    badge,
                ]))
            })
            .collect();
        let mut lstate = ListState::default();
        lstate.select(Some(
            state
                .discovered_selected
                .min(state.discovered.len().saturating_sub(1)),
        ));
        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("›");
        frame.render_stateful_widget(list, disc_inner, &mut lstate);
    }

    // Right: Tiers & Policy steppers
    let right_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(8), Constraint::Min(6)])
        .split(cols[1]);

    // Tiers card
    let tier_border = if state.focus == AuthorFocus::Tiers {
        Token::BorderFocus
    } else {
        Token::BorderDim
    };
    let active_lbl = state
        .active_model
        .as_deref()
        .unwrap_or("<new staged model>");
    let tier_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(tier_border, depth)))
        .title(Span::styled(
            format!(" Tier Checkboxes · {active_lbl} "),
            Style::default()
                .fg(color_or_reset(Token::Text, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let tier_inner = tier_block.inner(right_rows[0]);
    frame.render_widget(tier_block, right_rows[0]);

    let hint_line = if tier_inner.width >= 44 {
        " Model: [/] cycle  [x] Remove  [w] Prune placement  [1/2/3] Toggle"
    } else {
        " [/] model · [x] del · [w] prune · [1/2/3] tier"
    };
    let mut tier_lines = vec![Line::from(Span::styled(
        hint_line,
        Style::default().fg(color_or_reset(Token::Muted, depth)),
    ))];
    for (idx, t) in state.tier_options.iter().enumerate() {
        let focused = state.focus == AuthorFocus::Tiers && state.tier_selected == idx;
        let mark = if t.checked { "[x]" } else { "[ ]" };
        let tok = if t.checked { Token::Chroma } else { Token::Text };
        let row_style = if focused {
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, depth))
                .fg(color_or_reset(tok, depth))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color_or_reset(tok, depth))
        };
        tier_lines.push(Line::from(Span::styled(
            format!("  {} {}  ({})", idx + 1, mark, t.display),
            row_style,
        )));
    }
    // Tier member rows — priority (= fallback) order of the focused tier
    // (#112). [m] picks a row; [K/J] reorder it; [R] removes it.
    if state.focus == AuthorFocus::Tiers {
        if let Some(tier_key) = state.selected_tier_key() {
            let members = state.tier_members();
            if !members.is_empty() {
                tier_lines.push(Line::from(Span::styled(
                    format!(" {tier_key} order  [m] pick · [K/J] move · [R] remove"),
                    Style::default().fg(color_or_reset(Token::Muted, depth)),
                )));
                for (idx, model) in members.iter().enumerate() {
                    let selected = state.tier_member_selected == idx;
                    let style = if selected {
                        Style::default()
                            .bg(color_or_reset(Token::RowHighlightBg, depth))
                            .fg(color_or_reset(Token::Chroma, depth))
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(color_or_reset(Token::Text, depth))
                    };
                    let marker = if selected { "›" } else { " " };
                    tier_lines.push(Line::from(Span::styled(
                        format!("{marker} {}. {model}", idx + 1),
                        style,
                    )));
                }
            }
        }
    }
    // Placement rows for the active model — [←/→] picks, [w] prunes (#111).
    if state.focus == AuthorFocus::Tiers {
        let rows = state.placement_rows();
        if !rows.is_empty() {
            tier_lines.push(Line::from(Span::styled(
                " Placements  [←/→] pick · [w] prune",
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )));
            for (idx, (host, backend, model_id)) in rows.iter().enumerate() {
                let selected = state.placement_selected == idx;
                let style = if selected {
                    Style::default()
                        .bg(color_or_reset(Token::RowHighlightBg, depth))
                        .fg(color_or_reset(Token::Biolume, depth))
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(color_or_reset(Token::Text, depth))
                };
                let marker = if selected { "›" } else { " " };
                tier_lines.push(Line::from(Span::styled(
                    format!("{marker} {host}/{backend}  {model_id}"),
                    style,
                )));
            }
        }
    }
    frame.render_widget(Paragraph::new(tier_lines), tier_inner);

    // Policy & budget steppers card
    let pol_border = if state.focus == AuthorFocus::Policy {
        Token::BorderFocus
    } else {
        Token::BorderDim
    };
    let pol_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(pol_border, depth)))
        .title(Span::styled(
            " Policy & Budget Steppers [←/→] ",
            Style::default()
                .fg(color_or_reset(Token::Text, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let pol_inner = pol_block.inner(right_rows[1]);
    frame.render_widget(pol_block, right_rows[1]);

    let policy_rows = state.policy_rows();
    let compact_pol = pol_inner.width < 38;
    let pol_lines: Vec<Line> = policy_rows
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let focused = state.focus == AuthorFocus::Policy && state.policy_selected == idx;
            let label = match row {
                PolicyRow::IdleMinutes(m) => {
                    if compact_pol {
                        format!(" Idle      [-]{m:>3.0}m[+]")
                    } else {
                        format!("  Idle timeout     [-] {m:>3.0} min [+]")
                    }
                }
                PolicyRow::HeadroomGb(g) => {
                    if compact_pol {
                        format!(" Headroom  [-]{g:>3.0}G[+]")
                    } else {
                        format!("  Headroom budget  [-] {g:>3.0} GB  [+]")
                    }
                }
                PolicyRow::HostCeiling {
                    host,
                    ceiling_gb,
                    memory_gb,
                    explicit,
                } => {
                    if compact_pol {
                        format!(" {host:<9} [-]{ceiling_gb:>3.0}G[+]")
                    } else {
                        let tag = if *explicit { "" } else { " (mem)" };
                        format!("  {host:<14}   [-] {ceiling_gb:>3.0}/{memory_gb:.0}G [+]{tag}")
                    }
                }
            };
            let style = if focused {
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .fg(color_or_reset(Token::Biolume, depth))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Text, depth))
            };
            Line::from(Span::styled(label, style))
        })
        .collect();
    frame.render_widget(Paragraph::new(pol_lines), pol_inner);
}

fn render_ghost_overlay(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let ghosts = state.ghost_models();
    let popup = Rect::new(
        area.x + area.width.saturating_sub(64).min(area.width) / 2,
        area.y + area.height.saturating_sub(14).min(area.height) / 2,
        area.width.saturating_sub(8).min(70),
        area.height.saturating_sub(6).clamp(6, 16),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Gold, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            " Ghost models (declared, no discovered instance) ",
            Style::default()
                .fg(color_or_reset(Token::Gold, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height < 3 || inner.width < 16 {
        return;
    }
    let mut lines: Vec<Line> = Vec::new();
    if ghosts.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No ghost models — every declared model has a discovered instance.",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    } else {
        for (idx, name) in ghosts.iter().enumerate() {
            let selected = idx == state.ghost_selected;
            let style = if selected {
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .fg(color_or_reset(Token::Biolume, depth))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Text, depth))
            };
            let marker = if selected { "›" } else { " " };
            lines.push(Line::from(Span::styled(
                format!("{marker} {name}"),
                style,
            )));
        }
        lines.push(Line::from(Span::styled(
            "  [Enter/x] Remove selected ghost · [Esc] Back",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// Routing pools pane (#112): pool rows on the left, selected pool's
/// membership on the right. Mutations: [n] create, [D] delete, [Enter/Space]
/// add/remove active model, [R] remove selected member.
fn render_pools_overlay(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let popup = Rect::new(
        area.x + area.width.saturating_sub(72).min(area.width) / 2,
        area.y + area.height.saturating_sub(16).min(area.height) / 2,
        area.width.saturating_sub(8).min(78),
        area.height.saturating_sub(6).clamp(8, 18),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Biolume, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            " Routing pools ",
            Style::default()
                .fg(color_or_reset(Token::Biolume, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height < 4 || inner.width < 30 {
        return;
    }
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(inner);

    let rows = state.pool_rows();
    let mut left: Vec<Line> = Vec::new();
    if rows.is_empty() {
        left.push(Line::from(Span::styled(
            "  No pools — [n] create one",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    } else {
        for (idx, (name, count)) in rows.iter().enumerate() {
            let selected = idx == state.pool_selected;
            let style = if selected {
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .fg(color_or_reset(Token::Biolume, depth))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Text, depth))
            };
            let marker = if selected { "›" } else { " " };
            left.push(Line::from(Span::styled(
                format!("{marker} {name} ({count} models)"),
                style,
            )));
        }
    }
    left.push(Line::from(Span::styled(
        "  [n] New  [D] Delete  [Esc] Back",
        Style::default().fg(color_or_reset(Token::Muted, depth)),
    )));
    frame.render_widget(Paragraph::new(left).wrap(Wrap { trim: false }), cols[0]);

    let mut right: Vec<Line> = Vec::new();
    let members = state.pool_members();
    if members.is_empty() {
        right.push(Line::from(Span::styled(
            "  Empty pool — [Enter] adds the active model",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    } else {
        for (idx, model) in members.iter().enumerate() {
            let selected = idx == state.pool_member_selected;
            let style = if selected {
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .fg(color_or_reset(Token::Chroma, depth))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Text, depth))
            };
            let marker = if selected { "›" } else { " " };
            right.push(Line::from(Span::styled(
                format!("{marker} {model}"),
                style,
            )));
        }
    }
    right.push(Line::from(Span::styled(
        "  [Enter] Add/remove active · [R] Remove row · [↓] Descend",
        Style::default().fg(color_or_reset(Token::Muted, depth)),
    )));
    frame.render_widget(Paragraph::new(right).wrap(Wrap { trim: false }), cols[1]);
}

/// Decisioning pane (#112): the classifier model and its base_url.
fn render_decisioning_overlay(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let popup = Rect::new(
        area.x + area.width.saturating_sub(64).min(area.width) / 2,
        area.y + area.height.saturating_sub(12).min(area.height) / 2,
        area.width.saturating_sub(8).min(70),
        area.height.saturating_sub(6).clamp(7, 14),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Gold, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            " Decisioning model ",
            Style::default()
                .fg(color_or_reset(Token::Gold, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height < 3 || inner.width < 16 {
        return;
    }
    let (model, base_url) = state.decisioning();
    let row = |selected: bool, text: String| Line::from(Span::styled(
        text,
        if selected {
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, depth))
                .fg(color_or_reset(Token::Biolume, depth))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color_or_reset(Token::Text, depth))
        },
    ));
    let model_lbl = model.clone().unwrap_or_else(|| "<heuristic only>".to_string());
    let url_lbl = base_url.unwrap_or_else(|| "<none>".to_string());
    let mut lines = vec![
        row(
            state.decisioning_selected == 0,
            format!("› model    {model_lbl}"),
        ),
        row(
            state.decisioning_selected == 1,
            format!("  base_url {url_lbl}"),
        ),
        Line::from(Span::styled(
            "  [↓/Enter] URL edit · [Enter row0] Set model = active · [C] Clear",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )),
    ];
    if let Some((TextInputKind::DecisioningBaseUrl, buf)) = &state.text_input {
        lines.push(Line::from(Span::styled(
            format!("  base_url: {buf}_"),
            Style::default().fg(color_or_reset(Token::Chroma, depth)),
        )));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// Generated node-lifecycle command overlay (#113): copyable text, no
/// execution — the user pastes it into a shell.
fn render_command_overlay(cmd: &str, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let popup = Rect::new(
        area.x + area.width.saturating_sub(64).min(area.width) / 2,
        area.y + area.height.saturating_sub(8).min(area.height) / 2,
        area.width.saturating_sub(8).min(70),
        7,
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Chroma, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            " Node lifecycle command (copy to a shell) ",
            Style::default()
                .fg(color_or_reset(Token::Chroma, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height < 2 {
        return;
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                format!(" {cmd}"),
                Style::default()
                    .fg(color_or_reset(Token::Text, depth))
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                " Run it outside the TUI — the author screen never calls the control plane.",
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )),
        ]),
        inner,
    );
}

/// Hosts pane (#113): host rows on the left; the selected host's backends
/// and their scalar fields on the right. Mutations: [n] host, [b] backend,
/// [D]/[x] delete, [e] edit, [l] ceiling, [o]/[O] generated node commands.
fn render_hosts_overlay(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let popup = Rect::new(
        area.x + area.width.saturating_sub(76).min(area.width) / 2,
        area.y + area.height.saturating_sub(18).min(area.height) / 2,
        area.width.saturating_sub(8).min(82),
        area.height.saturating_sub(6).clamp(10, 20),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Biolume, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            " Hosts & backends ",
            Style::default()
                .fg(color_or_reset(Token::Biolume, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height < 5 || inner.width < 34 {
        return;
    }
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(inner);

    // Left: host rows.
    let rows = state.host_rows();
    let mut left: Vec<Line> = Vec::new();
    if rows.is_empty() {
        left.push(Line::from(Span::styled(
            "  No hosts — [n] add one",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    } else {
        for (idx, (name, os, mem)) in rows.iter().enumerate() {
            let selected = idx == state.host_selected;
            let style = if selected {
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .fg(color_or_reset(Token::Biolume, depth))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Text, depth))
            };
            let marker = if selected { "›" } else { " " };
            left.push(Line::from(Span::styled(
                format!("{marker} {name} · {os} · {mem:.0}G"),
                style,
            )));
        }
    }
    left.push(Line::from(Span::styled(
        "  [n] Host  [b] Backend  [e] Ed scalar  [l] Ceiling",
        Style::default().fg(color_or_reset(Token::Muted, depth)),
    )));
    left.push(Line::from(Span::styled(
        "  [D] Del host/backend  [o/O] node cmd  [Esc] Back",
        Style::default().fg(color_or_reset(Token::Muted, depth)),
    )));
    frame.render_widget(Paragraph::new(left).wrap(Wrap { trim: false }), cols[0]);

    // Right: backends of the selected host + field rows of the picked backend.
    let mut right: Vec<Line> = Vec::new();
    let backends = state.host_backend_rows();
    let Some(host) = state.selected_host() else {
        right.push(Line::from(Span::styled(
            "  No host selected",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
        frame.render_widget(Paragraph::new(right).wrap(Wrap { trim: false }), cols[1]);
        return;
    };
    if backends.is_empty() {
        right.push(Line::from(Span::styled(
            format!("  {host}: no backends — [b] add one"),
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    } else {
        for (idx, (name, gateway, _control)) in backends.iter().enumerate() {
            let selected = idx == state.backend_selected;
            let style = if selected {
                Style::default()
                    .bg(color_or_reset(Token::RowHighlightBg, depth))
                    .fg(color_or_reset(Token::Chroma, depth))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Text, depth))
            };
            let marker = if selected { "›" } else { " " };
            right.push(Line::from(Span::styled(
                format!("{marker} {name}  {gateway}"),
                style,
            )));
            if selected && state.hosts_region == HostsRegion::Fields {
                // Field rows render under the selected backend once ↓ has
                // descended into the Fields region; Enter/[e] edits (#113).
                for (fidx, field) in BACKEND_FIELDS.iter().enumerate() {
                    let value = state.backend_field_value(field);
                    let shown = if value.is_empty() { "—" } else { &value };
                    let field_selected = state.backend_field_selected == fidx;
                    let style = if field_selected {
                        Style::default()
                            .bg(color_or_reset(Token::RowHighlightBg, depth))
                            .fg(color_or_reset(Token::Biolume, depth))
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(color_or_reset(Token::Muted, depth))
                    };
                    let marker = if field_selected { "·›" } else { "  " };
                    right.push(Line::from(Span::styled(
                        format!("{marker} {field}: {shown}"),
                        style,
                    )));
                }
            }
        }
    }
    right.push(Line::from(Span::styled(
        "  [Enter/e] Edit field · [x] Del backend · ↓ descends",
        Style::default().fg(color_or_reset(Token::Muted, depth)),
    )));
    frame.render_widget(Paragraph::new(right).wrap(Wrap { trim: false }), cols[1]);
}

/// Policy editor overlay (#114): `routing.policy` scalar knobs, warm-standby
/// windows, and per-model/tier `wait_ms`. The active region is highlighted;
/// ←/→ switch regions, ↑/↓ walk rows, Enter edits, [x] removes a row.
fn render_policy_editor_overlay(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let popup = Rect::new(
        area.x + area.width.saturating_sub(88).min(area.width) / 2,
        area.y + area.height.saturating_sub(18).min(area.height) / 2,
        area.width.saturating_sub(8).min(92),
        area.height.saturating_sub(6).clamp(10, 18),
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Biolume, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            " routing.policy — knobs · warm_standby · wait_ms ",
            Style::default()
                .fg(color_or_reset(Token::Biolume, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let cols =
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(32), Constraint::Percentage(28)])
            .split(inner);

    // Column 1: scalar knobs.
    let mut knobs = Vec::new();
    if state.policy_editor_region == PolicyEditorRegion::Knobs {
        knobs.push(Line::from(Span::styled(
            "knobs ([Enter] edit · empty removes)",
            Style::default().fg(color_or_reset(Token::Chroma, depth)),
        )));
    }
    for (idx, key) in POLICY_KNOBS.iter().enumerate() {
        let value = state.policy_knob_value(key);
        let shown = if value.is_empty() { "(default)".to_string() } else { value };
        let selected = state.policy_editor_region == PolicyEditorRegion::Knobs
            && idx == state.policy_editor_selected;
        let marker = if selected { "·›" } else { "  " };
        let style = if selected {
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, depth))
                .fg(color_or_reset(Token::Biolume, depth))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color_or_reset(Token::Text, depth))
        };
        knobs.push(Line::from(Span::styled(
            format!("{marker} {key}: {shown}"),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(knobs).wrap(Wrap { trim: false }), cols[0]);

    // Column 2: warm-standby windows.
    let (_, ws_rows) = state.warm_standby_editor_rows();
    let mut ws = Vec::new();
    if state.policy_editor_region == PolicyEditorRegion::WarmStandby {
        ws.push(Line::from(Span::styled(
            "warm_standby ([x] removes · edits normalize to {model: minutes})",
            Style::default().fg(color_or_reset(Token::Chroma, depth)),
        )));
    }
    if ws_rows.is_empty() {
        ws.push(Line::from(Span::styled(
            "  (no warm-standby entries)",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    }
    for (idx, (model, minutes)) in ws_rows.iter().enumerate() {
        let shown = minutes
            .map(|m| format!("{m}m"))
            .unwrap_or_else(|| "(default window)".to_string());
        let selected = state.policy_editor_region == PolicyEditorRegion::WarmStandby
            && idx == state.policy_editor_selected;
        let marker = if selected { "·›" } else { "  " };
        let style = if selected {
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, depth))
                .fg(color_or_reset(Token::Chroma, depth))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color_or_reset(Token::Text, depth))
        };
        ws.push(Line::from(Span::styled(
            format!("{marker} {model}: {shown}"),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(ws).wrap(Wrap { trim: false }), cols[1]);

    // Column 3: wait_ms rows.
    let wait_rows = state.wait_ms_editor_rows();
    let mut wait = Vec::new();
    if state.policy_editor_region == PolicyEditorRegion::WaitMs {
        wait.push(Line::from(Span::styled(
            "wait_ms ([n] add · [x] removes)",
            Style::default().fg(color_or_reset(Token::Chroma, depth)),
        )));
    }
    if wait_rows.is_empty() {
        wait.push(Line::from(Span::styled(
            "  (no wait_ms entries)",
            Style::default().fg(color_or_reset(Token::Muted, depth)),
        )));
    }
    for (idx, (name, ms)) in wait_rows.iter().enumerate() {
        let selected = state.policy_editor_region == PolicyEditorRegion::WaitMs
            && idx == state.policy_editor_selected;
        let marker = if selected { "·›" } else { "  " };
        let style = if selected {
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, depth))
                .fg(color_or_reset(Token::Gold, depth))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color_or_reset(Token::Text, depth))
        };
        wait.push(Line::from(Span::styled(
            format!("{marker} {name}: {ms}ms"),
            style,
        )));
    }
    frame.render_widget(Paragraph::new(wait).wrap(Wrap { trim: false }), cols[2]);
}

/// Inline text prompt overlay (#112/#113) — pool name, decisioning base_url,
/// or a host/backend create/edit step.
fn render_text_input_overlay(
    kind: &TextInputKind,
    buffer: &str,
    frame: &mut Frame,
    area: Rect,
    depth: ColorDepth,
) {
    let (title, hint) = match kind {
        TextInputKind::PoolName => (" New routing pool ", "Enter applies · Esc cancels"),
        TextInputKind::DecisioningBaseUrl => (" decisioning base_url ", "Enter applies · empty clears · Esc cancels"),
        TextInputKind::HostName => (" New host: name ", "Enter next (os) · Esc cancels"),
        TextInputKind::HostOs => (" New host: os ", "Enter next (memory_gb) · Esc cancels"),
        TextInputKind::HostMemoryGb => (" New host: memory_gb ", "Enter applies · Esc cancels"),
        TextInputKind::BackendName => (" New backend: name ", "Enter next (URL) · Esc cancels"),
        TextInputKind::BackendUrl => (" New backend: engine URL ", "Enter applies · Esc cancels"),
        TextInputKind::BackendField => (" Backend field ", "Enter applies · empty clears where allowed · Esc cancels"),
        TextInputKind::HostMemory => (" Host memory_gb ", "Enter applies · Esc cancels"),
        TextInputKind::HostCeiling => (" Host ceiling_gb ", "Enter applies · empty clears · Esc cancels"),
        TextInputKind::PolicyKnob => (" routing.policy knob ", "Enter applies · empty removes the key · Esc cancels"),
        TextInputKind::WarmStandbyMinutes => (" warm_standby minutes ", "Enter applies · empty removes the entry · Esc cancels"),
        TextInputKind::WaitMs => (" wait_ms ", "Enter applies · empty removes the entry · Esc cancels"),
        TextInputKind::WaitMsName => (" wait_ms: name ", "Enter next (value) · Esc cancels"),
    };
    let popup = Rect::new(
        area.x + area.width.saturating_sub(60).min(area.width) / 2,
        area.y + area.height.saturating_sub(7).min(area.height) / 2,
        area.width.saturating_sub(8).min(66),
        5,
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Chroma, depth)))
        .style(Style::default().bg(color_or_reset(Token::Abyss, depth)))
        .title(Span::styled(
            title,
            Style::default()
                .fg(color_or_reset(Token::Chroma, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.height < 2 {
        return;
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                format!(" {buffer}_"),
                Style::default().fg(color_or_reset(Token::Text, depth)),
            )),
            Line::from(Span::styled(
                format!(" {hint}"),
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )),
        ]),
        inner,
    );
}

fn render_diff_preview(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let diff = state.compute_diff();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color_or_reset(Token::Biolume, depth)))
        .title(Span::styled(
            " Exact cluster.yaml Diff Preview ",
            Style::default()
                .fg(color_or_reset(Token::Text, depth))
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines: Vec<Line> = diff
        .iter()
        .skip(state.diff_scroll)
        .map(|dl| {
            let tok = match dl.kind {
                DiffLineKind::Hunk => Token::Biolume,
                DiffLineKind::Removed => Token::Magma,
                DiffLineKind::Added => Token::Chroma,
                DiffLineKind::Context => Token::Muted,
                DiffLineKind::Info => Token::Gold,
            };
            Line::from(Span::styled(
                dl.text.clone(),
                Style::default().fg(color_or_reset(tok, depth)),
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_saved_outcome(state: &AuthorState, frame: &mut Frame, area: Rect, depth: ColorDepth) {
    let mut lines = vec![Line::from("")];
    if let Some(out) = &state.apply_outcome {
        lines.push(Line::from(Span::styled(
            format!("  ✓ Saved {}", out.path.display()),
            Style::default()
                .fg(color_or_reset(Token::Chroma, depth))
                .add_modifier(Modifier::BOLD),
        )));
        if let Some(bak) = &out.backup {
            lines.push(Line::from(Span::styled(
                format!("  Backup:     {}", bak.display()),
                Style::default().fg(color_or_reset(Token::Muted, depth)),
            )));
        }
        lines.push(Line::from(Span::styled(
            format!(
                "  Control:    controller {} · router {}",
                if out.reloaded_controller {
                    "reloaded"
                } else {
                    "offline (written on disk)"
                },
                if out.reloaded_router {
                    "reloaded"
                } else {
                    "offline (written on disk)"
                }
            ),
            Style::default().fg(color_or_reset(Token::Biolume, depth)),
        )));
        let (litellm_text, litellm_tok) = if !out.litellm_changed {
            ("  LiteLLM:    unchanged".to_string(), Token::Muted)
        } else if out.litellm_restarted {
            ("  LiteLLM:    restarted".to_string(), Token::Chroma)
        } else if out.litellm_restart_failed {
            (
                "  LiteLLM:    RESTART FAILED — proxy may be down; run `cuttle apply`".to_string(),
                Token::Magma,
            )
        } else {
            (
                "  LiteLLM:    NOT restarted — run `cuttle apply`".to_string(),
                Token::Magma,
            )
        };
        lines.push(Line::from(Span::styled(
            litellm_text,
            Style::default().fg(color_or_reset(litellm_tok, depth)),
        )));
        lines.push(Line::from(Span::styled(
            format!("  Summary:    {}", out.summary),
            Style::default().fg(color_or_reset(Token::Text, depth)),
        )));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}
