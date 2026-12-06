<#
  framewall: the parts of install.ps1 that need administrator rights.
  Started by install.ps1 (elevated); not meant to be run by hand.
#>
param(
    [Parameter(Mandatory)] [string]$DriverDir,
    [Parameter(Mandatory)] [string]$TcpPorts,
    [Parameter(Mandatory)] [string]$UdpPorts,
    [switch]$NoViGEm,
    [switch]$Yes
)
$ErrorActionPreference = 'Stop'
trap { Write-Host "framewall: $_" -ForegroundColor Red; Read-Host 'Press Enter to close'; exit 1 }

function Ask([string]$question, [bool]$default) {
    if ($Yes) { return $true }
    $hint = if ($default) { '[Y/n]' } else { '[y/N]' }
    $a = Read-Host "$question $hint"
    if (-not $a) { return $default }
    return $a -match '^(y|yes)$'
}

# --- SudoVDA (virtual monitors) ---
$vda = Join-Path $DriverDir 'sudovda'
$nefcon = Join-Path $vda 'nefconc.exe'
$classGuid = '4D36E968-E325-11CE-BFC1-08002BE10318'
Write-Host ''
Write-Host 'framewall makes its virtual monitors with the SudoVDA driver. SudoVDA is signed with its own'
Write-Host 'certificate (CN=sudovda@su.mk, made by SudoMaker), not by Microsoft, so Windows only installs'
Write-Host "it once that certificate is trusted: it's added to this PC's Trusted Root and Trusted"
Write-Host "Publishers stores (Apollo's installer does the same). Code signed with it is then trusted too."
if (-not (Ask 'Trust the SudoVDA certificate and install the driver?' $false)) {
    throw 'SudoVDA is needed for the virtual monitors; nothing was installed'
}
foreach ($store in 'Root', 'TrustedPublisher') {
    certutil.exe -addstore -f $store (Join-Path $vda 'sudovda.cer') | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "adding SudoVDA's certificate to $store failed ($LASTEXITCODE)" }
}
# Replace any older SudoVDA device (fails harmlessly the first time; stderr
# redirected under 'Stop' would be a terminating error in PowerShell 5.1).
$ErrorActionPreference = 'Continue'
& $nefcon --remove-device-node --hardware-id 'root\sudomaker\sudovda' --class-guid $classGuid 2>&1 | Out-Null
$ErrorActionPreference = 'Stop'
& $nefcon --create-device-node --class-name Display --class-guid $classGuid --hardware-id 'root\sudomaker\sudovda'
if ($LASTEXITCODE -ne 0) { throw "creating the SudoVDA device failed ($LASTEXITCODE)" }
& $nefcon --install-driver --inf-path (Join-Path $vda 'SudoVDA.inf')
if ($LASTEXITCODE -ne 0) { throw "installing the SudoVDA driver failed ($LASTEXITCODE)" }
Write-Host 'framewall: SudoVDA installed'

# --- ViGEmBus (gamepad) ---
$vigem = Get-ChildItem -Path $DriverDir -Filter 'ViGEmBus_*.exe' -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $NoViGEm -and $vigem -and -not (Get-Service -Name ViGEmBus -ErrorAction SilentlyContinue)) {
    if (Ask "Install ViGEmBus, so the headset's controllers can act as an Xbox controller?" $true) {
        Start-Process -FilePath $vigem.FullName -Wait
    }
}

# --- Firewall: only the ports the headset needs ---
Get-NetFirewallRule -Group 'framewall' -ErrorAction SilentlyContinue | Remove-NetFirewallRule
New-NetFirewallRule -DisplayName 'framewall (TCP)' -Group 'framewall' -Direction Inbound -Action Allow `
    -Protocol TCP -LocalPort ($TcpPorts -split ',') -Profile Private, Domain | Out-Null
New-NetFirewallRule -DisplayName 'framewall (UDP)' -Group 'framewall' -Direction Inbound -Action Allow `
    -Protocol UDP -LocalPort ($UdpPorts -split ',') -Profile Private, Domain | Out-Null
Write-Host "framewall: firewall open for TCP $TcpPorts and UDP $UdpPorts (private and domain networks)"
exit 0
