//! Appearance (theme, density, font) and the Settings and Highlighters windows.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{
    self, FontData, FontDefinitions, FontFamily, FontId, RichText, Spacing, Ui, Vec2,
};
use mlog_core::highlight::{Rgb, Rule};
use mlog_core::pack::Packs;
use mlog_core::search::Mode;
use mlog_core::settings::{Density, Settings, Theme};

use crate::config;
use crate::log_view::{ViewStyle, color, contrast};

/// What was last applied to the egui context, to apply only changes.
#[derive(Clone, Debug, PartialEq)]
pub struct Applied {
    font_file: Option<PathBuf>,
    theme: Theme,
    density: Density,
}

/// Applies theme, density and font. Returns a message if the font couldn't be used.
pub fn apply(
    ctx: &egui::Context,
    settings: &Settings,
    last: &mut Option<Applied>,
) -> Option<String> {
    let now = Applied {
        font_file: settings.font_file.clone(),
        theme: settings.theme,
        density: settings.density,
    };
    if last.as_ref() == Some(&now) {
        return None;
    }
    let previous = last.replace(now);
    let mut problem = None;
    if previous.as_ref().map(|p| &p.font_file) != Some(&settings.font_file) {
        let mut fonts = FontDefinitions::default();
        if let Some(path) = &settings.font_file {
            match read_font(path) {
                Ok(bytes) => {
                    fonts
                        .font_data
                        .insert("mlog-mono".into(), Arc::new(FontData::from_owned(bytes)));
                    fonts
                        .families
                        .entry(FontFamily::Monospace)
                        .or_default()
                        .insert(0, "mlog-mono".into());
                }
                Err(err) => problem = Some(err),
            }
        }
        ctx.set_fonts(fonts);
    }
    ctx.set_theme(match settings.theme {
        Theme::System => egui::ThemePreference::System,
        Theme::Light => egui::ThemePreference::Light,
        Theme::Dark => egui::ThemePreference::Dark,
    });
    let density = settings.density;
    ctx.all_styles_mut(|style| {
        style.spacing = spacing(density);
    });
    problem
}

fn spacing(density: Density) -> Spacing {
    let mut spacing = Spacing::default();
    if density == Density::Compact {
        spacing.item_spacing = Vec2::new(6.0, 2.0);
        spacing.button_padding = Vec2::new(3.0, 0.0);
        spacing.interact_size.y = 16.0;
        spacing.menu_margin = egui::Margin::same(4);
        spacing.window_margin = egui::Margin::same(4);
    }
    spacing
}

/// Font and row spacing for the views.
pub fn view_style(settings: &Settings) -> ViewStyle {
    ViewStyle {
        font: FontId::monospace(settings.font_size),
        row_padding: match settings.density {
            Density::Comfortable => 3.0,
            Density::Compact => 0.0,
        },
    }
}

/// Reads a font file and checks egui can use it (egui panics on one it can't parse).
pub fn read_font(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("Can't read {}: {e}", path.display()))?;
    let font = skrifa::FontRef::from_index(&bytes, 0)
        .map_err(|_| format!("{} isn't a font file mlog can use", path.display()))?;
    use skrifa::MetadataProvider;
    if font.charmap().map('0').is_none() {
        return Err(format!("{} has no Latin characters", path.display()));
    }
    Ok(bytes)
}

/// What the Settings window asks the app to do.
#[derive(Default)]
pub struct SettingsResponse {
    pub pick_font_file: bool,
    pub add_pack_folder: bool,
    pub rescan_packs: bool,
}

