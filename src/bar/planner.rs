use super::*;

fn review_timing(
    ui: &mut egui::Ui,
    p: &Palette,
    interval: &mut u64,
    reports: &mut bool,
    save_immediate: &mut bool,
    mark_debounced: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Review every").size(12.0).color(p.muted));
        *mark_debounced |= ui
            .add(
                egui::DragValue::new(interval)
                    .range(PLANNER_INTERVAL)
                    .update_while_editing(false)
                    .suffix(" s"),
            )
            .on_hover_text("Drag or type 5–3600 seconds. Changes apply live.")
            .changed();
        for (secs, label) in [
            (5, "5 s"),
            (15, "15 s"),
            (30, "30 s"),
            (60, "1 min"),
            (300, "5 min"),
        ] {
            if ui.selectable_value(interval, secs, label).changed() {
                *save_immediate = true;
            }
        }
    });
    *save_immediate |= ui
        .checkbox(
            reports,
            "Review sooner when Skydive reports progress (5 s minimum)",
        )
        .changed();
    ui.label(
        RichText::new("Timing changes apply live. For a fixed interval, turn off earlier reviews. Typed corrections still take effect immediately.")
            .size(12.0)
            .color(p.muted),
    );
}

impl BarApp {
    pub(super) fn planner_controls(&mut self, ui: &mut egui::Ui) {
        let Some(status) = &self.state.planner_status else {
            return;
        };
        let p = self.palette;
        let mut edit = false;
        ui.horizontal(|ui| {
            edit = ui
                .link(RichText::new("Planner").size(12.0).strong().color(p.accent))
                .on_hover_text("Open the Planner pane")
                .clicked();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.planner_pause_button(ui, status.paused);
                let interval = format!("{} s", status.interval_seconds);
                let hint = if status.review_on_report {
                    "Reports can trigger earlier reviews."
                } else {
                    "Reports wait for the scheduled review."
                };
                edit |= action_button(ui, &p, &interval, p.ghost_tint(), true, ButtonSpec::CHIP)
                    .on_hover_text(format!("Review every {interval}. {hint} Click to change."))
                    .clicked();
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let latest = status.activity.as_ref().and_then(|activity| {
                        activity.message.as_ref().or(activity.directive.as_ref())
                    });
                    let summary = latest.map_or(&status.text, |message| &message.text);
                    let text = RichText::new(summary).size(12.5).color(p.text);
                    if status.awaiting_reply {
                        ui.add(egui::Label::new(text).wrap());
                    } else {
                        ui.add(egui::Label::new(text).truncate())
                            .on_hover_text(summary);
                    }
                });
            });
        });
        if edit {
            self.state.expanded = true;
            self.set_pane(ui.ctx(), Some(BarPane::Planner));
        }
    }

    pub(super) fn settings_planner_tab(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        save_immediate: &mut bool,
        mark_debounced: &mut bool,
    ) {
        let planner = &mut self.state.settings.planner;
        ui.label(
            RichText::new("A parent Codex model receives your text, reviews shared frames and directs Skydive. Each turn uses additional account quota.")
                .size(12.5)
                .color(p.text),
        );
        ui.horizontal(|ui| {
            if toggle_chip(ui, p, &mut planner.enabled, "Direct Skydive", true, false).clicked() {
                *save_immediate = true;
            }
            ui.label(
                RichText::new("Mode, model and prompt apply on the next connection.")
                    .size(12.0)
                    .color(p.muted),
            );
        });
        *save_immediate |= ui
            .checkbox(
                &mut planner.use_audio_settings,
                "Use normal microphone, system audio and wake settings in planner mode",
            )
            .on_hover_text("Leave off to start with text only. You can still opt in before connecting. Audio goes to Skydive only.")
            .changed();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Model").size(12.0).color(p.muted));
            *mark_debounced |= ui
                .add(TextEdit::singleline(&mut planner.model).desired_width(175.0))
                .changed();
        });
        review_timing(
            ui,
            p,
            &mut planner.interval_seconds,
            &mut planner.review_on_report,
            save_immediate,
            mark_debounced,
        );
        ui.label(
            RichText::new("Persistent meta prompt for the parent")
                .size(12.0)
                .color(p.muted),
        );
        *mark_debounced |= ui
            .add(
                TextEdit::multiline(&mut planner.instructions)
                    .font(FontId::proportional(12.5))
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("Priorities, milestones or lessons from earlier attempts…"),
            )
            .changed();
        ui.label(
            RichText::new("Open Planner during a session to follow directives and reports.")
                .size(12.0)
                .color(p.muted),
        );
    }

    pub(super) fn planner_pane_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let mut save = false;
        let mut debounce = false;
        let mut defaults = false;
        Frame::new()
            .fill(p.log_bg)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Planner").size(14.0).strong().color(p.text));
                    if let Some(status) = &self.state.planner_status {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            self.planner_pause_button(ui, status.paused);
                            defaults = action_button(
                                ui,
                                &p,
                                "Defaults",
                                p.ghost_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .on_hover_text("Model, meta prompt and audio for the next connection")
                            .clicked();
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&status.model).size(12.0).color(p.muted),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&status.model);
                            });
                        });
                    } else {
                        let label = if self.state.live_planner == Some(true) {
                            "Connecting…"
                        } else {
                            "For the next connection"
                        };
                        ui.label(RichText::new(label).size(12.0).color(p.muted));
                    }
                });
                if let Some(status) = &self.state.planner_status {
                    if status
                        .activity
                        .as_ref()
                        .is_none_or(|activity| activity.directive.is_none())
                    {
                        let color = if status.paused || status.awaiting_reply {
                            p.amber
                        } else {
                            p.accent
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(&status.text).strong().size(13.0).color(color),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(activity) = &status.activity {
                        activity_ui(ui, &p, activity);
                    }
                    ui.separator();
                    let settings = &self.state.settings;
                    let saved = settings.base_config.planner.as_ref().map_or_else(
                        || PlannerConfig::default().interval_seconds,
                        |p| p.interval_seconds,
                    );
                    let previous = if settings.dirty_since.is_some()
                        && settings.planner.interval_seconds != saved
                    {
                        settings.planner.interval_seconds
                    } else {
                        status.interval_seconds
                    };
                    let earlier = status.review_on_report;
                    let mut seconds = previous;
                    let mut reports = earlier;
                    review_timing(ui, &p, &mut seconds, &mut reports, &mut save, &mut debounce);
                    if previous != seconds || earlier != reports {
                        let change = if previous != seconds {
                            ReviewChange::IntervalSeconds(seconds)
                        } else {
                            ReviewChange::ReviewOnReport(reports)
                        };
                        self.edit_review_timing(change);
                    }
                } else {
                    ScrollArea::vertical()
                        .id_salt("planner_defaults")
                        .max_height(SETTINGS_HEIGHT)
                        .show(ui, |ui| {
                            self.settings_planner_tab(ui, &p, &mut save, &mut debounce)
                        });
                }
                if let SaveStatus::Error(error) = &self.state.settings.status {
                    ui.label(RichText::new(error).size(11.5).color(p.red_text));
                }
            });
        if save {
            self.save_settings_now(ctx);
        } else if debounce {
            self.state.settings.mark_dirty(now);
            ctx.request_repaint_after(SETTINGS_DEBOUNCE);
        }
        if defaults {
            self.state.settings.tab = SettingsTab::Planner;
            self.set_pane(ctx, Some(BarPane::Settings));
        }
    }

    fn planner_pause_button(&self, ui: &mut egui::Ui, paused: bool) {
        let (label, command) = if paused {
            ("Resume", "/planner resume")
        } else {
            ("Pause", "/planner pause")
        };
        if action_button(
            ui,
            &self.palette,
            label,
            self.palette.secondary_tint(),
            true,
            ButtonSpec::CHIP,
        )
        .clicked()
        {
            self.dispatch(BarAction::SendText(command.into()));
        }
    }

    fn edit_review_timing(&mut self, change: ReviewChange) {
        let settings = &mut self.state.settings;
        settings
            .planner
            .apply_review_change(change)
            .expect("UI constrains review timing");
        let defaults = PlannerConfig::default();
        let planner = settings.base_config.planner.as_ref().unwrap_or(&defaults);
        // Picking the saved value can still replace a CLI or session override.
        let saved = match change {
            ReviewChange::IntervalSeconds(seconds) => planner.interval_seconds == seconds,
            ReviewChange::ReviewOnReport(enabled) => planner.review_on_report == enabled,
        };
        if saved {
            self.dispatch(BarAction::PlannerReview(change));
        }
    }
}

