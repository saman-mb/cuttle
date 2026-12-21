//! Rendering half of the TUI app (issue #63 split of src/tui/app.rs).
//! Pure move: these were `impl CuttleApp` methods in app.rs.

use super::*;

impl CuttleApp {
    pub fn render(&mut self, frame: &mut Frame, elapsed: Duration) {
        let area = frame.area();
        let d = self.depth;
        let bg = color_or_reset(Token::Ink, d);
        frame.render_widget(Block::default().style(Style::default().bg(bg)), area);

        if self.swarm_mode {
            swarm::render_colony(self, frame, area);
            if self.modal.is_some() {
                self.render_modal(frame, area);
            }
            if let Some(toast) = &self.toast {
                self.render_toast(frame, area, toast.clone());
            }
            return;
        }

        if self.metrics_mode {
            metrics::render_cockpit(self, frame, area);
            if self.modal.is_some() {
                self.render_modal(frame, area);
            }
            if let Some(toast) = &self.toast {
                self.render_toast(frame, area, toast.clone());
            }
            return;
        }

        if self.admin_mode {
            admin::render_admin(self, frame, area);
            if self.modal.is_some() {
                self.render_modal(frame, area);
            }
            if let Some(toast) = &self.toast {
                self.render_toast(frame, area, toast.clone());
            }
            return;
        }

        let fleet_height = (self.view.backends.len() as u16 + 3).clamp(4, 8);
        let narrow = area.width < RAIL_MIN_WIDTH;

        let mut v_constraints = vec![
            Constraint::Length(2),
            Constraint::Length(fleet_height),
            Constraint::Min(6),
        ];
        if narrow && self.narrow_drawer_open {
            v_constraints.push(Constraint::Length(8));
        }
        v_constraints.push(Constraint::Length(1));

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(v_constraints)
            .split(area);

        self.render_header(frame, Rect { height: chunks[0].height.min(1), ..chunks[0] });
        let button = Rect { y: chunks[0].y.saturating_add(1), height: chunks[0].height.saturating_sub(1), ..chunks[0] };
        self.layout.engine_button = button;
        let title = if self.worker {" Decision engine"} else {" [Decision engine ▾]"};
        frame.render_widget(Paragraph::new(format!("{title} {}", self.engine_label))
            .style(Style::default().fg(color_or_reset(Token::Biolume, d))), button);
        self.render_fleet(frame, chunks[1]);

        self.layout.drawer_tabs.clear();
        self.layout.action_buttons.clear();

        if narrow {
            self.render_models(frame, chunks[2]);
            if self.narrow_drawer_open {
                self.render_drawer(frame, chunks[3]);
                self.render_footer(frame, chunks[4]);
            } else {
                self.render_footer(frame, chunks[3]);
            }
        } else {
            let body = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
                .split(chunks[2]);

            let models_needed = (self.view.models.len() as u16 + 3).clamp(6, body[0].height);
            let has_cluster_data = !self.view.nodes.is_empty()
                || self.view.cluster_vitals.mem_total_gb > 0.0
                || !self.view.telemetry.cluster_tps_history.is_empty();
            if body[0].height >= models_needed + 8 && has_cluster_data {
                let left_parts = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(models_needed.min(body[0].height.saturating_sub(8))),
                        Constraint::Min(8),
                    ])
                    .split(body[0]);
                self.render_models(frame, left_parts[0]);
                self.render_cluster_vitals_pane(frame, left_parts[1]);
            } else {
                self.render_models(frame, body[0]);
            }

