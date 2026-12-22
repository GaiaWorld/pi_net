#![allow(warnings)]
#![doc(html_no_source)]
#![feature(is_some_and)]
#![feature(io_slice_advance)]

use std::mem;
use std::ptr;
use std::rc::Rc;
use std::task::Waker;
use std::thread::{self, ThreadId};
use std::str::FromStr;
use std::future::Future;
use std::cell::{RefCell, UnsafeCell};
use std::any::{Any, TypeId};
use std::result::Result as GenResult;
use std::io::{Error, Result, ErrorKind};
use std::sync::{Arc, OnceLock, atomic::{AtomicBool, Ordering}};
use std::net::{SocketAddr, IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::AtomicUsize;

use futures::future::LocalBoxFuture;
use crossbeam_channel::Sender;
use mio::{Token, Interest, Poll,
          net::TcpStream};
use bytes::BytesMut;
use log::debug;

use pi_async_rt::rt::{serial::AsyncValue,
                      serial_local_thread::LocalTaskRuntime};
use pi_hash::XHashMap;

#[macro_use]
extern crate lazy_static;

pub mod acceptor;
pub mod connect;
pub mod tls_connect;
pub mod connect_pool;
pub mod server;
pub mod utils;

#[cfg(test)]
#[path = "context_binding_checks.rs"]
mod context_binding_checks;

use utils::{TlsConfig, SocketContext, Hibernate, Ready};

///
/// 默认的ipv4地址
///
pub const DEFAULT_TCP_IP_V4: &str = "0.0.0.0";

///
/// 默认的ipv6地址
///
pub const DEFAULT_TCP_IP_V6: &str = "::";

///
/// 默认的Tcp端口
///
pub const DEFAULT_TCP_PORT: u16 = 38080;

///
/// 默认缓冲区大小，16KB
///
pub const DEFAULT_BUFFER_SIZE: usize = 16384;

///
/// Tcp连接事件适配器
///
pub trait SocketAdapter: Send + Sync + 'static {
    type Connect: Socket;   //保证外部只可以操作Socket，而无法操作Stream

    /// 已连接
    fn connected(&self,
                 result: GenResult<SocketHandle<Self::Connect>, (SocketHandle<Self::Connect>, Error)>) -> LocalBoxFuture<'static, ()>;

    /// 已读
    fn readed(&self,
              result: GenResult<SocketHandle<Self::Connect>, (SocketHandle<Self::Connect>, Error)>) -> LocalBoxFuture<'static, ()>;

    /// 已写
    fn writed(&self,
              result: GenResult<SocketHandle<Self::Connect>, (SocketHandle<Self::Connect>, Error)>) -> LocalBoxFuture<'static, ()>;

    /// 已关闭
    fn closed(&self,
              result: GenResult<SocketHandle<Self::Connect>, (SocketHandle<Self::Connect>, Error)>) -> LocalBoxFuture<'static, ()>;

    /// 已超时
    fn timeouted(&self,
                 handle: SocketHandle<Self::Connect>,
                 event: SocketEvent) -> LocalBoxFuture<'static, ()>;
}

///
/// Tcp连接适配器工厂
///
pub trait SocketAdapterFactory {
    type Connect: Socket;
    type Adapter: SocketAdapter<Connect = Self::Connect>;

    //获取Tcp连接适配器实例
    fn get_instance(&self) -> Self::Adapter;
}

/*
* Tcp连接通用选项
*/
#[derive(Clone)]
pub struct SocketOption {
    pub recv_buffer_size:       usize,  //Socket接收缓冲大小，单位字节
    pub send_buffer_size:       usize,  //Socket发送缓冲大小，单位字节
    pub read_buffer_capacity:   usize,  //Socket读缓冲容量，单位字节
    pub write_buffer_capacity:  usize,  //Socket写缓冲容量，单位次
}

impl Default for SocketOption {
    fn default() -> Self {
        SocketOption {
            recv_buffer_size:       DEFAULT_BUFFER_SIZE, //默认的Socket接收缓冲大小，16KB
            send_buffer_size:       DEFAULT_BUFFER_SIZE, //默认的Socket发送缓冲大小，16KB
            read_buffer_capacity:   DEFAULT_BUFFER_SIZE, //默认的Socket读缓冲容量，16KB
            write_buffer_capacity:  16,                  //默认的Socket写缓冲次数，16次
        }
    }
}

///
/// Tcp连接配置
///
#[derive(Clone)]
pub enum SocketConfig {
    Raw(Vec<u16>, SocketOption),                            //非安全的tcp连接共享配置，可以同时在ipv4和ipv6上，绑定相同port
    Tls(Vec<(u16, TlsConfig)>, SocketOption),               //安全的tcp连接共享配置，可以同时在ipv4和ipv6上，绑定相同的port
    RawIpv4(IpAddr, Vec<u16>, SocketOption),                //非安全的tcp连接兼容配置，兼容ipv4和ipv4映射的ipv6
    TlsIpv4(IpAddr, Vec<(u16, TlsConfig)>, SocketOption),   //安全的tcp连接兼容配置，兼容ipv4和ipv4映射的ipv6
    RawIpv6(Ipv6Addr, Vec<u16>, SocketOption),              //非安全的tcp连接ipv6独占配置，可以与兼容的ipv4配置，绑定相同port
    TlsIpv6(Ipv6Addr, Vec<(u16, TlsConfig)>, SocketOption), //安全的tcp连接ipv6独占配置，可以与兼容的ipv4配置，绑定相同port
}

impl Default for SocketConfig {
    fn default() -> Self {
        SocketConfig::new(DEFAULT_TCP_IP_V4, &[DEFAULT_TCP_PORT])
    }
}

impl SocketConfig {
    /// 建一个指定ip和端口的Tcp连接兼容配置
    pub fn new(ip: &str, port: &[u16]) -> Self {
        if ip == DEFAULT_TCP_IP_V6 {
            //在本地ipv4和ipv6地址上绑定相同的port
            SocketConfig::Raw(port.to_vec(), SocketOption::default())
        } else {
            //在指定的本地地址上绑定port
            let addr: IpAddr;
            if let Ok(r) = Ipv4Addr::from_str(ip) {
                addr = IpAddr::V4(r);
            } else {
                if let Ok(r) = Ipv6Addr::from_str(ip) {
                    addr = IpAddr::V6(r);
                } else {
                    panic!("invalid ip");
                }
            }

            SocketConfig::RawIpv4(addr, port.to_vec(), SocketOption::default())
        }
    }

