param(
    [string]$Version = "0.2.0",
    [string]$SourceDir = "",
    [string]$OutDir = "",
    [string]$OutBaseName = "my-remote-win-x64-setup"
)

$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $SourceDir) {
    $SourceDir = Join-Path $repoRoot "dist\my-remote-win-x64"
}
if (-not $OutDir) {
    $OutDir = Join-Path $repoRoot "dist"
}
$SourceDir = [System.IO.Path]::GetFullPath($SourceDir)
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
$issFile = Join-Path $repoRoot "installer\windows\my_remote.iss"

if (-not (Test-Path (Join-Path $SourceDir "my-remote-app.exe"))) {
    throw "未找到 $SourceDir\my-remote-app.exe，请先运行 scripts\package_win_portable.ps1"
}

$iscc = $null
$cmd = Get-Command iscc -ErrorAction SilentlyContinue
if ($cmd) {
    $iscc = $cmd.Source
}
if (-not $iscc) {
    foreach ($candidate in @(
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe"
    )) {
        if (Test-Path $candidate) {
            $iscc = $candidate
            break
        }
    }
}
if (-not $iscc) {
    throw "未找到 Inno Setup 6 (ISCC.exe)。请先安装 Inno Setup 6（例如 choco install innosetup）"
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
Write-Host "[my_Remote] 正在使用 Inno Setup 编译 Windows 安装包 (v$Version)..." -ForegroundColor Cyan
& $iscc `
    "/DMyAppVersion=$Version" `
    "/DSourceDir=$SourceDir" `
    "/DOutputDir=$OutDir" `
    "/DOutputBaseFilename=$OutBaseName" `
    $issFile
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

$outExe = Join-Path $OutDir "$OutBaseName.exe"
if (-not (Test-Path $outExe)) {
    throw "Inno Setup 执行完成但未生成预期安装包: $outExe"
}

Write-Host "[完成] Windows 安装包已生成:" -ForegroundColor Green
Get-Item $outExe | Select-Object Name, @{N='SizeMB';E={[math]::Round($_.Length/1MB,2)}}, LastWriteTime | Format-Table -AutoSize
