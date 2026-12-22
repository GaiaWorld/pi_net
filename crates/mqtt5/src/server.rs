//! Socket callbacks only borrow pi_net buffers on the owning thread.
//! An independent task owns the protocol state for the entire connection.
use super::{protocol::Wire, *};
use futures::{
    executor::ThreadPool,
    future::{FutureExt, LocalBoxFuture},
};
use pi_async_rt::rt::serial::AsyncRuntimeBuilder;
use std::{
    io::{Error, Result},
    net::IpAddr,
};
use tcp::{
    AsyncService, Socket, SocketConfig, SocketEvent, SocketHandle, SocketStatus, Stream,
    connect::TcpSocket,
    server::{PortsAdapterFactory, SocketListener},
    tls_connect::TlsSocket,
};
use ws::{
    connect::WsSocket,
    server::WebsocketListener,
    utils::{ChildProtocol, WsFrameType, WsSession},
};

pub struct Listeners {
    pub ip: IpAddr,
    pub tcp: Option<u16>,
    pub ws: Option<u16>,
    pub tls: Option<TlsConfig>,
}
pub struct Server {
    stop: Option<Box<dyn FnOnce() + Send>>,
    broker: Broker,
}
impl Server {
    pub fn bind(broker: Broker, listeners: Listeners) -> Result<Self> {
        let Listeners { ip, tcp, ws, tls } = listeners;
        let config = &broker.0.config;
        if tcp == ws
            || tcp == Some(0)
            || ws == Some(0)
            || config.queue == 0
            || config.max_packet < 16
            || config.max_packet > 268435455
            || config.timeout.is_zero()
        {
            return Err(Error::other("invalid MQTT listener or limits"));
        }
        let ports = tcp.into_iter().chain(ws).collect::<Vec<_>>();
        let pool = ThreadPool::builder()
            .pool_size(2)
            .name_prefix("mqtt-")
            .create()?;
        let adapter = Adapter {
            pool: pool.clone(),
            broker: broker.clone(),
            inputs: Default::default(),
        };
        let stop = if let Some(tls) = tls {
            let ports = ports
                .into_iter()
                .map(|p| (p, tls.clone()))
                .collect::<Vec<_>>();
            listen::<TlsSocket>(
                adapter,
                tcp,
                ws,
                SocketConfig::with_tls(&ip.to_string(), &ports),
            )?
        } else {
            listen::<TcpSocket>(adapter, tcp, ws, SocketConfig::new(&ip.to_string(), &ports))?
        };
        let b = broker.clone();
        pool.spawn_ok(async move {
            loop {
                async_io::Timer::after(Duration::from_millis(100)).await;
                if b.0.state.lock().stopped {
                    break;
                }
                b.tick().await;
            }
        });
        Ok(Self {
            broker,
            stop: Some(stop),
        })
    }
    pub fn shutdown(&mut self) {
        if let Some(stop) = self.stop.take() {
            {
                let mut state = self.broker.0.state.lock();
                state.stopped = true;
                for s in state.sessions.values() {
                    if let Some(p) = &s.peer {
                        p.tx.close();
                    }
                }
            }
            stop();
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown()
    }
}
fn listen<S: Socket + Stream + Send>(
    a: Adapter,
    tcp: Option<u16>,
    ws: Option<u16>,
    mut config: SocketConfig,
) -> Result<Box<dyn FnOnce() + Send>> {
    let mut factory = PortsAdapterFactory::<S>::new();
    if let Some(p) = tcp {
        factory.bind(p, Box::new(a.clone()));
    }
    if let Some(p) = ws {
        factory.bind(
            p,
            Box::new(WebSocket {
                inner: WebsocketListener::with_protocol(Arc::new(a.clone())),
                adapter: a.clone(),
            }),
        );
    }
    config.set_option(16384, 16384, 16384, 16);
    let rt = AsyncRuntimeBuilder::default_local_thread(Some("mqtt-io"), None);
    let listener = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        SocketListener::bind(
            vec![rt],
            factory,
            config,
            64,
            2 * 1024 * 1024,
            128,
            16,
            4096,
            4096,
            Some(5),
        )
    }))
    .map_err(|_| Error::other("pi_tcp could not bind MQTT listener"))??;
    Ok(Box::new(move || {
        a.inputs.lock().clear();
        listener.close(Ok(()));
    }))
}
impl<S: Socket> Wire for SocketHandle<S> {
    fn write(&self, b: Vec<u8>) -> Result<()> {
        self.write_ready(b)
    }
    fn close(&self) {
        let _ = self.close(Ok(()));
    }
}
impl<S: Socket> Wire for WsSocket<S> {
    fn write(&self, b: Vec<u8>) -> Result<()> {
        self.send(WsFrameType::Binary, b)
    }
    fn close(&self) {
        let _ = self.close(Ok(()));
    }
}
// Wait for the pool's writable callback before handing it more packets.
// pi_tcp can coalesce or partially write a packet. This is a progress
// notification, never an acknowledgment from the MQTT client.
struct Channels {
    input: Sender<Vec<u8>>,
    writable: Sender<()>,
}
async fn writer(
    wire: Box<dyn Wire>,
    packets: async_channel::Receiver<Vec<u8>>,
    progress: async_channel::Receiver<()>,
) {
    while let Ok(bytes) = packets.recv().await {
        while progress.try_recv().is_ok() {}
        if wire.write(bytes).is_err() {
            break;
        }
        let notified = futures::select! {
        value=progress.recv().fuse()=>value.is_ok(),
        _=async_io::Timer::after(Duration::from_secs(3)).fuse()=>false,
        };
        if !notified {
            break;
        }
    }
    wire.close();
}
#[derive(Clone)]
struct Adapter {
    pool: ThreadPool,
    broker: Broker,
    inputs: Arc<Mutex<HashMap<usize, Channels>>>,
}
impl Adapter {
    fn open<S: Socket>(&self, h: SocketHandle<S>, websocket: bool) -> Result<()> {
        let mut inputs = self.inputs.lock();
        if inputs.len() >= self.broker.0.config.max_connections
            || self.broker.0.state.lock().stopped
        {
            return Err(Error::other("MQTT unavailable"));
        }
        let (tx, rx) = async_channel::bounded(self.broker.0.config.queue);
        let info = Connection {
            id: Id::new_v4(),
            client: String::new(),
            version: Version::V5,
            websocket,
            secure: h.is_security(),
            remote: h.get_remote().to_string(),
        };
        let (writable, progress) = async_channel::bounded(1);
        let (send, packets) = async_channel::bounded(self.broker.0.config.queue);
        inputs.insert(
            h.get_uid(),
            Channels {
                input: tx,
                writable,
            },
        );
        let wire: Box<dyn Wire> = if websocket {
            Box::new(WsSocket::new(h, 0))
        } else {
            Box::new(h)
        };
        self.pool.spawn_ok(writer(wire, packets, progress));
        self.pool
            .spawn_ok(protocol::run(self.broker.clone(), info, send, rx));
        Ok(())
    }
    fn written(&self, id: usize) {
        if let Some(c) = self.inputs.lock().get(&id) {
            let _ = c.writable.try_send(());
        }
    }
    fn input(&self, id: usize, b: Vec<u8>) -> Result<()> {
        if b.len() <= self.broker.0.config.max_packet as usize + 16384
            && self
                .inputs
                .lock()
                .get(&id)
                .is_some_and(|q| q.input.try_send(b).is_ok())
        {
            Ok(())
        } else {
            Err(Error::other("MQTT input buffer unavailable"))
        }
    }
}
type F = LocalBoxFuture<'static, ()>;
type WR = LocalBoxFuture<'static, Result<()>>;
impl<S: Socket> AsyncService<S> for Adapter {
    fn handle_connected(&self, h: SocketHandle<S>, s: SocketStatus) -> F {
        if matches!(s, SocketStatus::Connected(Ok(_)))
            && let Err(e) = self.open(h.clone(), false)
        {
            let _ = h.close(Err(e));
        }
        async {}.boxed_local()
    }
    fn handle_readed(&self, h: SocketHandle<S>, s: SocketStatus) -> F {
        if let SocketStatus::Readed(Ok(_)) = s {
            let buf = h.get_read_buffer();
            // SAFETY: pi_tcp invokes this callback on the owning pool. No await or
            // re-entry occurs while borrowing the buffer. Only owned bytes leave it.
            let data = unsafe { (&mut *buf.get()).as_mut().map(|b| b.split().to_vec()) };
            if let Some(b) = data
                && let Err(e) = self.input(h.get_uid(), b)
            {
                let _ = h.close(Err(e));
            }
        }
        async {}.boxed_local()
    }
    fn handle_writed(&self, h: SocketHandle<S>, _: SocketStatus) -> F {
        self.written(h.get_uid());
        async {}.boxed_local()
    }
    fn handle_closed(&self, h: SocketHandle<S>, _: SocketStatus) -> F {
        self.inputs.lock().remove(&h.get_uid());
        async {}.boxed_local()
    }
    fn handle_timeouted(&self, _: SocketHandle<S>, _: SocketStatus) -> F {
        async {}.boxed_local()
    }
}
impl<S: Socket> ChildProtocol<S> for Adapter {
    fn protocol_name(&self) -> &str {
        "mqtt"
    }
    fn is_strict(&self) -> bool {
        false
    }
    fn handshake_protocol(
        &self,
        h: SocketHandle<S>,
        _: &httparse::Request,
        proto: &Vec<&str>,
    ) -> Result<()> {
        if !proto.contains(&"mqtt") {
            return Err(Error::other("requires mqtt"));
        }
        self.open(h, true)
    }
    fn decode_protocol(&self, h: WsSocket<S>, s: &mut WsSession) -> WR {
        let r = if matches!(s.get_type(), WsFrameType::Binary) {
            self.input(h.get_uid(), s.pop_msg())
        } else {
            Err(Error::other("MQTT requires binary frames"))
        };
        async move { r }.boxed_local()
    }
    fn close_protocol(&self, h: WsSocket<S>, _: WsSession, _: Result<()>) -> F {
        self.inputs.lock().remove(&h.get_uid());
        async {}.boxed_local()
    }
    fn protocol_timeout(&self, _: WsSocket<S>, _: &mut WsSession, _: SocketEvent) -> WR {
        async { Ok(()) }.boxed_local()
    }
}

// pi_ws owns the upgrade and frame processing. Observe transport progress
// at the AsyncService boundary, which ChildProtocol does not expose.
struct WebSocket<S: Socket> {
    inner: WebsocketListener<S>,
    adapter: Adapter,
}
impl<S: Socket> AsyncService<S> for WebSocket<S> {
    fn handle_connected(&self, h: SocketHandle<S>, s: SocketStatus) -> F {
        self.inner.handle_connected(h, s)
    }
    fn handle_readed(&self, h: SocketHandle<S>, s: SocketStatus) -> F {
        self.inner.handle_readed(h, s)
    }
    fn handle_writed(&self, h: SocketHandle<S>, s: SocketStatus) -> F {
        self.adapter.written(h.get_uid());
        self.inner.handle_writed(h, s)
    }
    fn handle_timeouted(&self, h: SocketHandle<S>, s: SocketStatus) -> F {
        self.inner.handle_timeouted(h, s)
    }
    fn handle_closed(&self, h: SocketHandle<S>, s: SocketStatus) -> F {
        self.adapter.inputs.lock().remove(&h.get_uid());
        self.inner.handle_closed(h, s)
    }
}
