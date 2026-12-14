//! MongoDB store. Needs a replica set (a single-node one is fine): later
//! milestones use change streams to link several relay nodes.
//!
//! Collections:
//! * `devices`        one per host or client: role, secret hash, name
//! * `links`          host and client pairs that may talk
//! * `pairings`       open pairing ids, expired by a TTL index
//! * `sessions`       owner host and head seq of each session log
//! * `session_events` the logs, unique on `(session_id, seq)`; bodies sealed
//! * `key_envelopes`  wrapped keys, one per `(host, device, kid)`

use crate::store::{HostRecord, Store, StoreError};
use futures_util::TryStreamExt;
use mongodb::bson::{Binary, DateTime, Document, doc, spec::BinarySubtype};
use mongodb::error::{ErrorKind, WriteFailure};
use mongodb::options::IndexOptions;
use mongodb::{Client, Collection, Database, IndexModel};
use pi_protocol::{Event, EventKind, KeyEnvelope, Payload, Role};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

fn backend(e: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(e.to_string())
}

fn is_duplicate(e: &mongodb::error::Error) -> bool {
    matches!(&*e.kind, ErrorKind::Write(WriteFailure::WriteError(w)) if w.code == 11000)
}

#[derive(Serialize, Deserialize)]
struct EventDoc {
    session_id: String,
    seq: i64,
    host_id: String,
    kind: EventKind,
    ts: i64,
    body: Payload,
}

impl From<EventDoc> for Event {
    fn from(d: EventDoc) -> Self {
        Event {
            host_id: Some(d.host_id),
            session_id: d.session_id,
            seq: d.seq as u64,
            kind: d.kind,
            ts: d.ts as u64,
            body: d.body,
        }
    }
}

pub struct MongoStore {
    db: Database,
    events: Collection<EventDoc>,
    /// session id -> owner host, so appends skip a round trip.
    owners: Mutex<HashMap<String, String>>,
}

impl MongoStore {
    pub async fn connect(uri: &str, db_name: Option<&str>) -> Result<Self, StoreError> {
        let client = Client::with_uri_str(uri).await.map_err(backend)?;
        let db = match db_name {
            Some(n) => client.database(n),
            None => client
                .default_database()
                .unwrap_or_else(|| client.database("pi_relay")),
        };
        let store = Self {
            events: db.collection("session_events"),
            db,
            owners: Mutex::new(HashMap::new()),
        };
        store.ensure_indexes().await?;
        Ok(store)
    }

    fn coll(&self, name: &str) -> Collection<Document> {
        self.db.collection(name)
    }

    async fn ensure_indexes(&self) -> Result<(), StoreError> {
        let unique = |keys: Document| {
            IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().unique(true).build())
                .build()
        };
        let plain = |keys: Document| IndexModel::builder().keys(keys).build();
        self.events
            .create_index(unique(doc! {"session_id": 1, "seq": 1}))
            .await
            .map_err(backend)?;
        self.coll("links")
            .create_index(plain(doc! {"client_id": 1}))
            .await
            .map_err(backend)?;
        self.coll("sessions")
            .create_index(plain(doc! {"host_id": 1}))
            .await
            .map_err(backend)?;
        self.coll("key_envelopes")
            .create_index(plain(doc! {"host_id": 1, "device_id": 1}))
            .await
            .map_err(backend)?;
        self.coll("pairings")
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"expires_at": 1})
                    .options(
                        IndexOptions::builder()
                            .expire_after(Duration::from_secs(0))
                            .build(),
                    )
                    .build(),
            )
            .await
            .map_err(backend)?;
        Ok(())
    }

    /// Owner of a session, claiming it for `host_id` if new.
    async fn claim_session(&self, session_id: &str, host_id: &str) -> Result<(), StoreError> {
        if let Some(owner) = self.owners.lock().unwrap().get(session_id) {
            return if owner == host_id {
                Ok(())
            } else {
                Err(StoreError::WrongHost(session_id.into()))
            };
        }
        let sessions = self.coll("sessions");
        let res = sessions
            .update_one(
                doc! {"_id": session_id},
                doc! {"$setOnInsert": {"host_id": host_id, "head_seq": 0_i64}},
            )
            .upsert(true)
            .await;
        if let Err(e) = res
            && !is_duplicate(&e)
        {
            return Err(backend(e));
        }
        let owner = sessions
            .find_one(doc! {"_id": session_id})
            .await
            .map_err(backend)?
            .and_then(|d| d.get_str("host_id").ok().map(str::to_string))
            .ok_or_else(|| backend("session vanished"))?;
        self.owners
            .lock()
            .unwrap()
            .insert(session_id.into(), owner.clone());
        if owner == host_id {
            Ok(())
        } else {
            Err(StoreError::WrongHost(session_id.into()))
        }
    }
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::Host => "host",
        Role::Client => "client",
    }
}