pub fn settings_window(
    ctx: &egui::Context,
    open: &mut bool,
    settings: &mut Settings,
    saved_in: Option<&Path>,
    packs: &Packs,
    audit_log: Option<&Path>,
) -> SettingsResponse {
    let mut out = SettingsResponse::default();
    egui::Window::new("Settings")
        .open(open)
        .collapsible(false)
        .resizable(false)
        .default_pos(ctx.content_rect().center() - Vec2::new(200.0, 160.0))
        .show(ctx, |ui| {
            egui::Grid::new("settings-grid")
                .num_columns(2)
                .spacing([16.0, 10.0])
                .show(ui, |ui| {
                    ui.label("Font");
                    ui.horizontal(|ui| {
                        let fonts = config::system_monospace_fonts();
                        let current = match &settings.font_file {
                            None => "Built-in".to_string(),
                            Some(path) => fonts
                                .iter()
                                .find(|(_, p)| p == path)
                                .map(|(name, _)| name.to_string())
                                .unwrap_or_else(|| {
                                    path.file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .into_owned()
                                }),
                        };
                        ui.menu_button(current, |ui| {
                            if ui
                                .selectable_label(settings.font_file.is_none(), "Built-in")
                                .clicked()
                            {
                                settings.font_file = None;
                                ui.close();
                            }
                            for (name, path) in fonts {
                                let selected = settings.font_file.as_ref() == Some(&path);
                                if ui.selectable_label(selected, name).clicked() {
                                    settings.font_file = Some(path);
                                    ui.close();
                                }
                            }
                            ui.separator();
                            if ui.button("Font file…").clicked() {
                                out.pick_font_file = true;
                                ui.close();
                            }
                        });
                    });
                    ui.end_row();

                    ui.label("Size");
                    ui.horizontal(|ui| {
                        if ui.small_button("Smaller").clicked() {
                            settings.font_size -= 1.0;
                        }
                        ui.label(
                            RichText::new(format!("{:.0} pt", settings.font_size)).monospace(),
                        );
                        if ui.small_button("Larger").clicked() {
                            settings.font_size += 1.0;
                        }
                        settings.font_size = settings
                            .font_size
                            .clamp(Settings::MIN_FONT_SIZE, Settings::MAX_FONT_SIZE);
                    });
                    ui.end_row();

                    ui.label("Theme");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut settings.theme, Theme::System, "System");
                        ui.radio_value(&mut settings.theme, Theme::Light, "Light");
                        ui.radio_value(&mut settings.theme, Theme::Dark, "Dark");
                    });
                    ui.end_row();

                    ui.label("Density");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut settings.density, Density::Comfortable, "Comfortable");
                        ui.radio_value(&mut settings.density, Density::Compact, "Compact");
                    });
                    ui.end_row();

                    ui.label("Start");
                    ui.checkbox(
                        &mut settings.reopen_files,
                        "Reopen the files from last time when started without files",
                    );
                    ui.end_row();
                });
            ui.add_space(6.0);
            ui.separator();
            packs_section(ui, settings, packs, &mut out);
            ui.add_space(6.0);
            ui.separator();
            claude_section(ui, settings, audit_log);
            if let Some(path) = saved_in {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("Saved in {}", path.display()))
                        .weak()
                        .small(),
                );
            }
        });
    out
}

/// The highlighter editor. Changes apply as they are made.
pub fn highlighters_window(ctx: &egui::Context, open: &mut bool, rules: &mut Vec<Rule>) {
    egui::Window::new("Highlighters")
        .open(open)
        .collapsible(false)
        .default_width(760.0)
        .default_pos(ctx.content_rect().center() - Vec2::new(380.0, 200.0))
        .show(ctx, |ui| {
            ui.label(
                RichText::new(
                    "Each highlighter colours the lines it matches. The first one that matches a \
                     line decides its colours.",
                )
                .weak(),
            );
            ui.add_space(6.0);
            let mut action = None;
            egui::ScrollArea::vertical()
                .max_height(360.0)
                .show(ui, |ui| {
                    let count = rules.len();
                    for (i, rule) in rules.iter_mut().enumerate() {
                        ui.push_id(i, |ui| {
                            if let Some(a) = rule_row(ui, rule, i, count) {
                                action = Some(a);
                            }
                        });
                        ui.add_space(2.0);
                    }
                    if rules.is_empty() {
                        ui.label(RichText::new("No highlighters yet.").weak());
                    }
                });
            match action {
                Some(RowAction::Up(i)) if i > 0 => rules.swap(i, i - 1),
                Some(RowAction::Down(i)) if i + 1 < rules.len() => rules.swap(i, i + 1),
                Some(RowAction::Remove(i)) => {
                    rules.remove(i);
                }
                _ => {}
            }
            ui.add_space(6.0);
            if ui.button("Add highlighter").clicked() {
                rules.push(Rule::starter());
            }
        });
}

enum RowAction {
    Up(usize),
    Down(usize),
    Remove(usize),
}

fn rule_row(ui: &mut Ui, rule: &mut Rule, i: usize, count: usize) -> Option<RowAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.checkbox(&mut rule.enabled, "On");
        ui.add(
            egui::TextEdit::singleline(&mut rule.pattern)
                .desired_width(200.0)
                .font(egui::TextStyle::Monospace)
                .hint_text("pattern"),
        );
        ui.menu_button(rule.mode.name(), |ui| {
            for mode in Mode::ALL {
                if ui
                    .selectable_label(rule.mode == mode, mode.name())
                    .clicked()
                {
                    rule.mode = mode;
                    ui.close();
                }
            }
        });
        ui.toggle_value(&mut rule.ignore_case, "Aa")
            .on_hover_text("Ignore case");
        colour_choice(ui, "Text", &mut rule.foreground, Rgb(0xff, 0xff, 0xff));
        colour_choice(
            ui,
            "Background",
            &mut rule.background,
            Rgb(0x7a, 0x2e, 0x2e),
        );
        let mut sample = RichText::new(" sample ").monospace();
        if let Some(fg) = rule.foreground {
            sample = sample.color(color(fg));
        } else if let Some(bg) = rule.background {
            sample = sample.color(contrast(bg));
        }
        if let Some(bg) = rule.background {
            sample = sample.background_color(color(bg));
        }
        ui.label(sample);
        if ui
            .add_enabled(i > 0, egui::Button::new("Up").small())
            .clicked()
        {
            action = Some(RowAction::Up(i));
        }
        if ui
            .add_enabled(i + 1 < count, egui::Button::new("Down").small())
            .clicked()
        {
            action = Some(RowAction::Down(i));
        }
        if ui.small_button("Remove").clicked() {
            action = Some(RowAction::Remove(i));
        }
    });
    if rule.enabled
        && let Some(problem) = rule.problem()
    {
        ui.label(
            RichText::new(problem)
                .color(ui.visuals().error_fg_color)
                .small(),
        );
    }
    action
}

