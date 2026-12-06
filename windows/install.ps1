<#
.SYNOPSIS
  Install framewall's Windows host from this folder (the extracted zip).

.DESCRIPTION
  1. As administrator (one UAC prompt): trusts SudoVDA's certificate and
     installs the SudoVDA virtual display driver, optionally ViGEmBus (the
     headset's controllers as an Xbox controller), and opens the firewall
     ports framewall needs (private and domain networks).
  2. As you: copies framewall to -InstallDir, writes
     %APPDATA%\framewall\config.toml if there is none, adds `framewall` to
     your PATH and "Framewall panels" to the Start menu, and runs
     `framewall install` (starts it now and at every login).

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
$py = Join-Path $src 'python\python.exe'
if (-not (Test-Path $py)) { throw "python\python.exe not found next to install.ps1: run it from the extracted framewall zip" }

# The ports, from the config (default port 48389).
$configDir = Join-Path $env:APPDATA 'framewall'
$configFile = Join-Path $configDir 'config.toml'
if (-not (Test-Path $configFile)) {
    New-Item -ItemType Directory -Force -Path $configDir | Out-Null
    Copy-Item (Join-Path $src 'host\config.example.toml') $configFile
    Write-Host "framewall: wrote $configFile (edit the presets, then run 'framewall install' again)"
}
$hostDir = Join-Path $src 'host'
$ports = & $py -c "import sys; sys.path.insert(0, sys.argv[1]); from framewall_host import config; c = config.load(); print(','.join(map(str, c.firewall_ports('tcp'))) + ' ' + ','.join(map(str, c.firewall_ports('udp'))))" $hostDir
if ($LASTEXITCODE -ne 0) { throw "can't read $configFile" }
$tcp, $udp = $ports.Trim() -split ' '

# 1. Administrator part.
if (-not $SkipAdmin) {
    # One string, each path quoted: Start-Process joins an array without quoting.
    $adminArgs = "-NoProfile -ExecutionPolicy Bypass -File `"$(Join-Path $src 'admin-setup.ps1')`" " +
                 "-DriverDir `"$(Join-Path $src 'drivers')`" -TcpPorts $tcp -UdpPorts $udp"
    if ($NoViGEm) { $adminArgs += ' -NoViGEm' }
    if ($Yes) { $adminArgs += ' -Yes' }
    $p = Start-Process -FilePath 'powershell.exe' -ArgumentList $adminArgs -Verb RunAs -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "the administrator part failed or was cancelled (exit $($p.ExitCode))" }
}

# 2. Stop a running framewall before replacing its files.
$installedCmd = Join-Path $InstallDir 'framewall.cmd'
if (Test-Path $installedCmd) { & $installedCmd uninstall | Out-Null }

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
foreach ($item in 'host', 'python', 'sunshine', 'drivers', 'licenses', 'framewall.cmd', 'uninstall.ps1', 'README.txt', 'LICENSE') {
    $from = Join-Path $src $item
    if (-not (Test-Path $from)) { continue }
    $to = Join-Path $InstallDir $item
    if (Test-Path $to) { Remove-Item -Recurse -Force $to }
    Copy-Item -Recurse $from $to
}

# `framewall` on PATH (user).
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not $userPath) { $userPath = '' }
if (($userPath -split ';') -notcontains $InstallDir) {
    [Environment]::SetEnvironmentVariable('Path', (($userPath.TrimEnd(';') + ';' + $InstallDir).TrimStart(';')), 'User')
    Write-Host "framewall: added $InstallDir to your PATH (new terminals)"
}

# Start menu: Framewall panels.
$programs = [Environment]::GetFolderPath('Programs')
$shell = New-Object -ComObject WScript.Shell
$lnk = $shell.CreateShortcut((Join-Path $programs 'Framewall panels.lnk'))
$lnk.TargetPath = Join-Path $InstallDir 'python\pythonw.exe'
$lnk.Arguments = '"' + (Join-Path $InstallDir 'host\framewall-panels') + '"'
$lnk.WorkingDirectory = $InstallDir
$lnk.Description = "Resize and place framewall-vr's panels in the headset, live"
$lnk.Save()

# 3. Start it (and at every login).
& (Join-Path $InstallDir 'framewall.cmd') install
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
Write-Host 'Done. Pair from Moonlight on the headset, then enter the PIN in the web UI shown above.'
if ($ownWindow) { Read-Host 'Press Enter to close' | Out-Null }
