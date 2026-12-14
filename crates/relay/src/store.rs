//! Durable state of the relay, behind one trait: [`MemoryStore`] for tests and
//! quick local runs, [`crate::mongo::MongoStore`] for real deployments.

use pi_protocol::{Event, KeyEnvelope, Role};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("session {0} belongs to another host")]
    WrongHost(String),
    #[error("device secret does not match")]
    BadSecret,
    #[error("device {0} is registered as another role")]
    WrongRole(String),
    #[error("device {0} belongs to another account")]
    WrongAccount(String),
    #[error("pairing id is in use")]
    PairingTaken,
    #[error("storage: {0}")]
    Backend(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRecord {
    pub host_id: String,
    pub name: Option<String>,
}

/// An account on a hosted relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub user_id: String,
    pub email: Option<String>,
    pub plan: String,
}

/// A random id for new accounts.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub trait Store: Send + Sync + 'static {
    /// Register a device on first sight, or check it against what was
    /// registered: same role, same account, and the same secret hash if one
    /// was stored.
    fn check_device(
        &self,
        device_id: &str,
        role: Role,
        secret_hash: Option<[u8; 32]>,
        name: Option<&str>,
        user_id: Option<&str>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// The account a device is registered to, on a hosted relay.
    fn device_user(
        &self,
        device_id: &str,
    ) -> impl Future<Output = Result<Option<String>, StoreError>> + Send;

    fn host(
        &self,
        host_id: &str,
    ) -> impl Future<Output = Result<Option<HostRecord>, StoreError>> + Send;

    fn link(
        &self,
        host_id: &str,
        client_id: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
    fn unlink(
        &self,
        host_id: &str,
        client_id: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
    /// Hosts a client is paired with.
    fn linked_hosts(
        &self,
        client_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, StoreError>> + Send;

    fn open_pairing(
        &self,
        pairing_id: &str,
        host_id: &str,
        ttl: Duration,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
    /// The host behind an open pairing.
    fn pairing_host(
        &self,
        pairing_id: &str,
    ) -> impl Future<Output = Result<Option<String>, StoreError>> + Send;
    fn close_pairing(
        &self,
        pairing_id: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    fn put_envelopes(
        &self,
        host_id: &str,
        envelopes: &[KeyEnvelope],
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
    fn envelopes(
        &self,
        host_id: &str,
        device_id: &str,
    ) -> impl Future<Output = Result<Vec<KeyEnvelope>, StoreError>> + Send;
    /// Drop every envelope from a host for one device (on unlink).
    fn delete_envelopes(
        &self,
        host_id: &str,
        device_id: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// Append one event. Returns `false` when an event with the same
    /// `(session_id, seq)` already exists: re-sent frames are harmless.
    /// `keep_for` limits how long it is kept; `None` keeps it until deleted.
    fn append(
        &self,
        host_id: &str,
        event: &Event,
        keep_for: Option<Duration>,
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

    // ---- accounts, on a hosted relay ----

    fn account_for_token(
        &self,
        token_hash: [u8; 32],
    ) -> impl Future<Output = Result<Option<Account>, StoreError>> + Send;
    fn create_token(
        &self,
        user_id: &str,
        token_hash: [u8; 32],
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
    /// A one-time sign-in link for `email`.
    fn create_login(
        &self,
        email: &str,
        login_hash: [u8; 32],
        ttl: Duration,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
    /// Use up a sign-in link; returns its email if it was valid.
    fn take_login(
        &self,
        login_hash: [u8; 32],
    ) -> impl Future<Output = Result<Option<String>, StoreError>> + Send;
    /// Find or create the account for an email address.
    fn account_by_email(
        &self,
        email: &str,
    ) -> impl Future<Output = Result<Account, StoreError>> + Send;
    /// Find or create the account for a GitHub user. An account that signed
    /// in by email with the same address is reused.
    fn account_by_github(
        &self,
        github_id: i64,
        login: &str,
        email: Option<&str>,
    ) -> impl Future<Output = Result<Account, StoreError>> + Send;
    /// Change an account's plan. Returns false if no account has that email.
    fn set_plan(
        &self,
        email: &str,
        plan: &str,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send;
}

struct Device {
    role: Role,
    secret_hash: Option<[u8; 32]>,
    name: Option<String>,
    user_id: Option<String>,
}

#[derive(Default)]
struct SessionLog {
    host_id: String,
    events: BTreeMap<u64, Event>,
}

#[derive(Default)]
struct Inner {
    devices: HashMap<String, Device>,
    links: HashSet<(String, String)>,
    pairings: HashMap<String, (String, Instant)>,
    envelopes: BTreeMap<(String, String, String), KeyEnvelope>,
    sessions: HashMap<String, SessionLog>,
    accounts: HashMap<String, Account>,
    github: HashMap<i64, String>,
    tokens: HashMap<[u8; 32], String>,
    logins: HashMap<[u8; 32], (String, Instant)>,
}

/// In-memory store. Everything is lost when the relay stops, and nothing
/// expires except pairings and sign-in links.
#[derive(Default)]
pub struct MemoryStore {
    inner: Mutex<Inner>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for MemoryStore {
    async fn check_device(
        &self,
        device_id: &str,
        role: Role,
        secret_hash: Option<[u8; 32]>,
        name: Option<&str>,
        user_id: Option<&str>,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let Some(d) = inner.devices.get_mut(device_id) else {
            inner.devices.insert(
                device_id.into(),
                Device {
                    role,
                    secret_hash,
                    name: name.map(Into::into),
                    user_id: user_id.map(Into::into),
                },
            );
            return Ok(());
        };
        if d.role != role {
            return Err(StoreError::WrongRole(device_id.into()));
        }
        if d.user_id.as_deref() != user_id {
            return Err(StoreError::WrongAccount(device_id.into()));
        }
        if d.secret_hash.is_some() && d.secret_hash != secret_hash {
            return Err(StoreError::BadSecret);
        }
        if d.secret_hash.is_none() {
            d.secret_hash = secret_hash;
        }
        if name.is_some() {
            d.name = name.map(Into::into);
        }
        Ok(())
    }

    async fn device_user(&self, device_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .devices
            .get(device_id)
            .and_then(|d| d.user_id.clone()))
    }

    async fn host(&self, host_id: &str) -> Result<Option<HostRecord>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .devices
            .get(host_id)
            .filter(|d| d.role == Role::Host)
            .map(|d| HostRecord {
                host_id: host_id.into(),
                name: d.name.clone(),
            }))
    }

    async fn link(&self, host_id: &str, client_id: &str) -> Result<(), StoreError> {
        self.inner
            .lock()
            .unwrap()
            .links
            .insert((host_id.into(), client_id.into()));
        Ok(())
    }

    async fn unlink(&self, host_id: &str, client_id: &str) -> Result<(), StoreError> {
        self.inner
            .lock()
            .unwrap()
            .links
            .remove(&(host_id.into(), client_id.into()));
        Ok(())
    }

    async fn linked_hosts(&self, client_id: &str) -> Result<Vec<String>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .links
            .iter()
            .filter(|(_, c)| c == client_id)
            .map(|(h, _)| h.clone())
            .collect())
    }

    async fn open_pairing(
        &self,
        pairing_id: &str,
        host_id: &str,
        ttl: Duration,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        inner.pairings.retain(|_, (_, exp)| *exp > now);
        if let Some((h, _)) = inner.pairings.get(pairing_id)
            && h != host_id
        {
            return Err(StoreError::PairingTaken);
        }
        inner
            .pairings
            .insert(pairing_id.into(), (host_id.into(), now + ttl));
        Ok(())
    }

    async fn pairing_host(&self, pairing_id: &str) -> Result<Option<String>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .pairings
            .get(pairing_id)
            .filter(|(_, exp)| *exp > Instant::now())
            .map(|(h, _)| h.clone()))
    }

    async fn close_pairing(&self, pairing_id: &str) -> Result<(), StoreError> {
        self.inner.lock().unwrap().pairings.remove(pairing_id);
        Ok(())
    }

    async fn put_envelopes(
        &self,
        host_id: &str,
        envelopes: &[KeyEnvelope],
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        for e in envelopes {
            inner.envelopes.insert(
                (host_id.into(), e.device_id.clone(), e.kid.clone()),
                e.clone(),
            );
        }
        Ok(())
    }

    async fn envelopes(
        &self,
        host_id: &str,
        device_id: &str,
    ) -> Result<Vec<KeyEnvelope>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .envelopes
            .iter()
            .filter(|((h, d, _), _)| h == host_id && d == device_id)
            .map(|(_, e)| e.clone())
            .collect())
    }

    async fn delete_envelopes(&self, host_id: &str, device_id: &str) -> Result<(), StoreError> {
        self.inner
            .lock()
            .unwrap()
            .envelopes
            .retain(|(h, d, _), _| !(h == host_id && d == device_id));
        Ok(())
    }

    async fn append(
        &self,
        host_id: &str,
        event: &Event,
        _keep_for: Option<Duration>,
    ) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let log = inner
            .sessions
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
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .sessions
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
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .sessions
            .iter()
            .filter(|(_, log)| log.host_id == host_id)
            .filter_map(|(id, log)| log.events.keys().next_back().map(|seq| (id.clone(), *seq)))
            .collect())
    }

    async fn session_host(&self, session_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .sessions
            .get(session_id)
            .map(|l| l.host_id.clone()))
    }

    async fn account_for_token(&self, token_hash: [u8; 32]) -> Result<Option<Account>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .tokens
            .get(&token_hash)
            .and_then(|u| inner.accounts.get(u))
            .cloned())
    }

    async fn create_token(&self, user_id: &str, token_hash: [u8; 32]) -> Result<(), StoreError> {
        self.inner
            .lock()
            .unwrap()
            .tokens
            .insert(token_hash, user_id.into());
        Ok(())
    }

    async fn create_login(
        &self,
        email: &str,
        login_hash: [u8; 32],
        ttl: Duration,
    ) -> Result<(), StoreError> {
        self.inner
            .lock()
            .unwrap()
            .logins
            .insert(login_hash, (email.into(), Instant::now() + ttl));
        Ok(())
    }

    async fn take_login(&self, login_hash: [u8; 32]) -> Result<Option<String>, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        Ok(inner
            .logins
            .remove(&login_hash)
            .filter(|(_, exp)| *exp > Instant::now())
            .map(|(e, _)| e))
    }

    async fn account_by_email(&self, email: &str) -> Result<Account, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(a) = inner
            .accounts
            .values()
            .find(|a| a.email.as_deref() == Some(email))
        {
            return Ok(a.clone());
        }
        let a = Account {
            user_id: new_id(),
            email: Some(email.into()),
            plan: "free".into(),
        };
        inner.accounts.insert(a.user_id.clone(), a.clone());
        Ok(a)
    }

    async fn account_by_github(
        &self,
        github_id: i64,
        _login: &str,
        email: Option<&str>,
    ) -> Result<Account, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(u) = inner.github.get(&github_id).cloned() {
            return Ok(inner.accounts[&u].clone());
        }
        let existing = email.and_then(|e| {
            inner
                .accounts
                .values()
                .find(|a| a.email.as_deref() == Some(e))
                .cloned()
        });
        let a = existing.unwrap_or_else(|| Account {
            user_id: new_id(),
            email: email.map(Into::into),
            plan: "free".into(),
        });
        inner.accounts.insert(a.user_id.clone(), a.clone());
        inner.github.insert(github_id, a.user_id.clone());
        Ok(a)
    }

    async fn set_plan(&self, email: &str, plan: &str) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        match inner
            .accounts
            .values_mut()
            .find(|a| a.email.as_deref() == Some(email))
        {
            Some(a) => {
                a.plan = plan.into();
                Ok(true)
            }
            None => Ok(false),
        }
    }
}
