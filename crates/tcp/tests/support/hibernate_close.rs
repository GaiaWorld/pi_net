//! TCP-HIB-CLOSE-20261222、TCP-TLS-CLOSE-20261222。复用 context_lifecycle 的进程（process）
//! 截止和所属运行时（owner runtime）。直接观察连接池（connection pool）构造关闭回调
//! （closed callback）的时点，不替库唤醒或清理。调用方持有的引用在检查前全部归还。

use std::future::Future;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering::SeqCst}};
use std::task::{Context, Wake, Waker};
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, unbounded};
use futures::{channel::oneshot, future::{FutureExt, LocalBoxFuture, poll_fn}};
use pi_tcp::{Socket, SocketAdapter, SocketConfig, SocketDriver, SocketEvent, SocketHandle, Stream,
    connect::TcpSocket, connect_pool::TcpSocketPool, tls_connect::TlsSocket, utils::{Ready, TlsConfig}};

const LIMIT: Duration = Duration::from_secs(3);

/// 真实回环（loopback）流。加密连接（TLS）先完成握手和一字节传输，客户端（client）
/// 保持打开。这样可以单独结束服务端发送方向，稳定验证写入错误而不依赖断开时序。
fn connection<S: Socket + Stream>(tls: bool) -> (S, TcpStream) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let peer = TcpStream::connect_timeout(&listener.local_addr().unwrap(), LIMIT).unwrap();
    peer.set_read_timeout(Some(LIMIT)).unwrap();
    peer.set_write_timeout(Some(LIMIT)).unwrap();
    let (stream, remote) = listener.accept().unwrap();
    let local = stream.local_addr().unwrap();
    stream.set_nonblocking(true).unwrap();
    let config = if tls { super::server_config() } else { TlsConfig::Empty };
    let mut socket = S::new(&local, &remote, None, mio::net::TcpStream::from_std(stream),
        1, 4096, 4096, config);
    if !tls { return (socket, peer); }

    let client = std::thread::spawn(move || {
        let mut stream = rustls::StreamOwned::new(super::tls_client(), peer);
        stream.write_all(&[23]).unwrap();
        stream.flush().unwrap();
        stream.sock
    });
    let start = Instant::now();
    loop {
        assert!(start.elapsed() < LIMIT);
        let size = socket.recv().unwrap();
        if socket.get_interest().unwrap().is_writable() { socket.send().unwrap(); }
        if size != 0 {
            assert_eq!(size, 1);
            return (socket, client.join().unwrap());
        }
        std::thread::yield_now();
    }
}

/// 在接收端直接核实投递次数。两种失败都可能是管道断开（BrokenPipe），还要核对来源。
fn tls_notifications() {
    for fail_write in [false, true] {
        for disconnected in [false, true] {
            for reason in [Ok(()), Err(ErrorKind::ConnectionReset)] {
                let (mut socket, _peer) = connection::<TlsSocket>(true);
                socket.set_token(Some(mio::Token(19)));
                let (tx, rx) = unbounded();
                socket.set_close_listener(Some(tx));
                let receiver = (!disconnected).then_some(rx);
                if fail_write {
                    socket.get_stream_ref().shutdown(Shutdown::Write).unwrap();
                }
                let first = socket.close(reason.map_err(io::Error::from));
                assert!(socket.is_closed());
                if fail_write || disconnected {
                    let error = first.unwrap_err();
                    assert_eq!(error.kind(), ErrorKind::BrokenPipe);
                    if fail_write {
                        assert!(error.to_string().contains("Close tls socket failed"), "{error}");
                    }
                    if fail_write && disconnected {
                        assert!(error.to_string().contains("channel"), "{error}");
                    }
                } else {
                    first.unwrap();
                }
                if let Some(rx) = &receiver {
                    let (token, received) = rx.try_recv().unwrap();
                    assert_eq!(token, mio::Token(19));
                    assert_eq!(received.map_err(|e| e.kind()), reason);
                }
                socket.close(Err(ErrorKind::TimedOut.into())).unwrap();
                if let Some(rx) = receiver { assert!(rx.is_empty()); }
            }
        }
    }
}

/// 只统计已取消等待的通知，不额外持有连接。
struct Count(AtomicUsize);

