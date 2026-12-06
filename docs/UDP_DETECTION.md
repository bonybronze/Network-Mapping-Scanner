# UDP 服务识别与独立探测内核

[文档中心](README.md) · [服务探测分批计划](https://github.com/wshijiang/network-mapping/blob/main/docs/SERVICE_DETECTION_ROADMAP.md)

## 当前任务与库 API

plan v2 的 `udp_inventory` 支持下列默认协议，以及可单独选择的 NTP 和 STUN。DNS、NTP 和 STUN 复用独立库 `scanner_rs::udp_probe` 的报文校验。

UDP 任务默认选择 DNS、EtherNet/IP、经典 BACnet/IP（仅 IPv4）、SNMPv3、CoAP、RPCbind v4、SQL Browser、HTTP/3、QUIC、DTLS 和 TFTP，填写常用或自定义 UDP 端口即可。要缩小探测范围，可在控制台调整勾选，或在 API 的 `required_services` 中传入协议列表。已有 `udp_passive` 历史记录仍可查看。

扫描节点在每个 IP 与 UDP 端口上按任务中的协议顺序探测。首次收到有效且匹配的响应后记录该服务，跳过该端点的剩余协议，然后处理下一端点。当前协议未确认时继续尝试下一个适用协议。控制台按列表显示顺序提交已选协议，API 可通过 `required_services` 的顺序指定探测优先级。

先升级服务端，再配套升级扫描节点和 IPC 3 Worker，最后升级控制台。服务端会按任务保存的协议列表和节点的探测预算分配任务。新建默认 UDP 任务需要支持 11 个默认候选的节点。端点投影迁移及 API 示例见[服务协议识别与部署](https://github.com/wshijiang/network-mapping/blob/main/docs/SERVICE_PROTOCOLS.md#udp-主动任务)。

## 协议范围

| 协议 | 请求 | 响应关联与证据 |
| --- | --- | --- |
| DNS | 根 SOA，RD=0，无 ANY/EDNS/DNSSEC 或外部查询名 | 来源端点、事务 ID、完整消息和原问题匹配；记录数字 RCODE、TC、AA，不保留记录 |
| NTP | 48 字节 v4 mode 3 客户端请求 | 来源端点、mode 4、版本、stratum、originate 时间戳匹配；记录协议版本和 KoD，不推断软件版本 |
| STUN | 20 字节 Binding 请求 | 来源端点、magic cookie、96 位事务 ID、长度和 TLV 边界；成功要求合法 mapped-address，错误要求合法 error-code；不保存地址、软件名或错误原因 |
| SNMPv3（161） | 无凭据的 USM 引擎发现 | 校验关联的 USM Report，保留协议版本和确认类型 |
| CoAP（5683） | 根资源的可确认 GET | 校验同一消息的 ACK、Token 和响应结构，保留响应码；空 ACK 保持未确认 |
| RPCbind v4（111） | ONC RPC NULL | 校验请求关联和接受状态，保留 RPCbind 版本；不查询注册表 |
| SQL Browser（1434） | SSRP 单播发现 | 按来源端点和接收窗口关联，校验实例记录，只保留实例数 |
| HTTP/3（443） | QUIC 握手，ALPN `h3` | 固定目标 IP 和端口，完成证书校验和 `h3` 协商后记录握手证据 |
| QUIC（DoQ 常用 853） | QUIC 握手，ALPN `doq` | 证书校验和 `doq` 协商成功后记录 QUIC，DNS 查询及其结果不在范围内 |
| DTLS（例如 CoAPS 的 5684） | DTLS 1.2 握手 | 校验证书和服务名后记录 DTLS 1.2，不交换应用数据 |
| TFTP（69） | 随机文件名的只读请求 | 等待来自目标 IP 的「文件不存在」或「访问违规」应答，接受服务端切换源端口，记录错误码和端口切换状态 |

证书签给域名时，在高级识别参数中填写 TLS 服务名（API 为 `service_probe_options.server_name`）。省略时按目标 IP 验证证书。私有 CA 可通过 `tls_ca_pem` 增加。TLS 服务名用于 SNI 和证书验证，连接始终使用任务中的 IP 和端口。HTTP/3 和 QUIC 使用 Quinn，每次最多发送 32 个 QUIC 数据报。DTLS 使用 OpenSSL，GNU/Linux 构建时需 OpenSSL 开发库，运行时需配套动态库；发布的 musl 构建静态链接。DTLS 1.3、PSK 和客户端证书认证暂未接入。

TFTP 只接收首轮错误应答。以目标 IP、独立客户端源端口及探测窗口关联结果。TFTP 错误没有事务 ID，关联强度低于带随机事务 ID 的协议。探测不继续文件传输，也不保存服务端返回的错误文本。

请求 ID 使用平台安全随机源，每次重试更换。NTP 当前只接受基本 48 字节响应，带认证或扩展的其他长度保持未确认。STUN 仅执行 Binding 探测。

## API 与边界

`probe(SocketAddr, UdpService, ProbeOptions, watch::Receiver<bool>)` 返回结构化 `ProbeResult`。默认每次超时 2 秒、2 次尝试；允许 1–2 次及单次不超过 5 秒。取消信号为 true 或控制通道关闭均停止。调用方必须在授权目标范围内执行，负责全局/每 IP 速率、并发、任务期限和持久化；当前库 API 不提供批量扫描入口。

独立库的连接式 UDP 按来源 IP 和端口过滤响应。拒绝端口 0、未指定地址、组播和有限广播（含 IPv4-mapped IPv6）。接收缓冲多保留一个字节，超过 8 KiB 的报文整体拒绝，最多处理 32 个不匹配报文；DNS 在解码前限制声明的记录总数为 64。无效数据不能延长绝对超时。

| status | 含义 |
| --- | --- |
| identified | 已收到匹配协议响应，含 service 和有界 evidence |
| no_response | 未收到有效匹配响应；不能解释为 closed，也不证明 open |
| port_unreachable | 系统报告 ConnectionRefused；依赖平台 ICMP 交付能力 |
| response_limit | 无效/超限响应达到预算，识别未完成 |
| cancelled | 控制通道取消或关闭，识别未完成 |

其他 I/O 错误以 Result 错误返回，不伪装成无响应。错误、未确认和取消不得清除已有成功服务证据。

## 当前任务与后续范围

DNS TCP/UDP、DoH、DoT、VNC 及工业协议的实际范围见[完整支持矩阵](https://github.com/wshijiang/network-mapping/blob/main/docs/SERVICE_PROTOCOLS.md)。UDP 任务继续使用 plan v2 和含传输协议的端点标识。

[DNS 扩展计划](https://github.com/wshijiang/network-mapping/blob/main/docs/DNS_DOH_DOT_VNC_PLAN.md)与[工业协议计划](https://github.com/wshijiang/network-mapping/blob/main/docs/INDUSTRIAL_SERVICE_DETECTION_PLAN.md)保留分批设计历史，当前能力以支持矩阵和任务文档为准。

SNMPv3 目前仅确认 USM 发现响应。CoAP 目前仅识别在 ACK 中携带响应的明文单播端点。QUIC 识别限于证书已验证的 `h3` 或 `doq` 握手。NBNS、Memcached UDP、SIP 与 mDNS/SSDP 发现暂未提供。

## 验证

从扫描端仓库执行以下命令。

```sh
cargo test --locked --lib udp_probe
cargo test --locked --lib scan::engines::udp
cargo test --locked --lib scan::engines::http3
cargo test --locked --lib scan::engines::dtls
cargo test --locked --lib scan::engines::tftp
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

测试包括协议正反例、回显、错误事务 ID、其他来源、超限数据、重试旧响应、无响应、取消及 IPv4/IPv6 回环。测试需要本地 UDP socket 权限；全部使用回环地址，不访问外部目标。它们不是线上节点或真实服务端到端验收。
