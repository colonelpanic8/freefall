//! Local account controls for the Linux bar. No network or subprocesses run here.
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use anyhow::Result;
use eframe::egui::{self, Align, Frame, Layout, Margin, RichText, ScrollArea, Stroke, TextEdit};

use super::{ButtonSpec, Lead, Palette, Tint, action_button, button};
use crate::accounts::{Accounts, Cli, NONE, SYSTEM};

#[derive(Clone, Default)]
enum Page {
    #[default]
    List,
    Name(Option<String>),
    Details(String),
    Confirm {
        id: String,
        remove: bool,
    },
}

pub(super) struct Panel {
    store: Accounts,
    selected: String,
    signed_in: HashSet<String>,
    refresh: Instant,
    pub open: bool,
    page: Page,
    name: String,
    focus_name: bool,
    custom: Option<String>,
    copied_at: Option<Instant>,
    error: Option<String>,
}

fn chip(ui: &mut egui::Ui, label: &str, tint: Tint) -> bool {
    button(ui, label, tint, Lead::None, true, ButtonSpec::CHIP).clicked()
}

fn note(ui: &mut egui::Ui, p: Palette, text: &str) {
    ui.label(RichText::new(text).size(12.).color(p.muted));
}

impl Panel {
    pub fn load(requested: Option<&str>) -> Result<Self> {
        Self::from_store(Accounts::load()?, requested)
    }

    pub(super) fn from_store(store: Accounts, requested: Option<&str>) -> Result<Self> {
        let selected = store.settings.id_for(requested)?;
        Ok(Self {
            store,
            selected,
            signed_in: HashSet::new(),
            refresh: Instant::now(),
            open: false,
            page: Page::List,
            name: String::new(),
            focus_name: false,
            custom: None,
            copied_at: None,
            error: None,
        })
    }

    pub fn selected(&self) -> &str {
        &self.selected
    }

    pub fn ready(&self) -> bool {
        self.selected == SYSTEM || self.signed_in.contains(&self.selected)
    }

