# EasyTier v2.6.4 源码级补丁说明（`vendor/easytier`）

我们在阅读 `vendor/easytier`（tag `v2.6.4`）真实源码并结合本机实测日志后，精准定位并修复了原版在**代理 TUN / 上游透明代理 / 多虚拟网卡 / 企业低端口对称 NAT / `lazy_p2p` 双向唤醒**环境下导致打洞失败的 **10 个根源问题**：

## Patch 1：`easytier/src/common/network.rs` — 修复 Windows `InterfaceFilter` 放行虚拟/VPN 网卡与 APIPA
- **原版问题**：Windows 的 `InterfaceFilter::filter_iface` 仅通过 `mac != 0` 判断物理网卡，导致 **Clash `Meta`、深信服 SSL VPN、Hyper-V、VMware、WSL、Tailscale** 以及 **`169.254.x.x` APIPA 废地址** 全部被当成物理网卡塞进 `interface_ipv4s`，污染打洞候选列表并产生大量 `AddrNotAvailable (10049)` 超时。
- **修复内容**：新增 `is_ignored_ipv4()`（过滤 `169.254.0.0/16` APIPA、`198.18.0.0/15` Clash Fake-IP、`100.64.0.0/10` CGNAT 虚拟网）与 `is_virtual_iface_name()`，在源头剔除虚拟/代理网卡。

## Patch 2：`easytier/src/common/network.rs` — 阻断 `local_ipv4()` 把 Clash TUN `198.18.0.1` 注入绑定列表
- **原版问题**：`local_ipv4()` 通过 `connect("8.8.8.8:80")` 获取默认出口 IP；在开启 Clash TUN 模式时必然返回 `198.18.0.1`，随后直接推入 `ret.interface_ipv4s`——导致即使用户勾选了 `bind_device = true`，EasyTier 仍把打洞与节点连接绑定到 Clash TUN 上。
- **修复内容**：在 `do_collect_local_ip_addrs()` 推入 `local_ipv4()` 前执行 `!is_ignored_ipv4(v4_addr)` 校验。

## Patch 3：`easytier/src/common/stun.rs` — STUN 域名解析拒绝 `198.18.0.0/15` Fake-IP
- **原版问题**：`HostResolverIter::next()` 调用 `lookup_host(&host)` 后直接接受返回的任何 IPv4，若命中代理 Fake-IP 会导致 STUN 探测走代理 `gvisor` 栈而误判为 `Symmetric NAT`。
- **修复内容**：在 IPv4 过滤器中直接剔除 `198.18.0.0/15` Fake-IP。

## Patch 4：`easytier/build.rs` — 修复子工作区链接路径 & Win10/11 跳过 legacy Win7 thunk
- **原版问题**：`build.rs` 硬编码了相对路径 `easytier/third_party/x86_64/`，且在 Windows 上强制调用 `thunk::thunk()` 下载 Win7 兼容库并依赖系统安装 `7z`。
- **修复内容**：改用 `CARGO_MANIFEST_DIR` 定位 `third_party`，并将 Win7 `thunk` 改为仅在设置 `EASYTIER_WIN7_THUNK` 时启用。

## Patch 5：`easytier/src/common/stun.rs` + `easytier/src/connector/{udp_hole_punch,tcp_hole_punch,direct}.rs` — 三端全量 STUN 与打洞套接字（UDP + TCP）强制绑定物理出口 (`IP_UNICAST_IF` / `IP_BOUND_IF` / `SO_BINDTODEVICE`)
- **原版问题**：即使配置了 `bind_device = true`，原版 UDP/TCP STUN 探测、`udp_hole_punch`（含 `sym_to_cone` 84 端口数组）、`tcp_hole_punch::bind_addr_for_port` 与 `direct::connect_to_public_ipv4` 全部使用裸 `0.0.0.0` 绑定，未绑定物理网卡。在开启 Clash TUN (`198.18.0.1` / macOS `utun*`) 时，所有 STUN 与打洞包都会被系统路由表送入代理 TUN 虚拟网卡，甚至经海外代理 FullCone UDP 节点绕地球打通高延迟“伪直连”。
- **修复内容**：新增跨平台 `network::primary_physical_ipv4_iface_with_index()` 与 `network::bind_udp_v4_physical(port)`（Windows `IP_UNICAST_IF`、macOS `IP_BOUND_IF`、Linux `SO_BINDTODEVICE`）替换全部裸 UDP 绑定，并在 `TcpStunClient::connect`（Patch 5b）与 `tcp_hole_punch::bind_addr_for_port`（Patch 5c）同步绑定三端主物理出口，实现 Clash TUN **全链路 0 泄露**。

