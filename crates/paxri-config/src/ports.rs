//! Compact rule endpoints. Only the rule owner expands them; data streams still use one port.
use crate::{forward_target, limits::MAX_FORWARDS_CEILING, listen_address};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeSet, fmt, net::SocketAddr, str::FromStr};

pub type ListenPorts = PortList<SocketAddr>;
pub type TargetPorts = PortList<String>;

/// Keep the user's order and range boundaries, including non-contiguous lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PortList<T> {
    text: String,
    #[serde(skip)]
    endpoints: Vec<T>,
}

impl<T> PortList<T> {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &T> {
        self.endpoints.iter()
    }

    pub fn port_count(&self) -> usize {
        self.endpoints.len()
    }

    pub fn is_group(&self) -> bool {
        self.port_count() > 1
    }

    fn ports(&self) -> &str {
        // Both parsers store a canonical host, including brackets for IPv6.
        self.text.rsplit_once(':').expect("host:ports").1
    }
}

impl<T> fmt::Display for PortList<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl<'de, T> Deserialize<'de> for PortList<T>
where
    Self: FromStr<Err = anyhow::Error>,
{
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

fn number(text: &str) -> Result<u16> {
    let text = text.trim();
    if text.bytes().all(|b| b.is_ascii_digit())
        && let Ok(port) = text.parse()
    {
        return Ok(port);
    }
    bail!("Invalid port {text:?}. Use numbers, ranges or a comma-separated list.")
}

/// Split the port expression only after the host, so DNS hyphens and bracketed IPv6 are literal.
fn split(input: &str) -> Result<(&str, String, Vec<u16>)> {
    let input = input.trim();
    let (host, ports) = input.rsplit_once(':').unwrap_or(("127.0.0.1", input));
    ensure!(
        !host.contains([',', '，']),
        "Use one host followed by a list of ports"
    );
    let mut values = Vec::new();
    let mut parts = Vec::new();
    for part in ports.split([',', '，']) {
        let (start, end) = match part.split_once('-') {
            Some((a, b)) => (number(a)?, number(b)?),
            None => {
                let port = number(part)?;
                (port, port)
            }
        };
        ensure!(
            start <= end,
            "Port range {start}-{end} must be in ascending order"
        );
        let range = start..=end;
        ensure!(
            values.len() + range.len() <= MAX_FORWARDS_CEILING,
            "A forwarding rule can contain at most {MAX_FORWARDS_CEILING} ports"
        );
        values.extend(range);
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
    }
    Ok((host, parts.join(","), values))
}

impl FromStr for ListenPorts {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let (host, ports, values) = split(input)?;
        ensure!(
            values.len() == 1 || !values.contains(&0),
            "Listen port 0 must be used on its own"
        );
        let mut address =
            listen_address(&format!("{host}:{}", values[0])).map_err(anyhow::Error::msg)?;
        let mut seen = BTreeSet::new();
        let mut endpoints = Vec::with_capacity(values.len());
        for port in values {
            ensure!(seen.insert(port), "Duplicate listen port {port}");
            address.set_port(port);
            endpoints.push(address);
        }
        let canonical = address.to_string();
        let (ip, _) = canonical.rsplit_once(':').unwrap();
        Ok(Self {
            text: format!("{ip}:{ports}"),
            endpoints,
        })
    }
}

impl FromStr for TargetPorts {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let (host, ports, values) = split(input)?;
        ensure!(
            !values.contains(&0),
            "Target ports must be between 1 and 65535"
        );
        let canonical =
            forward_target(&format!("{host}:{}", values[0])).map_err(anyhow::Error::msg)?;
        let (host, _) = canonical.rsplit_once(':').unwrap();
        // Do not amplify a large, peer-supplied hostname for every port in a range.
        ensure!(
            values.len() == 1 || host.len() <= 255,
            "Target host is too long"
        );
        let endpoints = values.iter().map(|port| format!("{host}:{port}")).collect();
        Ok(Self {
            text: format!("{host}:{ports}"),
            endpoints,
        })
    }
}

/// Resolve a new rule before sending it to a gateway. Only copy the port expression:
/// an explicit host on one device must never change the bind address on another.
pub fn resolve_forward_ports(
    listen: Option<ListenPorts>,
    target: Option<TargetPorts>,
) -> Result<(ListenPorts, TargetPorts), String> {
    match (listen, target) {
        (Some(listen), Some(target)) => {
            listen.check_target(&target)?;
            Ok((listen, target))
        }
        (Some(listen), None) => {
            if listen.ports() == "0" {
                return Err("Specify a target when using listen port 0".into());
            }
            let target = listen.ports().parse().map_err(|e| format!("Target: {e}"))?;
            Ok((listen, target))
        }
        (None, Some(target)) => {
            let listen = target
                .ports()
                .parse()
                .map_err(|e| format!("{e}. Specify distinct listen ports for repeated targets."))?;
            Ok((listen, target))
        }
        (None, None) => Err("Enter listen or target ports".into()),
    }
}

impl ListenPorts {
    pub fn check_target(&self, target: &TargetPorts) -> Result<(), String> {
        let (listen, target) = (self.port_count(), target.port_count());
        if listen != target {
            return Err(format!(
                "Listen and target must have the same number of ports ({listen} vs {target})"
            ));
        }
        Ok(())
    }
}
