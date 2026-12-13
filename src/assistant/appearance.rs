//! Assistant panel appearance customization and Play-session persistence preferences.
//!
//! Ported and adapted from OpenMinis (`AppearanceSettingsView.swift`, `AlwaysOnOverlay.swift`),
//! stored cleanly outside secrets in `~/.config/rustudio/assistant_preferences.json`
//! (or `localStorage` under `rustudio_assistant_prefs_v1` on `wasm32`).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelPosition {
    #[default]
    Right,
    Left,
    Bottom,
}

impl PanelPosition {
    pub const ALL: [Self; 3] = [Self::Left, Self::Right, Self::Bottom];

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Bottom => "Bottom",
        }
    }
}

/// 5-step font scale ported from OpenMinis `AppearanceSettingsView.swift` (`FontScaleLevel`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontScaleLevel {
    XSmall,
    Small,
    #[default]
    Medium,
    Large,
    XLarge,
}

impl FontScaleLevel {
    pub const ALL: [Self; 5] = [
        Self::XSmall,
        Self::Small,
        Self::Medium,
        Self::Large,
        Self::XLarge,
    ];

    pub fn short_label(self) -> &'static str {
        match self {
            Self::XSmall => "XS",
            Self::Small => "S",
            Self::Medium => "M",
            Self::Large => "L",
            Self::XLarge => "XL",
        }
    }

    pub fn multiplier(self) -> f32 {
        match self {
            Self::XSmall => 0.85,
            Self::Small => 0.92,
            Self::Medium => 1.00,
            Self::Large => 1.10,
            Self::XLarge => 1.22,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageDensity {
    Compact,
    #[default]
    Comfortable,
    Spacious,
}

impl MessageDensity {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Comfortable, Self::Spacious];

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Comfortable => "Comfortable",
            Self::Spacious => "Spacious",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelLayoutMode {
    Compact,
    #[default]
    Standard,
    Expanded,
}

impl PanelLayoutMode {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Standard, Self::Expanded];

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Standard => "Standard",
            Self::Expanded => "Expanded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssistantAppearanceConfig {
    pub panel_width_fraction: f32,
    pub panel_position: PanelPosition,
    pub panel_opacity: f32,
    pub font_scale: FontScaleLevel,
    pub density: MessageDensity,
    pub message_spacing: f32,
    pub layout_mode: PanelLayoutMode,
    pub auto_expand_thinking: bool,
    pub fold_consecutive_tools: bool,
    pub keep_open_during_play: bool,
}

impl Default for AssistantAppearanceConfig {
    fn default() -> Self {
        Self {
            panel_width_fraction: 0.38,
            panel_position: PanelPosition::Right,
            panel_opacity: 0.95,
            font_scale: FontScaleLevel::Medium,
            density: MessageDensity::Comfortable,
            message_spacing: 8.0,
            layout_mode: PanelLayoutMode::Standard,
            auto_expand_thinking: false,
            fold_consecutive_tools: true,
            keep_open_during_play: false,
        }
    }
}

impl AssistantAppearanceConfig {
    pub fn normalized(mut self) -> Self {
        if !self.panel_width_fraction.is_finite() {
            self.panel_width_fraction = 0.38;
        }
        self.panel_width_fraction = self.panel_width_fraction.clamp(0.26, 0.72);
        if !self.panel_opacity.is_finite() {
            self.panel_opacity = 0.95;
        }
        self.panel_opacity = self.panel_opacity.clamp(0.55, 1.0);
        if !self.message_spacing.is_finite() {
            self.message_spacing = 8.0;
        }
        self.message_spacing = self.message_spacing.clamp(2.0, 20.0);
        self
    }

    pub fn body_font_size(&self) -> f32 {
        (14.0 * self.font_scale.multiplier()).clamp(11.5, 19.0)
    }

    pub fn small_font_size(&self) -> f32 {
        (12.0 * self.font_scale.multiplier()).clamp(10.0, 16.0)
    }

    pub fn code_font_size(&self) -> f32 {
        (13.0 * self.font_scale.multiplier()).clamp(10.5, 17.5)
    }

    pub fn user_bubble_pad(&self) -> (i8, i8) {
        match self.density {
            MessageDensity::Compact => (10, 6),
            MessageDensity::Comfortable => (12, 8),
            MessageDensity::Spacious => (14, 11),
        }
    }

    pub fn effective_message_gap(&self) -> f32 {
        let base = match self.density {
            MessageDensity::Compact => self.message_spacing * 0.65,
            MessageDensity::Comfortable => self.message_spacing,
            MessageDensity::Spacious => self.message_spacing * 1.35,
        };
        base.clamp(2.0, 26.0)
    }

    pub fn portrait_height_fraction(&self) -> f32 {
        match self.layout_mode {
            PanelLayoutMode::Compact => 0.36,
            PanelLayoutMode::Standard => 0.46,
            PanelLayoutMode::Expanded => 0.76,
        }
    }

    pub fn glass_alpha_u8(&self) -> u8 {
        ((self.panel_opacity.clamp(0.55, 1.0)) * 255.0).round() as u8
    }

    pub fn load() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(p) = prefs_path() else {
                return Self::default();
            };
            let Ok(raw) = std::fs::read_to_string(p) else {
                return Self::default();
            };
            serde_json::from_str::<Self>(&raw)
                .map(Self::normalized)
                .unwrap_or_default()
        }
        #[cfg(target_arch = "wasm32")]
        {
            let Some(raw) = rustudio_account::store::load_str("rustudio_assistant_prefs_v1") else {
                return Self::default();
            };
            serde_json::from_str::<Self>(&raw)
                .map(Self::normalized)
                .unwrap_or_default()
        }
    }

    pub fn save(&self) {
        let clean = self.clone().normalized();
        let Ok(json_str) = serde_json::to_string_pretty(&clean) else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(p) = prefs_path() else {
                return;
            };
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&p, json_str);
        }
        #[cfg(target_arch = "wasm32")]
        {
            rustudio_account::store::save_str("rustudio_assistant_prefs_v1", &json_str);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn prefs_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("rustudio").join("assistant_preferences.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_clamps_out_of_range_values_and_preserves_defaults() {
        let def = AssistantAppearanceConfig::default();
        assert!(!def.keep_open_during_play);
        assert_eq!(def.panel_position, PanelPosition::Right);

        let dirty = AssistantAppearanceConfig {
            panel_width_fraction: 9.9,
            panel_opacity: 0.05,
            message_spacing: -4.0,
            layout_mode: PanelLayoutMode::Expanded,
            font_scale: FontScaleLevel::XLarge,
            density: MessageDensity::Compact,
            keep_open_during_play: true,
            ..Default::default()
        }
        .normalized();

        assert_eq!(dirty.panel_width_fraction, 0.72);
        assert_eq!(dirty.panel_opacity, 0.55);
        assert_eq!(dirty.message_spacing, 2.0);
        assert!(dirty.body_font_size() > def.body_font_size());
        assert!(dirty.portrait_height_fraction() > 0.7);
        assert!(dirty.keep_open_during_play);

        let json = serde_json::to_string(&dirty).unwrap();
        let back: AssistantAppearanceConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, dirty);
    }
}
