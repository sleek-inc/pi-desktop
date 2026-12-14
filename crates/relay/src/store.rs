//! Durable state of the relay. M0 keeps it in memory; M1 adds MongoDB behind
//! the same trait.

use pi_protocol::Event;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("session {0} belongs to another host")]
    WrongHost(String),
    #[error("storage: {0}")]
    Backend(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRecord {
    pub host_id: String,
    pub name: Option<String>,
}

pub trait Store: Send + Sync + 'static {
    /// Remember a host and its display name.
    fn upsert_host(
        &self,
        host_id: &str,
        name: Option<&str>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    fn hosts(&self) -> impl Future<Output = Result<Vec<HostRecord>, StoreError>> + Send;

    /// Append one event. Returns `false` when an event with the same
    /// `(session_id, seq)` already exists: re-sent frames are harmless.
    fn append(
        &self,
        host_id: &str,
        event: &Event,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send;

    /// Events with `seq > after_seq`, in order, at most `limit`.
    fn events_after(
        &self,
        session_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<Event>, StoreError>> + Send;

    /// Highest stored seq of every session of a host.
    fn session_heads(
        &self,
        host_id: &str,
    ) -> impl Future<Output = Result<BTreeMap<String, u64>, StoreError>> + Send;

    fn session_host(
        &self,
        session_id: &str,
    ) -> impl Future<Output = Result<Option<String>, StoreError>> + Send;
}

#[derive(Default)]
struct SessionLog {
    host_id: String,
    events: BTreeMap<u64, Event>,
}

/// In-memory store for local development and tests. Everything is lost when
/// the relay stops.
#[derive(Default)]
pub struct MemoryStore {
    hosts: Mutex<BTreeMap<String, HostRecord>>,
    sessions: Mutex<HashMap<String, SessionLog>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for MemoryStore {
    async fn upsert_host(&self, host_id: &str, name: Option<&str>) -> Result<(), StoreError> {
        let mut hosts = self.hosts.lock().unwrap();
        let rec = hosts
            .entry(host_id.to_string())
            .or_insert_with(|| HostRecord {
                host_id: host_id.to_string(),
                name: None,
            });
        if name.is_some() {
            rec.name = name.map(str::to_string);
        }
        Ok(())
    }

    async fn hosts(&self) -> Result<Vec<HostRecord>, StoreError> {
        Ok(self.hosts.lock().unwrap().values().cloned().collect())
    }

    async fn append(&self, host_id: &str, event: &Event) -> Result<bool, StoreError> {
        let mut sessions = self.sessions.lock().unwrap();
        let log = sessions
            .entry(event.session_id.clone())
            .or_insert_with(|| SessionLog {
                host_id: host_id.to_string(),
                ..Default::default()
            });
        if log.host_id != host_id {
            return Err(StoreError::WrongHost(event.session_id.clone()));
        }
        if log.events.contains_key(&event.seq) {
            return Ok(false);
        }
        log.events.insert(event.seq, event.clone());
        Ok(true)
    }

    async fn events_after(
        &self,
        session_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<Event>, StoreError> {
        let sessions = self.sessions.lock().unwrap();
        Ok(sessions
            .get(session_id)
            .map(|log| {
                log.events
                    .range(after_seq.saturating_add(1)..)
                    .take(limit)
                    .map(|(_, e)| e.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn session_heads(&self, host_id: &str) -> Result<BTreeMap<String, u64>, StoreError> {
        let sessions = self.sessions.lock().unwrap();
        Ok(sessions
            .iter()
            .filter(|(_, log)| log.host_id == host_id)
            .filter_map(|(id, log)| log.events.keys().next_back().map(|seq| (id.clone(), *seq)))
            .collect())
    }

    async fn session_host(&self, session_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .get(session_id)
            .map(|l| l.host_id.clone()))
    }
}