impl Wake for Count {
    fn wake(self: Arc<Self>) { self.0.fetch_add(1, SeqCst); }
}

type Event<S> = Result<SocketHandle<S>, (SocketHandle<S>, io::Error)>;

/// 直接接入原连接池（connection pool），记录关闭开始、结束及读写任务（task）是否执行。
struct Observer<S: Socket> {
    connected: Sender<SocketHandle<S>>,
    entered: Sender<(usize, Option<ErrorKind>, oneshot::Sender<()>)>,
    finished: Sender<()>,
    notices: Arc<Count>,
    writes: Sender<()>,
    started: Arc<AtomicUsize>,
    close_on_write: bool,
}

impl<S: Socket> SocketAdapter for Observer<S> {
    type Connect = S;

    fn connected(&self, result: Event<S>) -> LocalBoxFuture<'static, ()> {
        self.connected.send(result.map_err(|(_, e)| e).unwrap()).unwrap();
        async {}.boxed_local()
    }

    fn readed(&self, _: Event<S>) -> LocalBoxFuture<'static, ()> {
        async {}.boxed_local()
    }

    /// 记录创建和真正开始执行两个时点。第一项主动关闭时不得继续取第二项。
    fn writed(&self, result: Event<S>) -> LocalBoxFuture<'static, ()> {
        let handle = result.map_err(|(_, e)| e).unwrap();
        let started = self.started.clone();
        let close = self.close_on_write;
        self.writes.send(()).unwrap();
        async move {
            started.fetch_add(1, SeqCst);
            if close { handle.close(Ok(())).unwrap(); }
        }.boxed_local()
    }

    /// 构造时观察通知。通过等待（await）暂缓回调返回，让真实等待者有机会在此期间退出。
    fn closed(&self, result: Event<S>) -> LocalBoxFuture<'static, ()> {
        let (handle, reason) = match result {
            Ok(h) => (h, None),
            Err((h, e)) => (h, Some(e.kind())),
        };
        assert!(handle.is_closed());
        let context = handle.get_context().unwrap();
        let (release, wait) = oneshot::channel();
        self.entered.send((self.notices.0.load(SeqCst), reason, release)).unwrap();
        let done = self.finished.clone();
        async move {
            wait.await.unwrap();
            assert!(Rc::ptr_eq(&context, &handle.get_context().unwrap()));
            done.send(()).unwrap();
        }.boxed_local()
    }

    fn timeouted(&self, _: SocketHandle<S>, _: SocketEvent) -> LocalBoxFuture<'static, ()> {
        async {}.boxed_local()
    }
}

