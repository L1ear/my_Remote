param(
    [Parameter(Mandatory=$true)][string]$Network,
    [Parameter(Mandatory=$true)][string]$Secret,
    [string]$Ipv4 = "10.126.126.2/24",
    [string]$Peer = "tcp://dreamlife.indevs.in:11010",
    [switch]$P2pOnly,
    [switch]$LazyP2p,
    [switch]$NoTun,
    [switch]$UseDebug
)

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $NoTun -and -not $isAdmin) {
    Write-Host "[提示] 创建 Windows Wintun 虚拟网卡需要管理员权限，请右键以「管理员身份运行」PowerShell 后再执行本脚本！" -ForegroundColor Yellow
    exit 1
}

$oldEt = Get-Process -Name "easytier-gui", "easytier-core" -ErrorAction SilentlyContinue
if ($oldEt) {
    Write-Host "[提示] 检测到官方 EasyTier 进程仍在运行 (PID: $($oldEt.Id -join ', '))，请先在托盘右键退出 easytier-gui 以免端口 11010 / IP 冲突！" -ForegroundColor Yellow
    exit 1
}

$releaseExe = "d:\my_Remote\target\release\my-remote-app.exe"
$debugExe = "d:\my_Remote\target\debug\my-remote-app.exe"
Remove-Item "d:\my_Remote\target\release\my-remote-app.running*.exe" -Force -ErrorAction SilentlyContinue
if (-not $UseDebug -and (Test-Path $releaseExe)) {
    $exe = $releaseExe
} elseif (Test-Path $debugExe) {
    $exe = $debugExe
} else {
    Write-Host "[错误] 未找到 my-remote-app.exe，请先执行 cargo build --release -j 4 -p my-remote-app --features embedded-easytier" -ForegroundColor Red
    exit 1
}

$argsList = @(
    "mesh-up",
    "--network", $Network,
    "--secret", $Secret,
    "--ipv4", $Ipv4,
    "--peer", $Peer
)
if ($P2pOnly) { $argsList += "--p2p-only" }
if ($LazyP2p) { $argsList += "--lazy-p2p" }
if ($NoTun) { $argsList += "--no-tun" }

Write-Host "[my_Remote] 启动自研内嵌加固版 EasyTier 组网 ($exe)..." -ForegroundColor Cyan
& $exe @argsList