/// A checkbox to use a colour, and the colour.
fn colour_choice(ui: &mut Ui, label: &str, value: &mut Option<Rgb>, default: Rgb) {
    let mut on = value.is_some();
    if ui.checkbox(&mut on, label).changed() {
        *value = on.then_some(value.unwrap_or(default));
    }
    if let Some(rgb) = value {
        let mut c = [rgb.0, rgb.1, rgb.2];
        if ui
            .color_edit_button_srgb(&mut c)
            .on_hover_text(label)
            .changed()
        {
            *rgb = Rgb(c[0], c[1], c[2]);
        }
    } else {
        // Keep the row's columns lined up.
        ui.add_space(ui.spacing().interact_size.x);
    }
}

/// The pack folders, the packs found and any problems with them.
fn packs_section(ui: &mut Ui, settings: &mut Settings, packs: &Packs, out: &mut SettingsResponse) {
    ui.horizontal(|ui| {
        ui.strong("Packs");
        ui.label(
            RichText::new("rules for particular file formats, found in these folders")
                .weak()
                .small(),
        );
    });
    let mut remove = None;
    for (i, path) in settings.packs.paths.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.monospace(path.display().to_string());
            if ui.small_button("Remove").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        settings.packs.paths.remove(i);
        out.rescan_packs = true;
    }
    ui.horizontal(|ui| {
        out.add_pack_folder |= ui.button("Add folder…").clicked();
        out.rescan_packs |= ui
            .button("Look again")
            .on_hover_text("Find packs again, after adding or changing one")
            .clicked();
    });
    if packs.packs.is_empty() {
        ui.label(RichText::new("No packs found.").weak());
    }
    for pack in &packs.packs {
        ui.label(format!("{}  ({})", pack.title(), pack.id))
            .on_hover_text(pack.dir.display().to_string());
    }
    for problem in &packs.problems {
        ui.label(
            RichText::new(problem)
                .color(ui.visuals().warn_fg_color)
                .small(),
        );
    }
}

/// Claude: whether `mlog mcp` answers, what is redacted, and the audit log.
fn claude_section(ui: &mut Ui, settings: &mut Settings, audit_log: Option<&Path>) {
    let claude = &mut settings.claude;
    ui.horizontal(|ui| {
        ui.strong("Claude");
        ui.label(
            RichText::new("Claude Code asks mlog about files through MCP tools")
                .weak()
                .small(),
        );
    });
    ui.checkbox(
        &mut claude.enabled,
        "Let Claude Code use mlog's tools (mlog mcp)",
    )
    .on_hover_text(
        "Claude gets answers of at most about 20 KB, only when it asks; never whole files",
    );
    ui.add_enabled_ui(claude.enabled, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Replace with pseudonyms:");
            ui.checkbox(&mut claude.redact.ip, "IP addresses");
            ui.checkbox(&mut claude.redact.email, "emails");
            ui.checkbox(&mut claude.redact.mac, "MAC addresses");
            ui.checkbox(&mut claude.redact.tokens, "tokens and keys");
        });
        if !claude.redact.custom.is_empty() {
            ui.label(
                RichText::new(format!(
                    "Also {} custom patterns from settings.toml",
                    claude.redact.custom.len()
                ))
                .weak()
                .small(),
            );
        }
        let mut audit = !claude.no_audit;
        if ui.checkbox(&mut audit, "Log every tool call").changed() {
            claude.no_audit = !audit;
        }
        if let Some(path) = audit_log.filter(|_| audit) {
            ui.label(
                RichText::new(format!("Log: {}", path.display()))
                    .weak()
                    .small(),
            );
        }
        ui.label(
            RichText::new(
                "To register mlog with Claude Code, run `mlog setup claude --apply` in a terminal. \
                 Changes here apply to the next Claude Code session.",
            )
            .weak()
            .small(),
        );
    });
}
