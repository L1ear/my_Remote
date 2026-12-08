# 临时协助

两端使用同一台 Lucidesk 协助服务器。被控端在「我的设备」点击「生成远控码」，将 8 位数字发给协助者。主控端输入远控码并点击「连接」。被控端确认申请人后点击「允许控制」，才开始共享画面和键鼠控制。

远控码从生成起有效 5 分钟，接到首个申请后即失效。拒绝、取消、关闭被控端主窗口或断开后，下次协助重新生成远控码。在主窗口顶端点击「结束协助」可立即停止会话。Windows 和 macOS 可作为被控端，Linux 可发起协助。macOS 被控端须有录屏和辅助功能权限。

临时协助复用现有 QUIC 桌面会话和证书指纹校验。双方从客户端主动发起 HTTPS WebSocket 连接，服务器匹配申请并中继加密的 QUIC 数据包。首版中继需要承担画面流量，可从双端不同网络验证连接。临时会话权限限于屏幕与键鼠。

## 从电脑端打开 Android 下载入口

在「我的设备」点击「手机远控」，展开「下载 Android App」可扫码打开官方发布页。发布方也可在编译桌面客户端时设置 `LUCIDESK_ANDROID_DOWNLOAD_URL`，把下载二维码指向公开的 HTTPS 下载地址。

安装后，在电脑的手机远控弹窗点击「生成临时协助码」，用 Android App 扫码提交申请。也可展开「手动输入」，填写协助服务器和远控码。电脑端确认请求后开始远控。尚未配置服务时，可从弹窗打开「访问安全」设置。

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

## 验收

1. 两台电脑分别接入宽带和手机热点，在尚未填写私人网络的情况下，用一个有效远控码建立会话。确认在被控端同意前无画面和键鼠输入。
2. 确认键鼠可用。被控端点击「结束协助」，主控端失去画面和控制，旧码不能再次发起申请。
3. 验证拒绝、输错、过期和重复输入时的提示。重新生成码后再建立一次会话。