    // Read only locally stored sign-in state. The bar never caches a token.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if !self.open && matches!(self.selected.as_str(), SYSTEM | NONE) {
            return;
        }
        if Instant::now() >= self.refresh {
            self.signed_in.clear();
            for profile in &self.store.settings.profiles {
                if (self.open || self.selected == profile.id)
                    && self.store.credentials(&profile.id).is_ok()
                {
                    self.signed_in.insert(profile.id.clone());
                }
            }
            self.refresh = Instant::now() + Duration::from_secs(1);
        }
        ctx.request_repaint_after(self.refresh.saturating_duration_since(Instant::now()));
    }

    pub fn label(&self) -> String {
        self.store.settings.find(&self.selected).map_or_else(
            |_| "Choose account".to_owned(),
            |profile| profile.name.chars().take(16).collect(),
        )
    }

    fn go(&mut self, page: Page) {
        self.copied_at = None;
        self.error = None;
        self.custom = None;
        self.focus_name = matches!(page, Page::Name(_));
        self.page = page;
        self.refresh = Instant::now();
    }

    pub fn show(&mut self, ui: &mut egui::Ui, p: Palette, locked: bool) {
        Frame::new()
            .fill(p.log_bg)
            .stroke(Stroke::new(1., p.border))
            .corner_radius(10)
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if locked {
                    note(
                        ui,
                        p,
                        "Finish the session, sign-in or diagnostics before managing profiles.",
                    );
                    return;
                }
                let result = match self.page.clone() {
                    Page::List => self.list(ui, p),
                    Page::Name(id) => self.edit_name(ui, p, id),
                    Page::Details(id) => self.details(ui, p, id),
                    Page::Confirm { id, remove } => self.confirm(ui, p, id, remove),
                };
                if let Err(e) = result {
                    self.error = Some(e.to_string());
                }
                if let Some(e) = &self.error {
                    ui.label(RichText::new(e).color(p.red_text).size(12.));
                }
            });
    }

    fn list(&mut self, ui: &mut egui::Ui, p: Palette) -> Result<()> {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Accounts").strong().size(15.).color(p.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if chip(ui, "+ Add account", p.primary_tint()) {
                    self.name.clear();
                    self.go(Page::Name(None));
                }
            });
        });
        let mut select = None;
        let mut details = None;
        ScrollArea::vertical()
            .id_salt("profiles")
            .max_height(122.)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.;
                let profiles = self
                    .store
                    .settings
                    .profiles
                    .iter()
                    .map(|a| (a.id.as_str(), a.name.as_str()));
                for (id, name) in std::iter::once((SYSTEM, "System account")).chain(profiles) {
                    let current = self.selected == id;
                    let signed = self.signed_in.contains(id);
                    let (state, color) = match (id, signed) {
                        (SYSTEM, _) => ("Freefall or Codex", p.muted),
                        (_, true) => ("Signed in", p.accent),
                        _ => ("Awaiting sign-in", p.amber),
                    };
                    ui.push_id(id, |ui| {
                        Frame::new()
                            .fill(if current { p.accent_bg } else { p.panel })
                            .corner_radius(7)
                            .inner_margin(Margin::symmetric(10, 5))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [175., 24.],
                                        egui::Label::new(
                                            RichText::new(name).strong().size(13.).color(p.text),
                                        )
                                        .truncate()
                                        .halign(Align::Min),
                                    )
                                    .on_hover_text(name);
                                    ui.label(RichText::new(state).size(12.).color(color));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if id != SYSTEM
                                            && chip(
                                                ui,
                                                if signed { "Manage" } else { "Sign in" },
                                                p.secondary_tint(),
                                            )
                                        {
                                            details = Some(id.to_owned());
                                        }
                                        if current {
                                            ui.label(
                                                RichText::new("Selected").size(12.).color(p.accent),
                                            );
                                        } else if chip(ui, "Use", p.secondary_tint()) {
                                            select = Some(id.to_owned());
                                        }
                                    });
                                });
                            });
                    });
                }
            });
        if let Some(id) = select {
            self.store.select(&id)?;
            self.selected = id;
            self.go(Page::List);
        }
        if let Some(id) = details {
            self.go(Page::Details(id));
        }
        self.cli_settings(ui, p)
    }

    fn cli_settings(&mut self, ui: &mut egui::Ui, p: Palette) -> Result<()> {
        let mut cli = self.store.settings.cli.clone();
        if self.custom.is_some() {
            cli = Cli::Custom(Default::default());
        }
        ui.horizontal(|ui| {
            note(ui, p, "Profile CLI");
            egui::ComboBox::from_id_salt("profile_cli")
                .width(158.)
                .selected_text(match cli {
                    Cli::Managed => "Freefall managed",
                    Cli::System => "System PATH",
                    Cli::Custom(_) => "Custom path",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut cli, Cli::Managed, "Freefall managed");
                    ui.selectable_value(&mut cli, Cli::System, "System PATH");
                    if ui
                        .selectable_label(matches!(cli, Cli::Custom(_)), "Custom path")
                        .clicked()
                    {
                        self.custom = Some(match &self.store.settings.cli {
                            Cli::Custom(path) => path.display().to_string(),
                            _ => String::new(),
                        });
                        cli = Cli::Custom(Default::default());
                    }
                });
            match &cli {
                Cli::Managed => note(
                    ui,
                    p,
                    if self.store.managed_installed() {
                        "Installed for all Freefall profiles."
                    } else {
                        "Installs once at first sign-in. No sudo needed."
                    },
                ),
                Cli::System => note(ui, p, "Uses codex from your terminal’s PATH."),
                Cli::Custom(_) => note(ui, p, "Choose a trusted Codex executable."),
            }
        });
        if let Some(path) = &mut self.custom
            && matches!(cli, Cli::Custom(_))
        {
            let save = ui
                .horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(path)
                            .hint_text("/absolute/path/to/codex")
                            .desired_width(385.),
                    );
                    let save = chip(ui, "Save path", p.primary_tint());
                    let cancel = chip(ui, "Cancel", p.secondary_tint());
                    (save, cancel)
                })
                .inner;
            if save.0 {
                self.store.set_cli(Cli::Custom(path.trim().into()))?;
                self.go(Page::List);
            } else if save.1 {
                self.go(Page::List);
            }
        } else {
            if self.custom.is_some() || cli != self.store.settings.cli {
                self.store.set_cli(cli)?;
                self.go(Page::List);
            }
            if let Cli::Custom(path) = &self.store.settings.cli {
                ui.add(
                    egui::Label::new(
                        RichText::new(path.display().to_string())
                            .size(12.)
                            .color(p.muted),
                    )
                    .truncate(),
                );
            }
        }
        Ok(())
    }

    fn edit_name(&mut self, ui: &mut egui::Ui, p: Palette, id: Option<String>) -> Result<()> {
        let title = if id.is_some() {
            "Rename account"
        } else {
            "Add account"
        };
        ui.label(RichText::new(title).strong().size(15.));
        let (save, cancel) = ui
            .horizontal(|ui| {
                let name = ui.add(
                    TextEdit::singleline(&mut self.name)
                        .char_limit(32)
                        .hint_text("Account name, e.g. Work")
                        .desired_width(375.),
                );
                if std::mem::take(&mut self.focus_name) {
                    name.request_focus();
                }
                let enter = name.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let save = action_button(
                    ui,
                    &p,
                    if id.is_some() { "Save" } else { "Create" },
                    p.primary_tint(),
                    !self.name.trim().is_empty(),
                    ButtonSpec::CHIP,
                )
                .clicked();
                (save || enter, chip(ui, "Cancel", p.secondary_tint()))
            })
            .inner;
        if id.is_none() {
            note(
                ui,
                p,
                "Creates a private Codex home and selects it for your next connection.",
            );
        }
        if cancel {
            self.go(id.map_or(Page::List, Page::Details));
        } else if save {
            let id = if let Some(id) = id {
                self.store.rename(&id, &self.name)?;
                id
            } else {
                let id = self.store.add(&self.name)?;
                self.selected.clone_from(&id);
                id
            };
            self.go(Page::Details(id));
        }
        Ok(())
    }

    fn details(&mut self, ui: &mut egui::Ui, p: Palette, id: String) -> Result<()> {
        let profile = self.store.settings.find(&id)?.clone();
        let signed = self.signed_in.contains(&id);
        let mut next = None;
        ui.horizontal(|ui| {
            if chip(ui, "Accounts", p.secondary_tint()) {
                next = Some(Page::List);
            }
            ui.add_sized(
                [190., 24.],
                egui::Label::new(RichText::new(&profile.name).strong().size(14.))
                    .truncate()
                    .halign(Align::Min),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (label, color) = if signed {
                    ("Signed in", p.accent)
                } else {
                    ("Awaiting sign-in", p.amber)
                };
                ui.label(RichText::new(label).size(12.).color(color));
            });
        });
        let command = self.store.command(&id)?;
        note(
            ui,
            p,
            if signed {
                "Login detected. Use this command again if you need to renew it."
            } else {
                "Paste this command in a terminal and sign in with ChatGPT in your browser."
            },
        );
        ui.horizontal(|ui| {
            Frame::new()
                .fill(p.input)
                .corner_radius(6)
                .inner_margin(6)
                .show(ui, |ui| {
                    ui.set_width(414.);
                    ui.add(
                        egui::Label::new(RichText::new(&command).monospace().size(11.5))
                            .wrap()
                            .selectable(true),
                    )
                    .on_hover_text(&command);
                });
            let copied = self
                .copied_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
            if chip(
                ui,
                if copied { "Copied" } else { "Copy command" },
                p.primary_tint(),
            ) {
                ui.ctx().copy_text(command);
                self.copied_at = Some(Instant::now());
            }
        });
        match &self.store.settings.cli {
            Cli::Managed => note(
                ui,
                p,
                if self.store.managed_installed() {
                    "This command uses the Codex CLI installed for Freefall."
                } else {
                    "The first command installs a verified Codex CLI for Freefall (about 120 MB)."
                },
            ),
            Cli::System => note(
                ui,
                p,
                "This profile uses the Codex CLI on your terminal’s PATH.",
            ),
            Cli::Custom(path) => {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("CLI   {}", path.display()))
                            .size(12.)
                            .color(p.muted),
                    )
                    .truncate(),
                );
            }
        }
        ui.horizontal(|ui| {
            if chip(ui, "Rename", p.secondary_tint()) {
                self.name.clone_from(&profile.name);
                next = Some(Page::Name(Some(id.clone())));
            }
            if signed && chip(ui, "Sign out", p.secondary_tint()) {
                next = Some(Page::Confirm {
                    id: id.clone(),
                    remove: false,
                });
            }
            if chip(ui, "Remove", p.ghost_tint()) {
                next = Some(Page::Confirm {
                    id: id.clone(),
                    remove: true,
                });
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.selected == id {
                    ui.label(RichText::new("Selected").size(12.).color(p.accent));
                    return Ok(());
                }
                if chip(ui, "Use account", p.accent_tint()) {
                    self.store.select(&id)?;
                    self.selected = id;
                    next = Some(Page::List);
                }
                Ok::<_, anyhow::Error>(())
            })
            .inner
        })
        .inner?;
        if let Some(page) = next {
            self.go(page);
        }
        Ok(())
    }

    fn confirm(&mut self, ui: &mut egui::Ui, p: Palette, id: String, remove: bool) -> Result<()> {
        let name = &self.store.settings.find(&id)?.name;
        let action = if remove { "Remove" } else { "Sign out" };
        let title = if remove {
            format!("Remove {name}?")
        } else {
            format!("Sign out of {name}?")
        };
        ui.label(RichText::new(title).size(14.).strong());
        note(
            ui,
            p,
            if remove {
                "Deletes this profile’s entire local Codex home, including its login. This cannot be undone."
            } else {
                "Clears the saved login from this profile on this device. Your other accounts stay signed in."
            },
        );
        let (confirm, cancel) = ui
            .horizontal(|ui| {
                (
                    chip(ui, action, p.danger_tint()),
                    chip(ui, "Cancel", p.secondary_tint()),
                )
            })
            .inner;
        if confirm && remove {
            self.store.remove(&id)?;
            if self.selected == id {
                self.selected = NONE.into();
            }
            self.go(Page::List);
        } else if confirm {
            self.store.sign_out(&id)?;
            self.go(Page::Details(id));
        } else if cancel {
            self.go(Page::Details(id));
        }
        Ok(())
    }
}