    /// 构建一个指定ip、端口和TLS配置的Tcp连接兼容配置
    pub fn with_tls(ip: &str, port: &[(u16, TlsConfig)]) -> Self {
        if ip == DEFAULT_TCP_IP_V6 {
            //在本地ipv4和ipv6地址上绑定相同的port
            SocketConfig::Tls(port.to_vec(), SocketOption::default())
        } else {
            //在指定的本地地址上绑定port
            let addr: IpAddr;
            if let Ok(r) = Ipv4Addr::from_str(ip) {
                addr = IpAddr::V4(r);
            } else {
                if let Ok(r) = Ipv6Addr::from_str(ip) {
                    addr = IpAddr::V6(r);
                } else {
                    panic!("invalid ip");
                }
            }

            SocketConfig::TlsIpv4(addr, port.to_vec(), SocketOption::default())
        }
    }

    /// 将地址转换为ipv6
    pub fn into_ipv6(self) -> Self {
        match self {
            SocketConfig::RawIpv4(ip, ports, option) => {
                //非安全的兼容配置，则转换为非安全的ipv6独占配置
                match ip {
                    IpAddr::V4(addr) => {
                        SocketConfig::RawIpv6(addr.to_ipv6_mapped(), ports, option)
                    },
                    IpAddr::V6(addr) => {
                        SocketConfig::RawIpv6(addr, ports, option)
                    },
                }
            },
            SocketConfig::TlsIpv4(ip, ports, option) => {
                //安全的兼容配置，则转换为安全的ipv6独占配置
                match ip {
                    IpAddr::V4(addr) => {
                        SocketConfig::TlsIpv6(addr.to_ipv6_mapped(), ports, option)
                    },
                    IpAddr::V6(addr) => {
                        SocketConfig::TlsIpv6(addr, ports, option)
                    },
                }
            },
            config => {
                //已经是ipv6独占或共享配置，则忽略
                config
            }
        }
    }

    /// 获取配置的连接通用选项
    pub fn option(&self) -> SocketOption {
        match self {
            SocketConfig::Raw(_ports, option) => option.clone(),
            SocketConfig::Tls(_ports, option) => option.clone(),
            SocketConfig::RawIpv4(_ip, _ports, option) => option.clone(),
            SocketConfig::TlsIpv4(_ip, _ports, option) => option.clone(),
            SocketConfig::RawIpv6(_ip, _ports, option) => option.clone(),
            SocketConfig::TlsIpv6(_ip, _ports, option) => option.clone(),
        }
    }

    /// 设置配置的连接通用选项
    pub fn set_option(&mut self,
                      recv_buffer_size: usize,
                      send_buffer_size: usize,
                      read_buffer_capacity: usize,
                      write_buffer_capacity: usize) {
        let option = match self {
            SocketConfig::Raw(_ports, option) => {
                option
            },
            SocketConfig::Tls(_ports, option) => {
                option
            },
            SocketConfig::RawIpv4(_ip, _ports, option) => {
                option
            },
            SocketConfig::TlsIpv4(_ip, _ports, option) => {
                option
            },
            SocketConfig::RawIpv6(_ip, _ports, option) => {
                option
            },
            SocketConfig::TlsIpv6(_ip, _ports, option) => {
                option
            },
        };

        option.recv_buffer_size = recv_buffer_size;
        option.send_buffer_size = send_buffer_size;
        option.read_buffer_capacity = read_buffer_capacity;
        option.write_buffer_capacity = write_buffer_capacity;
    }

    /// 获取配置的地址列表
    pub fn addrs(&self) -> Vec<(SocketAddr, TlsConfig)> {
        let mut addrs = Vec::with_capacity(1);

        match self {
            SocketConfig::Raw(ports, _option) => {
                for port in ports {
                    //同时插入默认的ipv4和ipv6地址
                    addrs.push((SocketAddr::new(IpAddr::V4(Ipv4Addr::from_str(DEFAULT_TCP_IP_V4).unwrap()), port.clone()), TlsConfig::empty()));
                    addrs.push((SocketAddr::new(IpAddr::V6(Ipv6Addr::from_str(DEFAULT_TCP_IP_V6).unwrap()), port.clone()), TlsConfig::empty()));
                }
            },
            SocketConfig::Tls(ports, _option) => {
                for (port, tls_cfg) in ports {
                    //同时插入默认的ipv4和ipv6地址
                    addrs.push((SocketAddr::new(IpAddr::V4(Ipv4Addr::from_str(DEFAULT_TCP_IP_V4).unwrap()), port.clone()), tls_cfg.clone()));
                    addrs.push((SocketAddr::new(IpAddr::V6(Ipv6Addr::from_str(DEFAULT_TCP_IP_V6).unwrap()), port.clone()), tls_cfg.clone()));
                }
            },
            SocketConfig::RawIpv4(ip, ports, _option) => {
                for port in ports {
                    addrs.push((SocketAddr::new(ip.clone(), port.clone()), TlsConfig::empty()))
                }
            },
            SocketConfig::TlsIpv4(ip, ports, _option) => {
                for (port, tls_cfg) in ports {
                    addrs.push((SocketAddr::new(ip.clone(), port.clone()), tls_cfg.clone()))
                }
            },
            SocketConfig::RawIpv6(ip, ports, _option) => {
                for port in ports {
                    addrs.push((SocketAddr::new(IpAddr::V6(ip.clone()), port.clone()), TlsConfig::empty()))
                }
            },
            SocketConfig::TlsIpv6(ip, ports, _option) => {
                for (port, tls_cfg) in ports {
                    addrs.push((SocketAddr::new(IpAddr::V6(ip.clone()), port.clone()), tls_cfg.clone()))
                }
            },
        }

        addrs
    }

