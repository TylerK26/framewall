<#
.SYNOPSIS
  Build framewall's Windows zip: framewall.exe and framewallw.exe (a release
  build), FFmpeg's DLLs, SudoVDA and ViGEmBus.

.DESCRIPTION
  Every download is pinned by SHA-256. Runs in GitHub Actions
  (.github/workflows/windows.yml) and also with pwsh on Linux.

.EXAMPLE
  pwsh windows/package.ps1 -BinDir target/x86_64-pc-windows-msvc/release -FfmpegDir ffmpeg -Version 0.4.0
#>
param(
    [Parameter(Mandatory)] [string]$BinDir,          # framewall.exe and framewallw.exe
    [string]$FfmpegDir = '',                         # an extracted FFmpeg build (bin\*.dll); default: the pinned one
    [string]$Version = 'dev',
    [string]$OutDir = (Join-Path $PSScriptRoot 'dist'),
    [string]$Cache = (Join-Path (Join-Path $PSScriptRoot 'dist') 'cache'),
    [string]$SevenZip = '7z'
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent

# The FFmpeg the host is built against (FFmpeg 9.1, GPL, shared): keep in
# step with .github/workflows/windows.yml.
$FfmpegPin = @{
    File = 'ffmpeg-n9.1-34-g0cad0744d7-win64-gpl-shared-9.1.zip'
    Url = 'https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-12-13-12-49/ffmpeg-n9.1-34-g0cad0744d7-win64-gpl-shared-9.1.zip'
    Sha = 'bb99022b930c0203071aeaf975fadc6e25439bccde2b9d9959568f609d127669'
}
$pins = @(
    # SudoVDA (MIT/CC0) ships inside Apollo's installer, with nefconc (MIT) to install it.
    @{ File = 'Apollo-0.4.6.exe'
       Url = 'https://github.com/ClassicOldSong/Apollo/releases/download/v0.4.6/Apollo-0.4.6.exe'
       Sha = '42b2aefaacb3474511517a56b96ee9f0517f30ac38b5dd2fda9fd5b478f5021a' },
    @{ File = 'ViGEmBus_1.22.0_x64_x86_arm64.exe'
       Url = 'https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe'
       Sha = '89220a7865076b342892f98865f3499fb7c4cfd673159e89d352c360fd014c6a' }
)

function Get-Pinned($pin) {
    $f = Join-Path $Cache $pin.File
    if ((Test-Path $f) -and (Get-FileHash -Algorithm SHA256 $f).Hash -eq $pin.Sha) { return $f }
    Write-Host "downloading $($pin.Url)"
    Invoke-WebRequest -Uri $pin.Url -OutFile $f -UseBasicParsing
    $h = (Get-FileHash -Algorithm SHA256 $f).Hash
    if ($h -ne $pin.Sha) { Remove-Item $f; throw "$($pin.File): SHA-256 $h, expected $($pin.Sha)" }
    return $f
}
function Invoke-Checked([string]$exe, [string[]]$arguments) {
    & $exe @arguments
    if ($LASTEXITCODE -ne 0) { throw "$exe $($arguments -join ' ') failed ($LASTEXITCODE)" }
}

New-Item -ItemType Directory -Force -Path $Cache, $OutDir | Out-Null
# Absolute: the zip step runs from inside $OutDir.
$OutDir = (Resolve-Path $OutDir).Path
$Cache = (Resolve-Path $Cache).Path
$BinDir = (Resolve-Path $BinDir).Path
$name = "framewall-windows-$Version"
$stage = Join-Path $OutDir $name
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
$files = @{}
foreach ($pin in $pins) { $files[$pin.File] = Get-Pinned $pin }

# --- framewall ---
foreach ($exe in 'framewall.exe', 'framewallw.exe') {
    $p = Join-Path $BinDir $exe
    if (-not (Test-Path $p)) { throw "$exe not found in $BinDir (cargo build --release -p framewall)" }
    Copy-Item $p $stage
}
foreach ($item in 'install.ps1', 'admin-setup.ps1', 'uninstall.ps1', 'README.txt') {
    Copy-Item (Join-Path $PSScriptRoot $item) $stage
}
Copy-Item (Join-Path $repo 'LICENSE') $stage
Copy-Item (Join-Path (Join-Path (Join-Path $repo 'crates') 'host-api') 'config.example.toml') $stage

# --- FFmpeg (libavcodec and what it needs) ---
if (-not $FfmpegDir) {
    $zip = Get-Pinned $FfmpegPin
    $FfmpegDir = Join-Path $Cache 'ffmpeg'
    if (Test-Path $FfmpegDir) { Remove-Item -Recurse -Force $FfmpegDir }
    Expand-Archive -Path $zip -DestinationPath $FfmpegDir
    $FfmpegDir = (Get-ChildItem -Path $FfmpegDir -Directory | Select-Object -First 1).FullName
}
$ffBin = Join-Path $FfmpegDir 'bin'
foreach ($lib in 'avcodec', 'avutil', 'swresample') {
    $dll = Get-ChildItem -Path $ffBin -Filter "$lib-*.dll" | Select-Object -First 1
    if (-not $dll) { throw "FFmpeg: $lib-*.dll missing from $ffBin" }
    Copy-Item $dll.FullName $stage
}

# --- drivers ---
$drivers = Join-Path $stage 'drivers'
New-Item -ItemType Directory -Force -Path $drivers | Out-Null
$sep = [IO.Path]::DirectorySeparatorChar
Invoke-Checked $SevenZip @('x', '-y', "-o$drivers", $files['Apollo-0.4.6.exe'], "drivers${sep}sudovda${sep}*") | Out-Null
$vdaOut = Join-Path $drivers 'sudovda'
Get-ChildItem -Path (Join-Path $drivers 'drivers') | Move-Item -Destination $drivers
Remove-Item (Join-Path $drivers 'drivers')
foreach ($f in 'SudoVDA.dll', 'SudoVDA.inf', 'sudovda.cat', 'sudovda.cer', 'nefconc.exe') {
    if (-not (Test-Path (Join-Path $vdaOut $f))) { throw "SudoVDA: $f missing from Apollo's installer" }
}
Remove-Item -Force (Join-Path $vdaOut '*.bat')
Copy-Item $files['ViGEmBus_1.22.0_x64_x86_arm64.exe'] $drivers

# --- licenses ---
$lic = Join-Path $stage 'licenses'
New-Item -ItemType Directory -Force -Path $lic | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'NOTICE.txt') $lic
Copy-Item (Join-Path $FfmpegDir 'LICENSE.txt') (Join-Path $lic 'FFmpeg-LICENSE.txt')

# --- zip ---
$zipOut = Join-Path $OutDir "$name.zip"
if (Test-Path $zipOut) { Remove-Item $zipOut }
Push-Location $OutDir
try { Invoke-Checked $SevenZip @('a', '-tzip', '-mx=7', $zipOut, $name) | Out-Null } finally { Pop-Location }
$hash = (Get-FileHash -Algorithm SHA256 $zipOut).Hash.ToLower()
Set-Content -Path "$zipOut.sha256" -Value "$hash  $name.zip"
Write-Host "built $zipOut ($([math]::Round((Get-Item $zipOut).Length / 1MB)) MiB, sha256 $hash)"
