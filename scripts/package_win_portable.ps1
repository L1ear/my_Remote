param(
    [string]$OutDir = "",
    [string]$TargetDir = "",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) {
    $OutDir = Join-Path $repoRoot "dist\my-remote-win-x64"
}
if (-not $TargetDir) {
    $TargetDir = Join-Path $repoRoot "target\release"
}
$exe = Join-Path $TargetDir "my-remote-app.exe"

if (-not $SkipBuild -and -not (Test-Path $exe)) {
    Write-Host "[my_Remote] 正在编译 Windows Release 主程序..." -ForegroundColor Cyan
    Push-Location $repoRoot
    try {
        cargo build --release -p my-remote-app --features embedded-easytier
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path $exe)) {
    Write-Host "[错误] 未找到 $exe，请先执行 cargo build --release -p my-remote-app --features embedded-easytier" -ForegroundColor Red
    exit 1
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$thirdPartyDllDir = Join-Path $repoRoot "vendor\easytier\easytier\third_party\x86_64"
foreach ($f in @("my-remote-app.exe", "wintun.dll", "Packet.dll")) {
    $src = Join-Path $TargetDir $f
    if (-not (Test-Path $src) -and $f -ne "my-remote-app.exe") {
        $fallback = Join-Path $thirdPartyDllDir $f
        if (Test-Path $fallback) { $src = $fallback }
    }
    if (-not (Test-Path $src)) {
        Write-Host "[错误] 缺少依赖文件: $src" -ForegroundColor Red
        exit 1
    }
    $dst = Join-Path $OutDir $f
    if ($f -eq "my-remote-app.exe" -and (Test-Path $dst)) {
        $oldRunning = Join-Path $OutDir "my-remote-app.prev.exe"
        Remove-Item $oldRunning -Force -ErrorAction SilentlyContinue
        try {
            Copy-Item $src $dst -Force -ErrorAction Stop
        } catch {
            Move-Item $dst $oldRunning -Force
            Copy-Item $src $dst -Force
        }
    } else {
        try { Copy-Item $src $dst -Force -ErrorAction Stop } catch {}
    }
}

# 附带 vcruntime140.dll，避免目标机器缺少 VC++ 运行库
$vcCandidates = @(
    (Join-Path $repoRoot "dist\my-remote-phase2-win-x64\vcruntime140.dll"),
    "$env:SystemRoot\System32\vcruntime140.dll"
)
foreach ($vc in $vcCandidates) {
    if (Test-Path $vc) {
        try { Copy-Item $vc (Join-Path $OutDir "vcruntime140.dll") -Force -ErrorAction Stop } catch {}
        break
    }
}

# 清理旧的压测脚本（如存在）
Remove-Item (Join-Path $OutDir "start_host.ps1"), (Join-Path $OutDir "test_connect.ps1") -Force -ErrorAction SilentlyContinue

@'
param(
    [Parameter(Mandatory=$true)][string]$Network,
    [Parameter(Mandatory=$true)][string]$Secret,
    [Parameter(Mandatory=$true)][string]$Ipv4,
    [string]$Peer = "tcp://dreamlife.indevs.in:11010",
    [switch]$LazyP2p,
    [switch]$P2pOnly,
    [switch]$NoTun
)

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $NoTun -and -not $isAdmin) {
    Write-Host "[提示] 创建 Wintun 虚拟网卡需要管理员权限，请右键以「管理员身份运行」PowerShell 后重试（或加 -NoTun）。" -ForegroundColor Yellow
    exit 1
}

$oldEt = Get-Process -Name "easytier-gui", "easytier-core" -ErrorAction SilentlyContinue
if ($oldEt) {
    Write-Host "[提示] 检测到官方 EasyTier 仍在运行 (PID: $($oldEt.Id -join ', '))，请先退出以免端口 11010 / IP 冲突。" -ForegroundColor Yellow
    exit 1
}

$exe = Join-Path $PSScriptRoot "my-remote-app.exe"
$argsList = @("mesh-up", "--network", $Network, "--secret", $Secret, "--ipv4", $Ipv4, "--peer", $Peer)
if ($LazyP2p) { $argsList += "--lazy-p2p" }
if ($P2pOnly) { $argsList += "--p2p-only" }
if ($NoTun) { $argsList += "--no-tun" }

Write-Host "[my_Remote] 启动加固版自研组网 ($Ipv4)..." -ForegroundColor Cyan
& $exe @argsList
'@ | Set-Content -Encoding UTF8 (Join-Path $OutDir "start_mesh.ps1")

@'
param(
    [string]$Bind = "",
    [int]$Port = 21180
)

$exe = Join-Path $PSScriptRoot "my-remote-app.exe"