            if self.drawer_tab == DrawerTab::Inspector && body[1].height >= 28 {
                let live_h = (body[1].height.saturating_sub(19)).clamp(7, 13);
                let right_parts = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Min(19), Constraint::Length(live_h)])
                    .split(body[1]);
                self.render_drawer(frame, right_parts[0]);
                self.render_live_mini_pane(frame, right_parts[1]);
            } else {
                self.render_drawer(frame, body[1]);
            }
            self.render_footer(frame, chunks[3]);
        }

        self.effects.process(elapsed, frame.buffer_mut(), area);
        self.layout.engine_rows.clear();
        if let Some(items) = &self.engine_menu {
            let rows = area.height.saturating_sub(3) as usize;
            for (i, name) in items.iter().skip(self.engine_offset).take(rows).enumerate() {
                let row = Rect::new(area.x,area.y+2+i as u16,area.width.min(72),1);
                frame.render_widget(ratatui::widgets::Clear, row);
                frame.render_widget(Paragraph::new(format!("  › {name}")).style(
                    Style::default().fg(color_or_reset(Token::Abyss,d)).bg(color_or_reset(Token::Biolume,d))), row);
                self.layout.engine_rows.push((name.clone(),row));
            }
        }

        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
        if let Some(toast) = &self.toast {
            self.render_toast(frame, area, toast.clone());
        }
    }

    fn border_style(&self, pane: FocusPane) -> Style {
        let tok = if self.focus == pane {
            Token::BorderFocus
        } else {
            Token::BorderDim
        };
        Style::default().fg(color_or_reset(tok, self.depth))
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let mut left_spans = vec![
            Span::styled(
                " cuttle",
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" · {} ", self.cluster_name),
                Style::default().fg(color_or_reset(Token::Muted, d)),
            ),
        ];
        if matches!(self.active_mode.as_str(), "speed" | "intelligence" | "auto") {
            left_spans.push(Span::raw(format!("[{}] ", self.active_mode)));
        }
        left_spans.push(Span::raw("  "));
        let down = self.view.summary.down;
        let degraded = down > 0 && self.ribbon.active_label().is_none();
        if degraded {
            let label = if down == 1 { "backend" } else { "backends" };
            left_spans.push(Span::styled(
                format!("● degraded · {down} {label} down · cuttle doctor"),
                Style::default()
                    .fg(color_or_reset(Token::Gold, d))
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            left_spans.extend(self.ribbon.render_spans(d));
        }

        let t = &self.view.telemetry;
        let spark_tail = &t.cluster_tps_history[t.cluster_tps_history.len().saturating_sub(10)..];
        let has_recent_spark = spark_tail.iter().any(|&v| v > 0);
        let mut right_spans = Vec::new();
        if area.width >= 95 && (t.active_count > 0 || has_recent_spark) {
            let spark = sparkline_str(spark_tail, 10);
            if t.active_count > 0 {
                right_spans.push(Span::styled(
                    format!("⚡{} · {:.0} t/s {spark} · ", t.active_count, t.cluster_live_tps),
                    Style::default()
                        .fg(color_or_reset(Token::Chroma, d))
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                right_spans.push(Span::styled(
                    format!("{spark} · "),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ));
            }
        }

        let cv = &self.view.cluster_vitals;
        if area.width >= 115 && cv.mem_total_gb > 0.0 {
            let gpu_part = cv
                .avg_gpu_pct
                .map(|g| format!(" · GPU {g:.0}%"))
                .unwrap_or_default();
            let vram_tok = if cv.avg_gpu_pct.is_some_and(|g| g >= 50.0) {
                Token::Chroma
            } else {
                Token::Biolume
            };
            right_spans.push(Span::styled(
                format!("RAM {:.0}/{:.0}G{gpu_part} · ", cv.mem_used_gb, cv.mem_total_gb),
                Style::default().fg(color_or_reset(vram_tok, d)),
            ));
        }

        right_spans.extend(self.poll_status_spans());

        let sum = &self.view.summary;
        let dec_color = color_or_reset(state_token(&sum.decisioning), d);
        right_spans.push(Span::styled(
            format!(
                "{}/{} serving · {:.1} GB · decisioning: ",
                sum.serving, sum.total_backends, sum.total_loaded_gb
            ),
            Style::default().fg(color_or_reset(Token::Text, d)),
        ));
        right_spans.push(Span::styled(
            format!("{} ", sum.decisioning),
            Style::default().fg(dec_color).add_modifier(Modifier::BOLD),
        ));
        let right_line = Line::from(right_spans);
        let left_line = Line::from(left_spans);
        // Reserve space for the remedy before optional telemetry on narrow screens.
        let min_left = if degraded { area.width.min(left_line.width() as u16 + 1) } else { 20 };

        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(min_left), Constraint::Length(right_line.width() as u16 + 1)])
            .split(area);

        frame.render_widget(
            Paragraph::new(left_line)
                .style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            cols[0],
        );
        frame.render_widget(
            Paragraph::new(right_line)
                .alignment(Alignment::Right)
                .style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            cols[1],
        );
    }

    /// Header spans describing how fresh the rendered snapshot is: the data
    /// age from the snapshot's own `ts`, a `(stale)` marker once the last
    /// successful poll is older than 2x the poll interval, or "reconnecting"
    /// while the latest poll is failing.
    fn poll_status_spans(&self) -> Vec<Span<'_>> {
        let d = self.depth;
        if self.poll_error.is_some() {
            return vec![Span::styled(
                "⟳ reconnecting · ".to_string(),
                Style::default()
                    .fg(color_or_reset(Token::Magma, d))
                    .add_modifier(Modifier::BOLD),
            )];
        }
        let Some(ts) = self.last_snapshot_ts else {
            return Vec::new();
        };
        let now = now_epoch_secs();
        let age = snapshot_age_secs(ts, now);
        let stale = poll_stale(self.last_poll_ok_epoch, now, POLL_INTERVAL.as_secs_f64());
        vec![Span::styled(
            format!(
                "{}{} · ",
                snapshot_age_label(age),
                if stale { " (stale)" } else { "" }
            ),
            Style::default().fg(color_or_reset(
                if stale { Token::Gold } else { Token::Muted },
                d,
            )),
        )]
    }

    fn memory_bar(&self, b: &BackendRow) -> String {
        let used = b.used_gb.unwrap_or(b.loaded_gb);
        if let Some(max) = b.max_gb.filter(|m| *m > 0.0) {
            let ratio = (used / max).clamp(0.0, 1.0);
            let filled = (ratio * 10.0).round() as usize;
            let bar: String = (0..10)
                .map(|i| if i < filled { '█' } else { '░' })
                .collect();
            format!("[{bar}] {used:.1}/{max:.0} GB")
        } else {
            let filled = if b.loaded_gb > 0.0 { 4 } else { 0 };
            let bar: String = (0..8)
                .map(|i| if i < filled { '█' } else { '░' })
                .collect();
            format!("[{bar}] {:.1} GB", b.loaded_gb)
        }
    }

    fn render_fleet(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let title = format!(" Backends ({}) ", self.view.backends.len());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.border_style(FocusPane::Fleet))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(
                        if self.focus == FocusPane::Fleet {
                            Token::Biolume
                        } else {
                            Token::Text
                        },
                        d,
                    ))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        self.layout.fleet_body = inner;

        let header = Row::new(["BACKEND", "STATE", "MEMORY", "REQ", "LOADED", "PID"])
            .style(
                Style::default()
                    .fg(color_or_reset(Token::Muted, d))
                    .bg(color_or_reset(Token::Abyss, d))
                    .add_modifier(Modifier::BOLD),
            );

        let rows: Vec<Row> = self
            .view
            .backends
            .iter()
            .map(|b| {
                let st_col = color_or_reset(state_token(&b.state_word), d);
                let glyph = state_glyph(&b.state_word);
                let bar = self.memory_bar(b);
                let loaded_str = if b.loaded_models.is_empty() {
                    "-".to_string()
                } else {
                    b.loaded_models.join(", ")
                };
                let pid_str = b
                    .pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string());
                Row::new(vec![
                    Cell::from(b.key.clone()).style(Style::default().fg(color_or_reset(Token::Text, d))),
                    Cell::from(format!("{glyph} {}", b.state_word)).style(Style::default().fg(st_col)),
                    Cell::from(bar).style(Style::default().fg(color_or_reset(Token::Biolume, d))),
                    Cell::from(b.active_requests.to_string())
                        .style(Style::default().fg(color_or_reset(Token::Muted, d))),
                    Cell::from(loaded_str).style(Style::default().fg(color_or_reset(Token::Text, d))),
                    Cell::from(pid_str).style(Style::default().fg(color_or_reset(Token::Muted, d))),
                ])
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(22),
                Constraint::Length(12),
                Constraint::Length(24),
                Constraint::Length(5),
                Constraint::Min(12),
                Constraint::Length(7),
            ],
        )
        .header(header)
        .block(block)
        .row_highlight_style(
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, d))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("› ");

        frame.render_stateful_widget(table, area, &mut self.fleet_state);
    }

    /// Issue #19: measured tok/s window for one model placement, read from
    /// the `/telemetry` snapshot's `measured` array (node keys are
    /// `host/backend` or bare `host`, mirroring fit.rs's placement keys).
    /// Returns `(tps_mean, samples, last_ts)`; None when the placement has
    /// no samples so callers never present a zero as a measurement.
    pub(crate) fn measured_window_for(
        &self,
        model: &str,
        host: &str,
        backend: &str,
    ) -> Option<(f64, usize, f64)> {
        let entries = self.last_telemetry.get("measured")?.as_array()?;
        entries
            .iter()
            .filter(|e| e.get("model").and_then(Value::as_str) == Some(model))
            .filter(|e| {
                e.get("node")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n == host || n == format!("{host}/{backend}"))
            })
            .filter_map(|e| {
                let mean = e.get("tps_mean")?.as_f64()?;
                let samples = e.get("samples")?.as_array()?.len();
                let last_ts = e.get("last_ts").and_then(Value::as_f64).unwrap_or(0.0);
                (samples > 0).then_some((mean, samples, last_ts))
            })
            .max_by(|a, b| a.2.total_cmp(&b.2))
    }

    fn render_models(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let title = format!(" Models ({}) ", self.view.models.len());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.border_style(FocusPane::Models))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(
                        if self.focus == FocusPane::Models {
                            Token::Biolume
                        } else {
                            Token::Text
                        },
                        d,
                    ))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        self.layout.models_body = inner;

        let body = inner;

        let w = inner.width;
        let show_node = w >= 76;
        let show_peak = w >= 65;
        let show_kv = w >= 90;
        let show_idle = w >= 90;

        let mut hdr_cells = vec!["", "MODEL"];
        if show_node {
            hdr_cells.push("NODE");
        }
        hdr_cells.extend(["SIZE", "BACKEND", "TOK/S"]);
        if show_peak {
            hdr_cells.push("PEAK");
        }
        if show_kv {
            hdr_cells.push("KV%");
        }
        if show_idle {
            hdr_cells.push("IDLE");
        }
        hdr_cells.push("STATUS");

        let header = Row::new(hdr_cells).style(
            Style::default()
                .fg(color_or_reset(Token::Muted, d))
                .bg(color_or_reset(Token::Abyss, d))
                .add_modifier(Modifier::BOLD),
        );

        let pulse_alt = !self.reduced_motion && ((self.pulse_phase as i32) % 2 == 1);
        let rows: Vec<Row> = self
            .view
            .models
            .iter()
            .map(|m| {
                let is_active = m.telemetry.active_streams > 0;
                let st_tok = if is_active {
                    if m.telemetry.live_tps.is_some_and(|t| t > 0.0) {
                        Token::Chroma
                    } else {
                        Token::Gold
                    }
                } else if m.is_loaded {
                    Token::Chroma
                } else {
                    state_token(&m.backend_state)
                };
                let st_col = color_or_reset(st_tok, d);
                let dot = if is_active {
                    if pulse_alt { "◉" } else { "●" }
                } else if m.is_loaded {
                    "●"
                } else {
                    state_glyph(&m.backend_state)
                };
                let mem_str = m
                    .memory_gb
                    .map(|g| format!("{g:.1} GB"))
                    .unwrap_or_else(|| "-".to_string());

                let (tps_text, tps_style) = if is_active {
                    if let Some(live) = m.telemetry.live_tps.filter(|&v| v > 0.0) {
                        let glyph = if pulse_alt { "✦" } else { "⚡" };
                        (
                            format!("{glyph} {live:.1}"),
                            Style::default()
                                .fg(color_or_reset(Token::Chroma, d))
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        (
                            "… prefill".to_string(),
                            Style::default()
                                .fg(color_or_reset(Token::Gold, d))
                                .add_modifier(Modifier::BOLD),
                        )
                    }
                } else if let Some((mean, samples, _)) =
                    self.measured_window_for(&m.name, &m.host, &m.backend)
                {
                    // Issue #19: rolling measured window, labelled with its
                    // sample count; historic averages keep the plain `~` form.
                    let tok = if m.is_loaded { Token::Biolume } else { Token::Muted };
                    (
                        format!("⚡{mean:.0}·{samples}"),
                        Style::default().fg(color_or_reset(tok, d)),
                    )
                } else if let Some(avg) = m.telemetry.avg_tps {
                    let tok = if m.is_loaded { Token::Biolume } else { Token::Muted };
                    (
                        format!("~{avg:.0}"),
                        Style::default().fg(color_or_reset(tok, d)),
                    )
                } else {
                    ("-".to_string(), Style::default().fg(color_or_reset(Token::Muted, d)))
                };

                let status_str = if is_active {
                    format!("serving ({})", m.telemetry.active_streams)
                } else {
                    m.backend_state.clone()
                };

                let mut cells = vec![
                    Cell::from(dot).style(Style::default().fg(st_col)),
                    Cell::from(m.display_name.clone()).style(Style::default().fg(color_or_reset(Token::Text, d))),
                ];
                if show_node {
                    let is_coordinator = self.view.coordinator.as_deref() == Some(m.host.as_str());
                    let node_text = if is_coordinator {
                        format!("{} ◆", m.host)
                    } else {
                        m.host.clone()
                    };
                    cells.push(
                        Cell::from(node_text).style(Style::default().fg(color_or_reset(
                            if is_active { Token::Text } else { Token::Muted },
                            d,
                        ))),
                    );
                }
                cells.push(Cell::from(mem_str).style(Style::default().fg(color_or_reset(Token::Muted, d))));
                cells.push(
                    Cell::from(m.backend.clone())
                        .style(Style::default().fg(color_or_reset(Token::Biolume, d))),
                );
                cells.push(Cell::from(tps_text).style(tps_style));
                if show_peak {
                    let pk = m
                        .telemetry
                        .max_tps
                        .map(|v| format!("↑{v:.0}"))
                        .unwrap_or_else(|| "-".to_string());
                    let pk_tok = if m.telemetry.max_tps.is_some() {
                        Token::Violet
                    } else {
                        Token::Muted
                    };
                    cells.push(Cell::from(pk).style(Style::default().fg(color_or_reset(pk_tok, d))));
                }
                if show_kv {
                    let kv = m
                        .telemetry
                        .cache_hit_pct
                        .map(|v| format!("{v:.0}%"))
                        .unwrap_or_else(|| "-".to_string());
                    cells.push(
                        Cell::from(kv).style(Style::default().fg(color_or_reset(
                            if m.telemetry.cache_hit_pct.is_some() {
                                Token::Biolume
                            } else {
                                Token::Muted
                            },
                            d,
                        ))),
                    );
                }
                if show_idle {
                    let (idle_txt, idle_tok) = if m.is_loaded {
                        match m.telemetry.eviction_remaining_s {
                            Some(rem) => (
                                format_duration_short(rem),
                                if rem < 120.0 { Token::Gold } else { Token::Muted },
                            ),
                            None => ("-".to_string(), Token::Muted),
                        }
                    } else {
                        ("-".to_string(), Token::Muted)
                    };
                    cells.push(
                        Cell::from(idle_txt).style(Style::default().fg(color_or_reset(idle_tok, d))),
                    );
                }
                cells.push(Cell::from(status_str).style(Style::default().fg(st_col)));
                Row::new(cells)
            })
            .collect();

        let mut constraints = vec![Constraint::Length(2), Constraint::Min(15)];
        if show_node {
            constraints.push(Constraint::Length(9));
        }
        constraints.extend([
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(10),
        ]);
        if show_peak {
            constraints.push(Constraint::Length(7));
        }
        if show_kv {
            constraints.push(Constraint::Length(5));
        }
        if show_idle {
            constraints.push(Constraint::Length(7));
        }
        constraints.push(Constraint::Length(11));

        frame.render_widget(block, area);
        let table = Table::new(rows, constraints)
        .header(header)
        .row_highlight_style(
            Style::default()
                .bg(color_or_reset(Token::RowHighlightBg, d))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("›");

        frame.render_stateful_widget(table, body, &mut self.models_state);
    }

    fn render_drawer(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(self.border_style(FocusPane::Drawer));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 2 || inner.width < 10 {
            return;
        }

        let tab_bar = Rect::new(inner.x, inner.y, inner.width, 1);
        let content = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);

        let live_cnt = self.view.telemetry.active_count;
        let compact = inner.width < 66;
        let live_label = if live_cnt > 0 {
            if compact {
                format!("[4]Live({live_cnt})")
            } else {
                format!("[4] Live ({live_cnt})")
            }
        } else if compact {
            "[4]Live".to_string()
        } else {
            "[4] Live".to_string()
        };
        let tabs: Vec<(DrawerTab, String)> = if compact {
            vec![
                (DrawerTab::Inspector, "[1] Inspector".to_string()),
                (DrawerTab::Decisions, "[2]Dec".to_string()),
                (DrawerTab::Events, "[3]Evt".to_string()),
                (DrawerTab::Live, live_label),
                (DrawerTab::Nodes, "[5]Node".to_string()),
            ]
        } else {
            vec![
                (DrawerTab::Inspector, "[1] Inspector".to_string()),
                (DrawerTab::Decisions, "[2] Decisions".to_string()),
                (DrawerTab::Events, "[3] Events".to_string()),
                (DrawerTab::Live, live_label),
                (DrawerTab::Nodes, "[5] Nodes".to_string()),
            ]
        };
        let mut x = tab_bar.x;
        let mut tab_spans = Vec::new();
        for (tab, label) in tabs {
            let active = self.drawer_tab == tab;
            let style = if active {
                Style::default()
                    .fg(color_or_reset(Token::Ink, d))
                    .bg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD)
            } else if tab == DrawerTab::Live && live_cnt > 0 {
                Style::default()
                    .fg(color_or_reset(Token::Chroma, d))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color_or_reset(Token::Muted, d))
            };
            let padded_lbl = if !compact || active {
                format!(" {label} ")
            } else {
                label
            };
            let w = padded_lbl.chars().count() as u16;
            let rect = Rect::new(x, tab_bar.y, w.min(tab_bar.right().saturating_sub(x)), 1);
            self.layout.drawer_tabs.push((tab, rect));
            tab_spans.push(Span::styled(padded_lbl, style));
            tab_spans.push(Span::raw(" "));
            x = x.saturating_add(w + 1);
        }
        frame.render_widget(
            Paragraph::new(Line::from(tab_spans))
                .style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            tab_bar,
        );

        match self.drawer_tab {
            DrawerTab::Inspector => self.render_inspector(frame, content),
            DrawerTab::Decisions => self.render_decisions(frame, content),
            DrawerTab::Events => self.render_events(frame, content),
            DrawerTab::Live => self.render_live(frame, content),
            DrawerTab::Nodes => self.render_nodes(frame, content),
        }
    }

    fn render_inspector(&mut self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let padded = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            area.height.saturating_sub(1),
        );
        if padded.height < 3 || padded.width < 10 {
            return;
        }

        let mut lines = Vec::new();
        let selected_model = self.selected_model().cloned();
        let selected_backend = self.selected_backend().cloned();
        let fleet_mode = self.focus == FocusPane::Fleet && selected_backend.is_some();

        if let (true, Some(b)) = (fleet_mode, selected_backend.as_ref()) {
            let st_col = color_or_reset(state_token(&b.state_word), d);
            lines.push(Line::from(vec![
                Span::styled(
                    b.key.clone(),
                    Style::default()
                        .fg(color_or_reset(Token::Text, d))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    format!("{} {}", state_glyph(&b.state_word), b.state_word),
                    Style::default().fg(st_col),
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("Host:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("{} ({})", b.host, b.backend),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Memory:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(self.memory_bar(b), Style::default().fg(color_or_reset(Token::Text, d))),
            ]));
            if b.headroom_gb.is_some() || b.pressure.is_some() || b.soft_gb.is_some() {
                let mut vram_parts = Vec::new();
                if let Some(p) = &b.pressure {
                    vram_parts.push(format!("pressure {p}"));
                }
                if let Some(h) = b.headroom_gb {
                    vram_parts.push(format!("{h:.1} GB free"));
                }
                if let (Some(soft), Some(hard)) = (b.soft_gb, b.hard_gb) {
                    vram_parts.push(format!("soft {soft:.0}/hard {hard:.0} GB"));
                }
                lines.push(Line::from(vec![
                    Span::styled("Headroom:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        vram_parts.join(" · "),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }
            lines.push(Line::from(vec![
                Span::styled("Active:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    if b.live_tps > 0.0 {
                        format!("{} reqs · ⚡ {:.1} t/s", b.active_requests, b.live_tps)
                    } else {
                        format!("{} reqs", b.active_requests)
                    },
                    Style::default().fg(color_or_reset(
                        if b.active_requests > 0 { Token::Chroma } else { Token::Text },
                        d,
                    )),
                ),
            ]));
            if !b.loaded_models.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled("Loaded:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        b.loaded_models.join(", "),
                        Style::default().fg(color_or_reset(Token::Biolume, d)),
                    ),
                ]));
            }
            if let Some(pid) = b.pid {
                lines.push(Line::from(vec![
                    Span::styled("PID:       ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        pid.to_string(),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }
            if let Some(nv) = self.view.nodes.iter().find(|n| n.host == b.host) {
                if let Some(chip) = nv.chip.as_deref().or(nv.gpu_name.as_deref()) {
                    lines.push(Line::from(vec![
                        Span::styled("Silicon:   ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            chip.to_string(),
                            Style::default().fg(color_or_reset(Token::Biolume, d)),
                        ),
                    ]));
                }
                if self.vitals_misses.state(&nv.host) != HostState::Offline {
                    let mut gpu_parts = Vec::new();
                    if let Some(gpu) = nv.gpu_util_pct {
                        gpu_parts.push(format!("{gpu:.0}%"));
                    }
                    if let (Some(gu), Some(gt)) = (nv.gpu_mem_used_gb, nv.gpu_mem_total_gb.filter(|&x| x > 0.0)) {
                        gpu_parts.push(format!("{gu:.1}/{gt:.0}G"));
                    }
                    if let Some(temp) = nv.gpu_temp_c {
                        gpu_parts.push(format!("{temp:.0}°C"));
                    }
                    if let Some(pwr) = nv.gpu_power_w {
                        gpu_parts.push(format!("{pwr:.1}W"));
                    }
                    if !gpu_parts.is_empty() {
                        lines.push(Line::from(vec![
                            Span::styled("Node GPU:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                            Span::styled(
                                gpu_parts.join(" · "),
                                Style::default().fg(color_or_reset(Token::Text, d)),
                            ),
                        ]));
                    }
                    let mut sys_parts = Vec::new();
                    if let Some(cpu) = nv.cpu_pct {
                        sys_parts.push(format!("CPU {cpu:.0}%"));
                    }
                    if let (Some(mu), Some(mt)) = (nv.mem_used_gb, nv.mem_total_gb.filter(|&x| x > 0.0)) {
                        sys_parts.push(format!("RAM {mu:.1}/{mt:.0}G"));
                    }
                    if let Some(load) = nv.load_1m {
                        sys_parts.push(format!("ld {load:.2}"));
                    }
                    if !sys_parts.is_empty() {
                        lines.push(Line::from(vec![
                            Span::styled("Node Sys:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                            Span::styled(
                                sys_parts.join(" · "),
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                        ]));
                    }
                }
            }
            if let Some(err) = b.error.as_deref().filter(|e| !e.is_empty()) {
                let err_tok = if b.state_word == "on demand" {
                    Token::Biolume
                } else {
                    Token::Magma
                };
                lines.push(Line::from(""));
                lines.push(Line::from(vec![
                    Span::styled("Error:     ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(err.to_string(), Style::default().fg(color_or_reset(err_tok, d))),
                ]));
                lines.push(Line::from(vec![
                    Span::styled("Hint:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        diagnose_backend_error(b).to_string(),
                        Style::default().fg(color_or_reset(Token::Gold, d)),
                    ),
                ]));
            }
        } else if let Some(m) = &selected_model {
            let st_col = color_or_reset(
                if m.is_loaded {
                    Token::Chroma
                } else {
                    state_token(&m.backend_state)
                },
                d,
            );
            lines.push(Line::from(vec![
                Span::styled(
                    m.display_name.clone(),
                    Style::default()
                        .fg(color_or_reset(Token::Text, d))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    format!("{} {}", state_glyph(&m.backend_state), m.backend_state),
                    Style::default().fg(st_col),
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("Host:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("{} / {}", m.host, m.backend),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Memory:    ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    m.memory_gb
                        .map(|g| format!("{g:.1} GB"))
                        .unwrap_or_else(|| "-".into()),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Placement: ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    m.placement_kind.clone(),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("Model ID:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    m.model_id.clone(),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ),
            ]));

            let tel = &m.telemetry;
            if tel.active_streams > 0 {
                let phase_str = tel.phase.as_deref().unwrap_or("active");
                let live_txt = match tel.live_tps.filter(|&v| v > 0.0) {
                    Some(t) => format!("⚡ {t:.1} t/s ({phase_str} · {} req)", tel.active_streams),
                    None => format!("{phase_str} ({} req)", tel.active_streams),
                };
                lines.push(Line::from(vec![
                    Span::styled("Live:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        live_txt,
                        Style::default()
                            .fg(color_or_reset(Token::Chroma, d))
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            }

            // Issue #19: measured tok/s window from the stats store, only
            // when samples exist — never presented as a zero or as live.
            if let Some((mean, samples, _)) =
                self.measured_window_for(&m.name, &m.host, &m.backend)
            {
                lines.push(Line::from(vec![
                    Span::styled(
                        "Measured:  ",
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    ),
                    Span::styled(
                        format!("~{mean:.1} t/s (measured, n={samples})"),
                        Style::default().fg(color_or_reset(Token::Biolume, d)),
                    ),
                ]));
            }

            if tel.avg_tps.is_some() || tel.max_tps.is_some() {
                let mut h_parts = Vec::new();
                if let Some(avg) = tel.avg_tps {
                    h_parts.push(format!("avg {avg:.1}"));
                }
                if let Some(max) = tel.max_tps {
                    match &tel.max_tps_node {
                        Some(n) => h_parts.push(format!("max {max:.1} ({n})")),
                        None => h_parts.push(format!("max {max:.1}")),
                    }
                }
                lines.push(Line::from(vec![
                    Span::styled("Historic:  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        h_parts.join(" · "),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }

            for n in &tel.by_node {
                let avg_s = n
                    .avg_tps
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "-".to_string());
                let max_s = n
                    .max_tps
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "-".to_string());
                lines.push(Line::from(vec![
                    Span::styled("  node     ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        format!("{:<9} {avg_s}/{max_s} t/s ({})", n.node, n.requests),
                        Style::default().fg(color_or_reset(Token::Biolume, d)),
                    ),
                ]));
            }

            if tel.ttft_p50_ms.is_some() || tel.cache_hit_pct.is_some() {
                let mut l_parts = Vec::new();
                if let Some(p50) = tel.ttft_p50_ms {
                    if let Some(p95) = tel.ttft_p95_ms.filter(|&v| (v - p50).abs() > 1.0) {
                        l_parts.push(format!("TTFT {p50:.0}/{p95:.0}ms"));
                    } else {
                        l_parts.push(format!("TTFT {p50:.0}ms"));
                    }
                }
                if let Some(kv) = tel.cache_hit_pct {
                    l_parts.push(format!("KV {kv:.1}%"));
                }
                lines.push(Line::from(vec![
                    Span::styled("Latency:   ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(
                        l_parts.join(" · "),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                ]));
            }

            if m.is_loaded {
                if let (Some(idle_s), Some(rem_s)) = (tel.idle_seconds, tel.eviction_remaining_s) {
                    let ttl_s = (self.view.idle_minutes * 60.0).max(1.0);
                    let filled = ((idle_s / ttl_s).clamp(0.0, 1.0) * 6.0).round() as usize;
                    let bar: String = (0..6).map(|i| if i < filled { '▓' } else { '░' }).collect();
                    let col = if rem_s < 120.0 { Token::Gold } else { Token::Muted };
                    lines.push(Line::from(vec![
                        Span::styled("Idle:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!(
                                "[{bar}] {} / {:.0}m (evicts {})",
                                format_duration_short(idle_s),
                                self.view.idle_minutes,
                                format_duration_short(rem_s)
                            ),
                            Style::default().fg(color_or_reset(col, d)),
                        ),
                    ]));
                }
            }

            if let Some(b) = self.last_bench.get(&m.name) {
                let (txt, tok) = if b.ok {
                    let tps_s = b
                        .tps
                        .map(|t| format!("{t:.1} t/s"))
                        .unwrap_or_else(|| "-".into());
                    let ttft_s = b
                        .ttft_ms
                        .map(|ms| format!("TTFT {ms:.0}ms"))
                        .unwrap_or_else(|| "TTFT -".into());
                    (format!("{tps_s} · {ttft_s} ({})", b.time_str), Token::Violet)
                } else {
                    (
                        format!(
                            "failed: {}",
                            b.error.as_deref().unwrap_or("error")
                        ),
                        Token::Magma,
                    )
                };
                lines.push(Line::from(vec![
                    Span::styled("Bench:     ", Style::default().fg(color_or_reset(Token::Muted, d))),
                    Span::styled(txt, Style::default().fg(color_or_reset(tok, d))),
                ]));
            }

            let backend_key = format!("{}/{}", m.host, m.backend);
            if let Some(b) = self.view.backends.iter().find(|b| b.key == backend_key) {
                if b.state_word == "down" {
                    if let Some(err) = b.error.as_deref().filter(|e| !e.is_empty()) {
                        lines.push(Line::from(""));
                        lines.push(Line::from(vec![
                            Span::styled(
                                "Error:     ",
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                            Span::styled(
                                err.to_string(),
                                Style::default().fg(color_or_reset(Token::Magma, d)),
                            ),
                        ]));
                        lines.push(Line::from(vec![
                            Span::styled(
                                "Hint:      ",
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                            Span::styled(
                                diagnose_backend_error(b).to_string(),
                                Style::default().fg(color_or_reset(Token::Gold, d)),
                            ),
                        ]));
                    }
                }
            }
        } else {
            lines.push(Line::from(Span::styled(
                "No model selected",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        }

        let buttons: Vec<(AppAction, &str, Token)> = if fleet_mode {
            vec![
                (AppAction::Probe, "[p] Probe", Token::Biolume),
                (AppAction::Sweep, "[s] Sweep", Token::Chroma),
                (AppAction::Reload, "[r] Reload", Token::Muted),
            ]
        } else if let Some(m) = selected_model.as_ref() {
            {
                vec![
                    (AppAction::Load(m.name.clone()), "[l] Load", Token::Chroma),
                    (AppAction::Unload(m.name.clone()), "[u] Unload", Token::Gold),
                    (AppAction::Bench(m.name.clone()), "[b] Bench", Token::Violet),
                    (AppAction::Probe, "[p] Probe", Token::Biolume),
                    (AppAction::Sweep, "[s] Sweep", Token::Biolume),
                    (AppAction::Reload, "[r] Reload", Token::Muted),
                ]
            }
        } else {
            vec![
                (AppAction::Probe, "[p] Probe", Token::Biolume),
                (AppAction::Sweep, "[s] Sweep", Token::Biolume),
                (AppAction::Reload, "[r] Reload", Token::Muted),
            ]
        };

        let btn_row_count = count_button_rows(&buttons, padded.x, padded.right());
        let reserve_bottom = btn_row_count + 1;
        let spark_data = selected_model
            .as_ref()
            .filter(|_| !fleet_mode)
            .map(|m| m.telemetry.tps_history.as_slice())
            .unwrap_or(&[]);

        let eff_w = padded.width.saturating_sub(2).max(1);
        let wrapped_rows: u16 = lines
            .iter()
            .map(|l| (l.width() as u16).div_ceil(eff_w).max(1))
            .sum();

        let spark_height: u16 =
            if !spark_data.is_empty() && padded.height >= wrapped_rows + reserve_bottom + 4 {
                3
            } else {
                0
            };
        let max_info_h = padded
            .height
            .saturating_sub(reserve_bottom + spark_height)
            .max(1);
        let info_height = wrapped_rows.min(max_info_h);
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            Rect::new(padded.x, padded.y, padded.width, info_height),
        );

        if spark_height == 3 {
            let sy = padded.y + info_height + 1;
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "Throughput trend (tok/s)",
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ))),
                Rect::new(padded.x, sy, padded.width, 1),
            );
            let spark_widget = Sparkline::default()
                .data(spark_data)
                .style(Style::default().fg(color_or_reset(Token::Biolume, d)));
            frame.render_widget(
                spark_widget,
                Rect::new(padded.x, sy + 1, padded.width, 1),
            );
        }

        let btn_y = padded.y + info_height + spark_height + 1;
        if btn_y < padded.y + padded.height {
            let mut bx = padded.x;
            let mut by = btn_y;
            let mut rows: Vec<(u16, Vec<Span<'static>>)> = vec![(by, Vec::new())];
            for (act, label, tok) in buttons {
                let w = label.len() as u16 + 2;
                if bx > padded.x && bx.saturating_add(w) > padded.right() {
                    by = by.saturating_add(1);
                    if by >= padded.y + padded.height {
                        break;
                    }
                    bx = padded.x;
                    rows.push((by, Vec::new()));
                }
                let avail_w = w.min(padded.right().saturating_sub(bx));
                if avail_w == 0 {
                    continue;
                }
                let rect = Rect::new(bx, by, avail_w, 1);
                self.layout.action_buttons.push((act, rect));
                if let Some((_, spans)) = rows.last_mut() {
                    spans.push(Span::styled(
                        format!(" {label} "),
                        Style::default()
                            .fg(color_or_reset(tok, d))
                            .bg(color_or_reset(Token::Abyss, d))
                            .add_modifier(Modifier::BOLD),
                    ));
                    spans.push(Span::raw(" "));
                }
                bx = bx.saturating_add(w + 1);
            }
            for (ry, spans) in rows {
                if !spans.is_empty() && ry < padded.y + padded.height {
                    frame.render_widget(
                        Paragraph::new(Line::from(spans)),
                        Rect::new(padded.x, ry, padded.width, 1),
                    );
                }
            }
        }
    }

    fn render_decisions(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        if self.decisions.is_empty() {
            frame.render_widget(
                Paragraph::new(" No routing decisions logged yet.\n Send a request with model=\"auto\" to see live decisions.")
                    .style(Style::default().fg(color_or_reset(Token::Muted, d))),
                area,
            );
            return;
        }
        let max_rows = area.height as usize;
        let start = self.drawer_scroll.min(self.decisions.len().saturating_sub(1));
        let lines: Vec<Line> = self
            .decisions
            .iter()
            .skip(start)
            .take(max_rows)
            .map(|dec| {
                let tier_tok = match dec.tier.as_str() {
                    "trivial" => Token::Chroma,
                    "normal" => Token::Biolume,
                    "heavy" => Token::Gold,
                    _ => Token::Magma,
                };
                Line::from(vec![
                    Span::styled(
                        format!(" {} ", dec.time_str),
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    ),
                    Span::styled(
                        format!("{:<8}", dec.tier),
                        Style::default()
                            .fg(color_or_reset(tier_tok, d))
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" {} ", dec.model),
                        Style::default().fg(color_or_reset(Token::Text, d)),
                    ),
                    Span::styled(
                        format!("({})", dec.preflight),
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    ),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn render_events(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        if self.events.is_empty() {
            frame.render_widget(
                Paragraph::new(" No events recorded yet.")
                    .style(Style::default().fg(color_or_reset(Token::Muted, d))),
                area,
            );
            return;
        }
        let max_rows = area.height as usize;
        let start = self.drawer_scroll.min(self.events.len().saturating_sub(1));
        let lines: Vec<Line> = self
            .events
            .iter()
            .rev()
            .skip(start)
            .take(max_rows)
            .map(|e| {
                Line::from(Span::styled(
                    format!(" {e}"),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn render_live(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let tel = &self.view.telemetry;
        let mut lines = Vec::new();
        let pulse_alt = !self.reduced_motion && ((self.pulse_phase as i32) % 2 == 1);
        let glyph = if pulse_alt { "✦" } else { "⚡" };

        lines.push(Line::from(vec![
            Span::styled(
                " In-flight: ",
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{} active · {:.1} t/s cluster", tel.active_count, tel.cluster_live_tps),
                Style::default().fg(color_or_reset(
                    if tel.active_count > 0 { Token::Chroma } else { Token::Muted },
                    d,
                )),
            ),
        ]));

        if tel.active_streams.is_empty() {
            lines.push(Line::from(Span::styled(
                "   (idle — waiting for requests)",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            self.append_active_stream_lines(&mut lines, glyph, d);
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " Recent completions:",
            Style::default()
                .fg(color_or_reset(Token::Biolume, d))
                .add_modifier(Modifier::BOLD),
        )));
        if tel.recent_requests.is_empty() {
            lines.push(Line::from(Span::styled(
                "   No completed requests recorded yet.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            self.append_recent_request_lines(&mut lines, d, usize::MAX);
        }

        let start = self.drawer_scroll.min(lines.len().saturating_sub(1));
        let visible: Vec<Line> = lines.into_iter().skip(start).collect();
        frame.render_widget(Paragraph::new(visible).wrap(Wrap { trim: false }), area);
    }

    fn append_active_stream_lines(&self, lines: &mut Vec<Line<'static>>, glyph: &str, d: ColorDepth) {
        for s in &self.view.telemetry.active_streams {
            let tps_s = s
                .live_tps
                .map(|t| format!("{t:.1} t/s"))
                .unwrap_or_else(|| s.phase.clone());
            let tier_s = s
                .tier
                .as_deref()
                .map(|t| format!(" [{t}]"))
                .unwrap_or_default();
            let ttft_s = s
                .ttft_ms
                .map(|ms| format!(" TTFT {ms:.0}ms"))
                .unwrap_or_default();
            let tok = if s.phase == "streaming" {
                Token::Chroma
            } else {
                Token::Gold
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {glyph} "),
                    Style::default()
                        .fg(color_or_reset(tok, d))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}@{} ", s.model, s.node),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
                Span::styled(
                    format!("{tps_s} · {} tok{ttft_s}{tier_s}", s.completion_tokens),
                    Style::default().fg(color_or_reset(tok, d)),
                ),
            ]));
        }
    }

    fn append_recent_request_lines(
        &self,
        lines: &mut Vec<Line<'static>>,
        d: ColorDepth,
        limit: usize,
    ) {
        for r in self.view.telemetry.recent_requests.iter().take(limit) {
            let tps_s = r
                .tps
                .map(|t| format!("{t:.1} t/s"))
                .unwrap_or_else(|| format!("{:.0}ms", r.duration_ms));
            let kv_s = r
                .cache_hit_pct
                .filter(|&p| p > 0.0)
                .map(|p| format!(" KV {p:.0}%"))
                .unwrap_or_default();
            let status_tok = if r.status < 400 {
                Token::Text
            } else {
                Token::Magma
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {} ", r.time_str),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ),
                Span::styled(
                    format!("{}@{} ", r.model, r.node),
                    Style::default().fg(color_or_reset(status_tok, d)),
                ),
                Span::styled(
                    format!("{tps_s} ({}t){kv_s}", r.completion_tokens),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ),
            ]));
        }
    }

    fn render_live_mini_pane(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let tel = &self.view.telemetry;
        let title = if self.worker {
            " Live Traffic · worker view ".to_string()
        } else if tel.active_count > 0 {
            format!(
                " Live Traffic · ⚡{} active · {:.1} t/s ",
                tel.active_count, tel.cluster_live_tps
            )
        } else {
            " Live Traffic · idle ".to_string()
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(color_or_reset(
                if tel.active_count > 0 {
                    Token::Chroma
                } else {
                    Token::BorderDim
                },
                d,
            )))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(
                        if tel.active_count > 0 {
                            Token::Chroma
                        } else {
                            Token::Text
                        },
                        d,
                    ))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 2 || inner.width < 10 {
            return;
        }
        let pulse_alt = !self.reduced_motion && ((self.pulse_phase as i32) % 2 == 1);
        let glyph = if pulse_alt { "✦" } else { "⚡" };
        let mut lines = Vec::new();
        if self.worker {
            lines.push(Line::from(Span::styled(
                " Worker view — live traffic and routing run on the coordinator.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
            lines.push(Line::from(Span::styled(
                " Load, unload, sweep and probe work from here.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            return;
        }
        if !tel.active_streams.is_empty() {
            self.append_active_stream_lines(&mut lines, glyph, d);
        }
        if tel.recent_requests.is_empty() && tel.active_streams.is_empty() {
            lines.push(Line::from(Span::styled(
                " No recent requests — press b to bench or t to route-test.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            self.append_recent_request_lines(&mut lines, d, inner.height as usize);
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

    fn node_card_lines(&self, nv: &crate::vitals::NodeVitals, d: ColorDepth) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        // Hysteresis (#97): only Offline renders the offline glyph; Degraded
        // keeps a distinct mark so one missed sample cannot flip the card.
        let (glyph, col, state_txt) = match self.vitals_misses.state(&nv.host) {
            HostState::Healthy => ("●", Token::Chroma, nv.source.as_str()),
            HostState::Degraded => (crate::tui::vitals::DEGRADED_MARK, Token::Gold, "degraded"),
            HostState::Offline => ("○", Token::Magma, "offline"),
        };
        let chip_s = nv
            .chip
            .as_deref()
            .or(nv.gpu_name.as_deref())
            .unwrap_or(&nv.os);
        let is_coordinator = self.view.coordinator.as_deref() == Some(nv.host.as_str());
        let role_txt = if is_coordinator {
            "coordinator".to_string()
        } else {
            state_txt.to_string()
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {glyph} "), Style::default().fg(color_or_reset(col, d))),
            Span::styled(
                format!("{:<10} ", nv.host),
                Style::default()
                    .fg(color_or_reset(Token::Text, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{chip_s} ({role_txt})"),
                Style::default().fg(color_or_reset(
                    if is_coordinator { Token::Gold } else { Token::Biolume },
                    d,
                )),
            ),
        ]));
        if self.vitals_misses.state(&nv.host) == HostState::Offline {
            if let Some(mem) = nv.mem_total_gb {
                lines.push(Line::from(Span::styled(
                    format!("   configured {:.0} GB · {} · offline", mem, nv.os),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                )));
            }
            return lines;
        }
        if nv.gpu_util_pct.is_some() || nv.gpu_mem_total_gb.is_some() {
            let gp = nv.gpu_util_pct.unwrap_or(0.0);
            let bar = ratio_bar(gp, 100.0, 6);
            let mem_s = match (nv.gpu_mem_used_gb, nv.gpu_mem_total_gb) {
                (Some(u), Some(t)) if t > 0.0 => format!(" · {u:.1}/{t:.0}G"),
                (Some(u), None) => format!(" · {u:.1}G"),
                _ => String::new(),
            };
            let therm = match (nv.gpu_temp_c, nv.gpu_power_w) {
                (Some(tc), Some(pw)) => format!(" · {tc:.0}°C · {pw:.1}W"),
                (Some(tc), None) => format!(" · {tc:.0}°C"),
                (None, Some(pw)) => format!(" · {pw:.1}W"),
                _ => String::new(),
            };
            lines.push(Line::from(vec![
                Span::styled("   GPU ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{bar}] {gp:>3.0}%{mem_s}{therm}"),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
        }
        if let (Some(u), Some(t)) = (nv.mem_used_gb, nv.mem_total_gb.filter(|&x| x > 0.0)) {
            let bar = ratio_bar(u, t, 6);
            let swap_s = nv
                .swap_used_gb
                .filter(|&s| s > 0.0)
                .map(|s| format!(" · swp {s:.1}G"))
                .unwrap_or_default();
            let pres_s = nv
                .mem_pressure
                .as_deref()
                .map(|p| format!(" · {p}"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled("   RAM ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{bar}] {u:.1}/{t:.0}G{swap_s}{pres_s}"),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
        }
        if nv.cpu_pct.is_some() || nv.load_1m.is_some() {
            let cp = nv.cpu_pct.unwrap_or(0.0);
            let bar = ratio_bar(cp, 100.0, 6);
            let load_s = nv
                .load_1m
                .map(|l| format!(" · ld {l:.2}"))
                .unwrap_or_default();
            let core_s = nv
                .cpu_cores
                .map(|c| format!(" · {c}c"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled("   CPU ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{bar}] {cp:>3.0}%{load_s}{core_s}"),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ),
            ]));
        }
        lines
    }

    fn render_cluster_vitals_pane(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let cv = &self.view.cluster_vitals;
        let tel = &self.view.telemetry;
        let gpu_hdr = cv
            .avg_gpu_pct
            .map(|g| format!(" · GPU {g:.0}%"))
            .unwrap_or_default();
        // Hysteresis (#97): once node samples are flowing, the online count is
        // the tracker's — degraded hosts still count online until the miss
        // threshold flips them offline.
        let (machines_online, machines_total) = if self.view.nodes.is_empty() {
            (cv.nodes_online, cv.nodes_total)
        } else {
            let (o, t) = self.vitals_misses.machines_count(cv.nodes_total as u32);
            (o as usize, t as usize)
        };
        let title = if cv.mem_total_gb > 0.0 {
            format!(
                " Machines ({}/{}) · Cluster · RAM {:.0}/{:.0}G{gpu_hdr} ",
                machines_online, machines_total, cv.mem_used_gb, cv.mem_total_gb
            )
        } else {
            format!(" Machines ({}/{}) · Cluster ", machines_online, machines_total)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(color_or_reset(Token::BorderDim, d)))
            .title(Span::styled(
                title,
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 4 || inner.width < 20 {
            return;
        }

        let has_spark = !tel.cluster_tps_history.is_empty() && inner.height >= 10;
        let top_rows: u16 = if has_spark { 3 } else { 1 };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(top_rows), Constraint::Min(3)])
            .split(inner);

        if has_spark {
            let sub = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Length(2)])
                .split(chunks[0]);
            let pwr_s = cv
                .total_gpu_power_w
                .map(|w| format!(" · GPU {w:.1}W"))
                .unwrap_or_default();
            let tps_lbl = if tel.active_count > 0 {
                format!(" ⚡ {} active · {:.1} t/s cluster{pwr_s}", tel.active_count, tel.cluster_live_tps)
            } else {
                format!(
                    " Cluster GPU {:.1}/{:.0} GB · CPU {:.0}%{pwr_s}",
                    cv.gpu_mem_used_gb,
                    cv.gpu_mem_total_gb,
                    cv.avg_cpu_pct.unwrap_or(0.0)
                )
            };
            frame.render_widget(
                Paragraph::new(Span::styled(
                    tps_lbl,
                    Style::default().fg(color_or_reset(
                        if tel.active_count > 0 { Token::Chroma } else { Token::Muted },
                        d,
                    )),
                )),
                sub[0],
            );
            frame.render_widget(
                Sparkline::default()
                    .data(&tel.cluster_tps_history)
                    .style(Style::default().fg(color_or_reset(Token::Biolume, d))),
                sub[1],
            );
        } else {
            let summary = format!(
                " RAM {:.1}/{:.0} GB · GPU {:.1}/{:.0} GB · CPU {:.0}%",
                cv.mem_used_gb,
                cv.mem_total_gb,
                cv.gpu_mem_used_gb,
                cv.gpu_mem_total_gb,
                cv.avg_cpu_pct.unwrap_or(0.0)
            );
            frame.render_widget(
                Paragraph::new(Span::styled(
                    summary,
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                )),
                chunks[0],
            );
        }

        let nodes_area = chunks[1];
        if self.view.nodes.is_empty() {
            return;
        }
        if inner.width >= 66 && self.view.nodes.len() >= 2 {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(nodes_area);
            for (i, nv) in self.view.nodes.iter().take(2).enumerate() {
                let card = self.node_card_lines(nv, d);
                frame.render_widget(Paragraph::new(card).wrap(Wrap { trim: false }), cols[i]);
            }
        } else {
            let mut card_lines = Vec::new();
            for nv in &self.view.nodes {
                card_lines.extend(self.node_card_lines(nv, d));
            }
            frame.render_widget(
                Paragraph::new(card_lines).wrap(Wrap { trim: false }),
                nodes_area,
            );
        }
    }

    fn render_nodes(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let cv = &self.view.cluster_vitals;
        let mut lines = Vec::new();

        // Same tracker-backed online count as the vitals pane header (#97).
        let (online, total) = if self.view.nodes.is_empty() {
            (cv.nodes_online as u32, cv.nodes_total as u32)
        } else {
            self.vitals_misses.machines_count(cv.nodes_total as u32)
        };

        lines.push(Line::from(vec![
            Span::styled(
                " Cluster: ",
                Style::default()
                    .fg(color_or_reset(Token::Biolume, d))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{online}/{total} nodes online"),
                Style::default().fg(color_or_reset(
                    if online == total && total > 0 {
                        Token::Chroma
                    } else if online > 0 {
                        Token::Gold
                    } else {
                        Token::Magma
                    },
                    d,
                )),
            ),
            Span::styled(
                match &self.view.coordinator {
                    Some(c) => format!(" · coordinator {c}"),
                    None => " · no coordinator".to_string(),
                },
                Style::default().fg(color_or_reset(Token::Gold, d)),
            ),
        ]));

        if cv.mem_total_gb > 0.0 {
            let ram_bar = ratio_bar(cv.mem_used_gb, cv.mem_total_gb, 8);
            lines.push(Line::from(vec![
                Span::styled("   RAM  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    format!("[{ram_bar}] {:.1}/{:.0} GB", cv.mem_used_gb, cv.mem_total_gb),
                    Style::default().fg(color_or_reset(Token::Text, d)),
                ),
            ]));
        }
        if cv.gpu_mem_total_gb > 0.0 || cv.avg_gpu_pct.is_some() {
            let mut gparts = Vec::new();
            if let Some(avg_g) = cv.avg_gpu_pct {
                let gbar = ratio_bar(avg_g, 100.0, 8);
                let peak = cv
                    .max_gpu_pct
                    .filter(|&m| (m - avg_g).abs() > 1.0)
                    .map(|m| format!(" (pk {m:.0}%)"))
                    .unwrap_or_default();
                gparts.push(format!("[{gbar}] {avg_g:.0}%{peak}"));
            }
            if cv.gpu_mem_total_gb > 0.0 {
                gparts.push(format!("{:.1}/{:.0} GB", cv.gpu_mem_used_gb, cv.gpu_mem_total_gb));
            }
            lines.push(Line::from(vec![
                Span::styled("   GPU  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    gparts.join(" · "),
                    Style::default().fg(color_or_reset(Token::Biolume, d)),
                ),
            ]));
        }
        if cv.avg_cpu_pct.is_some() || cv.total_gpu_power_w.is_some() {
            let mut sparts = Vec::new();
            if let Some(c) = cv.avg_cpu_pct {
                sparts.push(format!("CPU {c:.0}%"));
            }
            if let Some(w) = cv.total_gpu_power_w {
                sparts.push(format!("GPU power {w:.1}W"));
            }
            lines.push(Line::from(vec![
                Span::styled("   Sys  ", Style::default().fg(color_or_reset(Token::Muted, d))),
                Span::styled(
                    sparts.join(" · "),
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                ),
            ]));
        }

        if self.view.nodes.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " No node vitals collected yet.",
                Style::default().fg(color_or_reset(Token::Muted, d)),
            )));
        } else {
            for nv in &self.view.nodes {
                lines.push(Line::from(""));
                lines.extend(self.node_card_lines(nv, d));
            }
        }

        let start = self.drawer_scroll.min(lines.len().saturating_sub(1));
        let visible: Vec<Line> = lines.into_iter().skip(start).collect();
        frame.render_widget(Paragraph::new(visible).wrap(Wrap { trim: false }), area);
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let text = if self.worker {
            " ↑↓ sel · Tab focus · l/u load · s sweep · p probe · m metrics · : cmd · ? help · q"
        } else if area.width >= 120 {
            " ↑↓ sel · Tab focus · l/u load · b bench · D discover · a author · f/H hf-get · t route · m metrics · p probe · : cmd · ? help · q"
        } else {
            " ↑↓ · l/u · b bench · D disc · a author · f/H hf-get · t route · m · p · : cmd · ? · q"
        };
        let line = Line::from(Span::styled(
            text,
            Style::default().fg(color_or_reset(Token::Muted, d)),
        ));
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(color_or_reset(Token::Abyss, d))),
            area,
        );
    }

    fn render_modal(&self, frame: &mut Frame, area: Rect) {
        let d = self.depth;
        let Some(modal) = &self.modal else { return };
        if let Modal::Author(state) = modal {
            author::render_author_modal(state, frame, area, d);
            return;
        }
        if let Modal::Browser(state) = modal {
            browser::render_browser_modal(state, frame, area, d);
            return;
        }
        let w = area.width.clamp(30.min(area.width), 70);
        let h = match modal {
            Modal::Palette { .. } => 16.min(area.height.saturating_sub(2)),
            Modal::ConfirmUnloadAll => 7,
            Modal::RouteTest { .. } => 13.min(area.height.saturating_sub(2)),
            Modal::Help => 18.min(area.height.saturating_sub(2)),
            Modal::Author(_) | Modal::Browser(_) => unreachable!(),
        };
        let popup = Rect::new(
            area.x + area.width.saturating_sub(w) / 2,
            area.y + area.height.saturating_sub(h) / 2,
            w,
            h,
        );
        frame.render_widget(Clear, popup);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(color_or_reset(Token::Biolume, d)))
            .style(Style::default().bg(color_or_reset(Token::Abyss, d)));

        match modal {
            Modal::Help => {
                let b = block.title(" Shortcuts & Mouse ");
                let text = vec![
                    Line::from("  ↑/↓ or j/k    Move selection in focused pane"),
                    Line::from("  Tab           Cycle focus (Models → Backends → Drawer)"),
                    Line::from("  1..5          Inspector / Decisions / Events / Live / Nodes"),
                    Line::from("  ◆             Coordinator node (runs cuttled) · others are workers"),
                    Line::from("  Enter / l     Load selected model"),
                    Line::from("  u / U / z     Unload / Force unload / Undo within 5s"),
                    Line::from("  b / t         Bench selected model tok/s / Route test"),
                    Line::from("  s / p / r     Sweep idle / Probe backends / Reload config"),
                    Line::from("  D / a         Discover untracked models / Author cluster.yaml"),
                    Line::from("  f / H         Hugging Face model browser + llmfit auto-pick"),
                    Line::from("  d             Toggle Routing Decisions tab"),
                    Line::from("  m             Fullscreen metrics cockpit (↑↓ spotlight)"),
                    Line::from("  :             Fuzzy command palette"),
                    Line::from("  Mouse         Click row, double-click load/unload, scroll"),
                    Line::from(""),
                    Line::from("  Press Esc or ? to close"),
                ];
                frame.render_widget(Paragraph::new(text).block(b), popup);
            }
            Modal::RouteTest {
                query,
                pending,
                result,
                error,
            } => {
                let b = block.title(" Route Test (POST /route) ");
                let mut lines = vec![
                    Line::from(vec![
                        Span::styled(" Prompt: ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!("{query}_"),
                            Style::default().fg(color_or_reset(Token::Text, d)),
                        ),
                    ]),
                    Line::from(""),
                ];
                if *pending {
                    lines.push(Line::from(Span::styled(
                        " ◐ Classifying & checking preflight...",
                        Style::default().fg(color_or_reset(Token::Gold, d)),
                    )));
                } else if let Some(err) = error {
                    lines.push(Line::from(Span::styled(
                        format!(" ✕ {err}"),
                        Style::default().fg(color_or_reset(Token::Magma, d)),
                    )));
                } else if let Some(res) = result {
                    let tier_tok = match res.tier.as_str() {
                        "trivial" => Token::Chroma,
                        "normal" => Token::Biolume,
                        "heavy" => Token::Gold,
                        _ => Token::Magma,
                    };
                    lines.push(Line::from(vec![
                        Span::styled(" Tier:       ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!("{} ({:.0}%)", res.tier, res.confidence * 100.0),
                            Style::default()
                                .fg(color_or_reset(tier_tok, d))
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled(" Model:      ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            res.model.as_deref().unwrap_or("none").to_string(),
                            Style::default()
                                .fg(color_or_reset(Token::Chroma, d))
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled(" Wait/Retry: ", Style::default().fg(color_or_reset(Token::Muted, d))),
                        Span::styled(
                            format!(
                                "{}ms · fallbacks: {}",
                                res.wait_ms,
                                if res.fallbacks.is_empty() {
                                    "-".to_string()
                                } else {
                                    res.fallbacks.join(", ")
                                }
                            ),
                            Style::default().fg(color_or_reset(Token::Text, d)),
                        ),
                    ]));
                } else {
                    lines.push(Line::from(Span::styled(
                        " Type a sample prompt and press Enter to dry-run /route.",
                        Style::default().fg(color_or_reset(Token::Muted, d)),
                    )));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    " [Enter] Run route   [Esc] Close",
                    Style::default().fg(color_or_reset(Token::Muted, d)),
                )));
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(b), popup);
            }
            Modal::ConfirmUnloadAll => {
                let b = block
                    .border_style(Style::default().fg(color_or_reset(Token::Magma, d)))
                    .title(" Confirm Unload All ");
                let text = vec![
                    Line::from(""),
                    Line::from("  Unload every evictable model across all backends?"),
                    Line::from("  (Busy and pinned oMLX models remain loaded)"),
                    Line::from(""),
                    Line::from("  [y] Yes, unload all     [n / Esc] Cancel"),
                ];
                frame.render_widget(Paragraph::new(text).block(b), popup);
            }
            Modal::Palette { query, selected } => {
                let b = block.title(" Commands (:) ");
                let inner = b.inner(popup);
                frame.render_widget(b, popup);
                let parts = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(1), Constraint::Min(1)])
                    .split(inner);
                frame.render_widget(
                    Paragraph::new(format!("> {query}_"))
                        .style(Style::default().fg(color_or_reset(Token::Text, d))),
                    parts[0],
                );
                let hits = palette::fuzzy(query);
                let items: Vec<ListItem> = hits
                    .iter()
                    .map(|c| {
                        ListItem::new(Line::from(vec![
                            Span::styled(
                                format!("{:<12}", c.name),
                                Style::default()
                                    .fg(color_or_reset(Token::Biolume, d))
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                c.description,
                                Style::default().fg(color_or_reset(Token::Muted, d)),
                            ),
                        ]))
                    })
                    .collect();
                let mut lstate = ListState::default();
                if !hits.is_empty() {
                    lstate.select(Some((*selected).min(hits.len() - 1)));
                }
                let list = List::new(items).highlight_style(
                    Style::default()
                        .bg(color_or_reset(Token::RowHighlightBg, d))
                        .add_modifier(Modifier::BOLD),
                );
                frame.render_stateful_widget(list, parts[1], &mut lstate);
            }
            Modal::Author(_) | Modal::Browser(_) => {}
        }
    }

    fn render_toast(&self, frame: &mut Frame, area: Rect, toast: Toast) {
        let d = self.depth;
        if area.height == 0 || area.width < 8 {
            return;
        }
        let (glyph, tok) = match toast.level {
            ToastLevel::Ok => ("✓", Token::Chroma),
            ToastLevel::Warn => ("⚠", Token::Gold),
            ToastLevel::Err => ("✕", Token::Magma),
        };
        let text = format!(" {glyph} {} ", toast.msg);
        let w = (text.chars().count() as u16).min(area.width.saturating_sub(2));
        let y = area.bottom().saturating_sub(1);
        let rect = Rect::new(area.x + area.width.saturating_sub(w), y, w, 1);
        frame.render_widget(Clear, rect);
        let pill = Paragraph::new(Line::from(vec![Span::styled(
            text,
            Style::default()
                .fg(color_or_reset(tok, d))
                .bg(color_or_reset(Token::Abyss, d))
                .add_modifier(Modifier::BOLD),
        )]));
        frame.render_widget(pill, rect);
    }
}