    /// 获取配置列表
    pub fn configs(&self) -> Vec<(SocketAddr, SocketOption, TlsConfig)> {
        let mut configs = Vec::with_capacity(1);

        match self {
            SocketConfig::Raw(ports, option) => {
                for port in ports {
                    //同时插入默认的ipv4和ipv6配置
                    configs.push((SocketAddr::new(IpAddr::V4(Ipv4Addr::from_str(DEFAULT_TCP_IP_V4).unwrap()), port.clone()), option.clone(), TlsConfig::empty()));
                    configs.push((SocketAddr::new(IpAddr::V6(Ipv6Addr::from_str(DEFAULT_TCP_IP_V6).unwrap()), port.clone()), option.clone(), TlsConfig::empty()));
                }
            },
            SocketConfig::Tls(ports, option) => {
                for (port, tls_cfg) in ports {
                    //同时插入默认的ipv4和ipv6的安全配置
                    configs.push((SocketAddr::new(IpAddr::V4(Ipv4Addr::from_str(DEFAULT_TCP_IP_V4).unwrap()), port.clone()), option.clone(), tls_cfg.clone()));
                    configs.push((SocketAddr::new(IpAddr::V6(Ipv6Addr::from_str(DEFAULT_TCP_IP_V6).unwrap()), port.clone()), option.clone(), tls_cfg.clone()));
                }
            },
            SocketConfig::RawIpv4(ip, ports, option) => {
                for port in ports {
                    configs.push((SocketAddr::new(ip.clone(), port.clone()), option.clone(), TlsConfig::empty()))
                }
            },
            SocketConfig::TlsIpv4(ip, ports, option) => {
                for (port, tls_cfg) in ports {
                    configs.push((SocketAddr::new(ip.clone(), port.clone()), option.clone(), tls_cfg.clone()))
                }
            },
            SocketConfig::RawIpv6(ip, ports, option) => {
                for port in ports {
                    configs.push((SocketAddr::new(IpAddr::V6(ip.clone()), port.clone()), option.clone(), TlsConfig::empty()))
                }
            },
            SocketConfig::TlsIpv6(ip, ports, option) => {
                for (port, tls_cfg) in ports {
                    configs.push((SocketAddr::new(IpAddr::V6(ip.clone()), port.clone()), option.clone(), tls_cfg.clone()))
                }
            },
        }

        configs
    }
}

///
/// Tcp连接状态
///
#[derive(Debug)]
pub enum SocketStatus {
    Connected(Result<()>),  //已连接
    Readed(Result<()>),     //已读
    Writed(Result<()>),     //已写
    Closed(Result<()>),     //已关闭
    Timeout(SocketEvent),   //已超时
}

///
/// Tcp连接的事件
///
#[derive(Debug)]
pub struct SocketEvent {
    inner: Box<dyn Any + Send + 'static>, //内部事件
}

unsafe impl Send for SocketEvent {}

impl Default for SocketEvent {
    fn default() -> Self {
        let inner = Box::new(());
        Self { inner }
    }
}

impl SocketEvent {
    /// 创建空的事件
    pub fn empty() -> Self {
        Self::default()
    }

    /// 判断事件是否为空
    pub fn is_empty(&self) -> bool {
        self.inner.type_id() == TypeId::of::<()>()
    }

    /// 获取事件只读引用
    pub fn get<T: 'static>(&self) -> Option<&T> {
        if self.is_empty() {
            return None;
        }

        self.inner.downcast_ref::<T>()
    }

    /// 获取事件可写引用
    pub fn get_mut<T: 'static>(&mut self) -> Option<&mut T> {
        if self.is_empty() {
            return None;
        }

        self.inner.downcast_mut::<T>()
    }

    /// 设置事件，如果当前事件不为空，则设置失败
    pub fn set<T: Send + 'static>(&mut self, event: T) -> bool {
        if !self.is_empty() {
            return false;
        }

        self.inner = Box::new(event);
        true
    }

    /// 移除事件，如果当前有事件，则返回被移除的事件
    pub fn remove<T: 'static>(&mut self) -> Option<T> {
        if self.is_empty() {
            return None;
        }

        let old = mem::replace(&mut self.inner, Box::new(()));
        match old.downcast() {
            Err(_) => None,
            Ok(inner) => Some(*inner),
        }
    }
}

///
/// Tcp流
///
pub trait Stream: Sized + 'static {
    /// 构建Tcp流
    fn new(local: &SocketAddr,
           remote: &SocketAddr,
           token: Option<Token>,
           stream: TcpStream,
           recv_frame_buf_size: usize,
           readed_read_size_limit: usize,
           readed_write_size_limit: usize,
           tls_cfg: TlsConfig) -> Self;

    /// 设置连接所在运行时
    fn set_runtime(&mut self, rt: LocalTaskRuntime<()>);

    /// 设置Tcp流句柄
    fn set_handle(&mut self, shared: &Arc<UnsafeCell<Self>>);

    /// 获取连接流
    fn get_stream_ref(&self) -> &TcpStream;

    /// 获取连接流
    fn get_stream_mut(&mut self) -> &mut TcpStream;

    /// 设置连接令牌，返回上个连接令牌
    fn set_token(&mut self, token: Option<Token>) -> Option<Token>;

    /// 设置连接唯一id，返回上个连接唯一id
    fn set_uid(&mut self, uid: usize) -> Option<usize>;

    /// 获取当前流对哪类事件感兴趣，如果当前事件与上次事件相同，则返回None
    fn get_interest(&self) -> Option<Interest>;

    /// 设置当前流对哪类事件感兴趣
    fn set_interest(&self, ready: Interest);

    /// 获取读取的块大小
    fn get_read_block_len(&self) -> usize;

    /// 设置读取的块大小
    fn set_read_block_len(&self, len: usize);

    /// 获取写入的块大小
    fn get_write_block_len(&self) -> usize;

    /// 设置写入的块大小
    fn set_write_block_len(&self, len: usize);

    /// 设置连接绑定的轮询器
    fn set_poll(&mut self, poll: Rc<UnsafeCell<Poll>>);

    /// 设置写事件监听器
    fn set_write_listener(&mut self, listener: Option<Sender<(Token, Vec<u8>)>>);

    /// 设置关闭事件监听器
    fn set_close_listener(&mut self, listener: Option<Sender<(Token, Result<()>)>>);

    /// 设置定时器监听器
    fn set_timer_listener(&mut self,
                          listener: Option<Sender<(Token, Option<(usize, SocketEvent)>)>>);

    /// 设置定时器句柄，返回上个定时器句柄
    fn set_timer_handle(&mut self, timer: usize) -> Option<usize>;

    /// 取消定时器句柄，返回定时器句柄
    fn unset_timer_handle(&mut self) -> Option<usize>;

    /// 是否需要继续从连接流中接收数据
    fn is_require_recv(&self) -> bool;

    /// 接收流中的数据，返回成功，则表示本次接收了需要的字节数，并返回本次接收的字节数，否则返回接收错误
    fn recv(&mut self) -> Result<usize>;

    /// 发送数据到流，返回成功，则返回本次发送了多少字节数，否则返回发送错误原因
    fn send(&mut self) -> Result<usize>;
}

