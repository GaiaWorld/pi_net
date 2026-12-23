//! In-memory MQTT 3.1.1 / 5.0 broker. All publishes are QoS 0.
mod protocol;
mod server;
use async_channel::Sender;
use futures::future::BoxFuture;
use mqtt_protocol_core::mqtt::packet::Property;
use parking_lot::Mutex;
use pi_topic::{TopicIndex, validate_filter, validate_topic};
pub use server::{Listeners, Server};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
pub use tcp::utils::TlsConfig;

pub type Id = uuid::Uuid;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V311,
    V5,
}
#[derive(Debug, Clone)]
pub struct Connection {
    pub id: Id,
    pub client: String,
    pub version: Version,
    pub websocket: bool,
    pub secure: bool,
    pub remote: String,
}
pub struct Credentials {
    pub user: Option<String>,
    pub password: Option<Vec<u8>>,
}
#[derive(Clone, Debug, Default)]
pub struct Message {
    pub topic: String,
    pub payload: Arc<[u8]>,
    pub retain: bool,
    pub response_topic: Option<String>,
    pub correlation: Option<Vec<u8>>,
    pub content_type: Option<String>,
    pub properties: Vec<(String, String)>,
    pub expires: Option<Instant>,
    format: Option<Property>,
}
impl Message {
    pub fn new(topic: impl Into<String>, payload: impl Into<Arc<[u8]>>) -> Self {
        Self {
            topic: topic.into(),
            payload: payload.into(),
            ..Self::default()
        }
    }
    fn expired(&self) -> bool {
        self.expires.is_some_and(|d| d <= Instant::now())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Forward,
    Handled,
    Reject,
}
/// Policy futures run outside all broker locks. None rejects a CONNECT.
/// The returned principal, if set, also protects session takeover.
pub trait Hooks: Send + Sync + 'static {
    fn connect(
        &self,
        _: &Connection,
        _: Credentials,
        _: Option<&Message>,
    ) -> BoxFuture<'static, Option<String>> {
        Box::pin(async { Some(String::new()) })
    }
    fn subscribe(&self, _: &Connection, _: &str) -> bool {
        true
    }
    fn publish(
        &self,
        _: &Broker,
        _: &Connection,
        _: &Message,
        _will: bool,
    ) -> BoxFuture<'static, Decision> {
        Box::pin(async { Decision::Forward })
    }
    fn connected(&self, _: &Connection) {}
    fn disconnected(&self, _: &Connection) {}
    fn subscription(&self, _: &Connection, _: &str, _added: bool) {}
}
pub struct Open;
impl Hooks for Open {}
#[derive(Clone)]
pub struct Config {
    pub max_packet: u32,
    pub max_connections: usize,
    pub max_sessions: usize,
    pub max_subscriptions: usize,
    pub max_retained: usize,
    pub queue: usize,
    pub timeout: Duration,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            max_packet: 1024 * 1024,
            max_connections: 4096,
            max_sessions: 8192,
            max_subscriptions: 256,
            max_retained: 4096,
            queue: 64,
            timeout: Duration::from_secs(10),
        }
    }
}
#[derive(Debug, Default, Clone, Copy)]
pub struct Report {
    pub matched: usize,
    pub queued: usize,
    pub skipped: usize,
}
#[derive(Clone, Default)]
struct Sub {
    filter: String,
    managed: bool,
    no_local: bool,
    as_published: bool,
    handling: u8,
    identifier: Option<u32>,
}
impl Sub {
    fn target(&self) -> Option<(&str, bool)> {
        let s = &self.filter;
        validate_filter(s).ok()?;
        if let Some(rest) = s.strip_prefix("$share/") {
            let (group, f) = rest.split_once('/')?;
            if group.is_empty() || group.contains(['+', '#']) || self.no_local {
                return None;
            }
            validate_filter(f).ok()?;
            Some((f, true))
        } else {
            Some((s, false))
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    Offline,
    Full,
    Invalid,
}
struct Delivery {
    valid: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    msg: Message,
    ids: Vec<u32>,
}
struct Peer {
    active: bool,
    info: Connection,
    tx: Sender<Delivery>,
    expiry: u32,
    will: Option<Will>,
}
struct Will {
    message: Message,
    delay: u32,
    lifetime: Option<u32>,
}
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub connection: Option<Id>,
    pub subscriptions: usize,
    pub expires: Option<Instant>,
}
struct Session {
    principal: String,
    peer: Option<Peer>,
    expires: Option<Instant>,
    subs: HashMap<(String, bool), Sub>,
    will: Option<(Instant, Connection, Will)>,
}
#[derive(Default)]
struct State {
    sessions: HashMap<String, Session>,
    clients: HashMap<Id, String>,
    retained: HashMap<String, Message>,
    index: TopicIndex<(String, String, bool), (String, Sub)>,
    turn: usize,
    stopped: bool,
}
impl State {
    fn remove(&mut self, client: &str) {
        if let Some(s) = self.sessions.remove(client) {
            for ((raw, managed), sub) in s.subs {
                self.index
                    .remove(sub.target().unwrap().0, &(client.to_owned(), raw, managed));
            }
        }
    }
    fn peer(&self, id: Id) -> Option<&Peer> {
        self.sessions.get(self.clients.get(&id)?)?.peer.as_ref()
    }
    fn detach(&mut self, id: Id, normal: bool, expiry: Option<u32>) -> Option<Connection> {
        let name = self.clients.remove(&id)?;
        let s = self.sessions.get_mut(&name)?;
        let p = s.peer.take()?;
        p.tx.close();
        let ttl = expiry.unwrap_or(p.expiry);
        if ttl != u32::MAX {
            s.expires = Some(after(ttl))
        }
        if !normal && let Some(w) = p.will {
            s.will = Some((after(w.delay.min(ttl)), p.info.clone(), w));
        }
        p.active.then_some(p.info)
    }
}
fn after(secs: u32) -> Instant {
    Instant::now() + Duration::from_secs(secs.into())
}
#[derive(Clone)]
pub struct Broker(Arc<Inner>);
struct Inner {
    lifecycle: parking_lot::ReentrantMutex<()>,
    config: Config,
    hooks: Arc<dyn Hooks>,
    state: Mutex<State>,
}
impl Default for Broker {
    fn default() -> Self {
        Self::new(Config::default(), Arc::new(Open))
    }
}
impl Broker {
    pub fn new(config: Config, hooks: Arc<dyn Hooks>) -> Self {
        Self(Arc::new(Inner {
            lifecycle: Default::default(),
            config,
            hooks,
            state: Mutex::new(State::default()),
        }))
    }
    pub fn connection(&self, id: Id) -> Option<Connection> {
        Some(self.0.state.lock().peer(id)?.info.clone())
    }
    pub fn connection_count(&self) -> usize {
        self.0.state.lock().clients.len()
    }
    pub fn session_count(&self) -> usize {
        self.0.state.lock().sessions.len()
    }
    pub fn session(&self, client: &str) -> Option<SessionInfo> {
        let state = self.0.state.lock();
        let session = state.sessions.get(client)?;
        if session.expires.is_some_and(|d| d <= Instant::now()) {
            return None;
        }
        Some(SessionInfo {
            connection: session.peer.as_ref().map(|p| p.info.id),
            subscriptions: session.subs.len(),
            expires: session.expires,
        })
    }
    pub fn subscriptions(&self, id: Id) -> Vec<String> {
        let s = self.0.state.lock();
        let Some(client) = s.clients.get(&id) else {
            return vec![];
        };
        s.sessions[client]
            .subs
            .values()
            .map(|sub| sub.filter.clone())
            .collect()
    }
    pub fn subscribers(&self, filter: &str, offset: usize, limit: usize) -> Vec<Id> {
        let s = self.0.state.lock();
        let mut ids = s
            .clients
            .iter()
            .filter_map(|(id, c)| {
                s.sessions[c]
                    .subs
                    .values()
                    .any(|v| v.filter == filter)
                    .then_some(*id)
            })
            .collect::<Vec<_>>();
        ids.sort();
        ids.into_iter().skip(offset).take(limit.min(256)).collect()
    }
    pub fn is_subscribed(&self, id: Id, filter: &str) -> bool {
        let state = self.0.state.lock();
        let Some(client) = state.clients.get(&id) else {
            return false;
        };
        let subs = &state.sessions[client].subs;
        let mut key = (filter.to_owned(), false);
        if subs.contains_key(&key) {
            return true;
        }
        key.1 = true;
        subs.contains_key(&key)
    }
    pub fn send(&self, id: Id, msg: Message) -> bool {
        self.try_send(id, msg, None).is_ok()
    }
    /// Optional guard runs on the outbound worker, outside the broker lock.
    pub fn try_send(
        &self,
        id: Id,
        msg: Message,
        valid: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), SendError> {
        if validate_topic(&msg.topic).is_err()
            || msg.expired()
            || msg.payload.len() > self.0.config.max_packet as usize
        {
            return Err(SendError::Invalid);
        }
        let state = self.0.state.lock();
        let peer = state.peer(id).ok_or(SendError::Offline)?;
        peer.tx
            .try_send(Delivery {
                msg,
                ids: vec![],
                valid,
            })
            .map_err(|e| {
                if e.is_full() {
                    SendError::Full
                } else {
                    SendError::Offline
                }
            })
    }
    pub fn close(&self, id: Id) -> bool {
        self.0.state.lock().peer(id).is_some_and(|p| p.tx.close())
    }
    pub fn subscribe(&self, id: Id, filter: &str) -> bool {
        let Some(retained) = self.add(
            id,
            Sub {
                filter: filter.into(),
                managed: true,
                ..Default::default()
            },
        ) else {
            return false;
        };
        for d in retained {
            self.send(id, d.msg);
        }
        true
    }
    pub fn unsubscribe(&self, id: Id, filter: &str) -> bool {
        self.delete(id, filter, true)
    }
    pub fn unsubscribe_all(&self, id: Id) {
        for f in self.subscriptions(id) {
            self.unsubscribe(id, &f);
        }
    }
    fn add(&self, id: Id, sub: Sub) -> Option<Vec<Delivery>> {
        let (filter, shared) = sub.target()?;
        let info = self.connection(id)?;
        if !self.0.hooks.subscribe(&info, &sub.filter) {
            return None;
        }
        let mut s = self.0.state.lock();
        let client = s.clients.get(&id)?.clone();
        let session = s.sessions.get_mut(&client)?;
        let key = (sub.filter.clone(), sub.managed);
        if session.subs.len() >= self.0.config.max_subscriptions && !session.subs.contains_key(&key)
        {
            return None;
        }
        let new = session.subs.insert(key, sub.clone()).is_none();
        s.index
            .insert(
                filter,
                (client.clone(), sub.filter.clone(), sub.managed),
                (client, sub.clone()),
            )
            .ok()?;
        let mut pending = vec![];
        if !shared && (sub.handling == 0 || sub.handling == 1 && new) {
            for m in s
                .retained
                .values()
                .filter(|m| !m.expired() && pi_topic::matches(filter, &m.topic))
            {
                pending.push(Delivery {
                    valid: None,
                    msg: m.clone(),
                    ids: sub.identifier.into_iter().collect(),
                });
            }
        }
        drop(s);
        self.0.hooks.subscription(&info, &sub.filter, true);
        Some(pending)
    }
    fn delete(&self, id: Id, raw: &str, managed: bool) -> bool {
        let mut s = self.0.state.lock();
        let Some(p) = s.peer(id) else { return false };
        let info = p.info.clone();
        let Some(sub) = s
            .sessions
            .get_mut(&info.client)
            .unwrap()
            .subs
            .remove(&(raw.into(), managed))
        else {
            return false;
        };
        s.index.remove(
            sub.target().unwrap().0,
            &(info.client.clone(), raw.into(), managed),
        );
        drop(s);
        self.0.hooks.subscription(&info, raw, false);
        true
    }
    pub fn publish(&self, msg: Message) -> Report {
        self.distribute(None, msg)
    }
    fn distribute(&self, from: Option<Id>, msg: Message) -> Report {
        let mut r = Report::default();
        if validate_topic(&msg.topic).is_err()
            || msg.payload.len() > self.0.config.max_packet as usize
        {
            return r;
        }
        let mut s = self.0.state.lock();
        if s.stopped || from.is_some_and(|id| s.peer(id).is_none()) {
            return r;
        }
        if msg.retain {
            if msg.payload.is_empty() || msg.expired() {
                s.retained.remove(&msg.topic);
            } else if s.retained.len() < self.0.config.max_retained
                || s.retained.contains_key(&msg.topic)
            {
                s.retained.insert(msg.topic.clone(), msg.clone());
            }
        }
        if msg.expired() {
            return r;
        }
        let mut direct = HashMap::<Id, (bool, Vec<u32>)>::new();
        let mut groups = HashMap::<String, Vec<(Id, Sub)>>::new();
        for (client, sub) in s.index.lookup(&msg.topic).unwrap() {
            r.matched += 1;
            let Some(p) = s.sessions[&client].peer.as_ref().filter(|p| p.active) else {
                r.skipped += 1;
                continue;
            };
            let id = p.info.id;
            if sub.no_local && Some(id) == from {
                r.skipped += 1;
                continue;
            }
            if sub.filter.starts_with("$share/") {
                groups
                    .entry(sub.filter.clone())
                    .or_default()
                    .push((id, sub));
                continue;
            }
            let (rap, ids) = direct.entry(id).or_default();
            *rap |= sub.as_published;
            ids.extend(sub.identifier);
        }
        let mut targets = direct.into_iter().collect::<Vec<_>>();
        for mut group in groups.into_values() {
            group.sort_by_key(|v| v.0);
            let (id, sub) = &group[s.turn % group.len()];
            targets.push((
                *id,
                (sub.as_published, sub.identifier.into_iter().collect()),
            ));
        }
        s.turn = s.turn.wrapping_add(1);
        for (id, (rap, ids)) in targets {
            let mut m = msg.clone();
            m.retain &= rap;
            if s.peer(id)
                .unwrap()
                .tx
                .try_send(Delivery {
                    msg: m,
                    ids,
                    valid: None,
                })
                .is_ok()
            {
                r.queued += 1
            } else {
                r.skipped += 1
            }
        }
        r
    }
    fn activate(&self, info: &Connection) -> bool {
        let _ordering = self.0.lifecycle.lock();
        {
            let mut s = self.0.state.lock();
            if s.stopped {
                return false;
            }
            let Some(peer) = s
                .sessions
                .get_mut(&info.client)
                .and_then(|v| v.peer.as_mut())
            else {
                return false;
            };
            if peer.info.id != info.id || peer.tx.is_closed() {
                return false;
            }
            peer.active = true;
        }
        self.0.hooks.connected(info);
        true
    }
    fn attach(
        &self,
        peer: Peer,
        clean: bool,
        principal: String,
    ) -> Option<(bool, Option<(Connection, Will)>)> {
        let _ordering = self.0.lifecycle.lock();
        let mut s = self.0.state.lock();
        let client = peer.info.client.clone();
        if s.stopped
            || s.sessions.get(&client).is_some_and(|x| {
                x.principal != principal && x.expires.is_none_or(|d| d > Instant::now())
            })
            || !s.sessions.contains_key(&client) && s.sessions.len() >= self.0.config.max_sessions
        {
            return None;
        }
        let old = s
            .sessions
            .get(&client)
            .and_then(|x| x.peer.as_ref())
            .map(|p| p.info.id);
        if old.is_none() && s.clients.len() >= self.0.config.max_connections {
            return None;
        }
        let disconnected = old.and_then(|id| s.detach(id, false, None));
        let now = Instant::now();
        let reset = clean
            || s.sessions
                .get(&client)
                .is_some_and(|v| v.expires.is_some_and(|e| e <= now));
        let will = s
            .sessions
            .get_mut(&client)
            .and_then(|v| v.will.take())
            .and_then(|(at, c, w)| (reset || at <= now).then_some((c, w)));
        if reset {
            s.remove(&client)
        }
        let present = s.sessions.contains_key(&client);
        s.clients.insert(peer.info.id, client.clone());
        let session = s.sessions.entry(client).or_insert_with(|| Session {
            principal,
            peer: None,
            subs: HashMap::new(),
            expires: None,
            will: None,
        });
        session.peer = Some(peer);
        session.expires = None;
        drop(s);
        if let Some(c) = disconnected {
            self.0.hooks.disconnected(&c)
        }
        Some((present, will))
    }
    fn detach(&self, id: Id, normal: bool, expiry: Option<u32>) {
        let _ordering = self.0.lifecycle.lock();
        let c = self.0.state.lock().detach(id, normal, expiry);
        if let Some(info) = c {
            self.0.hooks.disconnected(&info);
        }
    }
    async fn fire(&self, c: Connection, mut w: Will) {
        w.message.expires = w.lifetime.map(after);
        use futures::FutureExt;
        let decision = self.0.hooks.publish(self, &c, &w.message, true);
        futures::select! {
        result=decision.fuse()=>if result==Decision::Forward{self.publish(w.message);},
        _=async_io::Timer::after(self.0.config.timeout).fuse()=>{},
        }
    }
    async fn tick(&self) {
        let mut due = vec![];
        {
            let now = Instant::now();
            let mut s = self.0.state.lock();
            let mut expired = HashSet::new();
            for (client, session) in &mut s.sessions {
                if session.will.as_ref().is_some_and(|(at, _, _)| *at <= now) {
                    let (_, c, w) = session.will.take().unwrap();
                    due.push((c, w));
                }
                if session.expires.is_some_and(|e| e <= now) {
                    expired.insert(client.clone());
                }
            }
            for c in expired {
                s.remove(&c);
            }
            s.retained.retain(|_, m| !m.expired());
        }
        for (c, w) in due {
            self.fire(c, w).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn connect(
        b: &Broker,
        client: &str,
        clean: bool,
    ) -> (Id, async_channel::Receiver<Delivery>, bool) {
        let (tx, rx) = async_channel::bounded(2);
        let id = Id::new_v4();
        let info = Connection {
            id,
            client: client.into(),
            websocket: false,
            remote: String::new(),
            secure: false,
            version: Version::V5,
        };
        let (present, _) = b
            .attach(
                Peer {
                    active: true,
                    info,
                    tx,
                    expiry: 60,
                    will: None,
                },
                clean,
                "owner".into(),
            )
            .unwrap();
        (id, rx, present)
    }
    #[test]
    fn managed_and_client_subscriptions_are_independent() {
        let b = Broker::default();
        let (id, out, _) = connect(&b, "one", true);
        assert!(!b.is_subscribed(id, "a/#"));
        assert!(b.subscribe(id, "a/#"));
        assert!(b.is_subscribed(id, "a/#"));
        b.add(
            id,
            Sub {
                filter: "a/#".into(),
                identifier: Some(7),
                ..Default::default()
            },
        )
        .unwrap();
        b.add(
            id,
            Sub {
                filter: "a/+".into(),
                identifier: Some(8),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(b.publish(Message::new("a/b", vec![1])).queued, 1);
        let mut ids = out.try_recv().unwrap().ids;
        ids.sort();
        assert_eq!(ids, [7, 8]);
        b.delete(id, "a/#", false);
        b.delete(id, "a/+", false);
        assert_eq!(b.subscriptions(id), ["a/#"]);
        b.unsubscribe_all(id);
        assert!(b.subscriptions(id).is_empty());
    }
    #[test]
    fn no_local_expiry_and_retained_deletion() {
        let b = Broker::default();
        let (id, out, _) = connect(&b, "one", true);
        b.add(
            id,
            Sub {
                filter: "a".into(),
                no_local: true,
                ..Default::default()
            },
        )
        .unwrap();
        let mut m = Message::new("a", vec![1]);
        m.retain = true;
        assert_eq!(b.distribute(Some(id), m.clone()).queued, 0);
        assert!(out.is_empty());
        let (other, second, _) = connect(&b, "two", true);
        assert!(b.subscribe(other, "a"));
        assert!(second.try_recv().unwrap().msg.retain);
        m.expires = Some(Instant::now());
        assert_eq!(b.publish(m.clone()).queued, 0);
        assert!(b.0.state.lock().retained.is_empty());
        m.expires = None;
        m.payload = Arc::default();
        b.publish(m);
        assert!(b.0.state.lock().retained.is_empty());
    }
    #[test]
    fn shared_and_slow_connections() {
        let b = Broker::default();
        let (a, rx, _) = connect(&b, "1", true);
        let (c, ry, _) = connect(&b, "2", true);
        for id in [a, c] {
            assert!(b.subscribe(id, "$share/group/a/#"))
        }
        for _ in 0..4 {
            assert_eq!(b.publish(Message::new("a", vec![1])).queued, 1)
        }
        assert_eq!((rx.len(), ry.len()), (2, 2));
        assert_eq!(b.publish(Message::new("a", vec![1])).skipped, 1);
    }
    #[test]
    fn late_disconnect_cannot_clear_replacement() {
        let b = Broker::default();
        let (old, rx, _) = connect(&b, "client", true);
        b.subscribe(old, "x");
        let (new, _, present) = connect(&b, "client", false);
        assert!(present && rx.is_closed());
        b.detach(old, false, None);
        assert_eq!(b.subscriptions(new), ["x"]);
        assert_eq!(b.connection_count(), 1);
        assert_eq!(
            b.distribute(Some(old), Message::new("x", vec![1])).queued,
            0
        );
        let (clean, _, present) = connect(&b, "client", true);
        assert!(!present);
        assert!(b.subscriptions(clean).is_empty());
    }
}
