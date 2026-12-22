//! TOML configuration.
//!
//! Every field has a default, so an empty file is a valid config. Unknown keys are
//! rejected so typos in safety settings fail loudly instead of being ignored.

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub safety: SafetyConfig,
    pub capture: CaptureConfig,
    pub hud: HudConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyConfig {
    /// Physical pointer movement beyond this many logical pixels triggers takeover.
    pub takeover_deadband_px: u32,
    /// Two physical Escape presses within this window stop the session.
    pub double_escape_window_ms: u64,
    /// A pending confirm is cancelled (never approved) after this long.
    pub confirm_timeout_secs: u64,
    /// Identical (action, screen) repeats before the loop guard intervenes.
    pub repeat_action_limit: u32,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            takeover_deadband_px: 6,
            double_escape_window_ms: 500,
            confirm_timeout_secs: 120,
            repeat_action_limit: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    /// Frames are downscaled so their longest edge is at most this many pixels.
    pub max_edge_px: u32,
    /// JPEG quality, 1..=100.
    pub jpeg_quality: u8,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            max_edge_px: 1568,
            jpeg_quality: 80,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HudConfig {
    /// Show the overlay. With the HUD disabled, every `ConfirmRequired` action fails
    /// closed: there is no other way to approve it.
    pub enabled: bool,
    /// Draw model-requested bounding boxes and labels.
    pub show_annotations: bool,
}

impl Default for HudConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            show_annotations: true,
        }
    }
}

/// Errors loading or validating a [`Config`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("invalid TOML: {0}")]
    Parse(String),
    #[error("could not serialize config: {0}")]
    Serialize(String),
    #[error("{field} = {value} is out of range ({range})")]
    OutOfRange {
        field: &'static str,
        value: u64,
        range: &'static str,
    },
}

impl Config {
    /// Parse and validate a TOML document.
    ///
    /// # Errors
    /// Returns [`ConfigError::Parse`] for malformed TOML or unknown keys, and
    /// [`ConfigError::OutOfRange`] for values outside their allowed range.
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(s).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Render as TOML.
    ///
    /// # Errors
    /// Returns [`ConfigError::Serialize`] if serialization fails.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError::Serialize(e.to_string()))
    }

    /// Check every field is within its allowed range.
    ///
    /// # Errors
    /// Returns the first [`ConfigError::OutOfRange`] found.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let s = &self.safety;
        let c = &self.capture;
        check(
            "safety.takeover_deadband_px",
            s.takeover_deadband_px.into(),
            1,
            200,
            "1..=200",
        )?;
        check(
            "safety.double_escape_window_ms",
            s.double_escape_window_ms,
            100,
            2_000,
            "100..=2000",
        )?;
        check(
            "safety.confirm_timeout_secs",
            s.confirm_timeout_secs,
            5,
            3_600,
            "5..=3600",
        )?;
        check(
            "safety.repeat_action_limit",
            s.repeat_action_limit.into(),
            2,
            20,
            "2..=20",
        )?;
        check(
            "capture.max_edge_px",
            c.max_edge_px.into(),
            256,
            8_192,
            "256..=8192",
        )?;
        check(
            "capture.jpeg_quality",
            c.jpeg_quality.into(),
            1,
            100,
            "1..=100",
        )?;
        Ok(())
    }
}

fn check(
    field: &'static str,
    value: u64,
    min: u64,
    max: u64,
    range: &'static str,
) -> Result<(), ConfigError> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(ConfigError::OutOfRange {
            field,
            value,
            range,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_document_yields_defaults() {
        let cfg = Config::from_toml_str("").unwrap();
        assert_eq!(cfg, Config::default());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn partial_document_overrides_only_given_fields() {
        let cfg = Config::from_toml_str(
            "[safety]\ntakeover_deadband_px = 12\n\n[hud]\nenabled = false\n",
        )
        .unwrap();
        assert_eq!(cfg.safety.takeover_deadband_px, 12);
        assert_eq!(cfg.safety.double_escape_window_ms, 500);
        assert!(!cfg.hud.enabled);
        assert!(cfg.hud.show_annotations);
        assert_eq!(cfg.capture, CaptureConfig::default());
    }

    #[test]
    fn round_trips_through_toml() {
        let mut cfg = Config::default();
        cfg.capture.jpeg_quality = 55;
        cfg.safety.confirm_timeout_secs = 30;
        let text = cfg.to_toml_string().unwrap();
        assert_eq!(Config::from_toml_str(&text).unwrap(), cfg);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(matches!(
            Config::from_toml_str("[safety]\ndeadband = 5\n"),
            Err(ConfigError::Parse(_))
        ));
        assert!(matches!(
            Config::from_toml_str("[safetyy]\n"),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn out_of_range_values_are_rejected() {
        let cases = [
            (
                "[safety]\ntakeover_deadband_px = 0",
                "safety.takeover_deadband_px",
            ),
            (
                "[safety]\ndouble_escape_window_ms = 5000",
                "safety.double_escape_window_ms",
            ),
            (
                "[safety]\nconfirm_timeout_secs = 0",
                "safety.confirm_timeout_secs",
            ),
            (
                "[safety]\nrepeat_action_limit = 1",
                "safety.repeat_action_limit",
            ),
            ("[capture]\nmax_edge_px = 100", "capture.max_edge_px"),
            ("[capture]\njpeg_quality = 0", "capture.jpeg_quality"),
        ];
        for (doc, expected) in cases {
            match Config::from_toml_str(doc) {
                Err(ConfigError::OutOfRange { field, .. }) => assert_eq!(field, expected),
                other => panic!("{doc}: expected OutOfRange, got {other:?}"),
            }
        }
    }

    #[test]
    fn wrong_types_are_rejected() {
        assert!(matches!(
            Config::from_toml_str("[capture]\njpeg_quality = 300"),
            Err(ConfigError::Parse(_))
        ));
        assert!(matches!(
            Config::from_toml_str("[hud]\nenabled = \"yes\""),
            Err(ConfigError::Parse(_))
        ));
    }
}
