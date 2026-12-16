#requires -Version 5.1
<#
.SYNOPSIS
  以管理员权限运行 MFT 直读探针（Phase 2 可行性验证）。

.DESCRIPTION
  自动请求 UAC 提权，编译并运行 mft_probe，
  验证 ntfs-ng 能否打开 \\.\C: 并扫描出与 Walk 同量级的统计。
  输出用 Transcript 落盘并在退出后回显。

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts/probe_mft.ps1

.EXAMPLE
  指定卷、线程数、是否无缓冲读：
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts/probe_mft.ps1 `
    -Volume C -Threads 8 -Unbuffered
#>
param(
    [string]$Volume = "C",
    [int]$Threads = 8,
    [int]$ChunkKb = 64,
    [switch]$Unbuffered,
    [switch]$SkipBuild,
    [switch]$__ElevatedChild
)

$ErrorActionPreference = "Stop"

function Test-IsElevated {
    $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object System.Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
}

$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$logDir = Join-Path $root "target/bench-results"
$logFile = Join-Path $logDir "mft-probe-$Volume.log"
New-Item -ItemType Directory -Force -Path $logDir | Out-Null

$probeArgs = @('--volume', $Volume, '--threads', [string]$Threads, '--chunk-kb', [string]$ChunkKb)
if ($Unbuffered) { $probeArgs += '--unbuffered' }

function Invoke-Probe {
    # Start-Process -Verb RunAs 会忽略 -WorkingDirectory，提权进程落在 system32。
    # 必须在这里显式切回项目根，否则 cargo 找不到 Cargo.toml。
    Set-Location -LiteralPath $root
    if (-not $SkipBuild) {
        Write-Host "[build] mft_probe (release) in $root"
        & cargo build --release --bin mft_probe
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE)" }
    }
    $exe = Join-Path $root "target/release/mft_probe.exe"
    if (-not (Test-Path -LiteralPath $exe)) { throw "missing $exe" }
    Write-Host "[admin] elevated=1 PID=$PID cwd=$((Get-Location).Path)"
    & $exe @probeArgs
    if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne $null) {
        throw "mft_probe failed (exit $LASTEXITCODE)"
    }
}

if ($__ElevatedChild) {
    if (-not (Test-IsElevated)) { throw "child not elevated" }
    Start-Transcript -LiteralPath $logFile -Force | Out-Null
    $code = 0
    try { Invoke-Probe } catch { Write-Host ("[ERROR] " + $_.Exception.Message); $code = 1 }
    finally { Stop-Transcript | Out-Null }
    exit $code
}

if (Test-IsElevated) {
    Invoke-Probe
    exit 0
}

Write-Host "[elevate] requesting administrator privileges (UAC prompt)..."
Write-Host "[elevate] volume=$Volume threads=$Threads unbuffered=$Unbuffered"
Write-Host ""

$childArgs = @(
    '-NoProfile', '-ExecutionPolicy', 'Bypass',
    '-File', "`"$PSCommandPath`"",
    '-Volume', $Volume,
    '-Threads', [string]$Threads,
    '-ChunkKb', [string]$ChunkKb,
    '-__ElevatedChild'
)
if ($Unbuffered) { $childArgs += '-Unbuffered' }
if ($SkipBuild) { $childArgs += '-SkipBuild' }

$psExe = Join-Path $PSHOME "powershell.exe"
try {
    $proc = Start-Process -FilePath $psExe `
        -ArgumentList $childArgs `
        -Verb RunAs -WorkingDirectory $root -PassThru -Wait
    $exitCode = $proc.ExitCode
} catch {
    throw "elevation failed or cancelled: $($_.Exception.Message)"
}

Write-Host ""
Write-Host "[elevate] exited with code $exitCode"
if (Test-Path -LiteralPath $logFile) {
    Write-Host "----- probe output -----"
    Get-Content -LiteralPath $logFile
    Write-Host "----- end -----"
}
if ($exitCode -ne 0) { throw "mft probe failed (exit $exitCode)" }
