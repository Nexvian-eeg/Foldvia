# 双平面网络与自动路由（2026-11-28，历史节点）

> 本页记录协议 v4 阶段的实现与验收。当前协议为 5，后台直连升级、双平面迁移与当前承载机制以 [稳定会话与路径](session-paths.md) 为准；当前剩余工作见 [工程交接](handoff.md)。本页的 v4 协议约定、待完成清单和测试结论不代表当前状态。

本节点采用协议 v4，不能与旧 C# 或 Rust v3 服务混连。官方/自建服务器及 LAN 独立身份保持隔离；本轮没有生产部署。

## 所有权

- `core/application.rs` 单独持有模式、确认请求、会话和任务生命周期。切换作用域取消旧任务并关闭两条传输平面。
- `core/peer/link.rs` 统一已授权连接的 Noise、媒体密钥分发、双向 UDP 返回路径验证与最终提交。LAN、P2P、中继使用同一实现；媒体和文件模块不选择路线。
- `core/peer/routing.rs` 使用会话状态机依次尝试 LAN → P2P → 当前服务器中继。直接路线各有 6 秒总预算；候选以 250 ms 间隔竞争证书固定的 QUIC 拨号，失败时立即补下一个候选，避免失效网卡耗尽整条路线预算。只有一个候选执行 Noise/路径证明/授权提交，其余连接由取消守卫关闭。身份/授权/协议错误终止，路径不可达/超时才能换路；明确的原生网络 I/O 不可达与本地地址消失共用同一可用性判断，未知错误不据文字推断。一次提交覆盖两条平面，不会把只有 QUIC 可用的桌面会话视作成功。
- `core/peer/network.rs` 持有选定服务器的探测连接、20 秒更新周期和当前地址观测。Quinn 与媒体仍各有一个 socket；探测复用已有媒体收包者，不增加 QUIC UDP 分用协议。

## LAN 独立模式

无需账号或服务器。IPv4/IPv6 链路本地 multicast 用 9 位控制码发现设备，TTL/hops 为 1；响应只包含随机查询 nonce、设备 ID、证书指纹和两个端口，不包含验证码。512 字节固定请求限制反射放大，响应有速率上限。相同控制码发现多个身份或证书时拒绝选择。

使用 opaque-ke 4.0.1 的 OPAQUE、Ristretto255、TripleDH/SHA-512 与 Argon2 完成验证码认证。会话上下文绑定实际 TLS exporter、双方自签名描述符、上线 epoch、权限、控制码及本轮凭据代次。验证码不作为明文或可离线枚举的客户端摘要发送。客户端 Argon2 在阻塞工作池执行；两份同时进行的认证、每分钟最多 8 次失败或未完成尝试用于限制 6 位验证码在线猜测，不是在线人数或账号限制。

验证码认证成功后仍必须由被控端确认。LAN 不提供同账号免确认。授权由被控端私钥签名，作用域为 `Lan { host, instance }`，不伪造 ServerId。实例变更、凭据轮换及确认等待超时取消未完成请求；既有会话在手工轮换时继续，禁用入站或关闭作用域则关闭入站会话；快速禁用再启用也不能恢复原有会话。保存无关设置不改变该撤销代次。