## Patch 6：`easytier/src/common/network.rs` — 调用 Win32 `GetIfEntry` 补全网卡真实硬件描述与连接状态，剔除深信服 VPN 与未连接/APIPA 网卡
- **原版问题**：`network_interface` crate 在 Windows 上不提供适配器描述与链路状态，导致深信服 SSL VPN（友好名仅为 `本地连接`、IP `2.0.1.1`）以及未连接但带 `fe80::` + `169.254.x.x` 的无线/直连虚拟网卡混入 `collect_interfaces` 与 `interface_ipv4s`。
- **修复内容**：新增 `windows_iface_meta(if_index)` 调用 Win32 `GetIfEntry` (`MIB_IFROW`) 读取 `bDescr`、`dwType` 与 `dwOperStatus`，在 `InterfaceFilter` 和 `primary_physical_ipv4_iface()` 中同步过滤未连接网卡（`dwOperStatus != 4/5`）、虚拟/隧道类型（`IF_TYPE_TUNNEL=131`、`IF_TYPE_PROP_VIRTUAL=53`、`SOFTWARE_LOOPBACK=24`）、硬件描述黑名单（`Sangfor`/`VNIC`/`Wintun` 等）以及纯 `fe80::` link-local IPv6。

## Patch 7：`easytier/src/common/stun.rs` + `my-remote-net/src/mesh.rs` — 纯国内 STUN + 阻止上游透明代理海外 IP 污染 `public_ip` 与 `tcp_nat_type`
- **原版问题**：原版 `DEFAULT_TCP_STUN_SERVERS` 全为海外服务器（如 `stun.hot-chilli.net`）；若上级软路由/旁路由配置了海外透明代理，TCP STUN 会返回海外代理出口 IP（实测 `4.79.52.22`）及虚假 `NoPat`，并被 `StunInfoCollector::get_stun_info()` 混入 `public_ip` 与 `tcp_nat_type`，导致对端不断向海外代理 IP 尝试打洞。
- **修复内容**：`get_stun_info()` 仅在 `udp_result` 无公网 IP 时才回退合并 `tcp_result`，且一旦 `tcp_public_ips` 与 `udp_public_ips` 无交集，将 `tcp_nat_type` 置为 `Unknown`（Patch 7b）；同时 `render_hardened_easytier_toml` 显式指定纯国内 UDP STUN 列表（`stun.miwifi.com` / `stun.chat.bilibili.com` / `stun.hitv.com`）。

### TCP STUN 复测与候选地址校验

- `common/tcp_probe_policy.rs` 将配置的 TCP STUN 服务分成每次最多三个的轮换批次。已验证的批次继续使用，网络切换时重置。初次样本不足等 10 秒，出口不一致或等待 UDP 等 30 秒。连续第二次失败等 90 秒，此后等 600 秒。时间从该轮探测结束算起。
- 开启 UDP STUN 后，只有与 UDP 出口一致的具体 TCP 映射才能交给对端。关闭 IPv4 UDP STUN 时，TCP 复测、映射和状态汇报均忽略旧 UDP 出口。更换 UDP 服务器列表会清除旧 UDP 缓存并触发复测。重新启用后须等待新 UDP 出口确认。
- 在 INFO 日志中查找 `TCP STUN probe decision`。字段 `raw` 是 TCP 单独探测的结果，`reason` 区分样本不足、等待 UDP、出口不匹配和校验通过，`retry_secs` 是下一次探测前的等待时间。`verified` 只表示通过出口检查，实际直连仍需核对双方链路。

## Patch 8：`easytier/src/connector/udp_hole_punch/{sym_to_cone,mod}.rs` — 企业/CGNAT 低端口对称 NAT 秒级精准打洞 + 消除等待毛刺
- **原版问题**：
  1. 企业防火墙 / 运营商 PBA-CGNAT 按目标 IP 从低端口段（实测 `2099 / 2173 / 2773`）顺序 `+1` 分配，原版归为 `HardSymmetric` 后做 `1..65535` 盲扫，且每轮先跑 `cone_to_cone`（~5s）+ `try_direct_connect`（~5s）+ 12s 随机盲扫，错过第 0 轮后要等 1~2 分钟；
  2. `send_symmetric_hole_punch_packet` 在 Windows 15.6ms 定时器下触发 4s RPC 超时，且命中后仍傻等 `punch_task.await` 白耗 3.3s。
