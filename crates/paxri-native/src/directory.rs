//! One expiring public node list per configured source, shared by the relay monitor and both clients.
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use paxri_config::{
    Url,
    nodes::{DirectoryStatus, NodeList, SourceStatus, default_sources},
};
use paxri_core::connection::unix_time_ms;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::watch;

const DEFAULT_TTL: u64 = 3600;
const RETRY_MS: i64 = 60_000;
const MAX_BYTES: usize = 128 * 1024;

#[derive(Deserialize)]
struct Document {
    version: u32,
    #[serde(default)]
    ttl_seconds: Option<u64>,
    #[serde(default)]
    expires_at: Option<i64>,
    #[serde(default)]
    relays: Vec<Node>,
    #[serde(default)]
    turn: Vec<Node>,
    #[serde(default)]
    turn_credentials_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Node {
    Url(Url),
    Expiring { url: Url, expires_at: i64 },
}

fn valid_nodes(
    list: NodeList, nodes: Vec<Node>, now: i64, deadlines: &mut BTreeMap<Url, i64>,
) -> Result<Vec<Url>> {
    let mut urls = Vec::new();
    for node in nodes {
        let (url, deadline) = match node {
            Node::Url(url) => (url, None),
            Node::Expiring { url, expires_at } => {
                let time = expires_at.saturating_mul(1000);
                if time <= now {
                    continue;
                }
                (url, Some(time))
            }
        };
        let url = list.parse(url.as_str()).map_err(anyhow::Error::msg)?;
        if let Some(deadline) = deadline {
            deadlines.insert(url.clone(), deadline);
        }
        urls.push(url);
    }
    list.validate(&urls).map_err(anyhow::Error::msg)?;
    Ok(urls)
}

#[derive(Clone, Serialize, Deserialize)]
struct Cached {
    expires_at_ms: i64,
    relays: Vec<Url>,
    turn: Vec<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_credentials_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    deadlines: BTreeMap<Url, i64>,
}

impl Cached {
    fn next_deadline(&self, after: i64) -> Option<i64> {
        if self.expires_at_ms <= after {
            return None;
        }
        self.deadlines.values().copied().filter(|time| *time > after)
            .chain([self.expires_at_ms]).min()
    }

    fn collect_live(&self, now: i64, list: NodeList, urls: &[Url], out: &mut Vec<Url>) {
        if self.expires_at_ms > now {
            for url in urls {
                if self.deadlines.get(url).is_none_or(|expiry| *expiry > now) {
                    list.extend(out, std::slice::from_ref(url));
                }
            }
        }
    }
}

impl Document {
    fn validate(self, source: &Url, now: i64) -> Result<Cached> {
        ensure!(self.version == 1, "unsupported directory version");
        let ttl =
            |s: u64| now.saturating_add(i64::try_from(s).unwrap_or(i64::MAX).saturating_mul(1000));
        let expires_at_ms = match (
            self.ttl_seconds.map(ttl),
            self.expires_at.map(|s| s.saturating_mul(1000)),
        ) {
            (Some(a), Some(b)) => a.min(b),
            (Some(t), None) | (None, Some(t)) => t,
            (None, None) => ttl(DEFAULT_TTL),
        };
        ensure!(expires_at_ms > now, "directory has expired");
        let mut deadlines = BTreeMap::new();
        let relays = valid_nodes(NodeList::Relays, self.relays, now, &mut deadlines)?;
        let turn = valid_nodes(NodeList::Turn, self.turn, now, &mut deadlines)?;
        Ok(Cached {
            expires_at_ms,
            relays,
            turn,
            deadlines,
            turn_credentials_url: self.turn_credentials_url.as_deref()
                .and_then(|reference| credential_endpoint(source, reference))
                .map(|endpoint| endpoint.to_string()),
        })
    }
}

#[derive(Default)]
struct Entry {
    cache: Option<Cached>,
    fetch_at_ms: i64,
    error: Option<String>,
    fetching: bool,
}

pub struct Directory {
    pub(crate) journal: crate::journal::Journal,
    requests: watch::Sender<(Vec<Url>, u64)>,
    state: watch::Receiver<DirectoryStatus>,
    enabled: bool,
}

impl Directory {
    pub fn start(profile: &Path, configured: Option<&[Url]>, enabled: bool) -> Self {
        Self::with_journal(profile, configured, enabled, Default::default())
    }