/// 同一连接（connection）的所有推进、关闭和弱引用（Weak）检查都回到所属线程（owner thread）。
/// 从建连起保留同一池到最后一次检查，避免把停止运行时（runtime）当作回收手段。
fn pool_case<S: Socket + Stream>(tls: bool, case: &'static str) {
    let (socket, mut peer) = connection::<S>(tls);
    if case == "write_error" {
        socket.get_stream_ref().shutdown(Shutdown::Write).unwrap();
    }
    let runtime = super::owner_runtime();
    let (accepted, sockets) = unbounded();
    let (connected, handles) = unbounded();
    let (entered, callbacks) = unbounded();
    let (finished, done) = unbounded();
    let (writes, written) = unbounded();
    let notices = Arc::new(Count(AtomicUsize::new(0)));
    let started = Arc::new(AtomicUsize::new(0));
    let mut driver = SocketDriver::new(&[]);
    driver.set_adapter(Observer {
        connected, entered, finished, writes, notices: notices.clone(),
        started: started.clone(), close_on_write: case == "running",
    });
    let pool = TcpSocketPool::new(1, "HibernateClose".into(), sockets, SocketConfig::default()).unwrap();
    accepted.send(socket).unwrap();
    pool.run(runtime.clone(), driver, 16, Some(10)).unwrap();
    let handle = handles.recv_timeout(LIMIT).unwrap();
    let next_write = (case == "running").then(|| handle.clone());

    let (check, ready) = oneshot::channel();
    let (after_close, closed) = oneshot::channel();
    let (counts, observed) = unbounded();
    let owner = runtime.clone();
    let (armed, pending) = unbounded();
    let (returned, results) = unbounded();
    let (resume, resume_rx) = oneshot::channel();
    let (requested, request) = unbounded();
    runtime.send(async move {
        let buffer = Rc::downgrade(&handle.get_read_buffer());
        let context = Rc::downgrade(&handle.get_context().unwrap());
        owner.spawn(async move {
            ready.await.unwrap();
            counts.send((context.strong_count(), buffer.strong_count())).unwrap();
        });

        // 仅关注写就绪（writable），使轮询器（Poll）先取得事件，连接池（connection pool）
        // 在同一轮处理关闭后，已派发的写任务（task）才有机会开始。
        let interest = if case == "late_write" { Ready::OnlyWrite } else { Ready::OnlyRead };
        let new_sleep = || handle.hibernate(handle.clone(), interest.clone()).unwrap();
        let waker = Waker::from(notices);
        let mut cx = Context::from_waker(&waker);
        let mut sleep = new_sleep();
        if case == "wait" || case == "write_error" {
            // 两个独立任务（task）各用自己的唤醒器（Waker），不主动重复推进。
            for mut waiting in [sleep, new_sleep()] {
                let tx = returned.clone();
                let mut first = Some(armed.clone());
                owner.spawn(async move {
                    let outcome = poll_fn(|cx| {
                        let result = Pin::new(&mut waiting).poll(cx);
                        if let Some(first) = first.take() {
                            assert!(result.is_pending());
                            first.send(()).unwrap();
                        }
                        result
                    }).await;
                    tx.send(outcome.map_err(|e| e.kind())).unwrap();
                });
            }
            resume_rx.await.unwrap();
        } else {
            if case != "first" {
                assert!(Pin::new(&mut sleep).poll(&mut cx).is_pending());
            }
            match case {
                "cancel" | "late_write" => {
                    let mut other = new_sleep();
                    assert!(Pin::new(&mut other).poll(&mut cx).is_pending());
                }
                "queued" | "running" => {
                    handle.write_ready([37]).unwrap();
                    resume_rx.await.unwrap();
                    assert!(handle.wakeup(Ok(())));
                    if case == "running" {
                        sleep.await.unwrap();
                        requested.send(Ok(())).unwrap();
                        return;
                    }
                }
                "published" => assert!(handle.wakeup(Ok(()))),
                "specific" | "delayed" => assert!(handle.wakeup(Err(ErrorKind::TimedOut.into()))),
                "first" => (),
                _ => unreachable!(),
            }
            if matches!(case, "first" | "published" | "specific" | "delayed") {
                handle.close(Ok(())).unwrap();
                assert!(handle.is_closed());
                assert!(handle.hibernate(handle.clone(), Ready::OnlyRead).is_none());
                requested.send(Ok(())).unwrap();
                if case == "delayed" { closed.await.unwrap(); }
                let outcome = sleep.now_or_never().expect("closed sleep still pending");
                returned.send(outcome.map_err(|e| e.kind())).unwrap();
                return;
            }
            drop(sleep);
        }
        let reason = if case == "write_error" { Err(ErrorKind::ConnectionReset.into()) } else { Ok(()) };
        requested.send(handle.close(reason).map_err(|e| e.kind())).unwrap();
    });

    if matches!(case, "wait" | "write_error") {
        pending.recv_timeout(LIMIT).unwrap();
        pending.recv_timeout(LIMIT).unwrap();
        resume.send(()).unwrap();
    } else if matches!(case, "queued" | "running") {
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [37]);
        written.recv_timeout(LIMIT).unwrap();
        if let Some(handle) = next_write {
            // 客户端（client）读到第一项后才提交第二项，避免两项被合成一次写入。
            runtime.send(async move { handle.write_ready([38]).unwrap(); });
            peer.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [38]);
            written.recv_timeout(LIMIT).unwrap();
        }
        resume.send(()).unwrap();
    }
    let error = case == "write_error";
    assert_eq!(request.recv_timeout(LIMIT).unwrap(), if error { Err(ErrorKind::BrokenPipe) } else { Ok(()) });
    let (notified, reason, release) = callbacks.recv_timeout(LIMIT).unwrap();
    assert_eq!(reason, error.then_some(ErrorKind::ConnectionReset));
    if case == "delayed" { after_close.send(()).unwrap(); }
    match case {
        "wait" | "write_error" => {
            for _ in 0..2 {
                assert_eq!(results.recv_timeout(LIMIT).unwrap(), Err(ErrorKind::ConnectionAborted));
            }
        }
        "first" | "published" => assert_eq!(results.recv_timeout(LIMIT).unwrap(), Err(ErrorKind::ConnectionAborted)),
        "specific" | "delayed" => assert_eq!(results.recv_timeout(LIMIT).unwrap(), Err(ErrorKind::TimedOut)),
        "cancel" | "late_write" => assert_eq!(notified, 2),
        _ => (),
    }
    release.send(()).unwrap();
    done.recv_timeout(LIMIT).unwrap();
    check.send(()).unwrap();
    assert_eq!(observed.recv_timeout(LIMIT).unwrap(), (0, 0));
    if case == "late_write" { assert!(written.is_empty()); }
    assert_eq!(started.load(SeqCst), usize::from(case == "running"));
    assert!(callbacks.is_empty());
    drop(accepted);
    let _ = runtime.close();
}