- **修复内容**：
  - 检测到低端口对称 NAT（`1024 <= min_port <= max_port <= 12000`）时，复用对端兼容的 `EasySym` RPC 在核心低端口段精准扫 120 端口带（Round 0/1 连续优先扫核心段、前 4 轮不跑 12s 盲扫）；
  - 命中建立隧道后立刻 `drop(punch_task)` 返回（省 3.3s）；确认对称 NAT 跳过每轮多余的 `cone_to_cone`（省 5s），`try_direct_connect` 限时 400ms 且仅 Round 0 执行，初始退避降至 `200ms`，将直连打洞收敛到 **1 ~ 3 秒**。

## Patch 9：`easytier/src/connector/direct.rs` — 过滤未打补丁对端广播的 APIPA (`169.254/16`) 与 Fake-IP (`198.18/15`) 废地址
- **原版问题**：当网络中存在未打补丁的官方 EasyTier 节点时，对端会广播大量 `169.254.x.x` APIPA 与 `198.18.x.x` Fake-IP，导致本端不断发起必超时的 TCP `SynSent` 探测。
- **修复内容**：在 `spawn_direct_connect_task` 展开对端 `interface_ipv4s` 前直接过滤 `169.254/16`、`198.18/15`、回环与组播地址。

## Patch 10：`easytier/src/peers/peer_manager.rs` + `my-remote-net/src/mesh.rs` — 修复 `lazy_p2p` 在对称 NAT ↔ 锥形 NAT 下的单向唤醒死角
- **原版问题**：
  1. 在 `Symmetric NAT ↔ Cone NAT` 组合中，只有对称 NAT 端可以发起 `sym_to_cone` 打洞；但原版 `PeerManager` 仅在**本机主动对外发包**时调用 `mark_recent_traffic`，收到远端发来的中继 `PacketType::Data` 数据包时不会唤醒本机打洞器，导致 Cone 端主动连入或探测时，对称 NAT 端长期处于休眠无法打洞。
  2. 一端开启常驻组网（`lazy_p2p = false`）时未同步广播 `need_p2p = true`，无法唤醒处于 `lazy_p2p = true` 的对称 NAT 对端。
- **修复内容**：
  - Patch 10a：在 `PeerManager::start_peer_recv` 收到通过 ACL 的远端 `PacketType::Data` 中继包时，同样登记 `recent_have_traffic` 并触发 `p2p_demand_notify`，实现任意方向首包瞬间唤醒对称端打洞；
  - Patch 10b：`render_hardened_easytier_toml` 在常驻组网模式（`lazy_p2p = false`）下自动写入 `need_p2p = true`，任意一端开启常驻即可双向自动打通 P2P。

## Patch 11：`easytier/src/{peers,connector,common}` — `lazy_p2p` 控制面 1-to-1 唤醒与 OSPF 短窗 boost
- **修复内容**：
  - Patch 11a：在 `DirectConnectorRpc::get_ip_list` 与 `UdpHolePunchRpc::select_punch_listener` 中通过 `BaseController` 透传调用方 `from_peer_id`，实现零广播 1-to-1 唤醒对端 `lazy_p2p` 打洞器；
  - Patch 11b：为出站流量增加 450ms 延迟触发、上限 12s 且直连后立即撤销的短窗 OSPF `need_p2p` boost；
  - Patch 11c：`BackOff::sleep_for_next_backoff_or_retry` 允许新需求唤醒长退避（`>2s`）并重置退避槽位。

