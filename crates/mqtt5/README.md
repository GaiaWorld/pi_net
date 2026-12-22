# pi_mqtt5

单节点内存 Broker，两个版本共用一份会话和订阅表。支持 MQTT 3.1.1 与 MQTT 5 的 QoS 0 子集。没有持久化、普通离线消息队列、QoS 1/2 投递或集群。旧平台 MQTT crate 无需参与。

从 pi_net 根目录执行 `cargo run -p pi_mqtt5 --example broker`。示例在本机 TCP 1883 和 WebSocket 8083 监听，按回车停止。同时设置 `MQTT_CERT` 和 `MQTT_KEY` 后使用 TLS 和 WSS。示例使用开放策略，适合本机联调。

- `Broker::default()` 创建允许匿名转发的 Broker。`Broker::new(Config, Arc<dyn Hooks>)` 可接入认证、逐项订阅授权、异步发布审核和生命周期通知。`Broker` 本身可克隆，克隆共享状态。
- `Server::bind(broker.clone(), Listeners { ... })` 启动一组 TCP 和 WS 端口。成功返回的 Server 要保留到停止。`shutdown` 或 Drop 请求关闭这组监听并停止该 Broker。沿用 pi_tcp 的 close，不提供所有底层线程已退出的保证。
- `publish` 返回匹配数、入队数和跳过数。`send` 按 UUID 定向投递。`subscribe`、`unsubscribe`、`unsubscribe_all` 处理服务端受管的订阅，客户端退订只清理自己的记录。`connection`、`session`、`subscriptions`、`subscribers` 提供状态查询。在线操作使用连接 ID，重连时更换 ID。
- 输入按连接增量解码。协议任务通过有界通道和 pi_net 适配器传递字节，写任务观察可写回调，进度等待最长 3 秒。该回调可能对应部分写入。QoS 0 的入队成功无法证明客户端收到数据。内存会话、保留值和遗嘱定期清理。异步审核按连接顺序转发，等待期间可以处理心跳。
- `Config::default()` 的单包上限为 1 MiB，最多 4096 个连接、8192 个会话、4096 个保留主题，每个会话 256 个过滤器。`pi_topic` 限制为 128 层。自行设置上限时需同时考虑正文、每连接队列和 WS 消息组装的内存。pi_ws 完成组帧后本适配器才检查输入长度。
- 双版本按接收方协议编码。5.0 支持别名、订阅标识、No Local、保留选项、共享订阅、用户属性和回应属性。发布及遗嘱限制 QoS 0，订阅可以申请更高等级，实际只授予 0。3.1.1 的 RPC 私有头由网关处理。库只传递标准主题和正文。

运行 `cargo test -p pi_mqtt5 -p pi_topic` 检查会话接管、订阅来源、共享订阅、队列饱和、过期和主题匹配。
