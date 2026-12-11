# 临时协助

两端使用同一台 Lucidesk 协助服务器。被控端在「我的设备」点击「生成远控码」，将 8 位数字发给协助者。主控端输入远控码并点击「连接」。被控端确认申请人后点击「允许控制」，才开始共享画面和键鼠控制。

远控码从生成起有效 5 分钟，接到首个申请后即失效。拒绝、取消、关闭被控端主窗口或断开后，下次协助重新生成远控码。在主窗口顶端点击「结束协助」可立即停止会话。Windows 和 macOS 可作为被控端，Linux 可发起协助。macOS 被控端须有录屏和辅助功能权限。

临时协助复用现有 QUIC 桌面会话和证书指纹校验。双方从客户端主动发起 HTTPS WebSocket 连接，服务器匹配申请并中继加密的 QUIC 数据包。首版中继需要承担画面流量，可从双端不同网络验证连接。临时会话权限限于屏幕与键鼠。

## 手机远控

Android 通过「手机远控」页面的统一二维码绑定电脑，详见 [Android 主控端](ANDROID_VIEWER.md)。手机远控与桌面临时协助可以共用同一台服务器。

## 部署服务器

从仓库根目录构建并启动协助服务。示例假定 HTTPS 反向代理和协助服务运行在同一台服务器上。

```sh
cargo build --release -p my-remote-assist-server
./target/release/my-remote-assist-server --listen 127.0.0.1:8787 --trust-local-proxy
```

将 `/v1/assistance` 映射到本机服务，并向该路径转发 WebSocket Upgrade。使用 `--trust-local-proxy` 时，由代理覆盖 `X-Real-IP` 以启用每个来源 IP 的限流。服务在内存中保存邀请码和连接，多实例部署需要保证协助双方进入同一实例。

```nginx
location = /v1/assistance {
    proxy_pass http://127.0.0.1:8787;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Real-IP $remote_addr;
    proxy_read_timeout 90s;
}
```

在两端的「设置 → 访问安全 → 临时协助服务器」填入 HTTPS 根地址，例如 `https://assist.example.com`。构建安装包时也可设置 `LUCIDESK_ASSISTANCE_URL`，客户端配置为空时使用该地址。开发时可在本机测试 `http://127.0.0.1:8787`。

## 为正式安装包启用手机跨网连接

1. 用同一版本的协助服务开启手机路由。将 `/v1/mobile` 的 HTTPS WebSocket Upgrade 转发到协助服务，保留 `/v1/assistance` 供原有临时协助使用。两端必须连接到同一个协助实例。
2. 如果要启用跨网 UDP 直连探测，启动服务时加上 `--mobile-udp-listen 0.0.0.0:8788`，并允许外网访问这个 UDP 端口。转发到不同公网端口时，加上 `--mobile-udp-port <公网端口>`。客户端使用 HTTPS 域名的 IPv4 地址发送 UDP 探测，HTTPS 和 UDP 可以经独立的代理转发。没有 UDP 探测时，跨网连接使用 WebSocket 中继。
3. 在 GitHub 仓库 Actions Variables 中设置 `LUCIDESK_MOBILE_RELAY_URL` 为服务的 HTTPS 根地址。发布工作流将它编入桌面安装包。Android 从连接码读取服务地址，用户无需填写。

自建版本可在构建桌面客户端时传入同名环境变量。未预置时，桌面端也接受已有的协助服务器配置，服务器需提供 `/v1/mobile`。手机连接和绑定在钉扎电脑证书的 QUIC 会话中完成，中继只转发加密的数据包。

## 验收

1. 两台电脑分别接入宽带和手机热点，在尚未填写私人网络的情况下，用一个有效远控码建立会话。确认在被控端同意前无画面和键鼠输入。
2. 确认键鼠可用。被控端点击「结束协助」，主控端失去画面和控制，旧码不能再次发起申请。
3. 验证拒绝、输错、过期和重复输入时的提示。重新生成码后再建立一次会话。