if (-not $Bind) {
    $etIp = (Get-NetIPAddress -InterfaceAlias "et_*" -AddressFamily IPv4 -ErrorAction SilentlyContinue | Select-Object -First 1).IPAddress
    if ($etIp) {
        $Bind = "${etIp}:${Port}"
        Write-Host "[my_Remote] 自动检测到虚拟组网网卡 IP: $etIp" -ForegroundColor Green
    } else {
        Write-Host "[提示] 未检测到 EasyTier 虚拟网卡 (et_*)，请先用管理员 PowerShell 运行 .\start_mesh.ps1，或手动指定 -Bind 127.0.0.1:21180 进行单机测试。" -ForegroundColor Yellow
        exit 1
    }
}

Write-Host "[my_Remote] 启动 Windows 真实桌面共享 ($Bind)..." -ForegroundColor Cyan
& $exe desktop-host --bind $Bind
'@ | Set-Content -Encoding UTF8 (Join-Path $OutDir "start_desktop_host.ps1")

@'
param(
    [Parameter(Mandatory=$true)][string]$Addr,
    [string]$Pair = "",
    [switch]$ViewOnly
)

$exe = Join-Path $PSScriptRoot "my-remote-app.exe"
if ($Addr -notmatch ":\d+$") {
    $Addr = "${Addr}:21180"
}

$argsList = @("desktop-connect", "--addr", $Addr)
if ($Pair) { $argsList += @("--pair", $Pair) }
if ($ViewOnly) { $argsList += "--view-only" }

Write-Host "[my_Remote] 启动 1:1 物理像素 4:4:4 远程桌面窗口 -> $Addr ..." -ForegroundColor Cyan
& $exe @argsList
'@ | Set-Content -Encoding UTF8 (Join-Path $OutDir "connect_desktop.ps1")

@'
my_Remote Windows 原生全功能便携版（原生 GPU 桌面端 + 自研加固 EasyTier P2P 组网 + 4:4:4 远程桌面）
====================================================================================================

【推荐方式：直接双击启动原生图形界面（零命令行、免百位配对码）】
  1. 双击运行 my-remote-app.exe（如需内置自动组网，点击界面左下角「以管理员重启启用组网」即可一键提权）
  2. 首次打开在左侧「网络与安全设置」填入私人网络名称与密钥（可选设置 6~8 位固定访问密码，默认同网一键免密），点击「保存并立即生效」
  3. 两台或多台 Win/Mac/Linux 设备填入相同网络身份后，设备卡片会自动出现在「设备列表」
  4. 点击卡片上的「一键连接」：自动拉起按需组网 -> 秒级 P2P 打洞 -> 4:4:4 远程桌面自适应窗口直达！
  5. 若需支持锁屏解锁 (Win+L)、UAC 弹窗与开机无人值守，在设置页点击「一键安装并启动系统服务」即可。
  6. 软件内置 GitHub Releases 自动更新：发现新版本点击「立即更新并重启」自动验签热替换并无缝重启服务。

【远控窗口顶部悬浮控制条 & 快捷键】
  - 默认「自适应等比缩放」（彻底告别跨分辨率超大窗口），点击顶部胶囊或按 F10 一键切换「1:1 原始物理像素」
  - F11：无边框全屏 / 退出全屏
  - Scroll Lock（1:1 模式下）：切换画布平移模式（方向键或鼠标中键拖拽）
  - 左侧边栏随时切换「允许被控」与「手动常驻组网」（默认空闲零打洞待机）
  - 首次跨机连接如遇 Windows 防火墙弹窗，请勾选「专用+公用网络」允许访问

【高级 CLI 兼容脚本（仅在需要命令行调试或一次性临时配对码时使用）】
  - .\start_mesh.ps1 / .\start_desktop_host.ps1 / .\connect_desktop.ps1
'@ | Set-Content -Encoding UTF8 (Join-Path $OutDir "README_DEPLOY.txt")

$distRoot = Split-Path -Parent $OutDir
$zipPath = Join-Path $distRoot "my-remote-win-x64.zip"
Remove-Item $zipPath -Force -ErrorAction SilentlyContinue
$zipItems = Get-ChildItem $OutDir -File | Where-Object { $_.Name -notlike "*.prev.exe" -and $_.Name -notlike "*.running*.exe" -and $_.Name -notlike "*.broken.exe" }
Compress-Archive -Path $zipItems.FullName -DestinationPath $zipPath -Force

Write-Host "[完成] 全功能合一便携包已生成:" -ForegroundColor Green
Get-ChildItem $OutDir | Select-Object Name, Length, LastWriteTime | Format-Table -AutoSize
Get-Item $zipPath | Select-Object Name, @{N='SizeMB';E={[math]::Round($_.Length/1MB,2)}}, LastWriteTime | Format-Table -AutoSize
