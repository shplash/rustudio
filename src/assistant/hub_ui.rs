//! Unified AI Settings Hub UI (shared between the editor assistant panel and Home screen).

use egui::{Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Sense, Stroke, Vec2};

use rustudio_engine::{theme, ti};

use crate::app::Editor;

use super::appearance::{
    AssistantAppearanceConfig, FontScaleLevel, MessageDensity, PanelLayoutMode, PanelPosition,
};
use super::oauth::{self, AnthropicAuthStatus};
use super::providers::{self, ApiProtocol, AuthMethod, CustomProviderConfig};
use super::secrets;
use super::thinking::{self, ThinkingLevel};
use super::ui::format_tokens;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HubTab {
    #[default]
    Model,
    Providers,
    Accounts,
    Context,
    Appearance,
}

impl HubTab {
    pub const ALL: [Self; 5] = [
        Self::Model,
        Self::Providers,
        Self::Accounts,
        Self::Context,
        Self::Appearance,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Model => "Model",
            Self::Providers => "Providers",
            Self::Accounts => "Accounts",
            Self::Context => "Context",
            Self::Appearance => "Appearance",
        }
    }
}

pub struct HubUiDraft {
    pub initialized: bool,
    pub selected_provider_id: String,
    pub key_input: String,
    pub key_dirty: bool,
    pub anthropic_key_input: String,
    pub anthropic_key_dirty: bool,
    pub new_provider_name: String,
    pub new_provider_url: String,
    pub new_provider_protocol: ApiProtocol,
    pub custom_header_name: String,
    pub custom_header_val: String,
    pub manual_model_id: String,
    pub manual_model_name: String,
    pub manual_model_ctx: String,
    pub manual_model_out: String,
    pub manual_model_reasoning: bool,
    pub manual_model_vision: bool,
    pub manual_model_tools: bool,
    pub manual_model_streaming: bool,
    pub practical_cap_input: String,
    pub compact_focus_input: String,
    pub status_banner: Option<(String, bool)>,
}

impl Default for HubUiDraft {
    fn default() -> Self {
        Self {
            initialized: false,
            selected_provider_id: String::new(),
            key_input: String::new(),
            key_dirty: false,
            anthropic_key_input: String::new(),
            anthropic_key_dirty: false,
            new_provider_name: String::new(),
            new_provider_url: String::new(),
            new_provider_protocol: ApiProtocol::OpenAiResponses,
            custom_header_name: String::new(),
            custom_header_val: String::new(),
            manual_model_id: String::new(),
            manual_model_name: String::new(),
            manual_model_ctx: String::new(),
            manual_model_out: String::new(),
            manual_model_reasoning: true,
            manual_model_vision: true,
            manual_model_tools: true,
            manual_model_streaming: true,
            practical_cap_input: String::new(),
            compact_focus_input: String::new(),
            status_banner: None,
        }
    }
}

fn hub_card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(theme::panel_dark())
        .stroke(Stroke::new(1.0, theme::divider()))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(120.0));
            add_contents(ui);
        });
}

fn hub_pill(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    touch: bool,
) -> egui::Response {
    let min_h = if touch { 34.0 } else { 25.0 };
    let font = FontId::proportional(if touch { 12.5 } else { 11.5 });
    let fill = if selected {
        theme::accent()
    } else {
        theme::panel_alt()
    };
    let fg = if selected {
        theme::text_on(theme::accent())
    } else {
        theme::text()
    };
    let galley = ui.painter().layout_no_wrap(label.into(), font, fg);
    let w = (galley.size().x + if touch { 22.0 } else { 16.0 }).max(42.0);
    let (r, resp) = ui.allocate_exact_size(Vec2::new(w, min_h), Sense::click());
    let bg = if resp.hovered() && !selected {
        theme::hover_bg()
    } else {
        fill
    };
    ui.painter().rect_filled(r, CornerRadius::same(8), bg);
    ui.painter().galley(
        egui::Pos2::new(r.center().x - galley.size().x / 2.0, r.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

fn hub_badge(ui: &mut egui::Ui, label: &str, fill: Color32, fg: Color32) {
    Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(label).size(10.5).strong().color(fg));
        });
}

impl Editor {
    fn sync_hub_draft_for_provider(&mut self, pid: &str) {
        self.assistant.hub_draft.selected_provider_id = pid.to_string();
        self.assistant.hub_draft.key_input = secrets::get_provider_key(pid).unwrap_or_default();
        self.assistant.hub_draft.key_dirty = false;
    }