    pub(crate) fn with_journal(profile: &Path, configured: Option<&[Url]>, enabled: bool, journal: crate::journal::Journal) -> Self {
        let urls = if enabled {
            configured
                .map(<[_]>::to_vec)
                .unwrap_or_else(default_sources)
        } else {
            vec![]
        };
        let (requests, input) = watch::channel((urls, 0));
        let (publish, state) = watch::channel(DirectoryStatus::default());
        tokio::spawn(run(
            profile.with_extension("nodes-cache.json"),
            input,
            publish,
            journal.clone(),
        ));
        Self {
            journal,
            requests,
            state,
            enabled,
        }
    }

    pub fn configure(&self, urls: Option<&[Url]>) {
        if !self.enabled {
            return;
        }
        let urls = urls.map(<[_]>::to_vec).unwrap_or_else(default_sources);
        self.requests.send_if_modified(|(selected, _)| {
            if *selected == urls {
                return false;
            }
            *selected = urls;
            true
        });
    }

    pub fn refresh(&self) {
        self.requests
            .send_modify(|(_, epoch)| *epoch = epoch.wrapping_add(1));
    }
    pub fn subscribe(&self) -> watch::Receiver<DirectoryStatus> {
        self.state.clone()
    }
}

pub(crate) fn http() -> Result<reqwest::Client> {
    let tls =
        iroh_relay::tls::CaTlsConfig::system().client_config(iroh_relay::tls::default_provider())?;
    let builder = reqwest::Client::builder();
    #[cfg(target_os = "android")]
    let builder = builder.proxy(reqwest::Proxy::custom(iroh_relay::client::android_http_proxy));
    Ok(builder.tls_backend_preconfigured(tls)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?)
}

async fn fetch(http: &reqwest::Client, url: &Url) -> Result<Cached> {
    let mut r = http
        .get(url.clone())
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(r.status().is_success(), "HTTP {}", r.status());
    let mut data = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(reqwest::Error::without_url)? {
        ensure!(
            data.len() + chunk.len() <= MAX_BYTES,
            "directory exceeds 128 KiB"
        );
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<Document>(&data)
        .context("invalid directory JSON")?
        .validate(url, unix_time_ms())
}

fn read_cache(path: &Path) -> BTreeMap<Url, Cached> {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return Default::default();
    };
    serde_json::from_reader(file.take((MAX_BYTES * 17) as u64)).unwrap_or_default()
}

fn save_cache(path: &Path, entries: &BTreeMap<Url, Entry>) -> Result<()> {
    let items: BTreeMap<_, _> = entries
        .iter()
        .filter_map(|(url, e)| Some((url, e.cache.as_ref()?)))
        .collect();
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("cache directory")?)?;
    serde_json::to_writer(&mut tmp, &items)?;
    tmp.flush()?;
    tmp.persist(path)?;
    Ok(())
}

fn credential_endpoint(source: &Url, reference: &str) -> Option<Url> {
    if reference.trim().is_empty() {
        return None;
    }
    let url = source.join(reference).ok()?;
    let host = url.host_str()?;
    let loopback = host == "localhost"
        || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let secure = url.scheme() == "https" || (loopback && url.scheme() == "http");
    (secure && url.origin() == source.origin() && url.username().is_empty()
        && url.password().is_none() && url.fragment().is_none()).then_some(url)
}

