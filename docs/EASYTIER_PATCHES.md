# EasyTier v2.6.4 源码级补丁说明（`vendor/easytier`）

我们在阅读 `vendor/easytier`（tag `v2.6.4`）真实源码并结合本机实测日志后，精准定位并修复了原版在**代理 TUN / 上游透明代理 / 多虚拟网卡 / 企业低端口对称 NAT / `lazy_p2p` 双向唤醒 / `no_tun` 动态端口转发**环境下导致打洞或转发失败的 **11 个根源问题**：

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

## Patch 11：`easytier/src/gateway/socks5.rs` — 修复 `no_tun` 动态端口转发二次重建失效
- **原版问题**：在 `Socks5Server::run_net_update_task` 中，当所有动态 `port_forward` 规则被移除（`cancel_tokens.is_empty()` 且未开启 SOCKS5）时，代码调用 `net.lock().await.take()` 销毁了 `smoltcp` 用户态协议栈，却没有重置局部变量 `prev_ipv4`。后续再通过 `ConfigRpc::patch_config` 动态添加新的端口转发（例如 Android 手机端无 VPN `no_tun` 模式连续发起多次远控会话）时，因 `prev_ipv4 == cur_ipv4` 分支被跳过，`net` 永远为 `None`，导致第二次及之后的转发静默失败。
- **修复内容**：在 `net.lock().await.take()` 之后同步执行 `prev_ipv4 = None;`，保证每次重建动态 UDP/TCP 端口转发都能完整恢复 `Socks5ServerNet`。

---

## 查看全部补丁差异

```bash
cd vendor/easytier
git diff
```
