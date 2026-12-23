use super::*;
use super::{Connection, Version};
use async_channel::Receiver;
use async_io::Timer;
use futures::{FutureExt, select, stream::FuturesOrdered};
use mqtt_protocol_core::mqtt::{
    self,
    common::Cursor,
    connection::{ConnectionOptions, Event as E, TimerKind},
    packet::{self, Packet as P, Qos, v3_1_1 as v4, v5_0 as v5},
    prelude::*,
    result_code::*,
};
type Engine = mqtt::Connection<mqtt::role::Server>;
pub(super) trait Wire: Send {
    fn write(&self, b: Vec<u8>) -> std::io::Result<()>;
    fn close(&self);
}
type Reviews = FuturesOrdered<BoxFuture<'static, (Decision, Message)>>;
struct Client {
    reviews: Reviews,
    broker: Broker,
    info: Connection,
    engine: Engine,
    wire: Sender<Vec<u8>>,
    tx: Sender<Delivery>,
    online: bool,
    done: bool,
    normal: bool,
    expiry: Option<u32>,
    deadline: Option<Instant>,
}
fn message(topic: &str, payload: &[u8], retain: bool, props: &[Property]) -> Message {
    let mut m = Message::new(topic, payload);
    m.retain = retain;
    for p in props {
        match p {
            Property::ResponseTopic(v) => m.response_topic = Some(v.val().into()),
            Property::CorrelationData(v) => m.correlation = Some(v.val().into()),
            Property::UserProperty(v) => m.properties.push((v.key().into(), v.val().into())),
            Property::ContentType(v) => m.content_type = Some(v.val().into()),
            Property::MessageExpiryInterval(v) => m.expires = Some(after(v.val())),
            Property::PayloadFormatIndicator(_) => m.format = Some(p.clone()),
            _ => {}
        }
    }
    m
}
fn will(
    topic: Option<&str>,
    payload: Option<&[u8]>,
    retain: bool,
    props: &[Property],
) -> Option<Will> {
    let mut w = Will {
        message: message(topic?, payload.unwrap_or_default(), retain, props),
        delay: 0,
        lifetime: None,
    };
    for p in props {
        match p {
            Property::WillDelayInterval(v) => w.delay = v.val(),
            Property::MessageExpiryInterval(v) => w.lifetime = Some(v.val()),
            _ => {}
        }
    }
    Some(w)
}
struct Login {
    clean: bool,
    credentials: Credentials,
    will: Option<Will>,
    expiry: u32,
    qos: bool,
}
impl Client {
    fn events(&mut self, events: Vec<E>) -> Option<P> {
        let mut received = None;
        for e in events {
            match e {
                E::RequestSendPacket { packet, .. } => {
                    if self.wire.try_send(packet.to_continuous_buffer()).is_err() {
                        self.done = true
                    }
                }
                E::RequestTimerReset {
                    kind: TimerKind::PingreqRecv,
                    duration_ms,
                } => self.deadline = Some(Instant::now() + Duration::from_millis(duration_ms)),
                E::RequestTimerCancel(TimerKind::PingreqRecv) => self.deadline = None,
                E::NotifyPacketReceived(p) => received = Some(p),
                E::RequestClose => self.done = true,
                E::NotifyError(_) => self.done = true,
                _ => {}
            }
        }
        received
    }
    async fn login(&mut self, l: Login) {
        let assigned = self.info.client.is_empty();
        if assigned {
            self.info.client = Id::new_v4().simple().to_string()
        }
        let mut reason = ConnectReasonCode::NotAuthorized;
        let mut present = false;
        if l.qos {
            reason = ConnectReasonCode::QosNotSupported
        } else if assigned && !l.clean && self.info.version == Version::V311 {
            reason = ConnectReasonCode::ClientIdentifierNotValid
        } else if l
            .will
            .as_ref()
            .is_none_or(|w| validate_topic(&w.message.topic).is_ok())
        {
            let b = self.broker.clone();
            let auth = b.0.hooks.connect(
                &self.info,
                l.credentials,
                l.will.as_ref().map(|w| &w.message),
            );
            let principal =
                select! {v=auth.fuse()=>v,_=Timer::after(b.0.config.timeout).fuse()=>None};
            if let Some(principal) = principal {
                let peer = Peer {
                    active: false,
                    info: self.info.clone(),
                    tx: self.tx.clone(),
                    expiry: l.expiry,
                    will: l.will,
                };
                if let Some((resumed, will)) = b.attach(peer, l.clean, principal) {
                    self.online = true;
                    present = resumed;
                    reason = ConnectReasonCode::Success;
                    // Re-check inherited subscriptions before exposing a resumed session.
                    if resumed {
                        for f in b.subscriptions(self.info.id) {
                            if !b.0.hooks.subscribe(&self.info, &f) {
                                b.delete(self.info.id, &f, false);
                                b.delete(self.info.id, &f, true);
                            }
                        }
                    }
                    if let Some((c, w)) = will {
                        b.fire(c, w).await
                    }
                }
            }
        }
        let events = if self.info.version == Version::V311 {
            self.engine.checked_send(
                v4::Connack::builder()
                    .session_present(present)
                    .return_code(if self.online {
                        ConnectReturnCode::Accepted
                    } else if assigned && !l.clean {
                        ConnectReturnCode::IdentifierRejected
                    } else {
                        ConnectReturnCode::NotAuthorized
                    })
                    .build()
                    .unwrap(),
            )
        } else {
            let mut props = vec![];
            if self.online {
                props.push(packet::MaximumQos::new(0).unwrap().into());
                props.push(packet::TopicAliasMaximum::new(32).unwrap().into());
                props.push(
                    packet::MaximumPacketSize::new(self.broker.0.config.max_packet)
                        .unwrap()
                        .into(),
                );
                if assigned {
                    props.push(
                        packet::AssignedClientIdentifier::new(self.info.client.clone())
                            .unwrap()
                            .into(),
                    );
                }
            }
            self.engine.checked_send(
                v5::Connack::builder()
                    .session_present(present)
                    .reason_code(reason)
                    .props(props)
                    .build()
                    .unwrap(),
            )
        };
        self.events(events);
        if !self.online || self.done || !self.broker.activate(&self.info) {
            self.done = true
        }
    }
    fn deliver(&mut self, d: Delivery) -> Result<(), MqttError> {
        if d.valid.as_ref().is_some_and(|check| !check()) {
            return Ok(());
        }
        let m = d.msg;
        if m.expired() {
            return Ok(());
        }
        let events = if self.info.version == Version::V311 {
            self.engine.checked_send(
                v4::Publish::builder()
                    .topic_name(m.topic)?
                    .payload(m.payload.to_vec())
                    .retain(m.retain)
                    .qos(Qos::AtMostOnce)
                    .build()?,
            )
        } else {
            let mut props = Vec::new();
            if let Some(t) = m.response_topic {
                props.push(packet::ResponseTopic::new(t)?.into())
            }
            if let Some(c) = m.correlation {
                props.push(packet::CorrelationData::new(c)?.into())
            }
            if let Some(c) = m.content_type {
                props.push(packet::ContentType::new(c)?.into())
            }
            if let Some(p) = m.format {
                props.push(p)
            }
            if let Some(end) = m.expires {
                props.push(
                    packet::MessageExpiryInterval::new(
                        end.saturating_duration_since(Instant::now())
                            .as_secs()
                            .max(1) as u32,
                    )?
                    .into(),
                )
            }
            for (k, v) in m.properties {
                props.push(packet::UserProperty::new(k, v)?.into())
            }
            for id in d.ids {
                props.push(packet::SubscriptionIdentifier::new(id)?.into())
            }
            self.engine.checked_send(
                v5::Publish::builder()
                    .topic_name(m.topic)?
                    .payload(m.payload.to_vec())
                    .props(props)
                    .retain(m.retain)
                    .qos(Qos::AtMostOnce)
                    .build()?,
            )
        };
        self.events(events);
        Ok(())
    }
    async fn publish(&mut self, m: Message, qos: Qos) {
        if qos != Qos::AtMostOnce {
            if self.info.version == Version::V5 {
                let e = self.engine.checked_send(
                    v5::Disconnect::builder()
                        .reason_code(DisconnectReasonCode::QosNotSupported)
                        .build()
                        .unwrap(),
                );
                self.events(e);
            }
            self.done = true;
            return;
        }
        if validate_topic(&m.topic).is_err() {
            self.done = true;
            return;
        }
        let b = &self.broker;
        let check = b.0.hooks.publish(b, &self.info, &m, false);
        // A slow audit must not delay PINGREQ or other socket traffic. Only
        // forwarding waits for earlier decisions on this connection.
        let timeout = Timer::after(b.0.config.timeout);
        let mut review = async move {
            let result = select! {v=check.fuse()=>v,_=timeout.fuse()=>Decision::Reject};
            (result, m)
        }
        .boxed();
        if self.reviews.is_empty()
            && let Some((result, msg)) = review.as_mut().now_or_never()
        {
            if result == Decision::Forward {
                b.distribute(Some(self.info.id), msg);
            }
        } else if self.reviews.len() < b.0.config.queue {
            self.reviews.push_back(review);
        } else {
            self.done = true
        }
    }
    async fn receive(&mut self, p: P) {
        let id = self.info.id;
        let mut retained = vec![];
        let events = match p {
            P::V3_1_1Connect(p) => {
                self.info.client = p.client_id().into();
                self.info.version = Version::V311;
                self.login(Login {
                    clean: p.clean_session(),
                    credentials: Credentials {
                        user: p.user_name().map(Into::into),
                        password: p.password().map(Into::into),
                    },
                    will: will(p.will_topic(), p.will_payload(), p.will_retain(), &[]),
                    expiry: if p.clean_session() { 0 } else { u32::MAX },
                    qos: p.will_qos() != Qos::AtMostOnce,
                })
                .await;
                return;
            }
            P::V5_0Connect(p) => {
                self.info.client = p.client_id().into();
                self.info.version = Version::V5;
                let mut expiry = 0;
                for prop in p.props() {
                    if let Property::SessionExpiryInterval(e) = prop {
                        expiry = e.val()
                    }
                }
                self.login(Login {
                    clean: p.clean_start(),
                    credentials: Credentials {
                        user: p.user_name().map(Into::into),
                        password: p.password().map(Into::into),
                    },
                    will: will(
                        p.will_topic(),
                        p.will_payload(),
                        p.will_retain(),
                        &p.will_props,
                    ),
                    expiry,
                    qos: p.will_qos() != Qos::AtMostOnce,
                })
                .await;
                return;
            }
            _ if !self.online || self.tx.is_closed() => {
                self.done = true;
                return;
            }
            P::V3_1_1Publish(p) => {
                self.publish(
                    message(p.topic_name(), p.payload().as_slice(), p.retain(), &[]),
                    p.qos(),
                )
                .await;
                return;
            }
            P::V5_0Publish(p) => {
                self.publish(
                    message(
                        p.topic_name(),
                        p.payload().as_slice(),
                        p.retain(),
                        p.props(),
                    ),
                    p.qos(),
                )
                .await;
                return;
            }
            P::V3_1_1Subscribe(p) => {
                let codes = p
                    .entries()
                    .iter()
                    .map(|entry| {
                        let sub = Sub {
                            filter: entry.topic_filter().to_owned(),
                            ..Default::default()
                        };
                        if let Some(d) = self.broker.add(id, sub) {
                            retained.extend(d);
                            SubackReturnCode::SuccessMaximumQos0
                        } else {
                            SubackReturnCode::Failure
                        }
                    })
                    .collect::<Vec<_>>();
                self.engine.checked_send(
                    v4::Suback::builder()
                        .packet_id(p.packet_id())
                        .return_codes(codes)
                        .build()
                        .unwrap(),
                )
            }
            P::V5_0Subscribe(p) => {
                let identifier = p.props().iter().find_map(|v| {
                    if let Property::SubscriptionIdentifier(i) = v {
                        Some(i.val())
                    } else {
                        None
                    }
                });
                let codes = p
                    .entries()
                    .iter()
                    .map(|entry| {
                        let opt = entry.sub_opts();
                        let sub = Sub {
                            filter: entry.topic_filter().into(),
                            managed: false,
                            no_local: opt.nl(),
                            as_published: opt.rap(),
                            handling: opt.rh() as u8,
                            identifier,
                        };
                        if let Some(d) = self.broker.add(id, sub) {
                            retained.extend(d);
                            SubackReasonCode::GrantedQos0
                        } else {
                            SubackReasonCode::NotAuthorized
                        }
                    })
                    .collect::<Vec<_>>();
                self.engine.checked_send(
                    v5::Suback::builder()
                        .packet_id(p.packet_id())
                        .reason_codes(codes)
                        .build()
                        .unwrap(),
                )
            }
            P::V3_1_1Unsubscribe(p) => {
                for entry in p.entries() {
                    self.broker.delete(id, entry.as_str(), false);
                }
                self.engine.checked_send(
                    v4::Unsuback::builder()
                        .packet_id(p.packet_id())
                        .build()
                        .unwrap(),
                )
            }
            P::V5_0Unsubscribe(p) => {
                let codes = p
                    .entries()
                    .iter()
                    .map(|f| {
                        if self.broker.delete(id, f.as_str(), false) {
                            UnsubackReasonCode::Success
                        } else {
                            UnsubackReasonCode::NoSubscriptionExisted
                        }
                    })
                    .collect::<Vec<_>>();
                self.engine.checked_send(
                    v5::Unsuback::builder()
                        .packet_id(p.packet_id())
                        .reason_codes(codes)
                        .build()
                        .unwrap(),
                )
            }
            P::V3_1_1Disconnect(_) => {
                self.normal = true;
                self.done = true;
                return;
            }
            P::V5_0Disconnect(p) => {
                self.normal =
                    p.reason_code() != Some(DisconnectReasonCode::DisconnectWithWillMessage);
                for prop in p.props.iter().flatten() {
                    if let Property::SessionExpiryInterval(e) = prop {
                        self.expiry = Some(e.val())
                    }
                }
                self.done = true;
                return;
            }
            _ => return,
        };
        self.events(events);
        for d in retained {
            if self.done {
                break;
            }
            let _ = self.deliver(d);
        }
    }
}
pub(super) async fn run(
    broker: Broker,
    info: Connection,
    wire: Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
) {
    let config = &broker.0.config;
    let (tx, out) = async_channel::bounded(config.queue);
    let mut engine = Engine::with_options(
        mqtt::Version::Undetermined,
        ConnectionOptions::new().maximum_packet_size_recv(config.max_packet),
    );
    engine.set_auto_ping_response(true);
    let first = Instant::now() + config.timeout;
    let mut c = Client {
        reviews: Reviews::new(),
        broker,
        info,
        engine,
        wire,
        tx,
        online: false,
        done: false,
        normal: false,
        expiry: None,
        deadline: None,
    };
    while !c.done && !c.tx.is_closed() {
        let deadline = if c.online { c.deadline } else { Some(first) };
        let timeout = async move {
            if let Some(t) = deadline {
                Timer::at(t).await;
            } else {
                futures::future::pending::<()>().await
            }
        }
        .fuse();
        futures::pin_mut!(timeout);
        let waiting = !c.reviews.is_empty();
        let decision = if waiting {
            futures::future::Either::Left(futures::StreamExt::next(&mut c.reviews))
        } else {
            futures::future::Either::Right(futures::future::pending())
        };
        select! {
        result=decision.fuse()=>if let Some((Decision::Forward,msg))=result{c.broker.distribute(Some(c.info.id),msg);},
        data=rx.recv().fuse()=>{
        let Ok(data)=data else{break};
        let mut cur=Cursor::new(data.as_slice());
        while !cur.remaining_slice().is_empty()&&!c.done&&!c.tx.is_closed(){
        let pos=cur.position();
        let events=c.engine.recv(&mut cur);
        if let Some(p)=c.events(events){c.receive(p).await;}
        if cur.position()==pos{c.done=true}
        }
        },
        item=out.recv().fuse()=>{if let Ok(d)=item{let _=c.deliver(d);}else{break}},
        _=timeout=>{
        if c.online{let events=c.engine.notify_timer_fired(TimerKind::PingreqRecv);c.events(events);}
        break
        }
        }
    }
    c.engine.notify_closed();
    c.broker.detach(c.info.id, c.normal, c.expiry);
    drop(c.wire);
}