fn activity_ui(ui: &mut egui::Ui, p: &Palette, activity: &crate::session::PlannerActivity) {
    let row = |ui: &mut egui::Ui, label: &str, text: &str, color| {
        let mut line = egui::text::LayoutJob::default();
        line.append(
            label,
            0.0,
            egui::TextFormat::simple(FontId::proportional(12.0), color),
        );
        line.append(
            text,
            9.0,
            egui::TextFormat::simple(FontId::proportional(13.0), p.text),
        );
        ui.add(egui::Label::new(line).wrap());
    };
    ScrollArea::vertical()
        .id_salt("planner_activity")
        .max_height(180.0)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            row(ui, "Goal", &activity.goal, p.muted);
            if let Some(update) = &activity.latest_update {
                row(ui, "Latest input", update, p.muted);
            }
            let mut dispatch = |label: &str, msg: &crate::session::PlannerMessage| {
                let (receipt, color) = if msg.accepted {
                    ("received", p.ok)
                } else {
                    ("awaiting receipt", p.amber)
                };
                row(ui, &format!("{label} · {receipt}"), &msg.text, color);
            };
            if let Some(directive) = &activity.directive {
                dispatch(
                    &format!("Directive #{}", activity.directive_number),
                    directive,
                );
            }
            if let Some(message) = &activity.message {
                dispatch("Message", message);
            }
            for report in &activity.reports {
                row(
                    ui,
                    &format!("Skydive · #{}", report.directive_number),
                    &report.text,
                    p.accent,
                );
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn draw(app: &mut BarApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        let width = expanded_bar_width(app.state.base_opts.mode) - 34.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(width, 900.0),
            )),
            events,
            ..Default::default()
        };
        let mut frame = ctx.run_ui(input, |ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(8.0);
            app.expanded_ui(ui, ctx, Instant::now());
        });
        frame.textures_delta.clear();
        frame
    }

    fn click(app: &mut BarApp, ctx: &egui::Context, label: &str) {
        let pos = draw(app, ctx, vec![])
            .shapes
            .iter()
            .find_map(|shape| {
                if let egui::Shape::Text(text) = &shape.shape
                    && text.galley.text() == label
                {
                    let rect = text.visual_bounding_rect();
                    assert!(shape.clip_rect.contains(rect.center()), "Clipped {label}");
                    Some(rect.center())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("Missing {label}"));
        for pressed in [true, false] {
            draw(
                app,
                ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
    }

    #[test]
    fn planner_pane_edits_defaults_and_controls_the_active_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from(["freefall", "--bar", "--planner-interval", "42"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let path = opts.save_config_path()?;
        let ctx = egui::Context::default();
        let logo = ctx.load_texture(
            "wordmark",
            load_wordmark(BarTheme::Dark)?,
            Default::default(),
        );
        let (tx, mut actions) = mpsc::unbounded_channel();
        let mut app = BarApp::new(
            opts,
            #[cfg(target_os = "linux")]
            accounts::Panel::from_store(
                crate::accounts::Accounts::open(
                    dir.path().join("accounts.json"),
                    dir.path().join("profile-data"),
                )?,
                None,
            )?,
            logo.clone(),
            logo.clone(),
            logo,
            tx,
            mpsc::unbounded_channel().1,
            Arc::default(),
            None,
            None,
            TrayHandle::disabled(),
        );
        configure_visuals(&ctx, &app.palette);
        app.state.expanded = true;
        click(&mut app, &ctx, "Planner");
        assert_eq!(app.state.pane, Some(BarPane::Planner));
        click(&mut app, &ctx, "Direct Skydive");
        assert!(app.state.base_opts.planner_enabled());
        assert!(!app.state.session_options(None).mic());
        app.state
            .apply_event(SessionEvent::State(ConnectionState::Connected));
        app.state.apply_event(SessionEvent::Planner(PlannerStatus {
            model: "a".repeat(128),
            activity: None,
            text: "Waiting for a typed goal.".into(),
            paused: false,
            awaiting_reply: false,
            interval_seconds: 42,
            review_on_report: true,
        }));
        app.state
            .apply_event(SessionEvent::PlannerActivity(Box::new(
                crate::session::PlannerActivity {
                    goal: "Check the queue".into(),
                    latest_update: None,
                    directive_number: 2,
                    directive: Some(crate::session::PlannerMessage {
                        text: "Read the first row".into(),
                        accepted: true,
                    }),
                    message: None,
                    reports: vec![crate::session::PlannerReport {
                        directive_number: 1,
                        text: "Two queues".into(),
                    }],
                },
            )));
        let frame = draw(&mut app, &ctx, vec![]);
        for label in ["Directive #2 · received", "Skydive · #1"] {
            assert!(
                frame.shapes.iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Text(text) if text.galley.text().contains(label)
                        && shape.clip_rect.contains(text.visual_bounding_rect().center())
                )),
                "Missing {label}"
            );
        }
        while actions.try_recv().is_ok() {}
        click(&mut app, &ctx, "15 s");
        assert!(matches!(
            actions.try_recv(),
            Ok(BarAction::PlannerReview(ReviewChange::IntervalSeconds(15)))
        ));
        app.state
            .apply_event(SessionEvent::PlannerReview(ReviewChange::IntervalSeconds(
                15,
            )));
        click(&mut app, &ctx, "1 min");
        let saved = ConfigFile::load_from_path(&path)?;
        assert_eq!(saved.planner.unwrap().interval_seconds, 60);
        while actions.try_recv().is_ok() {}
        click(&mut app, &ctx, "Pause");
        assert!(
            matches!(actions.try_recv(), Ok(BarAction::SendText(cmd)) if cmd == "/planner pause")
        );
        click(&mut app, &ctx, "Defaults");
        assert_eq!(app.state.pane, Some(BarPane::Settings));
        assert_eq!(app.state.settings.tab, SettingsTab::Planner);
        Ok(())
    }
}
