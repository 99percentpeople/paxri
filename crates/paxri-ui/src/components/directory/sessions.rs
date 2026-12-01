use super::{DeviceOption, SessionLocation, SessionScope, contains_terms, count_summary};
use crate::components::{Icon, ListState};
use gpui::SharedString;
use paxri_control::terminal::managed::Key;
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
};

/// One outstanding list per peer. New requests get distinct IDs even if the peer's state was reset.
#[derive(Default)]
pub struct SessionListRequest<T> {
    pending: Option<(u64, T)>,
}

impl<T> SessionListRequest<T> {
    pub fn begin(&mut self, context: T) -> Option<u64> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if self.pending.is_some() {
            return None;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.pending = Some((id, context));
        Some(id)
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn context_mut(&mut self) -> Option<&mut T> {
        self.pending.as_mut().map(|(_, context)| context)
    }

    pub fn finish(&mut self, id: u64) -> Option<T> {
        self.pending
            .take_if(|(current, _)| *current == id)
            .map(|(_, context)| context)
    }
}

pub type SessionEntries<V> = BTreeMap<Key, (SharedString, SessionLocation, Option<V>)>;

pub struct DeviceSessions<V> {
    pub can_launch: bool,
    pub loading: bool,
    pub failed: bool,
    pub entries: SessionEntries<V>,
}

pub struct SessionRow<'a, V> {
    pub peer: &'a str,
    pub name: &'a str,
    pub key: Key,
    pub title: SharedString,
    pub state: SessionLocation,
    pub local: Option<V>,
}

pub struct SessionDirectory<'a, V> {
    pub rows: Vec<SessionRow<'a, V>>,
    pub targets: Vec<DeviceOption>,
    total: usize,
    filtered: bool,
    loading: bool,
    failed: Vec<&'a str>,
}

impl SessionScope {
    pub fn collect<'a, V>(
        &self,
        devices: &'a [DeviceOption],
        query: &str,
        sessions: impl Fn(&DeviceOption) -> DeviceSessions<V>,
    ) -> SessionDirectory<'a, V> {
        let mut list = SessionDirectory {
            rows: Vec::new(),
            targets: Vec::new(),
            total: 0,
            filtered: self.device.is_some() || self.state.is_some() || !query.is_empty(),
            loading: false,
            failed: Vec::new(),
        };
        for device in devices {
            let (peer, name, _) = device;
            let data = sessions(device);
            list.total += data.entries.len();
            if self
                .device
                .as_ref()
                .is_some_and(|selected| selected != peer)
            {
                continue;
            }
            list.loading |= data.loading;
            if data.failed {
                list.failed.push(name);
            }
            if data.can_launch {
                list.targets.push(device.clone());
            }
            for (key, (title, state, local)) in data.entries {
                if self.state.is_some_and(|selected| selected != state) {
                    continue;
                }
                let number = key.number;
                if !query.is_empty()
                    && !contains_terms(
                        query,
                        format!(
                            "{name} {peer} {title} Session {number} #{number} {}",
                            state.label()
                        ),
                    )
                {
                    continue;
                }
                list.rows.push(SessionRow {
                    peer,
                    name,
                    key,
                    title,
                    state,
                    local,
                });
            }
        }
        list
    }
}

impl<V> SessionDirectory<'_, V> {
    pub fn subtitle(&self, gateway_transitioning: bool) -> String {
        if (self.loading || gateway_transitioning) && self.total == 0 {
            "Loading…".into()
        } else {
            count_summary(
                self.rows.len(),
                self.total,
                self.filtered,
                "session",
                "sessions",
            )
        }
    }

    fn refresh_error(&self) -> Option<String> {
        (!self.failed.is_empty())
            .then(|| format!("Couldn’t refresh sessions on {}.", self.failed.join(", ")))
    }

    pub fn warning(&self) -> Option<String> {
        if self.rows.is_empty() {
            None
        } else {
            self.refresh_error()
        }
    }

    pub fn notice(&self) -> Option<ListState> {
        if !self.rows.is_empty() {
            return None;
        }
        Some(if let Some(error) = self.refresh_error() {
            ListState::empty(Icon::Terminal, error)
        } else if self.loading {
            ListState::loading("Loading sessions…")
        } else if self.total == 0 {
            ListState::empty(Icon::Terminal, "No sessions yet")
        } else {
            ListState::filtered("No matching sessions")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paxri_config::DevicePlatform;

    #[test]
    fn old_list_reply_cannot_claim_new_request_or_its_context() {
        let mut listing = SessionListRequest::default();
        let old = listing.begin(vec![1]).unwrap();
        listing = SessionListRequest::default(); // gateway restarted or peer replaced
        let current = listing.begin(vec![2]).unwrap();
        assert!(listing.begin(vec![]).is_none());
        listing.context_mut().unwrap().push(3);
        assert_eq!(listing.finish(old), None);
        assert_eq!(listing.finish(current), Some(vec![2, 3]));
        assert_eq!(listing.finish(current), None);
    }

    #[test]
    fn waiting_and_partial_failures_use_the_visible_rows() {
        let devices = ["one", "two"].map(|name| (name.into(), name.into(), DevicePlatform::Linux));
        let get = |ready| {
            SessionScope::default().collect(&devices, "", |(peer, _, _)| {
                let entries = if ready && peer == "one" {
                    [(
                        Key {
                            number: 1,
                            nonce: 1,
                        },
                        ("shell".into(), SessionLocation::Gateway, None::<()>),
                    )]
                    .into()
                } else {
                    SessionEntries::new()
                };
                DeviceSessions {
                    can_launch: true,
                    loading: !ready,
                    failed: ready && peer == "two",
                    entries,
                }
            })
        };
        let waiting = get(false);
        assert_eq!(waiting.subtitle(false), "Loading…");
        assert!(waiting.rows.is_empty() && waiting.notice().is_some());
        let partial = get(true);
        assert_eq!(partial.subtitle(false), "1 session");
        assert_eq!(
            partial.warning().as_deref(),
            Some("Couldn’t refresh sessions on two.")
        );
        assert!(partial.notice().is_none());
    }

    #[test]
    fn header_rows_and_launcher_share_device_scope() {
        let devices = ["one", "two"].map(|name| (name.into(), name.into(), DevicePlatform::Linux));
        let scope = SessionScope {
            device: Some("two".into()),
            state: Some(SessionLocation::Open),
        };
        let list = scope.collect(&devices, "logs #2", |(peer, _, _)| DeviceSessions {
            can_launch: true,
            loading: false,
            failed: peer == "one",
            entries: [
                (
                    Key {
                        number: 1,
                        nonce: 1,
                    },
                    ("logs".into(), SessionLocation::Gateway, None),
                ),
                (
                    Key {
                        number: 2,
                        nonce: 2,
                    },
                    ("logs".into(), SessionLocation::Open, Some(42)),
                ),
            ]
            .into(),
        });
        assert_eq!(list.subtitle(false), "1 of 4 sessions");
        assert_eq!(list.rows.len(), 1);
        assert_eq!((list.rows[0].peer, list.rows[0].local), ("two", Some(42)));
        assert_eq!(list.targets, devices[1..]);
        assert!(list.notice().is_none() && list.warning().is_none());
    }
}