impl Store for MongoStore {
    async fn check_device(
        &self,
        device_id: &str,
        role: Role,
        secret_hash: Option<[u8; 32]>,
        name: Option<&str>,
    ) -> Result<(), StoreError> {
        let devices = self.coll("devices");
        let hash = secret_hash.map(|h| Binary {
            subtype: BinarySubtype::Generic,
            bytes: h.to_vec(),
        });
        // Two tries: a racing first connection of the same device may insert
        // between our read and our insert.
        for _ in 0..2 {
            let Some(d) = devices
                .find_one(doc! {"_id": device_id})
                .await
                .map_err(backend)?
            else {
                let mut d =
                    doc! {"_id": device_id, "role": role_str(role), "created_at": DateTime::now()};
                if let Some(h) = &hash {
                    d.insert("secret_hash", h.clone());
                }
                if let Some(n) = name {
                    d.insert("name", n);
                }
                match devices.insert_one(d).await {
                    Ok(_) => return Ok(()),
                    Err(e) if is_duplicate(&e) => continue,
                    Err(e) => return Err(backend(e)),
                }
            };
            if d.get_str("role").ok() != Some(role_str(role)) {
                return Err(StoreError::WrongRole(device_id.into()));
            }
            let stored = d.get_binary_generic("secret_hash").ok().cloned();
            if let Some(stored) = &stored
                && Some(stored.as_slice()) != secret_hash.as_ref().map(|h| h.as_slice())
            {
                return Err(StoreError::BadSecret);
            }
            let mut set = doc! {"seen_at": DateTime::now()};
            if stored.is_none()
                && let Some(h) = &hash
            {
                set.insert("secret_hash", h.clone());
            }
            if let Some(n) = name {
                set.insert("name", n);
            }
            devices
                .update_one(doc! {"_id": device_id}, doc! {"$set": set})
                .await
                .map_err(backend)?;
            return Ok(());
        }
        Err(backend("device registration raced twice"))
    }

    async fn host(&self, host_id: &str) -> Result<Option<HostRecord>, StoreError> {
        Ok(self
            .coll("devices")
            .find_one(doc! {"_id": host_id, "role": "host"})
            .await
            .map_err(backend)?
            .map(|d| HostRecord {
                host_id: host_id.into(),
                name: d.get_str("name").ok().map(str::to_string),
            }))
    }