fn publish(urls: &[Url], entries: &BTreeMap<Url, Entry>, out: &watch::Sender<DirectoryStatus>) {
    let now = unix_time_ms();
    let mut status = DirectoryStatus::default();
    for url in urls {
        let entry = &entries[url];
        if let Some(c) = &entry.cache {
            c.collect_live(now, NodeList::Relays, &c.relays, &mut status.relays);
            let mut turn = Vec::new();
            c.collect_live(now, NodeList::Turn, &c.turn, &mut turn);
            NodeList::Turn.extend(&mut status.turn, &turn);
            if let Some(endpoint) = c.turn_credentials_url.as_deref().and_then(|reference| credential_endpoint(url, reference)) {
                for server in turn.iter().filter(|s| status.turn.contains(s)) {
                    status.turn_credentials.entry(server.clone()).or_insert_with(|| endpoint.clone());
                }
            }
        }
        status.sources.push(SourceStatus {
            url: url.clone(),
            fetching: entry.fetching,
            expires_at_ms: entry.cache.as_ref().map(|c| c.next_deadline(now).unwrap_or(c.expires_at_ms)),
            error: entry.error.clone(),
        });
    }
    out.send_if_modified(|old| {
        if *old == status {
            return false;
        }
        *old = status;
        true
    });
}

