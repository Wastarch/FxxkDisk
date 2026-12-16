# Scan baseline collector for FxxkDisk (Windows / PowerShell 5.1+).
#
# Measures only our own scanner against the filesystem traversal lower bound:
#   1. bench/scan_bench  - pure read_dir traversal lower bound
#   2. scan_verify       - FxxkDisk scan kernel (8 threads by default)
#
# Writes per-path JSON plus summary.tsv / summary.json under
# target/bench-results/scan-<tag>/.
#
# Typical run (release build + 3 rounds on the default path set):
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/bench_baseline.ps1 -Repeat 3
#
# Re-summarize an existing tag without running benchmarks:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/bench_baseline.ps1 `
#     -SummarizeOnly -Tag <tag>

param(
    [int]$Repeat = 3,
    [int]$Threads = 8,
    [int]$Top = 100,
    [string[]]$Paths = @(),
    [string]$Tag = "",
    [switch]$SkipBuild,
    [switch]$SummarizeOnly
)

$ErrorActionPreference = "Stop"

$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $root

if ($Repeat -lt 1) { throw "-Repeat must be >= 1" }
if ($Threads -lt 1) { throw "-Threads must be >= 1" }
if ($Top -lt 1) { throw "-Top must be >= 1" }
if ($Tag -ne "" -and $Tag -notmatch '^[A-Za-z0-9._-]+$') {
    throw "-Tag may only contain letters, digits, dot, underscore, hyphen"
}
if ($SummarizeOnly -and $Tag -eq "") {
    throw "-SummarizeOnly requires -Tag"
}
if ($Tag -eq "") {
    $Tag = Get-Date -Format "yyyyMMdd-HHmmss"
}

if ($Paths.Count -gt 0) {
    $expandedPaths = @()
    foreach ($item in $Paths) {
        foreach ($part in ($item -split '[,;]')) {
            $trimmed = $part.Trim().Trim('"').Trim("'")
            if ($trimmed -ne "") { $expandedPaths += $trimmed }
        }
    }
    if ($expandedPaths.Count -eq 0) {
        throw "-Paths produced no usable paths"
    }
    $Paths = $expandedPaths
} else {
    $Paths = @(
        "E:/bench/100k",
        "E:/bench/1m",
        "C:/Windows",
        "C:/Users/$env:USERNAME",
        "C:/"
    )
}

$outDir = Join-Path $root "target/bench-results/scan-$Tag"
$scanVerify = Join-Path $root "target/release/scan_verify.exe"
$scanBench = Join-Path $root "bench/target/release/scan_bench.exe"

New-Item -ItemType Directory -Force -Path $outDir | Out-Null

function Write-Utf8NoBom {
    param([string]$LiteralPath, [string]$Text)
    $enc = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($LiteralPath, $Text, $enc)
}

function Get-SafeLabel {
    param([string]$PathText)
    $s = $PathText -replace '[:/\\\s]+', '_'
    $s = $s.Trim('_')
    if ($s -eq "") { return "root" }
    return $s
}

function Get-Field {
    param($Object, [string]$Name, $Default = $null)
    if ($null -eq $Object) { return $Default }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -eq $prop -or $null -eq $prop.Value) { return $Default }
    return $prop.Value
}

function Format-Runs {
    param($Json)
    $runs = Get-Field $Json "runs_ms"
    if ($null -eq $runs) { return "" }
    return (@($runs) | ForEach-Object { [string]$_ }) -join ","
}

if (-not $SummarizeOnly) {
    if (-not $SkipBuild) {
        Write-Host "[build] scan_verify (release)"
        & cargo build --release --bin scan_verify
        if ($LASTEXITCODE -ne 0) { throw "cargo build scan_verify failed (exit $LASTEXITCODE)" }

        Write-Host "[build] scan_bench (release)"
        & cargo build --release --manifest-path bench/Cargo.toml --bin scan_bench
        if ($LASTEXITCODE -ne 0) { throw "cargo build scan_bench failed (exit $LASTEXITCODE)" }
    }

    foreach ($exe in @($scanVerify, $scanBench)) {
        if (-not (Test-Path -LiteralPath $exe)) {
            throw "missing $exe; run without -SkipBuild or build release binaries first"
        }
    }

    $ranCount = 0
    foreach ($p in $Paths) {
        if (-not (Test-Path -LiteralPath $p)) {
            Write-Warning "skip missing path: $p"
            continue
        }

        $label = Get-SafeLabel $p
        $benchFile = Join-Path $outDir "scan_bench-$label.json"
        $verifyFile = Join-Path $outDir "scan_verify-$label.json"

        Write-Host ""
        Write-Host "[bench] $p (repeat=$Repeat)"

        $benchLines = & $scanBench --path $p --repeat $Repeat --json
        if ($LASTEXITCODE -ne 0) { throw "scan_bench failed for $p (exit $LASTEXITCODE)" }
        Write-Utf8NoBom $benchFile ((@($benchLines) -join "`n") + "`n")

        $verifyLines = & $scanVerify --path $p --threads $Threads --top $Top --repeat $Repeat --json
        if ($LASTEXITCODE -ne 0) { throw "scan_verify failed for $p (exit $LASTEXITCODE)" }
        Write-Utf8NoBom $verifyFile ((@($verifyLines) -join "`n") + "`n")

        Write-Host "  -> $benchFile"
        Write-Host "  -> $verifyFile"
        $ranCount += 1
    }
    if ($ranCount -eq 0) {
        throw "no valid paths were benchmarked; check -Paths (use commas or pass once per path)"
    }
}

