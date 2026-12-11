//! Network selections and the public portion of a node directory.
use crate::{Native, Url, relay_url_key};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SOURCE: &str = "https://paxri-node-directory.myzzzyearz-e00.workers.dev/v1/nodes";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeList {
    Sources,
    Relays,
    Turn,
}

impl NodeList {
    pub fn configured(self, native: &Native) -> Option<&[Url]> {
        match self {
            Self::Sources => native.directory_urls.as_deref(),
            Self::Relays => native.configured_relays(),
            Self::Turn => native.turn.urls.as_deref(),
        }
    }

    pub fn parse(self, text: &str) -> Result<Url, String> {
        let url: Url = text.parse().map_err(|_| "Enter a valid URL.".to_owned())?;
        if self == Self::Turn {
            return Ok(TurnEndpoint::parse(&url)?.url());
        }
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err("Enter an HTTP(S) URL without credentials or a fragment.".into());
        }
        Ok(url)
    }

    pub fn key(self, url: &Url) -> Url {
        if self == Self::Turn {
            return TurnEndpoint::parse(url).map_or_else(|_| url.clone(), |e| e.url());
        }
        relay_url_key(url)
    }

    fn limit(self) -> usize {
        if self == Self::Sources { 16 } else { 64 }
    }

    pub fn validate(self, urls: &[Url]) -> Result<(), String> {
        let limit = self.limit();
        if urls.len() > limit {
            return Err(format!("Select at most {limit} URLs."));
        }
        let mut seen = std::collections::BTreeSet::new();
        for url in urls {
            let parsed = self.parse(url.as_str())?;
            if !seen.insert(self.key(&parsed)) {
                return Err("Duplicate URL in selection.".into());
            }
        }
        Ok(())
    }

    pub fn extend(self, urls: &mut Vec<Url>, extra: &[Url]) {
        for url in extra {
            if urls.len() >= self.limit() {
                break;
            }
            let key = self.key(url);
            if !urls.iter().any(|u| self.key(u) == key) {
                urls.push(url.clone());
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnTransport {
    Udp,
    Tcp,
    Tls,
}

impl TurnTransport {
    pub fn label(self) -> &'static str {
        match self {
            Self::Udp => "UDP",
            Self::Tcp => "TCP",
            Self::Tls => "TLS",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnEndpoint {
    pub host: String,
    pub port: u16,
    pub transport: TurnTransport,
}

impl TurnEndpoint {
    pub fn parse(url: &Url) -> Result<Self, String> {
        let tls = match url.scheme() {
            "turn" => false,
            "turns" => true,
            _ => return Err("Use turn:host:port or turns:host:port.".into()),
        };
        let authority = url.path();
        if authority.is_empty()
            || authority.contains(['/', '@', '#', '%', '\\'])
            || url.fragment().is_some()
        {
            return Err("Invalid TURN host or port.".into());
        }
        // Use a scheme without a default port so explicit port 443 is preserved.
        let addr: Url = format!("paxri://{authority}")
            .parse()
            .map_err(|_| "Invalid TURN host or port.")?;
        let raw = addr
            .host_str()
            .ok_or("Missing TURN host.")?
            .trim_end_matches('.');
        let host = url::Host::parse(raw)
            .map_err(|_| "Invalid TURN host.")?
            .to_string()
            .to_ascii_lowercase();
        let port = addr.port().unwrap_or(if tls { 5349 } else { 3478 });
        if port == 0 || authority.ends_with(':') {
            return Err("Invalid TURN port.".into());
        }
        let transport = match (tls, url.query()) {
            (false, None | Some("transport=udp")) => TurnTransport::Udp,
            (false, Some("transport=tcp")) => TurnTransport::Tcp,
            (true, None | Some("transport=tcp")) => TurnTransport::Tls,
            _ => return Err("Unsupported TURN transport.".into()),
        };
        Ok(Self {
            host,
            port,
            transport,
        })
    }

    /// TCP carrier destination for CONNECT proxy matching and TLS.
    pub fn stream_url(&self) -> Option<Url> {
        let scheme = match self.transport {
            TurnTransport::Udp => return None,
            TurnTransport::Tcp => "http",
            TurnTransport::Tls => "https",
        };
        format!("{scheme}://{}:{}", self.host, self.port).parse().ok()
    }

    pub fn url(&self) -> Url {
        let (scheme, transport) = match self.transport {
            TurnTransport::Udp => ("turn", "udp"),
            TurnTransport::Tcp => ("turn", "tcp"),
            TurnTransport::Tls => ("turns", "tcp"),
        };
        format!("{scheme}:{}:{}?transport={transport}", self.host, self.port)
            .parse()
            .expect("validated TURN URL")
    }
}

/// Official relays shown when editing settings offline, in iroh RelayMap order.
pub fn default_relay_urls() -> Vec<Url> {
    [
        "https://aps1-1.relay.n0.iroh.link./",
        "https://euc1-1.relay.n0.iroh.link./",
        "https://use1-1.relay.n0.iroh.link./",
        "https://usw1-1.relay.n0.iroh.link./",
    ].map(|url| url.parse().expect("valid built-in relay URL")).into()
}

pub fn default_sources() -> Vec<Url> {
    vec![DEFAULT_SOURCE.parse().expect("built-in directory URL")]
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectoryStatus {
    pub sources: Vec<SourceStatus>,
    pub relays: Vec<Url>,
    pub turn: Vec<Url>,
    /// Public credential endpoint per currently advertised canonical TURN URL.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub turn_credentials: std::collections::BTreeMap<Url, Url>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStatus {
    pub url: Url,
    pub expires_at_ms: Option<i64>,
    pub fetching: bool,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NativeChange, file};

    #[test]
    fn pinned_relay_profiles_follow_the_selection_limits_and_url_rules() {
        let check = |urls: &[String]| crate::parse(&format!("version=1\n[network]\nrelay_urls={urls:?}"));
        let mut urls: Vec<_> = (0..64).map(|i| format!("https://r{i}.example")).collect();
        assert!(check(&urls).is_ok());
        urls.push("https://extra.example".to_owned());
        assert!(check(&urls).is_err());
        for url in ["https://relay.example/#section", "https://user@relay.example/"] {
            assert!(check(&[url.to_owned()]).is_err());
        }
    }

    #[test]
    fn turn_addresses_preserve_ports_and_validate_the_transport() {
        let parse = |s| NodeList::Turn.parse(s);
        assert_eq!(
            parse("turns:EXAMPLE.org").unwrap().as_str(),
            "turns:example.org:5349?transport=tcp"
        );
        assert_eq!(
            parse("turn:example.org:443?transport=tcp")
                .unwrap()
                .as_str(),
            "turn:example.org:443?transport=tcp"
        );
        for bad in [
            "stun:example.org",
            "turn:user:pass@example.org",
            "turn:example.org/path",
            "turns:example.org?transport=udp",
            "turn:example.org:0",
            "turn://example.org",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(
            NodeList::Turn
                .validate(&[
                    "turn:example.org".parse().unwrap(),
                    parse("turn:example.org").unwrap()
                ])
                .is_err()
        );
    }

    #[test]
    fn tag_groups_preserve_pins_empty_selections_and_reset_independently() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "version=1\n[network]\nupnp=false # keep\nrelay_url='https://old.test'\n",
        )?;
        let edit = |list, expected, urls| {
            file::set_native(
                &path,
                NativeChange::NodeUrls {
                    list,
                    expected,
                    urls,
                },
                false,
            )
        };
        let source: Url = "https://nodes.test/list".parse()?;
        edit(NodeList::Sources, None, Some(vec![source.clone()]))?;
        edit(NodeList::Turn, None, Some(vec![]))?;
        assert!(edit(NodeList::Sources, None, None).is_err());
        let after = edit(NodeList::Sources, Some(vec![source]), None)?;
        assert!(after.directory_urls.is_none());
        assert_eq!(after.turn.urls, Some(vec![]));
        let after = edit(NodeList::Turn, Some(vec![]), None)?;
        assert!(after.turn.urls.is_none());
        assert_eq!(
            after.configured_relays().unwrap()[0].host_str(),
            Some("old.test")
        );
        assert!(std::fs::read_to_string(path)?.contains("# keep"));
        Ok(())
    }
}
