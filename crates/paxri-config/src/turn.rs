use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredTurn")]
pub struct TurnSettings {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub urls: Option<Vec<crate::Url>>,
}

impl Default for TurnSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            urls: None,
        }
    }
}

// Old profiles remain readable. The previous issuer and file references are never opened.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTurn {
    #[serde(default = "enabled")]
    enabled: bool,
    #[serde(default)]
    urls: Option<Vec<crate::Url>>,
    #[serde(default, rename = "key_id")]
    _key: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "token_file")]
    _token: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "credentials_file")]
    _logins: Option<serde::de::IgnoredAny>,
}
fn enabled() -> bool {
    true
}
impl From<StoredTurn> for TurnSettings {
    fn from(value: StoredTurn) -> Self {
        Self {
            enabled: value.enabled,
            urls: value.urls,
        }
    }
}

impl TurnSettings {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if let Some(urls) = &self.urls {
            crate::nodes::NodeList::Turn.validate(urls)?;
        }
        Ok(())
    }
}