参考 API：[OPAQUE 文档](https://docs.rs/opaque-ke/4.0.1/opaque_ke/)。这不是对本产品或当前库版本完成独立安全审计的声明。

## NAT 观测与打洞

客户端用同一个 Quinn endpoint 连接当前服务器的固定 QUIC 网络端口。设备租约和私钥签名证明绑定实际 TLS exporter；服务器得到可靠平面的源地址。每台设备只保留一条探测连接，重连关闭旧连接。

观察可靠连接的失败显式区分临时可用性和终止错误。证书/身份/协议等验证失败停止该作用域的观察，不能把错误字符串转换为不可达后继续请求 P2P/Relay。真实超时保留 Quinn 的原始关闭原因；临时 DNS 解析失败可以重试，权限拒绝和无效配置停止。LAN 发现候选与服务器 DNS 候选复用同一网络可用性策略。

服务器通过认证 QUIC 流签发短期随机 UDP 探测 ticket。媒体 socket 使用独立方向 HKDF/ChaCha20-Poly1305 密钥发送固定 512 字节报文；服务器 challenge 绑定真实源地址，客户端确认 cookie 后才记录该原生 UDP 地址。ticket 限时、有界，每份最多处理 64 个认证报文，不允许用 HTTP 提交的地址直接建立转发。丢失或重放的旧 ticket 不能把端点迁移到其他地址。

P2P 路由请求唤醒被控端；被控端使用原 Quinn socket 主动连接控制端观测地址，Punch 签名绑定该连接的 TLS exporter、设备描述符及服务器授权。控制端同时尝试被控端候选。被控端再按本会话授权读取服务器已经证明的独立媒体端点，不从 QUIC 源 IP 推断 UDP 公网 IP。随后 Noise 内协商媒体路径，两端主动发送加密 challenge，验证双向原生 UDP。没有根据单一探测服务器宣称完成 NAT 类型分类或解决所有对称 NAT。

Quinn 的 `local_ip()` 只保证入站 dst_ip，主动连接可能返回 None。通配地址主动连接通过不发送数据的 UDP `connect` 查询 OS 路由表，取得实际本地接口。Windows 显式 IPv6 绑定采用 v6-only，通配 `[::]` 保留双栈；线上的媒体地址比较忽略仅本机有效的 IPv6 zone ID，实际发送保留本机 zone。

## 当前服务器中继

可靠平面由双方各自向选中服务器建立本会话专用 Quinn 连接。服务器校验租约、连接签名、授权、角色、最终权限和当前会话状态，再配对并有界转发双向流。首流及后续文件/剪贴板流仍分别使用 Noise IK；服务器不持有端到端内容密钥。关闭一个会话不会关闭其他会话的连接。

原生 UDP 媒体通过独立服务器 UDP 入口转发原有 AEAD 密文。双方在自己的地址族上访问同一服务器，握手用显式 Relay 媒体目标，不能要求两端看到相同的服务器 IP；IPv6 被控端与 IPv4 控制端可经双栈服务中继。只授权文件的会话不建立媒体转发槽。只有已配对、已授权会话的两个已证明地址能够互相转发；还需校验通过 QUIC 分角色签发的独立 hop key、16 字节逐包认证标签及 1024 包防重放窗口。伪造源地址或旧密文不能通过中继准入。hop key 不能解密内部媒体密文。最大 1226 字节 UDP 载荷保留在 IPv6 最小 MTU 预算内；媒体 Pacing、FEC/NACK、编码码率和文件带宽预算计入所选路线的实际封装开销。服务器不解密、重编码媒体，不使用 QUIC Datagram 承载视频。文件/剪贴板仍使用现有 BulkGate 及媒体反馈预算；首个控制流和后续辅助流的优先级在中继的两个 QUIC 发送方向上保留，端点和中继共用同一组优先级常量。

中继和端点每 3 秒复核同一 Directory 授权，撤销、注销、解绑及权限变化结束会话。关闭连接后，端点完成有界的角色授权撤销，中继也收回自己的已配对会话；统一由 Directory 完成清理。被控端结束入口验证设备租约、宿主身份和 epoch，控制端租约不能冒用。活动授权改为 45 秒续租，设备在线心跳不能维持已经停止会话心跳的旧授权；避免原先一次提交后占用配额 24 小时。原始签名授权仍只允许一次新连接提交。

未认证握手有独立 256 并发上限和 QUIC Retry 地址校验；已认证容量由 `online_devices + 2 × remote_sessions` 推导，默认 16384 个网络连接槽，不能误读为 256 个用户上限。默认仍为 8192 台在线设备、4096 个远控会话。每台被控设备最多 8 个远控会话、客户端最多 16 个同时入站握手，均不是账号数或服务器在线人数上限。

## 运行与验证边界

除现有 HTTP loopback 后端配置外，Rust 服务端新增：

```powershell
$env:FOLDVIA_QUIC_BIND='[::]:47981'
$env:FOLDVIA_MEDIA_BIND='[::]:47982'
```

HTTPS `/remotelink/server/status` 返回服务身份、协议与网络端口/证书指纹。公网需要直接放行这两个 UDP 端口；HTTP 反向代理不能替代 QUIC/原生 UDP 入口。现有 C# 部署、数据与反向代理没有被修改。

本机测试使用实际 Axum、Quinn、OPAQUE、Noise、原生 UDP 和应用 actor，覆盖独立 LAN 发现/确认/文件、错误验证码/凭据轮换、IPv4/IPv6 中继、P2P 打洞签名、自动换路、撤销和辅助加密流。通过延后应用入站接收者制造直接路线超时，属于真实套接字故障注入，不能写成公网 NAT 实测。

UDP 接收先读取完整的标准 UDP 载荷，再按 512 字节探测和 1226 字节媒体中继上限验证；避免 Windows 的 WSAEMSGSIZE 把单个非法大包升级为接收任务退出。可恢复的 ICMP/连接重置错误不会关闭共享接收者。大包之后继续进行真实握手、认证媒体和文件传输的回归使用实际 socket。

新增容量验收已经覆盖 2000 个真实账号、认证 QUIC 观察连接和独立原生 UDP hub，保持 45 秒并重复探测；服务器与客户端同进程，测试 QUIC 客户端共用一个 endpoint，不是 2000 路视频中继吞吐验收。30/40/80 Mbps 和不限速的常规及延迟/丢包/乱序中继矩阵采用实际授权、Quinn、Noise、媒体双层认证与共享 FIFO 整形，负载为合成媒体和可靠数据，不能写成硬件画质验收或公网 NAT 成功率。详见验收记录。

尚需完成：公网两机和移动/运营商网络、实际端口受限与对称 NAT、长稳及独立服务器资源/更大规模并发测量；跨注册代次恢复与跨会话 QoS。当前作用域的可靠链路和真实视频单平面故障恢复均已通过全新授权验收，早期系统许可提示阻挡仅作为历史记录。最新受限 NAT、实际 GPU 显示与输入恢复见[媒体故障验收](benchmarks/media-recovery.json)。

可复现的本地命令（资源句柄检查须串行，硬件检查只捕获自有窗口）：

```powershell
cargo clippy --workspace --all-targets --release --offline -- -D warnings
cargo test --workspace --release --offline -- --test-threads=1
cargo test -p foldvia-core --release --offline --test lan --test lan_application -- --test-threads=1
cargo test -p foldvia-server --release --offline --test network_routes -- --test-threads=1
cargo test -p foldvia-server --release --offline --test video_session wgc_hardware_video_through_current_server_relay -- --ignored --nocapture --test-threads=1
cargo test -p foldvia-server --release --offline --test video_session wgc_media_only_faults_reauthorize_and_restore_the_actual_controller -- --ignored --nocapture --test-threads=1
```

本轮续接结果：路径、媒体生命周期与拥塞恢复调整后 111 项普通测试通过；8 个实际加密中继整形场景连续两轮通过，40→16 Mbps 骤降自适应检查通过。2000 个认证 QUIC 观察连接/原生 UDP 探测短时保持采用既有报告，未重复不受影响的容量门禁。当前作用域恢复已验证全新授权、确认和无写入重放，桌面控制专项覆盖可用性终止和正常 Stop，见[恢复设计](reconnection.md)。早期硬件数据按源码阶段保留，最新硬件及恢复视图验收记录见[开发状态](development-status.md)、[验收范围](benchmarks/network-routing.json)及[中继整形数值](benchmarks/relay-network-matrix.json)。

后续登录生命周期节点：整工作区 122 项普通测试、全目标 Clippy、Release 与实际媒体单平面恢复再次通过；登录意图独立于注册，已验证不写盘的账号在独立服务进程重启后重新绑定，并明确发起全新授权的中继文件会话。旧活动会话跨注册自动续接仍未完成，详见[注册恢复范围](benchmarks/registration-recovery.json)。没有为这些账号变化重复容量和带宽矩阵，也没有把本机进程验证写成公网 NAT 成功率。
