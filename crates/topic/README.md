# pi_topic

`TopicIndex<K, V>` 用 zenoh-keyexpr 的 KeBoxTree 保存 MQTT 过滤器，使用 parking_lot 读写锁允许并发查询。每个索引独立，调用方按协议分别创建。`insert(filter, id, value)` 在同一过滤器下按 id 替换，`remove(filter, &id)` 删除单项，`lookup(topic)` 返回全部匹配值的副本。调用者负责订阅来源、去重和共享组选择。

输入最多 65535 字节、128 层。支持空层、单层通配 `+` 和尾部多层通配 `#`。首层通配不会匹配以 `$` 开头的主题。普通层按字节编码，避免第三方表达式语法改变字面含义。共享订阅由 Broker 拆出组名后再索引。
