use std::path::Path;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::{BackendKind, CastError, Result};

const DEFAULT_QUIRKS_TOML: &str = include_str!("../../../config/quirks.toml");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QuirkMatch {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuirkRule {
    #[serde(rename = "match")]
    pub matcher: QuirkMatch,
    pub backend: BackendKind,
    #[serde(default)]
    pub http_content_type: Option<String>,
    #[serde(default)]
    pub send_content_features: Option<bool>,
    #[serde(default)]
    pub didl_class: Option<String>,
    #[serde(default)]
    pub max_h264_level: Option<String>,
    #[serde(default)]
    pub audio: Option<String>,
    #[serde(default)]
    pub url_suffix: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct QuirksFile {
    #[serde(default)]
    quirk: Vec<QuirkRule>,
}

#[derive(Debug, Clone)]
struct CompiledQuirk {
    rule: QuirkRule,
    manufacturer_re: Option<Regex>,
    model_re: Option<Regex>,
}

/// Device-specific quirk overrides loaded from bundled defaults and optional user overrides.
#[derive(Debug, Clone, Default)]
pub struct QuirksRegistry {
    rules: Vec<CompiledQuirk>,
}

impl QuirksRegistry {
    pub fn load_default_and(extra_path: Option<&Path>) -> Result<Self> {
        let mut rules = Vec::new();
        Self::push_toml(&mut rules, DEFAULT_QUIRKS_TOML)?;
        if let Some(path) = extra_path
            && path.exists()
        {
            let content = std::fs::read_to_string(path)?;
            Self::push_toml(&mut rules, &content)?;
        }
        Ok(Self { rules })
    }

    pub fn from_toml_str(toml_str: &str) -> Result<Self> {
        let mut rules = Vec::new();
        Self::push_toml(&mut rules, toml_str)?;
        Ok(Self { rules })
    }

    fn push_toml(out: &mut Vec<CompiledQuirk>, raw: &str) -> Result<()> {
        let parsed: QuirksFile = toml::from_str(raw)
            .map_err(|e| CastError::Config(format!("invalid quirks.toml: {e}")))?;
        for rule in parsed.quirk {
            let manufacturer_re = rule
                .matcher
                .manufacturer
                .as_deref()
                .map(|p| Regex::new(&format!("(?i){p}")))
                .transpose()
                .map_err(|e| CastError::Config(format!("invalid quirk manufacturer regex: {e}")))?;
            let model_re = rule
                .matcher
                .model
                .as_deref()
                .map(|p| Regex::new(&format!("(?i){p}")))
                .transpose()
                .map_err(|e| CastError::Config(format!("invalid quirk model regex: {e}")))?;
            out.push(CompiledQuirk {
                rule,
                manufacturer_re,
                model_re,
            });
        }
        Ok(())
    }

    /// Finds the highest-priority matching quirk (later entries override earlier ones).
    pub fn find(
        &self,
        backend: BackendKind,
        manufacturer: Option<&str>,
        model: Option<&str>,
    ) -> Option<&QuirkRule> {
        self.rules
            .iter()
            .rev()
            .find(|c| {
                if c.rule.backend != backend {
                    return false;
                }
                if let Some(re) = &c.manufacturer_re
                    && !manufacturer.is_some_and(|m| re.is_match(m))
                {
                    return false;
                }
                if let Some(re) = &c.model_re
                    && !model.is_some_and(|m| re.is_match(m))
                {
                    return false;
                }
                true
            })
            .map(|c| &c.rule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samsung_and_lg_quirks_match() {
        let reg = QuirksRegistry::load_default_and(None).unwrap();
        let samsung = reg
            .find(
                BackendKind::Dlna,
                Some("Samsung Electronics"),
                Some("UE55TU7000"),
            )
            .expect("samsung quirk");
        assert_eq!(samsung.http_content_type.as_deref(), Some("video/mpeg"));

        let lg = reg
            .find(
                BackendKind::Dlna,
                Some("LG Electronics"),
                Some("LG webOS TV C2"),
            )
            .expect("lg quirk");
        assert_eq!(lg.http_content_type.as_deref(), Some("video/mp2t"));
    }
}