## Patch 12：`easytier/src/{common/{network,stun},connector/{mod,udp_hole_punch/{common,sym_to_cone}},peers/peer_manager}.rs` — 修复切网缓存卡死、UDP 防洪风暴与退避失效
- **实测问题**：
  1. **切网后 IP/STUN/打洞套接字长期陈旧**：`IPCollector` 60s 才刷新网卡，切换 Wi-Fi 瞬间还可能因 `interface_ipv4s` 为空使 `bind_device = true` 回退到未绑定 socket 漏进 Clash TUN (`198.18.0.1`)；`StunInfoCollector` 成功后 `sleep(600s)` 且不响应切网事件，导致切网后长达 10 分钟沿用旧公网 IP 与旧 NAT 类型；`UdpSocketArray` 与 `UdpHolePunchListener` 仍绑定在已失效的旧物理 IP 上。
  2. **UDP 突发风暴与退避失效**：`send_symmetric_hole_punch_packet` 内外 `2×2=4` 倍重复发包叠加 `32 端口/1ms` 突发（瞬时 >14,000 pps），同时 `sym_to_cone` 在 `round >= 4` 后仍每轮重复扫已失败的 4 个固定低端口段；`p2p_retry_notify` 被持续转发流量与周期打洞 RPC 每 3s 重置一次，彻底消灭退避，打爆家用路由/运营商 NAT 连接跟踪与 UDP 防洪限速，导致 STUN 超时卡死 `Unknown` 且已打通的直连 8s 后即因 100% 丢包断开。
  3. **UDP STUN 临时为空时海外 TCP STUN 污染 `public_ip`**：UDP STUN 尚未恢复时 `get_stun_info()` 回退合并海外 TCP STUN，把代理出口 IP（如 `4.79.52.22`）写进 `public_ip`。
- **修复内容**：
  - Patch 12a：`IPCollector` 改为 3s（切换/恢复期 1s）轮询本地物理 IPv4 变更；一旦变化立即刷新 `NETWORK_CHANGE_EPOCH`、失效 `PRIMARY_PHYS_IFACE_CACHE`、清空 STUN 缓存并基于代际号（`redetect_epoch`）零丢唤醒立即重测，同时按 `network_epoch` 自动重建 `UdpSocketArray` 与淘汰旧 `UdpHolePunchListener`。
  - Patch 12b：`send_symmetric_hole_punch_packet` 去除冗余内层双发并改为基于墙钟的 ~1500 pps（16 包突发）平稳限速（同时免疫 Windows 15.6ms 定时器抖动）；`sym_to_cone` 仅在早期轮次执行局部端口段扫描（窄段 4 轮、宽段 2 轮），后续轮次不再重复扫描已失败的固定段。
  - Patch 12c：`p2p_retry_notify` 仅在真实空闲→活跃的新需求（`idle_gap >= 10s` 或首次/过期唤醒）时触发，持续中继流量和周期性入站打洞 RPC 不再打断指数退避。
  - Patch 12d：配置了 UDP STUN 时禁止 `get_stun_info()` 在 `udp_public_ips` 为空时回退合并海外 TCP STUN，且 `get_udp_port_mapping_with_socket` 跨不同 STUN 域名各取 1 IP 竞速。
  - Patch 12e：`bind_device = true` 时优先注入当前主物理网卡 IPv4，若切换瞬间无任何可用物理 IPv4 则拒绝非回环连接回退默认路由，彻底杜绝漏进 Clash TUN。

## Patch 13：`easytier/src/common/{network,stun}.rs`（联动 `my-remote-net/src/{net_watch,nic_filter}.rs`）— 消除 OS 路由噪声误杀打洞监听、STUN 多厂商容错与 Windows 默认网关加权
- **实测问题**：
  1. `v0.15.5` 引入的 `net_watch` 直接监听原始内核路由事件并在未过滤 `RTM_MISS`/ARP/虚拟网卡变更且未校验物理出口指纹的情况下调用 `notify_network_changed()`，导致 macOS 每 0.25~3s 飙升 `NETWORK_CHANGE_EPOCH`（8 分钟 848 次），持续处决正在使用的 `UdpHolePunchListener` 并导致 Symmetric 端（如 Windows）陷入 `failed to find listener` 与每轮换端口死循环、无法完成 P2P 打洞；Windows/Linux 也存在虚拟网卡与参数更新误触发风险。
  2. `StunInfoCollector::get_udp_port_mapping_with_socket` 当缓存仅有 1~2 个高丢包/限速 STUN IP 时不会补充解析其他 STUN 域名，`StunClient::bind_request` 背靠背 0ms 双发易撞限速，导致创建打洞监听频繁在 760ms 报 `Not found`。
  3. Windows 端 `primary_physical_ipv4_iface_with_index` 未加权默认 IPv4 网关接口，存在多有线/仅局域网口压过带外网网关 Wi-Fi 口的风险。