///
/// Tcp连接
///
pub trait Socket: Sized + 'static {
    /// 线程安全的判断是否已关闭Tcp连接
    fn is_closed(&self) -> bool;

    /// 线程安全的判断是否写后立即刷新连接
    fn is_flush(&self) -> bool;

    /// 线程安全的设置是否写后立即刷新连接
    fn set_flush(&self, flush: bool);

    /// 获取当前Tcp连接的句柄
    fn get_handle(&self) -> SocketHandle<Self>;

    /// 移除当前Tcp连接的句柄
    fn remove_handle(&mut self) -> Option<SocketHandle<Self>>;

    /// 获取连接本地地址
    fn get_local(&self) -> &SocketAddr;

    /// 获取连接远端地址
    fn get_remote(&self) -> &SocketAddr;

    /// 获取连接令牌
    fn get_token(&self) -> Option<&Token>;

    /// 获取连接唯一id
    fn get_uid(&self) -> Option<&usize>;

    /// 取得所属线程（owner thread）内的真实上下文（Context）持有。
    ///
    /// 返回Rc只可在该线程（thread）使用；未准备/已解除返回Unavailable，错误线程
    /// （thread）返回WrongThread。取得不占业务许可（access permit），不代表连接（socket）
    /// 仍活动；实现须满足SocketContextBinding的准备/解除及错误顺序合同。
    /// 不等待任务（task）、不执行网络（network）操作；线程身份（thread identity）查询成本
    /// 及耗时边界同SocketContextBinding::get_context。关联context_sequence及context_binding_checks。
    fn get_context(&self) -> GenResult<Rc<SocketContext>, SocketContextGetError>;

    /// 设置连接的超时定时器，同时只允许设置一个定时器，新的定时器会覆盖未超时的旧定时器
    fn set_timeout(&self, timeout: usize, event: SocketEvent);

    /// 取消连接的未超时超时定时器
    fn unset_timeout(&self);

    /// 是否是安全的连接
    fn is_security(&self) -> bool;

    /// 通知连接读就绪，可以开始接收指定字节数的数据，如果当前需要等待接收则返回AsyncValue, 否则返回接收缓冲区中已有数据的字节数
    /// 设置准备读取的字节大小为0，则表示准备接收任意数量的字节，直到当前连接的流没有可接收的数据
    /// 设置准备读取的字节大小大于0，则表示至少需要接收指定数量的字节，如果还未接收到指定数量的字节，则继续从流中接收
    /// 异步阻塞读取读缓冲前应该保证调用此函数对读缓冲进行填充，避免异步读取被异步阻塞
    /// 返回0长度，表示当前连接已关闭，继续操作将是未定义行为
    /// 注意调用此方法，在保持连接的前提下，必须保证后续一定还可以接收到数据，否则会导致无法唤醒当前异步准备读取器
    fn read_ready(&mut self, adjust: usize) -> GenResult<AsyncValue<usize>, usize>;

    /// 判断当前连接是否有异步准备读取器
    fn is_wait_wakeup_read_ready(&self) -> bool;

    /// 唤醒当前连接异步阻塞的读就绪，如果当前连接没有异步准备读取器则忽略
    fn wakeup_read_ready(&mut self);

    /// 获取连接的输入缓冲区的只读引用
    fn get_read_buffer(&self) -> Rc<UnsafeCell<Option<BytesMut>>>;

    /// 获取连接的输出缓冲区的可写引用
    fn get_write_buffer(&mut self) -> Option<&mut BytesMut>;

    /// 通知连接写就绪，可以开始发送指定的数据
    fn write_ready<B>(&mut self, buf: B) -> Result<()>
        where B: AsRef<[u8]> + 'static;

    /// 重新注册当前流感兴趣的事件
    fn reregister_interest(&mut self, ready: Ready) -> Result<()>;

    /// 判断当前连接是否已休眠
    fn is_hibernated(&self) -> bool;

    /// 内置连接休眠期间暂存新任务（task）。关闭后不再接收，未开始的任务由连接池（connection pool）释放。
    fn push_hibernated_task<F>(&self,
                               task: F)
        where F: Future<Output = ()> + 'static;

    /// 内置连接依次执行休眠期间积压的任务（task），直到队列为空或连接关闭。已开始的一项可完成。
    fn run_hibernated_tasks(&self);

    /// 获取当前连接的休眠对象，返回空表示连接已关闭
    fn hibernate(&self,
                 handle: SocketHandle<Self>,
                 ready: Ready) -> Option<Hibernate<Self>>;

    /// 设置当前连接的休眠对象，设置成功返回真
    fn set_hibernate(&self, hibernate: Hibernate<Self>) -> bool;

    /// 设置当前连接在休眠时挂起的其它休眠对象的唤醒器
    fn set_hibernate_wakers(&self, waker: Waker);

    /// 尝试发布当前休眠的结果；内置TCP/TLS实现可能同步等待短临界区的锁。
    /// false表示本次未完成，true也不是网络回包确认；关闭连接的忽略分支返回true。
    /// 其它等待者通知、成本与重试禁忌见 [`SocketHandle::wakeup`]；其它实现自行约定。
    fn wakeup(&mut self, result: Result<()>) -> bool;

    /// 线程安全的关闭Tcp连接
    fn close(&mut self, reason: Result<()>) -> Result<()>;
}