    pub fn assistant_hub_ui(&mut self, ui: &mut egui::Ui, show_back_btn: bool, touch: bool) {
        self.assistant.load_store();

        if !self.assistant.hub_draft.initialized {
            let init_pid = self
                .assistant
                .byok
                .effective_active_provider_id()
                .map(str::to_string)
                .or_else(|| {
                    self.assistant
                        .byok
                        .providers
                        .first()
                        .map(|p| p.id.clone())
                })
                .unwrap_or_else(|| "xingchi".into());
            self.sync_hub_draft_for_provider(&init_pid);
            self.assistant.hub_draft.anthropic_key_input =
                secrets::get_provider_key("anthropic").unwrap_or_default();
            self.assistant.hub_draft.anthropic_key_dirty = false;
            self.assistant.hub_draft.practical_cap_input = self
                .assistant
                .byok
                .compaction
                .practical_window_cap
                .map(|c| c.to_string())
                .unwrap_or_default();
            self.assistant.hub_draft.initialized = true;
        }

        let resolved_active = self.assistant.byok.resolve_provider_and_model(None, None);
        let active_billing = match &resolved_active {
            None => "Roblox Quota",
            Some((p, _)) => p.auth_method.billing_badge(),
        };
        let active_summary = match &resolved_active {
            None => "Roblox Assistant (auto)".to_string(),
            Some((p, mid)) => format!(
                "{} · {}",
                p.effective_display_name(),
                if mid.is_empty() { "No model" } else { mid.as_str() }
            ),
        };

        let outer_w = ui.available_width().max(180.0);
        ui.set_width(outer_w);

        // Header + Back button
        Frame::new()
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width((outer_w - 24.0).max(140.0));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                    if show_back_btn {
                        if hub_pill(ui, "← Back", false, touch).clicked() {
                            self.assistant.settings_open = false;
                        }
                    }
                    let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                    ti::paint(ui.painter(), ir, "sparkles", theme::accent());
                    ui.label(
                        RichText::new("AI Hub")
                            .size(if touch { 16.0 } else { 14.5 })
                            .strong()
                            .color(theme::text()),
                    );
                    hub_badge(
                        ui,
                        active_billing,
                        theme::panel_alt(),
                        if resolved_active
                            .as_ref()
                            .is_some_and(|(p, _)| p.auth_method.is_oauth())
                        {
                            theme::accent()
                        } else {
                            theme::text()
                        },
                    );
                });
                ui.add_space(2.0);
                ui.label(RichText::new(active_summary).size(11.5).color(theme::text_dim()));
                ui.add_space(8.0);

                // Tab bar
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    for tab in HubTab::ALL {
                        let sel = self.assistant.hub_tab == tab;
                        if hub_pill(ui, tab.label(), sel, touch).clicked() {
                            self.assistant.hub_tab = tab;
                            self.assistant.hub_draft.status_banner = None;
                        }
                    }
                });
            });

        // Optional status banner
        if let Some((msg, is_err)) = self.assistant.hub_draft.status_banner.clone() {
            Frame::new()
                .inner_margin(Margin::symmetric(12, 0))
                .show(ui, |ui| {
                    let (fill, stroke, fg) = if is_err {
                        (
                            Color32::from_rgb(56, 26, 30),
                            Color32::from_rgb(120, 50, 56),
                            Color32::from_rgb(248, 190, 190),
                        )
                    } else {
                        (
                            Color32::from_rgb(24, 48, 36),
                            Color32::from_rgb(48, 96, 68),
                            Color32::from_rgb(184, 240, 200),
                        )
                    };
                    Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(1.0, stroke))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width((ui.available_width()).max(100.0));
                            ui.horizontal(|ui| {
                                ui.add(egui::Label::new(RichText::new(&msg).size(11.5).color(fg)).wrap());
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.small_button("×").clicked() {
                                        self.assistant.hub_draft.status_banner = None;
                                    }
                                });
                            });
                        });
                });
            ui.add_space(6.0);
        }

        egui::ScrollArea::vertical()
            .id_salt(("ai_hub_tab_scroll", self.assistant.hub_tab))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                Frame::new()
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        let content_w = (outer_w - 24.0).max(140.0);
                        ui.set_width(content_w);
                        match self.assistant.hub_tab {
                            HubTab::Model => self.hub_model_tab(ui, touch),
                            HubTab::Providers => self.hub_providers_tab(ui, touch),
                            HubTab::Accounts => self.hub_accounts_tab(ui, touch),
                            HubTab::Context => self.hub_context_tab(ui, touch),
                            HubTab::Appearance => self.hub_appearance_tab(ui, touch),
                        }
                    });
            });
    }

    fn hub_model_tab(&mut self, ui: &mut egui::Ui, touch: bool) {
        let oauth_signed_in = oauth::load_openai_session().is_some();
        let cur_pid = self
            .assistant
            .byok
            .effective_active_provider_id()
            .map(str::to_string);
        let cur_mid = self.assistant.byok.effective_active_model_id();

        hub_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Active Provider & Model").size(13.0).strong().color(theme::text()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if hub_pill(ui, "Refresh", false, touch).clicked() {
                        self.assistant.refresh_all_configured_models(true);
                    }
                });
            });
            ui.add_space(6.0);

            let rbx_signed_in = self.game.account.active_id().is_some();
            if rbx_signed_in || cur_pid.is_none() {
                if hub_pill(ui, "Roblox Assistant (Auto)", cur_pid.is_none(), touch).clicked() {
                    self.assistant.byok.select_active(None, None);
                    if let Some(t) = self.assistant.active_thread_mut() {
                        t.provider_id = None;
                        t.model_id = None;
                    }
                    self.assistant.byok.save();
                    self.assistant.save_store();
                }
                ui.add_space(6.0);
            }

            let providers_snapshot: Vec<CustomProviderConfig> = self
                .assistant
                .byok
                .providers
                .iter()
                .filter(|p| p.enabled)
                .cloned()
                .collect();

            let mut any_ready = false;
            for p in &providers_snapshot {
                let has_creds = p.has_credentials(oauth_signed_in);
                if has_creds {
                    any_ready = true;
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(p.effective_display_name())
                            .size(12.5)
                            .strong()
                            .color(if has_creds { theme::text() } else { theme::text_dim() }),
                    );
                    hub_badge(ui, p.protocol.short_label(), theme::panel_alt(), theme::text_dim());
                    hub_badge(ui, p.auth_method.billing_badge(), theme::panel_alt(), theme::text_dim());
                    if !has_creds {
                        if hub_pill(ui, "Configure →", false, touch).clicked() {
                            if p.auth_method == AuthMethod::OpenAiChatGptOAuth {
                                self.assistant.hub_tab = HubTab::Accounts;
                            } else {
                                self.sync_hub_draft_for_provider(&p.id);
                                self.assistant.hub_tab = HubTab::Providers;
                            }
                        }
                    }
                });

                if !has_creds {
                    continue;
                }

                if self.assistant.provider_models_loading.contains(&p.id) {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Discovering models…").size(11.5).color(theme::text_dim()));
                    });
                } else if let Some(err) = self.assistant.provider_models_error.get(&p.id) {
                    ui.label(RichText::new(err).size(11.0).color(theme::warn()));
                }

                if p.models.is_empty() && !p.default_model_id.trim().is_empty() {
                    let sel = cur_pid.as_deref() == Some(p.id.as_str()) && cur_mid == p.default_model_id;
                    if hub_pill(ui, &p.default_model_id, sel, touch).clicked() {
                        let dm = p.default_model_id.clone();
                        self.assistant.byok.select_active(Some(&p.id), Some(&dm));
                        if let Some(t) = self.assistant.active_thread_mut() {
                            t.provider_id = None;
                            t.model_id = None;
                        }
                        self.assistant.byok.save();
                        self.assistant.save_store();
                    }
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                        for m in p.models.iter().take(16) {
                            let sel = cur_pid.as_deref() == Some(p.id.as_str()) && cur_mid == m.id;
                            let cap_lbl = format!(
                                "{} ({} ctx)",
                                m.label(),
                                format_tokens(u64::from(m.context_window))
                            );
                            if hub_pill(ui, &cap_lbl, sel, touch).clicked() {
                                self.assistant.byok.select_active(Some(&p.id), Some(&m.id));
                                if let Some(t) = self.assistant.active_thread_mut() {
                                    t.provider_id = None;
                                    t.model_id = None;
                                }
                                self.assistant.byok.save();
                                self.assistant.save_store();
                            }
                        }
                    });
                }
            }

            if !any_ready {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("No external provider key or ChatGPT OAuth session is configured yet. Open Providers or Accounts to add Xingchi, OpenAI, Anthropic, Gemini, or any custom endpoint.")
                        .size(11.5)
                        .color(theme::text_dim()),
                );
            }
        });

        ui.add_space(10.0);

        // Thinking / Reasoning section
        let resolved = self.assistant.byok.resolve_provider_and_model(None, None);
        hub_card(ui, |ui| {
            ui.label(RichText::new("Thinking & Reasoning").size(13.0).strong().color(theme::text()));
            ui.add_space(4.0);

            if let Some((p, mid)) = resolved {
                let caps = p.thinking_capabilities(&mid);
                if caps.supports_any() && !caps.supported.is_empty() {
                    let cur_thread_override = self
                        .assistant
                        .active_thread()
                        .and_then(|t| t.thinking_override);
                    let default_level = self.assistant.byok.default_thinking;
                    let effective = thinking::resolve_thinking_level(
                        cur_thread_override.unwrap_or(default_level),
                        &caps,
                    )
                    .unwrap_or(caps.default_level);

                    ui.label(
                        RichText::new(format!(
                            "Model '{}' supports: {}",
                            mid,
                            caps.supported
                                .iter()
                                .map(|l| l.short_label())
                                .collect::<Vec<_>>()
                                .join(" · ")
                        ))
                        .size(11.5)
                        .color(theme::text_dim()),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("This Chat Override (Active: {})", effective.label()))
                            .size(12.0)
                            .color(theme::text()),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                        if hub_pill(ui, "Use Default", cur_thread_override.is_none(), touch).clicked()
                        {
                            if let Some(t) = self.assistant.active_thread_mut() {
                                t.thinking_override = None;
                            }
                            self.assistant.save_store();
                        }
                        for &lvl in &caps.supported {
                            let sel = cur_thread_override == Some(lvl);
                            if hub_pill(ui, lvl.label(), sel, touch).clicked() {
                                if let Some(t) = self.assistant.active_thread_mut() {
                                    t.thinking_override = Some(lvl);
                                }
                                self.assistant.save_store();
                            }
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Global Default Level (new chats)")
                            .size(12.0)
                            .color(theme::text()),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                        for &lvl in ThinkingLevel::ALL.iter() {
                            let supported = caps.supported.contains(&lvl);
                            let label = if supported {
                                lvl.short_label().to_string()
                            } else {
                                format!("{}*", lvl.short_label())
                            };
                            let sel = self.assistant.byok.default_thinking == lvl;
                            if hub_pill(ui, &label, sel, touch)
                                .on_hover_text(if supported {
                                    lvl.label()
                                } else {
                                    "Not supported on current model; gracefully mapped to nearest supported level"
                                })
                                .clicked()
                            {
                                self.assistant.byok.default_thinking = lvl;
                                self.assistant.byok.save();
                            }
                        }
                    });
                } else {
                    ui.label(
                        RichText::new(format!(
                            "Reasoning effort levels are not supported by '{}' — no unsupported parameters will be sent.",
                            mid
                        ))
                        .size(11.5)
                        .color(theme::text_dim()),
                    );
                }
            } else {
                ui.label(
                    RichText::new("Roblox Assistant uses managed backend reasoning. Switch to an OpenAI Responses, Anthropic, or Gemini model to select explicit reasoning effort.")
                        .size(11.5)
                        .color(theme::text_dim()),
                );
            }
        });
    }

    fn hub_providers_tab(&mut self, ui: &mut egui::Ui, touch: bool) {
        let oauth_signed_in = oauth::load_openai_session().is_some();

        // Quick preset + Add custom provider
        hub_card(ui, |ui| {
            ui.label(RichText::new("Quick Presets & Custom Providers").size(13.0).strong().color(theme::text()));
            ui.add_space(6.0);

            let xingchi_exists = self.assistant.byok.find_provider("xingchi").is_some();
            if hub_pill(
                ui,
                if xingchi_exists {
                    "Select Xingchi (gpt-6.1-sol)"
                } else {
                    "+ Add Xingchi Preset (gpt-6.1-sol)"
                },
                self.assistant.hub_draft.selected_provider_id == "xingchi",
                touch,
            )
            .clicked()
            {
                if !xingchi_exists {
                    self.assistant.byok.upsert_provider(providers::preset_xingchi());
                    self.assistant.byok.select_active(Some("xingchi"), Some("gpt-6.1-sol"));
                    self.assistant.byok.save();
                }
                self.sync_hub_draft_for_provider("xingchi");
                self.assistant.hub_draft.status_banner = Some((
                    "Xingchi (https://api.xingchiapi.com · OpenAI Responses · gpt-6.1-sol · 1.05M ctx) ready. Enter your API key below — keys are stored securely and never hardcoded."
                        .into(),
                    false,
                ));
            }

            egui::CollapsingHeader::new("Add a custom provider")
                .default_open(false)
                .show(ui, |ui| {
            ui.add_space(8.0);
            ui.label(RichText::new("Add Custom Provider").size(12.0).strong().color(theme::text()));
            ui.add_space(4.0);
            let field_w = ui.available_width().max(120.0);
            ui.add_sized(
                Vec2::new(field_w, if touch { 32.0 } else { 24.0 }),
                egui::TextEdit::singleline(&mut self.assistant.hub_draft.new_provider_name)
                    .hint_text("Provider Name (e.g. OpenRouter, Local Ollama, Custom)"),
            );
            ui.add_space(4.0);
            ui.add_sized(
                Vec2::new(field_w, if touch { 32.0 } else { 24.0 }),
                egui::TextEdit::singleline(&mut self.assistant.hub_draft.new_provider_url)
                    .hint_text("Base URL (e.g. https://api.example.com)"),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for proto in ApiProtocol::ALL {
                    if hub_pill(
                        ui,
                        proto.short_label(),
                        self.assistant.hub_draft.new_provider_protocol == proto,
                        touch,
                    )
                    .clicked()
                    {
                        self.assistant.hub_draft.new_provider_protocol = proto;
                    }
                }
                if hub_pill(ui, "+ Create Provider", false, touch).clicked() {
                    let name = self.assistant.hub_draft.new_provider_name.trim().to_string();
                    let url = self.assistant.hub_draft.new_provider_url.trim().to_string();
                    if name.is_empty() {
                        self.assistant.hub_draft.status_banner =
                            Some(("Enter a provider name first.".into(), true));
                    } else if let Err(e) = secrets::validate_base_url(&url) {
                        self.assistant.hub_draft.status_banner = Some((e, true));
                    } else {
                        let slug_base: String = name
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
                            .collect();
                        let mut id = format!("custom_{slug_base}");
                        let mut n = 2usize;
                        while self.assistant.byok.find_provider(&id).is_some() {
                            id = format!("custom_{slug_base}_{n}");
                            n += 1;
                        }
                        let auth = match self.assistant.hub_draft.new_provider_protocol {
                            ApiProtocol::AnthropicMessages => AuthMethod::AnthropicApiKey,
                            ApiProtocol::Gemini => AuthMethod::GeminiApiKey,
                            _ => AuthMethod::BearerApiKey,
                        };
                        let cfg = CustomProviderConfig {
                            id: id.clone(),
                            name: name.clone(),
                            display_name: name,
                            base_url: url,
                            append_v1: true,
                            protocol: self.assistant.hub_draft.new_provider_protocol,
                            auth_method: auth,
                            custom_headers: Vec::new(),
                            models: Vec::new(),
                            default_model_id: String::new(),
                            enabled: true,
                            builtin: false,
                        };
                        self.assistant.byok.upsert_provider(cfg);
                        self.assistant.byok.save();
                        self.assistant.hub_draft.new_provider_name.clear();
                        self.assistant.hub_draft.new_provider_url.clear();
                        self.sync_hub_draft_for_provider(&id);
                        self.assistant.hub_draft.status_banner =
                            Some(("Custom provider created.".into(), false));
                    }
                }
            });
                });
        });

        ui.add_space(10.0);

        // Provider selector chips
        let provider_list: Vec<(String, String, bool)> = self
            .assistant
            .byok
            .providers
            .iter()
            .map(|p| {
                (
                    p.id.clone(),
                    p.effective_display_name().to_string(),
                    p.has_credentials(oauth_signed_in),
                )
            })
            .collect();

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            for (pid, pname, ready) in &provider_list {
                let sel = self.assistant.hub_draft.selected_provider_id == *pid;
                let lbl = if *ready {
                    format!("{pname} · ready")
                } else {
                    pname.clone()
                };
                if hub_pill(ui, &lbl, sel, touch).clicked() {
                    self.sync_hub_draft_for_provider(pid);
                }
            }
        });

        ui.add_space(8.0);

        // Selected provider editor
        let sel_id = self.assistant.hub_draft.selected_provider_id.clone();
        if let Some(mut p) = self.assistant.byok.find_provider(&sel_id).cloned() {
            let mut changed = false;
            let mut set_active_now = false;
            let mut discover_now = false;
            let mut delete_provider_now = false;

            hub_card(ui, |ui| {
                let field_w = ui.available_width().max(120.0);
                let field_h = if touch { 32.0 } else { 24.0 };

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(p.effective_display_name())
                            .size(14.0)
                            .strong()
                            .color(theme::text()),
                    );
                    if ui.checkbox(&mut p.enabled, "Enabled").changed() {
                        changed = true;
                    }
                    if hub_pill(
                        ui,
                        "Set Active",
                        self.assistant.byok.effective_active_provider_id() == Some(p.id.as_str()),
                        touch,
                    )
                    .clicked()
                    {
                        set_active_now = true;
                    }
                    if !p.builtin && hub_pill(ui, "Delete Provider", false, touch).clicked() {
                        delete_provider_now = true;
                    }
                });

                ui.add_space(6.0);
                ui.label(RichText::new("Display Name").size(11.5).color(theme::text_dim()));
                if ui
                    .add_sized(
                        Vec2::new(field_w, field_h),
                        egui::TextEdit::singleline(&mut p.display_name),
                    )
                    .changed()
                {
                    changed = true;
                }

                ui.add_space(6.0);
                ui.label(RichText::new("Base URL").size(11.5).color(theme::text_dim()));
                if ui
                    .add_sized(
                        Vec2::new(field_w, field_h),
                        egui::TextEdit::singleline(&mut p.base_url),
                    )
                    .changed()
                {
                    changed = true;
                }
                match secrets::validate_base_url(&p.base_url) {
                    Ok(_) => {
                        ui.label(
                            RichText::new(format!("Generation endpoint: {}", p.generation_url(
                                if p.default_model_id.is_empty() { "<model>" } else { &p.default_model_id }
                            )))
                            .size(10.5)
                            .color(theme::text_dim()),
                        );
                    }
                    Err(err) => {
                        ui.label(RichText::new(err).size(10.5).color(theme::error()));
                    }
                }
                if ui.checkbox(&mut p.append_v1, "Append /v1 to base URL").changed() {
                    changed = true;
                }

                ui.add_space(6.0);
                ui.label(RichText::new("API Protocol").size(11.5).color(theme::text_dim()));
                ui.horizontal_wrapped(|ui| {
                    for proto in ApiProtocol::ALL {
                        if hub_pill(ui, proto.label(), p.protocol == proto, touch).clicked() {
                            p.protocol = proto;
                            changed = true;
                        }
                    }
                });

                if p.id != "openai_chatgpt_oauth" {
                    ui.add_space(6.0);
                    ui.label(RichText::new("Authentication").size(11.5).color(theme::text_dim()));
                    ui.horizontal_wrapped(|ui| {
                        for (lbl, am) in [
                            ("Bearer API Key", AuthMethod::BearerApiKey),
                            ("Anthropic x-api-key", AuthMethod::AnthropicApiKey),
                            ("Gemini Key", AuthMethod::GeminiApiKey),
                            ("No Auth (Local)", AuthMethod::None),
                        ] {
                            if hub_pill(ui, lbl, p.auth_method == am, touch).clicked() {
                                p.auth_method = am;
                                changed = true;
                            }
                        }
                    });
                }

                // Credentials entry (OS Keychain / restricted storage ONLY)
                if p.auth_method == AuthMethod::OpenAiChatGptOAuth {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Uses Official 'Sign in with ChatGPT' PKCE OAuth. Manage sign-in under Accounts.")
                            .size(11.5)
                            .color(theme::text_dim()),
                    );
                    if hub_pill(ui, "Open Accounts Tab →", false, touch).clicked() {
                        self.assistant.hub_tab = HubTab::Accounts;
                    }
                } else if p.auth_method.needs_key_secret() {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("API Key (stored in OS Keychain / secret store, never in config JSON)")
                                .size(11.5)
                                .color(theme::text_dim()),
                        );
                    });
                    let key_resp = ui.add_sized(
                        Vec2::new(field_w, field_h),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.key_input)
                            .password(true)
                            .hint_text("Paste API key…"),
                    );
                    if key_resp.changed() {
                        self.assistant.hub_draft.key_dirty = true;
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if hub_pill(ui, "Save Key", false, touch).clicked() {
                            let val = self.assistant.hub_draft.key_input.trim().to_string();
                            match secrets::set_provider_key(&p.id, &val) {
                                Ok(_) => {
                                    self.assistant.hub_draft.key_dirty = false;
                                    self.assistant.refresh_custom_provider_models(&p.id, true);
                                    self.assistant.hub_draft.status_banner =
                                        Some(("API key saved securely.".into(), false));
                                }
                                Err(e) => {
                                    self.assistant.hub_draft.status_banner = Some((e, true));
                                }
                            }
                        }
                        if hub_pill(ui, "Clear Key", false, touch).clicked() {
                            let _ = secrets::delete_provider_key(&p.id);
                            self.assistant.hub_draft.key_input.clear();
                            self.assistant.hub_draft.key_dirty = false;
                            self.assistant.hub_draft.status_banner =
                                Some(("API key removed.".into(), false));
                        }
                    });
                }

                egui::CollapsingHeader::new("Custom headers")
                    .default_open(false)
                    .show(ui, |ui| {
                // Custom headers editor
                ui.add_space(8.0);
                ui.label(RichText::new("Custom Headers").size(12.0).strong().color(theme::text()));
                let mut rm_hdr_idx: Option<usize> = None;
                for (hi, (hk, hv)) in p.custom_headers.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let shown = if hk.to_ascii_lowercase().contains("auth")
                            || hk.to_ascii_lowercase().contains("key")
                        {
                            "<redacted>"
                        } else {
                            hv.as_str()
                        };
                        ui.label(RichText::new(format!("{hk}: {shown}")).size(11.0).color(theme::text_dim()));
                        if ui.small_button("×").clicked() {
                            rm_hdr_idx = Some(hi);
                        }
                    });
                }
                if let Some(hi) = rm_hdr_idx {
                    p.custom_headers.remove(hi);
                    changed = true;
                }
                ui.horizontal(|ui| {
                    let half = ((field_w - 70.0) * 0.5).max(50.0);
                    ui.add_sized(
                        Vec2::new(half, field_h),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.custom_header_name)
                            .hint_text("Header"),
                    );
                    ui.add_sized(
                        Vec2::new(half, field_h),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.custom_header_val)
                            .hint_text("Value"),
                    );
                    if hub_pill(ui, "Add", false, touch).clicked() {
                        let hk = self.assistant.hub_draft.custom_header_name.trim().to_string();
                        let hv = self.assistant.hub_draft.custom_header_val.trim().to_string();
                        let mut cand = p.custom_headers.clone();
                        cand.push((hk, hv));
                        match secrets::validate_custom_headers(&cand) {
                            Ok(valid) => {
                                p.custom_headers = valid;
                                self.assistant.hub_draft.custom_header_name.clear();
                                self.assistant.hub_draft.custom_header_val.clear();
                                changed = true;
                            }
                            Err(e) => {
                                self.assistant.hub_draft.status_banner = Some((e, true));
                            }
                        }
                    }
                });

                    });

                // Model discovery & Manual model entry
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Models").size(12.5).strong().color(theme::text()));
                    if hub_pill(ui, "Discover Models", false, touch).clicked() {
                        discover_now = true;
                    }
                    if self.assistant.provider_models_loading.contains(&p.id) {
                        ui.spinner();
                    }
                });
                if let Some(err) = self.assistant.provider_models_error.get(&p.id) {
                    ui.label(RichText::new(err).size(11.0).color(theme::warn()));
                }

                ui.add_space(6.0);
                egui::CollapsingHeader::new("Add or edit a model")
                    .default_open(false)
                    .show(ui, |ui| {
                ui.label(RichText::new("Manual Model Entry").size(11.5).strong().color(theme::text_dim()));
                ui.horizontal_wrapped(|ui| {
                    let half = ((field_w - 8.0) * 0.5).max(70.0);
                    ui.add_sized(
                        Vec2::new(half, field_h),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.manual_model_id)
                            .hint_text("Model ID (e.g. gpt-6.1-sol)"),
                    );
                    ui.add_sized(
                        Vec2::new(half, field_h),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.manual_model_name)
                            .hint_text("Display Name"),
                    );
                    ui.add_sized(
                        Vec2::new(half, field_h),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.manual_model_ctx)
                            .hint_text("Context (e.g. 1050000)"),
                    );
                    ui.add_sized(
                        Vec2::new(half, field_h),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.manual_model_out)
                            .hint_text("Max Output (e.g. 128000)"),
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.assistant.hub_draft.manual_model_reasoning, "Reasoning");
                    ui.checkbox(&mut self.assistant.hub_draft.manual_model_vision, "Vision");
                    ui.checkbox(&mut self.assistant.hub_draft.manual_model_tools, "Tools");
                    ui.checkbox(&mut self.assistant.hub_draft.manual_model_streaming, "Stream");
                    if hub_pill(ui, "+ Add / Update Model", false, touch).clicked() {
                        let mid = self.assistant.hub_draft.manual_model_id.trim().to_string();
                        if mid.is_empty() {
                            self.assistant.hub_draft.status_banner =
                                Some(("Model ID is required.".into(), true));
                        } else {
                            let mut mc = providers::infer_model_defaults(p.protocol, &p.base_url, &mid, true);
                            mc.manual = true;
                            let dname = self.assistant.hub_draft.manual_model_name.trim();
                            if !dname.is_empty() {
                                mc.display_name = dname.to_string();
                            }
                            if let Ok(ctx) = self.assistant.hub_draft.manual_model_ctx.trim().parse::<u32>() {
                                if ctx > 0 {
                                    mc.context_window = ctx;
                                }
                            }
                            if let Ok(out) = self.assistant.hub_draft.manual_model_out.trim().parse::<u32>() {
                                if out > 0 {
                                    mc.max_output_tokens = out;
                                }
                            }
                            mc.supports_reasoning = self.assistant.hub_draft.manual_model_reasoning;
                            mc.supports_vision = self.assistant.hub_draft.manual_model_vision;
                            mc.supports_tools = self.assistant.hub_draft.manual_model_tools;
                            mc.supports_streaming = self.assistant.hub_draft.manual_model_streaming;

                            if let Some(ex) = p.models.iter_mut().find(|m| m.id == mid) {
                                *ex = mc;
                            } else {
                                p.models.push(mc);
                            }
                            if p.default_model_id.is_empty() {
                                p.default_model_id = mid.clone();
                            }
                            self.assistant.hub_draft.manual_model_id.clear();
                            self.assistant.hub_draft.manual_model_name.clear();
                            changed = true;
                            self.assistant.hub_draft.status_banner =
                                Some((format!("Saved model '{mid}'."), false));
                        }
                    }
                });

                    });

                egui::CollapsingHeader::new(format!("Configured models ({})", p.models.len()))
                    .default_open(false)
                    .show(ui, |ui| {
                // Existing models on this provider
                let mut rm_model_idx: Option<usize> = None;
                let active_pid_now = self.assistant.byok.effective_active_provider_id().map(str::to_string);
                let active_mid_now = self.assistant.byok.effective_active_model_id();
                for (mi, m) in p.models.iter_mut().enumerate() {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        let is_cur = active_pid_now.as_deref() == Some(p.id.as_str()) && active_mid_now == m.id;
                        if hub_pill(ui, if is_cur { "Active" } else { "Use" }, is_cur, touch).clicked()
                        {
                            self.assistant.byok.select_active(Some(&p.id), Some(&m.id));
                            self.assistant.byok.save();
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} ({} ctx / {} out)",
                                m.id,
                                format_tokens(u64::from(m.context_window)),
                                format_tokens(u64::from(m.max_output_tokens))
                            ))
                            .size(11.5)
                            .color(theme::text()),
                        );
                        if ui.checkbox(&mut m.supports_reasoning, "Reason").changed() {
                            changed = true;
                        }
                        if ui.checkbox(&mut m.supports_vision, "Vision").changed() {
                            changed = true;
                        }
                        if ui.checkbox(&mut m.supports_tools, "Tools").changed() {
                            changed = true;
                        }
                        if ui.checkbox(&mut m.supports_streaming, "Stream").changed() {
                            changed = true;
                        }
                        if ui.small_button("×").clicked() {
                            rm_model_idx = Some(mi);
                        }
                    });
                }
                if let Some(mi) = rm_model_idx {
                    p.models.remove(mi);
                    changed = true;
                }
                    });
            });

            if delete_provider_now {
                if self.assistant.byok.remove_custom_provider(&sel_id) {
                    self.assistant.byok.save();
                    let next_id = self
                        .assistant
                        .byok
                        .providers
                        .first()
                        .map(|x| x.id.clone())
                        .unwrap_or_default();
                    self.sync_hub_draft_for_provider(&next_id);
                    self.assistant.hub_draft.status_banner =
                        Some(("Custom provider removed.".into(), false));
                }
            } else {
                if changed {
                    self.assistant.byok.upsert_provider(p.clone());
                    self.assistant.byok.save();
                }
                if set_active_now {
                    let mid = if p.default_model_id.is_empty() {
                        p.models.first().map(|m| m.id.clone())
                    } else {
                        Some(p.default_model_id.clone())
                    };
                    self.assistant.byok.select_active(Some(&p.id), mid.as_deref());
                    if let Some(t) = self.assistant.active_thread_mut() {
                        t.provider_id = None;
                        t.model_id = None;
                    }
                    self.assistant.byok.save();
                    self.assistant.save_store();
                }
                if discover_now {
                    self.assistant.refresh_custom_provider_models(&p.id, true);
                }
            }
        }
    }

    fn hub_accounts_tab(&mut self, ui: &mut egui::Ui, touch: bool) {
        // 1. OpenAI Codex / ChatGPT Official PKCE OAuth
        hub_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("OpenAI Codex (Sign in with ChatGPT)")
                        .size(13.5)
                        .strong()
                        .color(theme::text()),
                );
                hub_badge(
                    ui,
                    "Subscription OAuth — never falls back to API billing",
                    theme::panel_alt(),
                    theme::accent(),
                );
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new("Uses OpenAI's official open-source PKCE OAuth 2.0 flow with loopback callback validation, JWKS signature check, and Keychain/secret storage.")
                    .size(11.5)
                    .color(theme::text_dim()),
            );
            ui.add_space(6.0);

            if let Some(sess) = oauth::load_openai_session() {
                ui.label(
                    RichText::new(sess.account_summary())
                        .size(12.0)
                        .color(Color32::from_rgb(130, 224, 156)),
                );
                ui.label(
                    RichText::new(if sess.has_required_siwc_scope() {
                        "Scope check: chatgpt.tokens.use.direct verified"
                    } else {
                        "Warning: missing chatgpt.tokens.use.direct scope — sign in again if requests fail."
                    })
                    .size(11.0)
                    .color(theme::text_dim()),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if hub_pill(ui, "Use Codex OAuth", false, touch).clicked() {
                        self.assistant
                            .byok
                            .select_active(Some("openai_chatgpt_oauth"), None);
                        self.assistant.byok.save();
                        self.assistant
                            .refresh_custom_provider_models("openai_chatgpt_oauth", true);
                        self.assistant.hub_draft.status_banner =
                            Some(("Switched active provider to OpenAI Codex (ChatGPT OAuth).".into(), false));
                    }
                    if hub_pill(ui, "Refresh Session", false, touch).clicked() {
                        match oauth::ensure_valid_access_token() {
                            Ok(_) => {
                                self.assistant.hub_draft.status_banner =
                                    Some(("ChatGPT OAuth session is valid and refreshed.".into(), false));
                            }
                            Err(e) => {
                                self.assistant.hub_draft.status_banner = Some((e, true));
                            }
                        }
                    }
                    if hub_pill(ui, "Sign Out & Revoke", false, touch).clicked() {
                        match oauth::sign_out_openai() {
                            Ok(()) => {
                                self.assistant.hub_draft.status_banner =
                                    Some(("Signed out of ChatGPT OAuth and revoked token.".into(), false));
                            }
                            Err(e) => {
                                self.assistant.hub_draft.status_banner = Some((e, true));
                            }
                        }
                    }
                });
            } else if self.assistant.oauth.in_progress {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(
                            self.assistant
                                .oauth
                                .status_message
                                .as_deref()
                                .unwrap_or("Waiting for ChatGPT sign-in in browser…"),
                        )
                        .size(12.0)
                        .color(theme::text()),
                    );
                });
                ui.add_space(4.0);
                if hub_pill(ui, "Cancel Sign-In", false, touch).clicked() {
                    self.assistant.oauth.cancel();
                }
            } else {
                if hub_pill(ui, "Sign in with ChatGPT", true, touch).clicked() {
                    self.assistant.oauth.start_openai_signin();
                }
            }

            if let Some(err) = &self.assistant.oauth.last_error {
                ui.add_space(4.0);
                ui.label(RichText::new(err).size(11.5).color(theme::error()));
            }
        });

        ui.add_space(10.0);

        // 2. Anthropic Claude / Claude Code
        let ant_status = AnthropicAuthStatus::current();
        hub_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Anthropic Claude / Claude Code")
                        .size(13.5)
                        .strong()
                        .color(theme::text()),
                );
                hub_badge(ui, "API Key Billing", theme::panel_alt(), theme::warn());
            });
            ui.add_space(4.0);
            ui.label(RichText::new(ant_status.policy_summary).size(11.5).color(theme::text()));
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!("Reference: {}", ant_status.compliance_reference))
                    .size(10.5)
                    .color(theme::text_dim()),
            );
            ui.label(
                RichText::new(format!("Supported alternative: {}", ant_status.recommended_alternative))
                    .size(11.0)
                    .color(theme::text_dim()),
            );
            ui.add_space(6.0);

            let field_w = ui.available_width().max(120.0);
            let field_h = if touch { 32.0 } else { 24.0 };
            if ui
                .add_sized(
                    Vec2::new(field_w, field_h),
                    egui::TextEdit::singleline(&mut self.assistant.hub_draft.anthropic_key_input)
                        .password(true)
                        .hint_text("Anthropic Console API key (sk-ant-…)"),
                )
                .changed()
            {
                self.assistant.hub_draft.anthropic_key_dirty = true;
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if hub_pill(ui, "Save Anthropic Key", false, touch).clicked() {
                    let key = self.assistant.hub_draft.anthropic_key_input.trim().to_string();
                    match secrets::set_provider_key("anthropic", &key) {
                        Ok(_) => {
                            self.assistant.hub_draft.anthropic_key_dirty = false;
                            self.assistant.refresh_custom_provider_models("anthropic", true);
                            self.assistant.hub_draft.status_banner =
                                Some(("Anthropic API key saved securely (API Key Billing).".into(), false));
                        }
                        Err(e) => {
                            self.assistant.hub_draft.status_banner = Some((e, true));
                        }
                    }
                }
                if hub_pill(ui, "Clear Key", false, touch).clicked() {
                    let _ = secrets::delete_provider_key("anthropic");
                    self.assistant.hub_draft.anthropic_key_input.clear();
                    self.assistant.hub_draft.anthropic_key_dirty = false;
                }
                if hub_pill(ui, "Open Anthropic Console", false, touch).clicked() {
                    let _ = rustudio_core::platform::open_url("https://console.anthropic.com");
                }
            });
        });

        ui.add_space(10.0);

        // 3. Roblox Studio account
        hub_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Roblox Studio Account").size(13.5).strong().color(theme::text()));
                hub_badge(ui, "Roblox Quota", theme::panel_alt(), theme::text_dim());
            });
            ui.add_space(4.0);
            if self.game.account.active_id().is_some() {
                ui.label(
                    RichText::new("Signed in to Roblox Studio (Native Roblox Assistant & Cloud MCP available).")
                        .size(11.5)
                        .color(Color32::from_rgb(130, 224, 156)),
                );
            } else {
                ui.label(
                    RichText::new("Not signed in to Roblox.")
                        .size(11.5)
                        .color(theme::text_dim()),
                );
                ui.add_space(4.0);
                if hub_pill(ui, "Sign in to Roblox", false, touch).clicked() {
                    self.game.account.open = true;
                }
            }
        });
    }

    fn hub_context_tab(&mut self, ui: &mut egui::Ui, touch: bool) {
        let snap = self.assistant_context_snapshot();
        let marker_count = self
            .assistant
            .active_thread()
            .map_or(0, |t| t.compact_markers.len());
        let pct = (snap.fraction * 100.0).clamp(0.0, 100.0);

        // Put the information users need first; keep tuning knobs out of the way.
        hub_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Context usage").size(14.0).strong().color(theme::text()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format!("{pct:.1}%")).size(13.0).strong().color(theme::accent()));
                });
            });
            ui.add_space(5.0);
            let used = format_tokens(snap.used_tokens);
            let max = format_tokens(snap.max_tokens);
            ui.label(RichText::new(format!("{used} of {max} tokens")).size(13.0).color(theme::text()));
            let (bar, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), egui::Sense::hover());
            ui.painter().rect_filled(bar, 4.0, theme::panel_alt());
            let fill_w = bar.width() * snap.fraction.clamp(0.0, 1.0);
            if fill_w > 0.0 {
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(bar.min, Vec2::new(fill_w, bar.height())),
                    4.0,
                    if snap.fraction >= 0.85 { theme::error() } else if snap.fraction >= 0.65 { theme::warn() } else { theme::accent() },
                );
            }
            ui.add_space(5.0);
            ui.label(RichText::new(format!(
                "{} usage · {} compacted context marker(s)",
                if snap.exact { "Provider-reported" } else { "Estimated" },
                marker_count,
            )).size(11.5).color(theme::text_dim()));
            if snap.compact_threshold_tokens > 0 {
                ui.label(RichText::new(format!(
                    "Automatic compaction at approximately {} tokens{}",
                    format_tokens(snap.compact_threshold_tokens),
                    if snap.effective_cap_override { " · custom cap active" } else { "" },
                )).size(11.5).color(theme::text_dim()));
            }
        });

        ui.add_space(8.0);
        let mut cfg_changed = false;
        hub_card(ui, |ui| {
            ui.label(RichText::new("Automatic compaction").size(13.0).strong().color(theme::text()));
            ui.add_space(5.0);
            if ui.checkbox(
                &mut self.assistant.byok.compaction.auto_compact_enabled,
                "Automatically compact long conversations",
            ).changed() {
                cfg_changed = true;
            }
            if self.assistant.byok.compaction.auto_compact_enabled {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Trigger").size(12.0).color(theme::text()));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(format!("{}%", self.assistant.byok.compaction.auto_compact_threshold_pct)).size(12.0).strong().color(theme::text()));
                    });
                });
                if ui.add(egui::Slider::new(
                    &mut self.assistant.byok.compaction.auto_compact_threshold_pct,
                    50..=95,
                ).suffix("%")).changed() {
                    cfg_changed = true;
                }
            }
            egui::CollapsingHeader::new("Advanced compaction settings")
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Keep recent user turns").size(12.0).color(theme::text()));
                        let mut turns = self.assistant.byok.compaction.keep_recent_user_turns as i32;
                        if hub_pill(ui, "−", false, touch).clicked() && turns > 1 {
                            turns -= 1;
                            self.assistant.byok.compaction.keep_recent_user_turns = turns as usize;
                            cfg_changed = true;
                        }
                        ui.label(RichText::new(format!("{turns}")).size(12.5).strong());
                        if hub_pill(ui, "+", false, touch).clicked() && turns < 8 {
                            turns += 1;
                            self.assistant.byok.compaction.keep_recent_user_turns = turns as usize;
                            cfg_changed = true;
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(RichText::new("Practical context-window cap").size(11.5).color(theme::text_dim()));
                    ui.horizontal_wrapped(|ui| {
                        let cur_cap = self.assistant.byok.compaction.practical_window_cap;
                        for (label, cap) in [
                            ("Model max", None),
                            ("128K", Some(128_000)),
                            ("200K", Some(200_000)),
                            ("400K", Some(400_000)),
                            ("600K", Some(600_000)),
                        ] {
                            if hub_pill(ui, label, cur_cap == cap, touch).clicked() {
                                self.assistant.byok.compaction.practical_window_cap = cap;
                                self.assistant.hub_draft.practical_cap_input = cap.map(|v| v.to_string()).unwrap_or_default();
                                cfg_changed = true;
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            Vec2::new((ui.available_width() - 84.0).max(90.0), if touch { 32.0 } else { 24.0 }),
                            egui::TextEdit::singleline(&mut self.assistant.hub_draft.practical_cap_input)
                                .hint_text("Custom token limit"),
                        );
                        if hub_pill(ui, "Apply", false, touch).clicked() {
                            let raw = self.assistant.hub_draft.practical_cap_input.trim();
                            if raw.is_empty() {
                                self.assistant.byok.compaction.practical_window_cap = None;
                                cfg_changed = true;
                            } else if let Ok(value) = raw.parse::<u32>() {
                                self.assistant.byok.compaction.practical_window_cap = Some(value.max(8_192));
                                cfg_changed = true;
                            }
                        }
                    });
                });
        });

        if cfg_changed {
            self.assistant.byok.compaction = self.assistant.byok.compaction.clone().normalized();
            self.assistant.byok.save();
        }

        ui.add_space(8.0);
        hub_card(ui, |ui| {
            egui::CollapsingHeader::new("Manual compaction & recovery")
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Optionally tell the compactor what information to preserve.").size(11.5).color(theme::text_dim()));
                    let field_w = ui.available_width().max(120.0);
                    ui.add_sized(
                        Vec2::new(field_w, if touch { 32.0 } else { 24.0 }),
                        egui::TextEdit::singleline(&mut self.assistant.hub_draft.compact_focus_input)
                            .hint_text("Focus instruction (optional)"),
                    );
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if self.assistant.compaction.is_some() {
                            ui.spinner();
                            if hub_pill(ui, "Cancel", false, touch).clicked() {
                                self.assistant_cancel_compaction();
                            }
                        } else {
                            if hub_pill(ui, "Compact now", true, touch).clicked() {
                                let focus = {
                                    let value = self.assistant.hub_draft.compact_focus_input.trim();
                                    (!value.is_empty()).then(|| value.to_string())
                                };
                                self.assistant_trigger_manual_compact(focus);
                            }
                            if marker_count > 0 && hub_pill(ui, "Revert last compact", false, touch).clicked() {
                                self.assistant_revert_last_compact();
                            }
                        }
                    });
                });
        });
    }

    fn hub_appearance_tab(&mut self, ui: &mut egui::Ui, touch: bool) {
        let mut changed = false;

        hub_card(ui, |ui| {
            ui.label(RichText::new("Play Mode & Panel Layout").size(13.0).strong().color(theme::text()));
            ui.add_space(6.0);
            if ui
                .checkbox(
                    &mut self.assistant.appearance.keep_open_during_play,
                    "Keep Assistant panel open during Play sessions",
                )
                .changed()
            {
                changed = true;
            }
            ui.label(
                RichText::new("Preserves thread & panel visibility when entering/exiting Play without blocking gameplay touch or camera movement outside the sheet.")
                    .size(11.0)
                    .color(theme::text_dim()),
            );

            ui.add_space(8.0);
            ui.label(RichText::new("Layout Mode").size(12.0).color(theme::text()));
            ui.horizontal_wrapped(|ui| {
                for mode in PanelLayoutMode::ALL {
                    if hub_pill(
                        ui,
                        mode.label(),
                        self.assistant.appearance.layout_mode == mode,
                        touch,
                    )
                    .clicked()
                    {
                        self.assistant.appearance.layout_mode = mode;
                        changed = true;
                    }
                }
            });

            ui.add_space(6.0);
            ui.label(RichText::new("Panel Position").size(12.0).color(theme::text()));
            ui.horizontal_wrapped(|ui| {
                for pos in PanelPosition::ALL {
                    if hub_pill(
                        ui,
                        pos.label(),
                        self.assistant.appearance.panel_position == pos,
                        touch,
                    )
                    .clicked()
                    {
                        self.assistant.appearance.panel_position = pos;
                        changed = true;
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Panel Width:").size(12.0).color(theme::text()));
                if ui
                    .add(egui::Slider::new(
                        &mut self.assistant.appearance.panel_width_fraction,
                        0.22..=0.60,
                    ))
                    .changed()
                {
                    changed = true;
                }
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Panel Opacity:").size(12.0).color(theme::text()));
                if ui
                    .add(egui::Slider::new(
                        &mut self.assistant.appearance.panel_opacity,
                        0.55..=1.0,
                    ))
                    .changed()
                {
                    changed = true;
                }
            });
        });

        ui.add_space(10.0);

        hub_card(ui, |ui| {
            ui.label(RichText::new("Typography & Message Spacing").size(13.0).strong().color(theme::text()));
            ui.add_space(6.0);

            ui.label(RichText::new("Font Size").size(12.0).color(theme::text()));
            ui.horizontal_wrapped(|ui| {
                for fs in FontScaleLevel::ALL {
                    if hub_pill(
                        ui,
                        fs.short_label(),
                        self.assistant.appearance.font_scale == fs,
                        touch,
                    )
                    .clicked()
                    {
                        self.assistant.appearance.font_scale = fs;
                        changed = true;
                    }
                }
            });

            ui.add_space(6.0);
            ui.label(RichText::new("Message Density").size(12.0).color(theme::text()));
            ui.horizontal_wrapped(|ui| {
                for d in MessageDensity::ALL {
                    if hub_pill(
                        ui,
                        d.label(),
                        self.assistant.appearance.density == d,
                        touch,
                    )
                    .clicked()
                    {
                        self.assistant.appearance.density = d;
                        changed = true;
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Message Spacing:").size(12.0).color(theme::text()));
                if ui
                    .add(
                        egui::Slider::new(&mut self.assistant.appearance.message_spacing, 4.0..=20.0)
                            .suffix(" px"),
                    )
                    .changed()
                {
                    changed = true;
                }
            });

            ui.add_space(4.0);
            if ui
                .checkbox(
                    &mut self.assistant.appearance.auto_expand_thinking,
                    "Auto-expand reasoning blocks",
                )
                .changed()
            {
                changed = true;
            }
            if ui
                .checkbox(
                    &mut self.assistant.appearance.fold_consecutive_tools,
                    "Group consecutive tool steps",
                )
                .changed()
            {
                changed = true;
            }
            ui.add_space(6.0);
            if hub_pill(ui, "Reset Appearance Defaults", false, touch).clicked() {
                self.assistant.appearance = AssistantAppearanceConfig::default();
                changed = true;
            }
        });

        if changed {
            self.assistant.appearance = self.assistant.appearance.clone().normalized();
            self.assistant.appearance.save();
        }
    }
}
