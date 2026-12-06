<#
.SYNOPSIS
  Build framewall's Windows zip: the host, the patched Sunshine, an embedded
  Python with PySide6 (for the panel editor), SudoVDA and ViGEmBus.

.DESCRIPTION
  Every download is pinned by SHA-256. Runs in GitHub Actions
  (.github/workflows/windows.yml) and also with pwsh on Linux.

.EXAMPLE
  pwsh windows/package.ps1 -SunshineZip build/cpack_artifacts/Sunshine.zip -Version 0.3.0
#>
param(
    [Parameter(Mandatory)] [string]$SunshineZip,   # Sunshine.zip from `cpack -G ZIP` (patched build)
    [string]$Version = 'dev',
    [string]$OutDir = (Join-Path $PSScriptRoot 'dist'),
    [string]$Cache = (Join-Path (Join-Path $PSScriptRoot 'dist') 'cache'),
    [string]$Python = 'python',                     # any Python 3 with pip, to fetch the PySide6 wheels
    [string]$SevenZip = '7z'
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent

$PythonVersion = '3.14.10'
$PySideVersion = '6.12.1'
$pins = @(
    @{ File = "python-$PythonVersion-embed-amd64.zip"
       Url = "https://www.python.org/ftp/python/$PythonVersion/python-$PythonVersion-embed-amd64.zip"
       Sha = '90905e64a840557d8c1bc4f5b74db3d7ee85e3ffb217611cac1c7813acea4159' },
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
$SunshineZip = (Resolve-Path $SunshineZip).Path
$name = "framewall-windows-$Version"
$stage = Join-Path $OutDir $name
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
$files = @{}
foreach ($pin in $pins) { $files[$pin.File] = Get-Pinned $pin }

# --- the host ---
$hostOut = Join-Path $stage 'host'
New-Item -ItemType Directory -Force -Path $hostOut | Out-Null
foreach ($item in 'framewall', 'framewall-panels', 'config.example.toml', 'framewall_host') {
    Copy-Item -Recurse (Join-Path (Join-Path $repo 'host') $item) $hostOut
}
Get-ChildItem -Path $hostOut -Recurse -Directory -Filter '__pycache__' | Remove-Item -Recurse -Force
foreach ($item in 'install.ps1', 'admin-setup.ps1', 'uninstall.ps1', 'framewall.cmd', 'README.txt') {
    Copy-Item (Join-Path $PSScriptRoot $item) $stage
}
Copy-Item (Join-Path $repo 'LICENSE') $stage

# --- Sunshine (patched; cpack's zip may hold one top folder) ---
$sun = Join-Path $stage 'sunshine'
Expand-Archive -Path $SunshineZip -DestinationPath $sun
$top = @(Get-ChildItem -Path $sun)
if ($top.Count -eq 1 -and $top[0].PSIsContainer -and -not (Test-Path (Join-Path $sun 'sunshine.exe'))) {
    Get-ChildItem -Path $top[0].FullName -Force | Move-Item -Destination $sun
    Remove-Item $top[0].FullName
}
if (-not (Test-Path (Join-Path $sun 'sunshine.exe'))) { throw "no sunshine.exe at the top of $SunshineZip" }
# Sunshine's service/firewall helper scripts don't apply: framewall runs it.
$p = Join-Path $sun 'scripts'
if (Test-Path $p) { Remove-Item -Recurse -Force $p }

# --- embedded Python + PySide6 (for framewall-panels) ---
$py = Join-Path $stage 'python'
Expand-Archive -Path $files["python-$PythonVersion-embed-amd64.zip"] -DestinationPath $py
$pth = Get-ChildItem -Path $py -Filter 'python3*._pth' | Select-Object -First 1
Add-Content -Path $pth.FullName -Value 'Lib\site-packages'
$site = Join-Path (Join-Path $py 'Lib') 'site-packages'
Invoke-Checked $Python @('-m', 'pip', 'install', '--disable-pip-version-check', '--no-compile',
    '--target', $site, '--platform', 'win_amd64', '--implementation', 'cp',
    '--python-version', ($PythonVersion -replace '^(\d+\.\d+).*', '$1'), '--only-binary=:all:',
    "PySide6-Essentials==$PySideVersion")
# framewall-panels uses QtCore, QtGui, QtWidgets and QtNetwork only: keep
# those (221 MB -> 54 MB; tested with the embedded Python, TLS via Schannel).
$qt = Join-Path $site 'PySide6'
$keepTop = '^(__init__\.py|_config\.py|_git_pyside_version\.py|py\.typed|support|plugins|pyside6\.abi3\.dll|(msvcp|vcruntime|concrt|vccorlib|vcomp|vcamp)140.*\.dll|Qt6(Core|Gui|Widgets|Network)\.dll|Qt(Core|Gui|Widgets|Network)\.pyd)$'
Get-ChildItem -Path $qt | Where-Object { $_.Name -notmatch $keepTop } | Remove-Item -Recurse -Force
$keepPlugins = 'platforms', 'styles', 'tls', 'imageformats', 'iconengines', 'networkinformation', 'generic'
Get-ChildItem -Path (Join-Path $qt 'plugins') | Where-Object { $keepPlugins -notcontains $_.Name } | Remove-Item -Recurse -Force
Get-ChildItem -Path (Join-Path $site 'shiboken6') | Where-Object { $_.Name -match '^(include|lib)$|\.(lib|pyi)$' } | Remove-Item -Recurse -Force
$bin = Join-Path $site 'bin'
if (Test-Path $bin) { Remove-Item -Recurse -Force $bin }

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
Copy-Item (Join-Path $py 'LICENSE.txt') (Join-Path $lic 'Python-LICENSE.txt')
foreach ($info in Get-ChildItem -Path $site -Directory -Filter '*.dist-info') {
    $dest = Join-Path $lic ($info.Name -replace '-[\d.]+\.dist-info$', '')
    New-Item -ItemType Directory -Force -Path $dest | Out-Null
    Copy-Item (Join-Path $info.FullName 'METADATA') $dest
    Get-ChildItem -Path $info.FullName -Recurse -File | Where-Object { $_.Name -match '^(LICENSE|COPYING)' -or $_.Directory.Name -eq 'licenses' } |
        Copy-Item -Destination $dest
}

# --- zip ---
$zip = Join-Path $OutDir "$name.zip"
if (Test-Path $zip) { Remove-Item $zip }
Push-Location $OutDir
try { Invoke-Checked $SevenZip @('a', '-tzip', '-mx=7', $zip, $name) | Out-Null } finally { Pop-Location }
$hash = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
Set-Content -Path "$zip.sha256" -Value "$hash  $name.zip"
Write-Host "built $zip ($([math]::Round((Get-Item $zip).Length / 1MB)) MiB, sha256 $hash)"