///
/// 接收器指令
///
#[derive(Clone)]
pub enum AcceptorCmd {
    Continue,       //继续
    Pause(usize),   //暂停，指定的暂停时间，单位ms
    Close(String),  //关闭，需要指定关闭原因
}

///
/// Tcp连接驱动器，用于处理接收和发送的二进制数据
///
pub struct SocketDriver<S: Socket + Stream, A: SocketAdapter<Connect = S>> {
    addrs:      Rc<XHashMap<SocketAddr, usize>>,                                //驱动器绑定的地址
    controller: Option<Rc<Sender<Box<dyn FnOnce() -> AcceptorCmd + Send>>>>,    //连接接受器的控制器
    count:      Rc<AtomicUsize>,                                                //内部连接计数器
    router:     Rc<Vec<Sender<S>>>,                                             //连接路由表
    adapter:    Option<Arc<A>>,                                                 //连接协议适配器
}

unsafe impl<S: Socket + Stream, A: SocketAdapter<Connect = S>> Send for SocketDriver<S, A> {}
unsafe impl<S: Socket + Stream, A: SocketAdapter<Connect = S>> Sync for SocketDriver<S, A> {}

impl<S: Socket + Stream, A: SocketAdapter<Connect = S>> Clone for SocketDriver<S, A> {
    fn clone(&self) -> Self {
        SocketDriver {
            addrs: self.addrs.clone(),
            controller: self.controller.clone(),
            count: self.count.clone(),
            router: self.router.clone(),
            adapter: self.adapter.clone(),
        }
    }
}

impl<S: Socket + Stream, A: SocketAdapter<Connect = S>> SocketDriver<S, A> {
    /// 构建一个Tcp连接驱动器
    pub fn new(bind: &[(SocketAddr, Sender<S>)]) -> Self {
        let size = bind.len();
        let mut map = XHashMap::default();
        let mut vec = Vec::with_capacity(size);

        let mut index: usize = 0;
        for (addr, sender) in bind {
            map.insert(addr.clone(), index);
            vec.push(sender.clone());
            index += 1;
        }
        let count = AtomicUsize::new(0);

        SocketDriver {
            addrs: Rc::new(map),
            controller: None,
            count: Rc::new(count),
            router: Rc::new(vec),
            adapter: None,
        }
    }

    /// 获取Tcp连接驱动器绑定的地址
    pub fn get_addrs(&self) -> Vec<SocketAddr> {
        self.addrs.keys().map(|addr| {
            addr.clone()
        }).collect::<Vec<SocketAddr>>()
    }

    /// 获取连接驱动的控制器
    pub fn get_controller(&self) -> Option<&Rc<Sender<Box<dyn FnOnce() -> AcceptorCmd + Send>>>> {
        self.controller.as_ref()
    }

    /// 设置连接驱动的控制器
    pub fn set_controller(&mut self, controller: Sender<Box<dyn FnOnce() -> AcceptorCmd + Send>>) {
        self.controller = Some(Rc::new(controller));
    }

    /// 将连接路由到对应的连接池中等待处理
    pub fn route(&self, mut socket: S) -> Result<()> {
        if let Some(_token) = socket.set_token(None) {
            let router = &self.router[self.count.fetch_add(1, Ordering::Relaxed) % self.router.len()];

            match router.try_send(socket) {
                Err(e) => {
                    Err(Error::new(ErrorKind::BrokenPipe,
                                   format!("tcp socket route failed, e: {:?}",
                                           e)))
                },
                Ok(_) => Ok(()),
            }
        } else {
            Err(Error::new(ErrorKind::Interrupted,
                           format!("tcp socket route failed, e: invalid accept token")))
        }
    }

    /// 获取连接适配器
    pub fn get_adapter(&self) -> &A {
        self.adapter.as_ref().unwrap()
    }

    /// 复制连接适配器
    pub fn clone_adapter(&self) -> Arc<A> {
        self
            .adapter
            .as_ref()
            .unwrap()
            .clone()
    }

    /// 设置连接适配器
    pub fn set_adapter(&mut self, adapter: A) {
        self.adapter = Some(Arc::new(adapter));
    }
}

/// 上下文（Context）准备、取得或解除的结果错误（result error）。
///
/// 只携带结果数据（result data），不分配、不等待或改变原绑定（binding）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketContextGetError {
    /// 已发布的所属线程（owner thread）与调用线程（calling thread）不同。
    WrongThread,
    /// 尚未准备或已经解除；同一绑定（binding）解除后不再重新准备。
    Unavailable,
}

// D-LOCAL-04-SHARED/LAST-RELEASE：控制对象（control object）只发布一次。
// 本地位置（local slot）始终保持有效Some/None，只能经下方方法（method）访问。
// 不派生读取本地位置（local slot）的Debug/Clone/Eq，也没有自动清理（cleanup）。
struct PreparedSocketContext {
    owner: ThreadId,
    local: mem::ManuallyDrop<RefCell<Option<Rc<SocketContext>>>>,
}

// 安全依据（safety rationale）：OnceLock在完整构造后同步发布（publish）本对象；
// owner此后不可变，所有本地Rc/RefCell操作均先核验实际ThreadId。非所属线程
// （owner thread）只观察固定身份（identity），不读取本地位置（local slot）。
// 最后控制Arc可在任意线程（thread）归还，ManuallyDrop使其不操作未解除的Rc；
// 唯一例外是尚未发布的set候选（candidate），它只在创建线程（thread）消费归还。
// 该私有类型（private type）不向调用者导出，不赋予SocketContext跨线程能力。
unsafe impl Send for PreparedSocketContext {}
unsafe impl Sync for PreparedSocketContext {}