async fn run(
    path: PathBuf,
    mut input: watch::Receiver<(Vec<Url>, u64)>,
    out: watch::Sender<DirectoryStatus>,
    journal: crate::journal::Journal,
) {
    let mut cached = read_cache(&path);
    let mut entries = BTreeMap::<Url, Entry>::new();
    let http = http().map_err(|e| e.to_string());
    let mut pending = FuturesUnordered::new();
    let mut previous_urls = Vec::new();
    let mut epoch = 0;
    loop {
        let (urls, requested) = input.borrow_and_update().clone();
        if previous_urls != urls || requested != epoch {
            pending.clear();
            for entry in entries.values_mut().filter(|e| e.fetching) {
                entry.fetching = false;
                entry.fetch_at_ms = 0;
            }
            previous_urls.clone_from(&urls);
        }
        entries.retain(|url, _| urls.contains(url));
        let now = unix_time_ms();
        for url in &urls {
            let entry = entries.entry(url.clone()).or_insert_with(|| {
                let cache = cached.remove(url);
                let fetch_at_ms = cache.as_ref().and_then(|c| c.next_deadline(0)).unwrap_or(0);
                Entry { cache, fetch_at_ms, ..Default::default() }
            });
            if entry.fetching || (requested == epoch && entry.fetch_at_ms > now) {
                continue;
            }
            entry.fetching = true;
            let http = &http;
            let url = url.clone();
            pending.push(async move {
                let result = match http {
                    Ok(client) => fetch(client, &url).await,
                    Err(error) => Err(anyhow::anyhow!("{error}")),
                };
                (url, result)
            });
        }
        epoch = requested;
        publish(&urls, &entries, &out);
        let next = entries
            .values()
            .flat_map(|entry| {
                let expiry = entry.cache.as_ref().and_then(|c| c.next_deadline(now));
                expiry.into_iter().chain((!entry.fetching).then_some(entry.fetch_at_ms))
            })
            .min()
            .unwrap_or(i64::MAX);
        // Recheck wall-clock deadlines on resume and after clock corrections.
        let wait = Duration::from_millis(next.saturating_sub(now).clamp(0, 60_000) as u64);
        tokio::select! {
            biased;
            signal = input.changed() => if signal.is_err() { return; },
            Some((url, result)) = pending.next(), if !pending.is_empty() => {
                let entry = entries.get_mut(&url).expect("active directory");
                entry.fetching = false;
                let now = unix_time_ms();
                use paxri_core::network_log::{EventKind, Level};
                let source = url.host_str().unwrap_or("directory");
                match result {
                    Ok(list) => {
                        crate::journal::append(&journal, None, EventKind::Directory, Level::Info,
                            format!("Refreshed node directory {source}"));
                        entry.fetch_at_ms = list.next_deadline(0).unwrap_or(now);
                        entry.cache = Some(list);
                        entry.error = None;
                    }
                    Err(e) => {
                        crate::journal::append(&journal, None, EventKind::Directory, Level::Warn,
                            format!("Node directory {source} refresh failed: {e}"));
                        entry.error = Some(e.to_string());
                        entry.fetch_at_ms = entry.cache.as_ref().and_then(|c| c.next_deadline(now))
                            .unwrap_or(i64::MAX).min(now.saturating_add(RETRY_MS));
                    }
                }
                if let Err(e) = save_cache(&path, &entries) { log::debug!("saving node directory cache: {e}"); }
            }
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    #[test]
    fn expiry_is_the_earliest_live_deadline() {
        let d: Document = serde_json::from_str(r#"{"version":1,"ttl_seconds":300,"expires_at":400,
            "relays":[{"url":"https://old.test","expires_at":1},{"url":"https://new.test","expires_at":200},"https://long.test"]}"#).unwrap();
        let source = "https://directory.test/nodes".parse().unwrap();
        let c = d.validate(&source, 100_000).unwrap();
        assert_eq!(c.next_deadline(100_000), Some(200_000));
        assert_eq!(c.next_deadline(200_000), Some(400_000));
        assert_eq!(c.relays.len(), 2);
        let mut live = vec![];
        c.collect_live(200_000, NodeList::Relays, &c.relays, &mut live);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].host_str(), Some("long.test"));
        let expired: Document = serde_json::from_str(r#"{"version":1,"expires_at":2}"#).unwrap();
        assert!(expired.validate(&source, 2_000).is_err());
    }

    #[test]
    fn issuer_is_limited_to_the_publishing_directory() {
        let source: Url = "https://directory.test/v1/nodes".parse().unwrap();
        assert_eq!(credential_endpoint(&source, "credentials").unwrap().path(), "/v1/credentials");
        for reference in ["", "//other.test/issue", "http://directory.test/issue",
            "https://name:password@directory.test/issue", "/issue#fragment"] {
            let doc: Document = serde_json::from_value(serde_json::json!({
                "version": 1, "turn_credentials_url": reference,
            })).unwrap();
            assert!(doc.validate(&source, 10).unwrap().turn_credentials_url.is_none());
        }
        let insecure = "http://directory.test/nodes".parse().unwrap();
        assert!(credential_endpoint(&insecure, "/issue").is_none());
    }

    #[tokio::test]
    async fn expiry_manual_refresh_cache_and_source_removal() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url: Url = format!("http://{}/nodes", listener.local_addr()?).parse()?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 1024];
                if socket.read(&mut buf).await.unwrap_or(0) == 0 {
                    continue;
                }
                let n = count.fetch_add(1, Ordering::Relaxed) + 1;
                let ttl = if n == 1 { 1 } else { 3600 };
                let data = format!(
                    r#"{{"version":1,"ttl_seconds":{ttl},"relays":["https://relay{n}.test"],"turn":["turn:turn.test:3478"],"turn_credentials_url":"/issue","credential":"never-cache-this"}}"#
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                    data.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let dir = tempfile::tempdir()?;
        let profile = dir.path().join("config.toml");
        // This source accepts a TCP connection but never returns HTTP headers.
        let slow = TcpListener::bind("127.0.0.1:0").await?;
        let sources = [url, format!("http://{}/nodes", slow.local_addr()?).parse()?];
        let start = || Directory::start(&profile, Some(&sources), true);
        let directory = start();
        let mut state = directory.subscribe();
        let relay = |s: &DirectoryStatus, host: &str| {
            s.relays.first().and_then(Url::host_str) == Some(host)
        };
        timeout(
            Duration::from_secs(6),
            state.wait_for(|s| relay(s, "relay1.test")),
        )
        .await??;
        timeout(
            Duration::from_secs(6),
            state.wait_for(|s| relay(s, "relay2.test")),
        )
        .await??;
        directory.refresh();
        timeout(
            Duration::from_secs(6),
            state.wait_for(|s| relay(s, "relay3.test")),
        )
        .await??;
        drop(directory);
        drop(state);
        let directory = start();
        let mut state = directory.subscribe();
        timeout(
            Duration::from_secs(3),
            state.wait_for(|s| relay(s, "relay3.test")),
        )
        .await??;
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        let turn = NodeList::Turn.parse("turn:turn.test:3478").unwrap();
        assert_eq!(state.borrow().turn_credentials.get(&turn), Some(&sources[0].join("/issue")?));
        assert!(!std::fs::read_to_string(profile.with_extension("nodes-cache.json"))?.contains("never-cache-this"));
        directory.configure(Some(&[]));
        timeout(
            Duration::from_secs(3),
            state.wait_for(|s| s.sources.is_empty() && s.relays.is_empty() && s.turn_credentials.is_empty()),
        )
        .await??;
        server.abort();
        Ok(())
    }
}
