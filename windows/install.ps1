<#
.SYNOPSIS
  Install framewall's Windows host from this folder (the extracted zip).

.DESCRIPTION
  1. As administrator (one UAC prompt): trusts SudoVDA's certificate and
     installs the SudoVDA virtual display driver, optionally ViGEmBus (the
     headset's controllers as an Xbox controller), and opens framewall's port
     in the firewall (TCP and UDP, private and domain networks).
  2. As you: copies framewall to -InstallDir, writes
     %APPDATA%\framewall\config.toml if there is none, adds `framewall` to
     your PATH, and runs `framewall install` (starts it now and at every
     login).

  Run it again to update; your config and pairing are kept.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File .\install.ps1
#>
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\framewall'),
    [switch]$NoViGEm,      # don't offer ViGEmBus
    [switch]$Yes,          # don't ask (accept the SudoVDA certificate, install ViGEmBus)
    [switch]$SkipAdmin     # skip the administrator part (driver, firewall)
)
$ErrorActionPreference = 'Stop'
# Started by "Run with PowerShell" (its own window): keep the window open at the end.
$ownWindow = [Environment]::CommandLine -like "*$PSCommandPath*"
trap {
    Write-Host "framewall: $_" -ForegroundColor Red
    if ($ownWindow) { Read-Host 'Press Enter to close' | Out-Null }
    exit 1
}
$src = $PSScriptRoot
if (-not (Test-Path (Join-Path $src 'framewall.exe'))) {
    throw "framewall.exe not found next to install.ps1: run it from the extracted framewall zip"
}

# The config, and its port (default 48389).
$configDir = Join-Path $env:APPDATA 'framewall'
$configFile = Join-Path $configDir 'config.toml'
if (-not (Test-Path $configFile)) {
    New-Item -ItemType Directory -Force -Path $configDir | Out-Null
    Copy-Item (Join-Path $src 'config.example.toml') $configFile
    Write-Host "framewall: wrote $configFile"
}
$port = 48389
$m = Select-String -Path $configFile -Pattern '^\s*port\s*=\s*(\d+)' | Select-Object -First 1
if ($m) { $port = [int]$m.Matches[0].Groups[1].Value }

# 1. Administrator part.
if (-not $SkipAdmin) {
    # One string, each path quoted: Start-Process joins an array without quoting.
    $adminArgs = "-NoProfile -ExecutionPolicy Bypass -File `"$(Join-Path $src 'admin-setup.ps1')`" " +
                 "-DriverDir `"$(Join-Path $src 'drivers')`" -Port $port"
    if ($NoViGEm) { $adminArgs += ' -NoViGEm' }
    if ($Yes) { $adminArgs += ' -Yes' }
    $p = Start-Process -FilePath 'powershell.exe' -ArgumentList $adminArgs -Verb RunAs -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "the administrator part failed or was cancelled (exit $($p.ExitCode))" }
}

# 2. Stop a running framewall before replacing its files (this version's,
#    or the Python/Sunshine one before 0.4).
$installedExe = Join-Path $InstallDir 'framewall.exe'
$oldCmd = Join-Path $InstallDir 'framewall.cmd'
if (Test-Path $installedExe) { & $installedExe uninstall | Out-Null }
elseif (Test-Path $oldCmd) { & $oldCmd uninstall | Out-Null }

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
# What earlier versions installed and this one doesn't.
foreach ($old in 'host', 'python', 'sunshine', 'framewall.cmd') {
    $p = Join-Path $InstallDir $old
    if (Test-Path $p) { Remove-Item -Recurse -Force $p }
}
Remove-Item -Force (Join-Path ([Environment]::GetFolderPath('Programs')) 'Framewall panels.lnk') -ErrorAction SilentlyContinue
Get-ChildItem -Path $InstallDir -Filter '*.dll' -ErrorAction SilentlyContinue | Remove-Item -Force
foreach ($item in (Get-ChildItem -Path $src)) {
    if ($item.Name -in 'install.ps1', 'admin-setup.ps1') { continue }
    $to = Join-Path $InstallDir $item.Name
    if (Test-Path $to) { Remove-Item -Recurse -Force $to }
    Copy-Item -Recurse $item.FullName $to
}

# `framewall` on PATH (user).
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not $userPath) { $userPath = '' }
if (($userPath -split ';') -notcontains $InstallDir) {
    [Environment]::SetEnvironmentVariable('Path', (($userPath.TrimEnd(';') + ';' + $InstallDir).TrimStart(';')), 'User')
    Write-Host "framewall: added $InstallDir to your PATH (new terminals)"
}

# 3. Start it (and at every login).
& $installedExe install
if ($LASTEXITCODE -ne 0) { throw "framewall install failed" }
# The firewall rules cover private and domain networks only.
$public = @(Get-NetConnectionProfile -ErrorAction SilentlyContinue | Where-Object { $_.NetworkCategory -eq 'Public' })
if ($public) {
    Write-Host ''
    Write-Host 'framewall: these networks are Public, so the headset cannot connect through them:' -ForegroundColor Yellow
    foreach ($n in $public) { Write-Host "    $($n.InterfaceAlias) ($($n.Name))" -ForegroundColor Yellow }
    Write-Host '  If the headset uses one (Wi-Fi, Ethernet or the Steam Frame adapter), set it to Private:' -ForegroundColor Yellow
    Write-Host '  Settings > Network & internet > the network > Network profile type > Private network' -ForegroundColor Yellow
}
Write-Host ''
Write-Host 'Done. Open framewall-vr on the headset and pick this PC: it shows a 4-digit PIN.'
Write-Host 'Then, in a new terminal on this PC:  framewall pair <PIN>'
if ($ownWindow) { Read-Host 'Press Enter to close' | Out-Null }