/// 同一底层连接（socket）及其全部镜像（SocketImage）共享的不透明绑定（opaque binding）。
///
/// 构造和克隆（Clone）可跨线程（thread），只操作控制Arc；每个底层连接（socket）
/// 应独立创建一份，不能为每个镜像（SocketImage）重建或让不同连接（socket）共用。
/// 控制对象（control object）不持有连接（socket）、镜像（SocketImage）或运行时（runtime）。
/// Context业务值与普通句柄（context handle）仍只在所属线程（owner thread）使用。
///
/// 准备/取得/解除只提供本地生命周期（local lifecycle）操作，不关闭网络（network）、
/// 不等待任务（task）或缓存归还。正常结束必须显式解除；未完成解除时，即使最后控制Arc
/// 在所属线程（owner thread）归还，也保留那份Rc及其可达资源，不自动执行用户析构（Drop）。
/// 此保留边界不代表网络（network）收尾已经完成。关联context_binding_checks的BIND-U01～U09，
/// 设计依据为docs/TCP_CONTEXT_REPAIR_ALIGNMENT_20261023.md第38节。
pub struct SocketContextBinding(Arc<OnceLock<PreparedSocketContext>>);

impl Clone for SocketContextBinding {
    /// 克隆（clone）同一控制对象（control object），不读取或克隆本地Rc。
    fn clone(&self) -> Self {
        SocketContextBinding(self.0.clone())
    }
}

impl SocketContextBinding {
    /// 为一个新连接（socket）创建未准备绑定（binding）。
    ///
    /// 无入参，返回独立控制对象（control object）；O(1)时间/空间及一次固定分配
    /// （allocation），不创建Context Rc、不发布所属线程（owner thread），不做网络I/O。
    /// 分配（allocation）失败沿全局分配器（allocator）策略，没有锁（lock）等待或任务（task）。
    /// 非幂等（idempotent）地创建新对象；需要共享时使用Clone。关联BIND-U01/U05。
    pub fn new() -> Self {
        SocketContextBinding(Arc::new(OnceLock::new()))
    }

    /// 在实际调用线程（calling thread）首次准备空上下文（Context），一次发布所属线程（owner thread）。
    ///
    /// 同一所属线程（owner thread）重复准备仍有绑定（binding）的对象返回Ok，不创建新Rc；
    /// 已发布其它所属线程（owner thread）返回WrongThread，已经解除返回Unavailable。
    /// 对第一次成功准备分配一个空Context Rc，O(1)管理/空间；并发冷准备（cold preparation）
    /// 可能等待标准库（standard library）一次发布，不承诺固定时限，不进入逐消息路径。
    /// 线程身份（thread identity）查询的标准库成本（standard-library cost）另计，见get_context。
    /// 未发布候选（candidate）由创建线程（thread）归还；不执行用户业务、网络或异步（async）操作。
    /// 关联BIND-U01/U02/U04～U06；不为同一已解除连接（socket）重新建立上下文（Context）。
    pub fn prepare_context(&self) -> std::result::Result<(), SocketContextGetError> {
        let owner = thread::current().id();
        if self.0.get().is_none() {
            let candidate = PreparedSocketContext {
                owner,
                local: mem::ManuallyDrop::new(RefCell::new(Some(Rc::new(SocketContext::empty())))),
            };
            if let Err(unpublished) = self.0.set(candidate) {
                // 此候选（candidate）尚未发布，其Rc只属于当前创建线程（thread）。
                // 消费完整有效的包装值（wrapped value），不提前销毁已发布位置（slot）。
                drop(mem::ManuallyDrop::into_inner(unpublished.local).into_inner());
            }
        }
        let prepared = self.0.get().expect("Context preparation must publish an owner");
        if prepared.owner != owner {
            return Err(SocketContextGetError::WrongThread);
        }
        let present = prepared.local.try_borrow().expect("Context binding access conflict").is_some();
        if present { Ok(()) } else { Err(SocketContextGetError::Unavailable) }
    }

    /// 取得当前容器（container）的真实Rc持有，不取得业务数据许可（access permit）。
    ///
    /// 无额外入参；尚未发布身份（identity）返回Unavailable，发布后先核实际线程（thread），
    /// 错误线程（thread）即使在解除后也返回WrongThread；所属线程（owner thread）解除后
    /// 返回Unavailable。普通业务数据Busy不影响取得；不重新创建或准备，不经连接（socket）指针。
    /// 本层管理O(1)时间/空间，一次非等待式发布检查，成功时一次本地Rc克隆（clone）；
    /// 不克隆本绑定控制Arc（binding control Arc）、不分配Context Rc、不等待任务（task），
    /// 不执行用户代码或网络（network）操作。返回Rc仍不可跨线程（thread）。
    /// 线程身份（thread identity）查询另计：当前工具链（toolchain）的标准库（standard library）
    /// 会克隆/归还线程句柄（thread handle）内的Arc；尚未初始化该句柄的外部线程（external thread）
    /// 首次查询可能发生标准库分配（standard-library allocation），不承诺固定耗时。
    /// 私有位置（slot）的非法重入（reentrancy）为诊断，不伪装成业务Busy。关联BIND-U01～U04。
    pub fn get_context(&self) -> std::result::Result<Rc<SocketContext>, SocketContextGetError> {
        let prepared = self.0.get().ok_or(SocketContextGetError::Unavailable)?;
        if prepared.owner != thread::current().id() {
            return Err(SocketContextGetError::WrongThread);
        }
        let context = {
            let local = prepared.local.try_borrow().expect("Context binding access conflict");
            local.clone()
        };
        context.ok_or(SocketContextGetError::Unavailable)
    }

    /// 由所属线程（owner thread）移出本绑定（binding）的Rc持有，返回后由调用方（caller）归还。
    ///
    /// 未准备Unavailable；已发布时先核实际线程（thread），错误线程（thread）WrongThread；
    /// 所属线程（owner thread）首次返回Ok(Some(Rc))，重复解除Ok(None)。不移出业务T、
    /// 不撤销缓存持有或等待数据许可（access permit），同一绑定（binding）不重新准备。
    /// 本层移出O(1)时间/空间，不分配Context Rc、不等待任务（task）或执行用户代码；
    /// 线程身份（thread identity）查询成本及耗时边界同get_context。本地借用（borrow）在返回前
    /// 结束。调用方（caller）须再结束连接（socket）等其它内部借用（borrow），
    /// 然后归还返回Rc，用户析构（Drop）可在该时刻执行。关联BIND-U03/U04/U07～U09。
    pub fn detach_context(&self) -> std::result::Result<Option<Rc<SocketContext>>, SocketContextGetError> {
        let prepared = self.0.get().ok_or(SocketContextGetError::Unavailable)?;
        if prepared.owner != thread::current().id() {
            return Err(SocketContextGetError::WrongThread);
        }
        let context = {
            let mut local = prepared.local.try_borrow_mut().expect("Context binding access conflict");
            local.take()
        };
        Ok(context)
    }
}