/// 每个场景（scenario）独立进程（process），由上层提供总截止。
pub(super) fn run(mode: &str) {
    match mode {
        "hibernate_tcp_cancel" => pool_case::<TcpSocket>(false, "cancel"),
        "hibernate_tls_cancel" => pool_case::<TlsSocket>(true, "cancel"),
        "hibernate_late_write" => pool_case::<TlsSocket>(true, "late_write"),
        "hibernate_tcp_wait" => pool_case::<TcpSocket>(false, "wait"),
        "hibernate_tls_wait" => pool_case::<TlsSocket>(true, "wait"),
        "hibernate_first" => pool_case::<TcpSocket>(false, "first"),
        "hibernate_published" => pool_case::<TcpSocket>(false, "published"),
        "hibernate_specific" => pool_case::<TlsSocket>(true, "specific"),
        "hibernate_delayed" => pool_case::<TlsSocket>(true, "delayed"),
        "hibernate_queued" => pool_case::<TcpSocket>(false, "queued"),
        "hibernate_running" => pool_case::<TcpSocket>(false, "running"),
        "hibernate_notifications" => tls_notifications(),
        "hibernate_write_error" => pool_case::<TlsSocket>(true, "write_error"),
        _ => unreachable!(),
    }
}

/// 已取消的等待在构造关闭回调（closed callback）前得到通知，随后不再保留连接。
#[test]
fn test_cancelled() {
    super::run_child("hibernate_tcp_cancel");
    super::run_child("hibernate_tls_cancel");
}

/// 加密连接（TLS）的写就绪事件在关闭后才被处理，不得再构造或执行写回调（callback）。
#[test]
fn test_late_write() { super::run_child("hibernate_late_write"); }

/// 两名实际等待者不依赖关闭回调（closed callback）返回。
#[test]
fn test_waiting() {
    super::run_child("hibernate_tcp_wait");
    super::run_child("hibernate_tls_wait");
}

/// 首次推进前已经关闭，等待直接得到连接已中止（ConnectionAborted）。
#[test]
fn test_first_poll() { super::run_child("hibernate_first"); }
/// 唤醒（wakeup）已受理，但事件尚未恢复时关闭。
#[test]
fn test_published() { super::run_child("hibernate_published"); }
/// 已发布的超时（TimedOut）在注销前后都要保留。
#[test]
fn test_specific_error() {
    super::run_child("hibernate_specific");
    super::run_child("hibernate_delayed");
}

/// 积压写任务（task）在关闭时释放，不开始执行。
#[test]
fn test_queued() { super::run_child("hibernate_queued"); }
/// 第一项触发关闭，已排队的第二项不得执行。
#[test]
fn test_running() { super::run_child("hibernate_running"); }

/// 加密连接（TLS）无休眠时，独立核对首次通知、两种失败及重复关闭。
#[test]
fn test_notifications() { super::run_child("hibernate_notifications"); }
/// 通知写失败时仍解除休眠（Hibernate），保留首次关闭原因。
#[test]
fn test_write_error() { super::run_child("hibernate_write_error"); }