    async fn link(&self, host_id: &str, client_id: &str) -> Result<(), StoreError> {
        self.coll("links")
            .update_one(
                doc! {"_id": format!("{host_id}|{client_id}")},
                doc! {"$setOnInsert": {"host_id": host_id, "client_id": client_id, "created_at": DateTime::now()}},
            )
            .upsert(true)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn unlink(&self, host_id: &str, client_id: &str) -> Result<(), StoreError> {
        self.coll("links")
            .delete_one(doc! {"_id": format!("{host_id}|{client_id}")})
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn linked_hosts(&self, client_id: &str) -> Result<Vec<String>, StoreError> {
        let docs: Vec<Document> = self
            .coll("links")
            .find(doc! {"client_id": client_id})
            .await
            .map_err(backend)?
            .try_collect()
            .await
            .map_err(backend)?;
        Ok(docs
            .iter()
            .filter_map(|d| d.get_str("host_id").ok().map(str::to_string))
            .collect())
    }

    async fn open_pairing(
        &self,
        pairing_id: &str,
        host_id: &str,
        ttl: Duration,
    ) -> Result<(), StoreError> {
        let pairings = self.coll("pairings");
        let now = DateTime::now();
        // Expired documents may linger until the TTL monitor runs.
        pairings
            .delete_one(doc! {"_id": pairing_id, "expires_at": {"$lte": now}})
            .await
            .map_err(backend)?;
        let expires = DateTime::from_millis(now.timestamp_millis() + ttl.as_millis() as i64);
        let res = pairings
            .update_one(
                doc! {"_id": pairing_id, "host_id": host_id},
                doc! {"$set": {"expires_at": expires}},
            )
            .upsert(true)
            .await;
        match res {
            Ok(_) => Ok(()),
            Err(e) if is_duplicate(&e) => Err(StoreError::PairingTaken),
            Err(e) => Err(backend(e)),
        }
    }

    async fn pairing_host(&self, pairing_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .coll("pairings")
            .find_one(doc! {"_id": pairing_id, "expires_at": {"$gt": DateTime::now()}})
            .await
            .map_err(backend)?
            .and_then(|d| d.get_str("host_id").ok().map(str::to_string)))
    }

    async fn close_pairing(&self, pairing_id: &str) -> Result<(), StoreError> {
        self.coll("pairings")
            .delete_one(doc! {"_id": pairing_id})
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn put_envelopes(
        &self,
        host_id: &str,
        envelopes: &[KeyEnvelope],
    ) -> Result<(), StoreError> {
        let coll = self.coll("key_envelopes");
        for e in envelopes {
            coll.update_one(
                doc! {"_id": format!("{host_id}|{}|{}", e.device_id, e.kid)},
                doc! {"$set": {
                    "host_id": host_id, "device_id": &e.device_id, "kid": &e.kid,
                    "enc": &e.enc, "wrapped": &e.wrapped,
                }},
            )
            .upsert(true)
            .await
            .map_err(backend)?;
        }
        Ok(())
    }

    async fn envelopes(
        &self,
        host_id: &str,
        device_id: &str,
    ) -> Result<Vec<KeyEnvelope>, StoreError> {
        let docs: Vec<Document> = self
            .coll("key_envelopes")
            .find(doc! {"host_id": host_id, "device_id": device_id})
            .await
            .map_err(backend)?
            .try_collect()
            .await
            .map_err(backend)?;
        Ok(docs
            .iter()
            .filter_map(|d| {
                Some(KeyEnvelope {
                    kid: d.get_str("kid").ok()?.into(),
                    device_id: d.get_str("device_id").ok()?.into(),
                    enc: d.get_str("enc").ok()?.into(),
                    wrapped: d.get_str("wrapped").ok()?.into(),
                })
            })
            .collect())
    }

    async fn delete_envelopes(&self, host_id: &str, device_id: &str) -> Result<(), StoreError> {
        self.coll("key_envelopes")
            .delete_many(doc! {"host_id": host_id, "device_id": device_id})
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn append(&self, host_id: &str, event: &Event) -> Result<bool, StoreError> {
        self.claim_session(&event.session_id, host_id).await?;
        let d = EventDoc {
            session_id: event.session_id.clone(),
            seq: event.seq as i64,
            host_id: host_id.into(),
            kind: event.kind,
            ts: event.ts as i64,
            body: event.body.clone(),
        };
        match self.events.insert_one(&d).await {
            Ok(_) => {}
            Err(e) if is_duplicate(&e) => return Ok(false),
            Err(e) => return Err(backend(e)),
        }
        self.coll("sessions")
            .update_one(
                doc! {"_id": &event.session_id},
                doc! {"$max": {"head_seq": event.seq as i64}},
            )
            .await
            .map_err(backend)?;
        Ok(true)
    }

    async fn events_after(
        &self,
        session_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<Event>, StoreError> {
        let docs: Vec<EventDoc> = self
            .events
            .find(doc! {"session_id": session_id, "seq": {"$gt": after_seq as i64}})
            .sort(doc! {"seq": 1})
            .limit(limit as i64)
            .await
            .map_err(backend)?
            .try_collect()
            .await
            .map_err(backend)?;
        Ok(docs.into_iter().map(Event::from).collect())
    }

    async fn session_heads(&self, host_id: &str) -> Result<BTreeMap<String, u64>, StoreError> {
        let docs: Vec<Document> = self
            .coll("sessions")
            .find(doc! {"host_id": host_id})
            .await
            .map_err(backend)?
            .try_collect()
            .await
            .map_err(backend)?;
        Ok(docs
            .iter()
            .filter_map(|d| {
                Some((
                    d.get_str("_id").ok()?.to_string(),
                    d.get_i64("head_seq").ok()? as u64,
                ))
            })
            .filter(|(_, h)| *h > 0)
            .collect())
    }

    async fn session_host(&self, session_id: &str) -> Result<Option<String>, StoreError> {
        if let Some(o) = self.owners.lock().unwrap().get(session_id) {
            return Ok(Some(o.clone()));
        }
        Ok(self
            .coll("sessions")
            .find_one(doc! {"_id": session_id})
            .await
            .map_err(backend)?
            .and_then(|d| d.get_str("host_id").ok().map(str::to_string)))
    }
}
