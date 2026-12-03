//! Each gateway obtains short-lived credentials from the directory that advertised the server.
use anyhow::{Result, ensure};
use paxri_config::{Url, nodes::NodeList};
use paxri_core::connection::unix_time_ms;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Credentials {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub credential: String,
}

impl Credentials {
    fn valid(&self) -> bool {
        [&self.username, &self.credential]
            .iter()
            .all(|v| !v.is_empty() && v.len() <= 1024 && !v.chars().any(char::is_control))
    }
}

#[derive(Clone)]
pub(super) struct Login {
    pub credentials: Credentials,
    pub expires_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    ice_servers: Vec<IceServer>,
    #[serde(rename = "expires_at")]
    expires_at: i64,
}

#[derive(Deserialize)]
struct IceServer {
    urls: Urls,
    #[serde(flatten)]
    credentials: Credentials,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Urls {
    One(String),
    Many(Vec<String>),
}

fn parse(bytes: &[u8], requested: &[Url]) -> Result<BTreeMap<Url, Login>> {
    let response: Response = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("invalid directory credential response"))?;
    let expires_at = response.expires_at.saturating_mul(1000);
    ensure!(
        expires_at > unix_time_ms() + 15_000,
        "directory credentials expire too soon"
    );
    let mut logins = BTreeMap::new();
    for server in response.ice_servers {
        if !server.credentials.valid() {
            continue;
        }
        let urls = match &server.urls {
            Urls::One(url) => std::slice::from_ref(url),
            Urls::Many(urls) => urls.as_slice(),
        };
        for value in urls {
            if let Ok(url) = NodeList::Turn.parse(value)
                && requested.contains(&url)
            {
                logins.entry(url).or_insert_with(|| Login {
                    credentials: server.credentials.clone(),
                    expires_at,
                });
            }
        }
    }
    Ok(logins)
}

pub(super) async fn fetch(
    http: &reqwest::Client,
    endpoint: Url,
    requested: &[Url],
) -> Result<BTreeMap<Url, Login>> {
    let mut response = http
        .post(endpoint)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        response.status().is_success(),
        "TURN directory returned HTTP {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            bytes.len() + chunk.len() <= 16 * 1024,
            "oversized TURN credential response"
        );
        bytes.extend_from_slice(&chunk);
    }
    parse(&bytes, requested)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_expired_and_unadvertised_credentials() {
        let url = NodeList::Turn.parse("turn:one.test:3478").unwrap();
        let mut response = serde_json::json!({"expires_at":unix_time_ms()/1000+600,"iceServers":[
            {"urls":"stun:stun.test:3478"},
            {"urls":["turn:one.test:3478"],"username":"missing-password"},
            {"urls":["turn:two.test:3478"],"username":"other","credential":"other"},
            {"urls":"turn:one.test:3478","username":"selected","credential":"test"}
        ]});
        let logins = parse(
            &serde_json::to_vec(&response).unwrap(),
            std::slice::from_ref(&url),
        )
        .unwrap();
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[&url].credentials.username, "selected");
        response["expires_at"] = 1.into();
        assert!(parse(&serde_json::to_vec(&response).unwrap(), &[url]).is_err());
    }
}