- **修复内容**：
  - Patch 13a：`IPCollector` 同步感知外部 `NETWORK_CHANGE_EPOCH` 变更（配合 `net_watch` 物理出口指纹校验后零误报），确保真实切网/切网关时同步触发 `StunInfoCollector::on_network_changed()` 且避免重复递增代际号；Windows `primary_physical_ipv4_iface_with_index` 通过 `GetIpForwardTable` 对默认路由物理接口加权 `+50`。
  - Patch 13b：`StunClient::bind_request` 改为首包立发 + 220ms 错峰重传（正常场景减少 50% STUN 发包，容错 `RecvError::Lagged`）；`get_udp_port_mapping_with_socket` 始终补充解析至多 4 个跨域名候选、按 `/16` 前缀打散厂商顺序并发竞速 3 路，全超时后自动补解析新 IP 兜底。

## Patch 14：`easytier/src/{common/network.rs,connector/udp_hole_punch/{common,sym_to_cone}.rs}` — 防护 Windows `UdpSocketArray` 静默枯竭与恢复 UPnP 1-RTT 直连探测
- **实测问题**：
  1. `UdpSocketArray::add_new_socket` 仅使用 24 字节接收缓冲且对任何 `recv_from` 错误直接 `break` 移除套接字；在 Windows 上收到任何大于 24 字节的 UDP 包会触发 `WSAEMSGSIZE (10040)`（或回退套接字触发 `WSAECONNRESET (10054)`）导致监听池逐步枯竭，而 `prepare_udp_array()` 从不检查剩余套接字数、`send_with_all` 在 0 套接字时也静默返回 `Ok(())`。
  2. `sym_to_cone` 原在 `dst_nat_info == PortRestricted` 时跳过第 0 轮 `try_direct_connect`，导致对端虽通过 `select_punch_listener(prefer_port_mapping: true)` 成功建立 UPnP/IGD 公网映射、却仍被迫走随机生日喷射。
- **修复内容**：
  - 将 `UdpSocketArray` 接收缓冲扩大至 2048 字节、忽略瞬态 `10054`/`10040`/`WouldBlock`/`Interrupted` 错误、为 Windows 回退套接字补齐 `disable_connection_reset`、`prepare_udp_array` 自动补足缺失套接字并在 0 套接字发送时报错重建，同时在 `sym_to_cone punch attempt` 日志中输出 `active_sockets`。
  - 恢复第 0 轮 150ms `try_direct_connect` 探测（不因 `PortRestricted` 跳过），使对称 NAT 面对开启 UPnP/IGD 映射的对端可 1-RTT 秒连。

## Patch 15：`easytier/src/connector/udp_hole_punch/{sym_to_cone,mod,common}.rs` — 素数步长梳状探测（71 步长）+ 企业防火墙 IPS 友好限速与冷却退避
- **实测问题**：
  1. 企业防火墙 / 运营商 PBA-CGNAT 为每个目标 IP 维护独立 `+1` 连续端口计数器（实测同目标连续 5 个 socket 分配 `17971..17975`，而不同目标分布于 `2836` / `3766` / `17970`）；原版 Round 0/1 向 STUN 观测端口上下扫 800 包必然扑空，Round 2 起以 `2×700=1400` 包/0.9s 的高突发随机盲扫不仅平均需 2,000~5,000 包才命中，还极易触发企业防火墙 UDP 端口扫描 IPS 动态拉黑，且 24s 固定退避不断刷新 IPS 封禁计时器导致永久失联。
- **修复内容**：
  - `PunchSymToConeHoleServer` 将探测序列表重构为**素数步长 71 梳状陪集**（`< 84` 个并发 socket，陪集间按黄金分割步长 37 均匀分散、陪集内随机打乱防特征识别，且 Coset 0 优先覆盖热点段 `1024..=24000`）：
    - Round 0 仅发 **340 包（~0.38s）**即在数学上 **100% 必中** `1024..=24000` 内任意 84 端口连续块；
    - Round 0–2 累计仅 **920 包（<2s）**即 **100% 覆盖全部 `1024..=65535`** 连续块（同时对纯随机对称 NAT 保持完全相同的生日攻击命中率）；
  - 仅在 `span <= 400` 的共享紧池启用静态边缘带，宽跨度按目标 IP 分配 NAT 直接进入 Round 0 梳状探测；
  - `send_punch_packet_hard_sym` 改为单趟轻柔 900 pps 限速、远端监听端口变化或超时时重置 `port_idx = 0`，并将长尾退避扩展至 `45s / 90s / 180s` 避免持续刷新企业 IPS 黑名单。

---

## 查看全部补丁差异

```bash
cd vendor/easytier
git diff
```