$rows = New-Object System.Collections.Generic.List[object]
$benchFiles = @(Get-ChildItem -LiteralPath $outDir -Filter "scan_bench-*.json" | Sort-Object Name)

foreach ($file in $benchFiles) {
    $label = $file.BaseName -replace '^scan_bench-', ''
    $bench = Get-Content -LiteralPath $file.FullName -Raw | ConvertFrom-Json
    $verifyPath = Join-Path $outDir "scan_verify-$label.json"
    $verify = $null
    if (Test-Path -LiteralPath $verifyPath) {
        $verify = Get-Content -LiteralPath $verifyPath -Raw | ConvertFrom-Json
    }

    $pathText = [string](Get-Field $bench "path" $label)
    $rows.Add([pscustomobject]@{
        Path      = $pathText
        Tool      = "scan_bench"
        Repeat    = [string](Get-Field $bench "repeat" "")
        BestMs    = [string](Get-Field $bench "best_ms" (Get-Field $bench "elapsed_ms" ""))
        MedianMs  = [string](Get-Field $bench "median_ms" "")
        WorstMs   = [string](Get-Field $bench "worst_ms" "")
        RunsMs    = Format-Runs $bench
        Files     = [string](Get-Field $bench "files" "")
        Dirs      = [string](Get-Field $bench "dirs" "")
        Bytes     = [string](Get-Field $bench "bytes" "")
        PeakRssMb = ""
        Denied    = [string](Get-Field $bench "denied_dirs" "")
        IoErrors  = [string](Get-Field $bench "io_errors" "")
    })

    if ($null -ne $verify) {
        $rows.Add([pscustomobject]@{
            Path      = [string](Get-Field $verify "path" $pathText)
            Tool      = "scan_verify"
            Repeat    = [string](Get-Field $verify "repeat" "")
            BestMs    = [string](Get-Field $verify "best_ms" (Get-Field $verify "elapsed_ms" ""))
            MedianMs  = [string](Get-Field $verify "median_ms" "")
            WorstMs   = [string](Get-Field $verify "worst_ms" "")
            RunsMs    = Format-Runs $verify
            Files     = [string](Get-Field $verify "files" "")
            Dirs      = [string](Get-Field $verify "dirs" "")
            Bytes     = [string](Get-Field $verify "bytes" "")
            PeakRssMb = [string](Get-Field $verify "peak_rss_mb" "")
            Denied    = [string](Get-Field $verify "denied" "")
            IoErrors  = [string](Get-Field $verify "io_errors" "")
        })
    }
}

$rowArray = $rows.ToArray()
$summaryTsv = Join-Path $outDir "summary.tsv"
$summaryJson = Join-Path $outDir "summary.json"
$tsvText = ($rowArray | ConvertTo-Csv -NoTypeInformation -Delimiter "`t") -join "`n"
$jsonText = ConvertTo-Json -InputObject $rowArray -Depth 4
Write-Utf8NoBom $summaryTsv ($tsvText + "`n")
Write-Utf8NoBom $summaryJson ($jsonText + "`n")

Write-Host ""
Write-Host "[done] $outDir"
Write-Host ""
$rowArray |
    Format-Table Path, Tool, Repeat, BestMs, MedianMs, WorstMs, Files, Dirs, PeakRssMb, Denied, IoErrors -AutoSize |
    Out-String -Width 4096 |
    Write-Host
Write-Host "summary.tsv : $summaryTsv"
Write-Host "summary.json: $summaryJson"