///
/// Tcp连接句柄
///
pub struct SocketHandle<S: Socket>(Arc<SocketImage<S>>);

unsafe impl<S: Socket> Send for SocketHandle<S> {}
unsafe impl<S: Socket> Sync for SocketHandle<S> {}

impl<S: Socket> Clone for SocketHandle<S> {
    fn clone(&self) -> Self {
        SocketHandle(self.0.clone())
    }
}

impl<S: Socket> Drop for SocketHandle<S> {
    fn drop(&mut self) {
        debug!("Drop socket handle, token: {:?}, uid: {:?}, remote: {:?}, local: {:?}, closed: {:?}, socket image shared: {:?}",
            self.0.token,
            self.0.uid,
            self.0.remote,
            self.0.local,
            self.0.closed.load(Ordering::Relaxed),
            Arc::strong_count(&self.0));
    }
}

impl<S: Socket> SocketHandle<S> {
    /// 构建Tcp连接句柄
    pub fn new(image: SocketImage<S>) -> Self {
        SocketHandle(Arc::new(image))
    }

    /// 线程安全的判断连接是否关闭
    pub fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Acquire)
    }

    /// 线程安全的获取连接令牌
    pub fn get_token(&self) -> &Token {
        &self.0.token
    }

    /// 线程安全的获取连接令牌
    pub fn get_uid(&self) -> usize {
        self.0.uid
    }

    /// 线程安全的获取连接本地地址
    pub fn get_local(&self) -> &SocketAddr {
        &self.0.local
    }

    /// 线程安全的获取连接远端地址
    pub fn get_remote(&self) -> &SocketAddr {
        &self.0.remote
    }

    /// 线程安全的设置超时定时器
    pub fn set_timeout(&self, timeout: usize, event: SocketEvent) {
        let _ = self
            .0
            .timer_listener
            .send((self.0.token, Some((timeout, event))));
    }

    /// 线程安全的取消超时定时器
    pub fn unset_timeout(&self) {
        let _ = self
            .0
            .timer_listener
            .send((self.0.token, None));
    }

    /// 线程安全的判断是否是安全连接
    pub fn is_security(&self) -> bool {
        self.0.security
    }

    /// 取得所属线程（owner thread）的真实上下文（Context）持有，不先访问底层连接（socket）。
    ///
    /// 无额外入参；未准备/已解除返回Unavailable，已发布其它线程（thread）返回WrongThread。
    /// 返回Rc不可跨线程（thread），合法缓存（cache）可跨本地异步等待（await）且不因解除
    /// 而失效。业务许可（access permit）Busy不影响取得；本操作不隐式准备或关闭连接（socket）。
    /// 本层直接转发绑定（binding），管理O(1)，成功时一次本地Rc克隆（clone），不分配Context Rc、
    /// 不等待任务（task）或执行用户代码/网络I/O。线程身份（thread identity）查询成本及耗时
    /// 边界、准确状态（state）与归还限制见SocketContextBinding。关联context_sequence及BIND-U01～U04。
    pub fn get_context(&self) -> GenResult<Rc<SocketContext>, SocketContextGetError> {
        self.0.context.get_context()
    }

    /// 为冷装配（cold assembly）克隆同一不透明绑定（opaque binding）。
    ///
    /// 无额外入参；只增加控制Arc持有，不读取S或本地Rc，不准备/解除，不改变业务状态
    /// （state）。O(1)时间/空间，无分配（allocation）/等待/回调（callback）；返回控制对象
    /// 可跨线程（thread），其本地操作仍受所属线程（owner thread）检查。关联BL-V03。
    pub fn get_context_binding(&self) -> SocketContextBinding {
        self.0.context.clone()
    }

    /// 线程安全的准备读
    pub fn read_ready(&self, size: usize) -> GenResult<AsyncValue<usize>, usize> {
        unsafe {
            (&mut *self.0.inner.get()).read_ready(size)
        }
    }

    /// 线程安全的获取连接的接收缓冲区的引用
    pub fn get_read_buffer(&self) -> Rc<UnsafeCell<Option<BytesMut>>> {
        unsafe {
            (&*self.0.inner.get()).get_read_buffer()
        }
    }

    /// 线程安全的写
    pub fn write_ready<B>(&self, buf: B) -> Result<()>
        where B: AsRef<[u8]> + 'static {
        unsafe {
            (&mut *self.0.inner.get()).write_ready(buf)
        }
    }

    /// 重新注册当前流感兴趣的事件
    pub fn reregister_interest(&self, ready: Ready) -> Result<()> {
        unsafe {
            (&mut *self.0.inner.get()).reregister_interest(ready)
        }
    }

    /// 交给所属运行时（owner runtime）执行积压任务（task）。内置连接关闭后不再取下一项。
    pub fn run_hibernated_tasks(&self) {
        unsafe {
            (&*self.0.inner.get()).run_hibernated_tasks();
        }
    }

    /// 创建休眠对象（Hibernate）。内置连接已关闭时返回 `None`，否则由所属运行时（owner runtime）
    /// 推进。允许内部或外部唤醒（wakeup）。恢复完成前关闭时保留具体错误，否则返回连接已中止（ConnectionAborted）。
    pub fn hibernate(&self,
                     handle: SocketHandle<S>,
                     ready: Ready) -> Option<Hibernate<S>> {
        unsafe {
            (&*self.0.inner.get()).hibernate(handle, ready)
        }
    }

    /// 线程安全的设置当前连接的休眠对象
    pub fn set_hibernate(&self, hibernate: Hibernate<S>) -> bool {
        unsafe {
            (&*self.0.inner.get()).set_hibernate(hibernate)
        }
    }

    /// 线程安全的设置当前连接在休眠时挂起的其它休眠对象的唤醒器
    fn set_hibernate_wakers(&self, waker: Waker) {
        unsafe {
            (&*self.0.inner.get()).set_hibernate_wakers(waker);
        }
    }

    /// 尝试为当前休眠发布 `result`，并通知对应唤醒器；具体行为由 `S` 实现。
    ///
    /// 内置TCP/TLS实现中，`result`移交所有权，成功发布后由休眠Future取得；
    /// false表示尚无可完成的当前休眠、候选已换代或需要再次轮询，并非严格的锁忙检测。
    /// true表示已发布/已有结果，或连接关闭而忽略；不代表Future已经执行，更不是
    /// 对端已收到网络数据的确认。false时不保存本次未采用的错误值，需要重试时由调用者
    /// 重新构造结果；不要假定错误载荷可以复制。
    ///
    /// 这是同步操作而非异步等待。内部使用同步自旋锁，竞争时可能等待线程；不得
    /// 在持有该调用链需要的锁时调用，不得用无限紧循环阻碍所属运行时继续poll。
    /// 应按业务截止和原异步调度策略重试；true后不应继续重试，以免唤醒后续另一轮休眠。
    /// 不纯、非幂等，副作用包括修改休眠状态及通知等待者，不隐式关闭网络连接。
    /// 状态协调O(1)，另通知k个等待者为O(k)，额外空间O(1)，均不含锁等待或唤醒器耗时。
    /// 克隆句柄不改变原Socket的线程/引用访问边界；本接口不为其余Socket操作作额外保证。
    /// 唤醒器实现的panic继续传播；关联Hibernate真实TCP/TLS锁序专项与外部唤醒基准。
    ///
    /// 示例中的句柄应来自既有连接业务上下文；false交给上层有截止的调度策略处理，
    /// 此函数自身不循环，也不把返回true当作客户端确认。示例只编译，不启动网络。
    /// ```no_run
    /// fn try_resume<S: pi_tcp::Socket>(handle: &pi_tcp::SocketHandle<S>) -> bool {
    ///     handle.wakeup(Ok(()))
    /// }
    /// ```
    pub fn wakeup(&self, result: Result<()>) -> bool {
        unsafe {
            (&mut *self.0.inner.get()).wakeup(result)
        }
    }

    /// 线程安全的关闭连接
    pub fn close(&self, reason: Result<()>) -> Result<()> {
        unsafe {
            (&mut *self.0.inner.get()).close(reason)
        }
    }
}

