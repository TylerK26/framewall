<#
.SYNOPSIS
  Remove framewall's Windows host. Your config and pairing
  (%APPDATA%\framewall) are kept unless -Purge.

.DESCRIPTION
  Stops framewall and its login entry, removes its files, PATH entry, Start
  menu shortcut and firewall rules. With -RemoveDriver also the SudoVDA
  device and its certificate (other programs, e.g. Apollo, may use them).
#>
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\framewall'),
    [switch]$RemoveDriver,
    [switch]$Purge
)
$ErrorActionPreference = 'Continue'
$cmd = Join-Path $InstallDir 'framewall.cmd'
if (Test-Path $cmd) { & $cmd uninstall }

$admin = @"
Get-NetFirewallRule -Group 'framewall' -ErrorAction SilentlyContinue | Remove-NetFirewallRule
"@
if ($RemoveDriver) {
    $nefcon = (Join-Path $InstallDir 'drivers\sudovda\nefconc.exe') -replace "'", "''"
    $admin += @"

if (Test-Path '$nefcon') { & '$nefcon' --remove-device-node --hardware-id 'root\sudomaker\sudovda' --class-guid '4D36E968-E325-11CE-BFC1-08002BE10318' }
Get-ChildItem Cert:\LocalMachine\Root, Cert:\LocalMachine\TrustedPublisher | Where-Object { `$_.Subject -eq 'CN=sudovda@su.mk' } | Remove-Item
"@
}
# -EncodedCommand: the script survives Start-Process's argument joining as is.
$encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($admin))
Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -ArgumentList "-NoProfile -EncodedCommand $encoded"

Remove-Item -Force (Join-Path ([Environment]::GetFolderPath('Programs')) 'Framewall panels.lnk') -ErrorAction SilentlyContinue
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if ($userPath) {
    $kept = ($userPath -split ';' | Where-Object { $_ -and $_ -ne $InstallDir }) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $kept, 'User')
}
# This script may be running from inside the folder: remove it from outside.
Set-Location $env:TEMP
Remove-Item -Recurse -Force $InstallDir -ErrorAction SilentlyContinue
if ($Purge) { Remove-Item -Recurse -Force (Join-Path $env:APPDATA 'framewall') -ErrorAction SilentlyContinue }
Write-Host 'framewall: removed'