///
/// Tcp连接镜像
///
pub struct SocketImage<S: Socket> {
    inner:          Arc<UnsafeCell<S>>,                             //Tcp连接指针
    local:          SocketAddr,                                     //TCP连接本地地址
    remote:         SocketAddr,                                     //TCP连接远端地址
    token:          Token,                                          //Tcp连接令牌
    uid:            usize,                                          //Tcp连接唯一id
    security:       bool,                                           //Tcp连接是否安全
    closed:         Arc<AtomicBool>,                                //Tcp连接关闭状态
    close_listener: Sender<(Token, Result<()>)>,                    //关闭事件监听器
    timer_listener: Sender<(Token, Option<(usize, SocketEvent)>)>,  //定时事件监听器
    context:        SocketContextBinding,                           //与原连接（socket）共享的绑定（binding）
}

unsafe impl<S: Socket> Send for SocketImage<S> {}
unsafe impl<S: Socket> Sync for SocketImage<S> {}

impl<S: Socket> Drop for SocketImage<S> {
    fn drop(&mut self) {
        debug!("Drop socket image, token: {:?}, uid: {:?}, remote: {:?}, local: {:?}, closed: {:?}, socket shared: {:?}",
            self.token,
            self.uid,
            self.remote,
            self.local,
            self.closed.load(Ordering::Relaxed),
            Arc::strong_count(&self.inner));
    }
}

impl<S: Socket> SocketImage<S> {
    /// 构建连接镜像（SocketImage），共享原连接（socket）的绑定（binding）。
    ///
    /// shared保活原连接（socket）；local/remote/token/uid/security及原监听器（listener）
    /// 参数沿原装配合同。context必须来自该同一底层连接（socket），其全部镜像（SocketImage）
    /// 及重复set_handle共用，不为每个镜像（SocketImage）新建；不检查外部错误配对。
    /// 本方法（method）只保存传入绑定（binding），不准备/取得本地Rc。手工驱动者须在业务
    /// 首次使用前由所属线程（owner thread）显式prepare_context，正常结束时显式detach_context，
    /// 并在结束内部借用（borrow）后归还返回Rc；未完成解除沿已接受资源保留（resource retention）。
    /// 原共享持有克隆（clone）O(1)，无新增等待或网络I/O。关联BL-V01～V06。
    pub fn new(shared: &Arc<UnsafeCell<S>>,
               local: SocketAddr,
               remote: SocketAddr,
               token: Token,
               uid: usize,
               security: bool,
               closed: Arc<AtomicBool>,
               close_listener: Sender<(Token, Result<()>)>,
               timer_listener: Sender<(Token, Option<(usize, SocketEvent)>)>,
               context: SocketContextBinding
    ) -> Self {
        SocketImage {
            inner: shared.clone(),
            local,
            remote,
            token,
            uid,
            security,
            closed,
            close_listener,
            timer_listener,
            context,
        }
    }
}

///
/// Tcp连接异步服务
///
pub trait AsyncService<S: Socket>: Send + Sync + 'static {
    /// 异步处理已连接
    fn handle_connected(&self, handle: SocketHandle<S>, status: SocketStatus) -> LocalBoxFuture<'static, ()>;

    /// 异步处理已读
    fn handle_readed(&self, handle: SocketHandle<S>, status: SocketStatus) -> LocalBoxFuture<'static, ()>;

    /// 异步处理已写
    fn handle_writed(&self, handle: SocketHandle<S>, status: SocketStatus) -> LocalBoxFuture<'static, ()>;

    /// 异步处理已关闭
    fn handle_closed(&self, handle: SocketHandle<S>, status: SocketStatus) -> LocalBoxFuture<'static, ()>;

    /// 异步处理已超时
    fn handle_timeouted(&self, handle: SocketHandle<S>, status: SocketStatus) -> LocalBoxFuture<'static, ()>;
}
