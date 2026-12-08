framewall for Windows (host)
============================

framewall streams your screens plus extra virtual monitors to framewall-vr on
a VR headset as ONE stream: a wall of monitors around you.
Source, the headset app and the full README: https://github.com/TylerK26/framewall

Needs: Windows 10 21H2 or Windows 11, 64-bit, a GPU with a hardware video
encoder (NVIDIA, AMD or Intel), and the headset on the same network.


Install
-------
1. Extract this zip anywhere (Downloads is fine).
2. Right-click install.ps1 > "Run with PowerShell", or in a terminal:

       powershell -ExecutionPolicy Bypass -File .\install.ps1

   It asks once for administrator rights, to:
     - install the SudoVDA virtual display driver (makes the virtual monitors).
       IMPORTANT: SudoVDA is signed with its own certificate, not by Microsoft.
       To install it, its certificate (CN=sudovda@su.mk) is added to this PC's
       "Trusted Root" and "Trusted Publishers" stores, as Apollo's installer
       does. Anything else signed with that certificate would then be trusted
       too. The installer asks before doing this; say no and nothing is
       installed.
     - optionally install ViGEmBus (the headset's controllers act as an Xbox
       controller),
     - open framewall's ports in Windows Firewall, for private and domain
       networks only (see "Network: set it to Private" below).
   Then, as you, it copies framewall to %LOCALAPPDATA%\Programs\framewall,
   adds `framewall` to your PATH, adds "Framewall panels" to the Start menu,
   and starts framewall (and at every login).
3. On the headset, pair with this PC in Moonlight (add it by IP, port 48389,
   e.g. 192.168.1.20:48389), then enter the PIN at https://localhost:48390
   on this PC (the browser warns about the certificate: it's Sunshine's own,
   made on this PC). framewall-vr uses Moonlight's pairing. If the headset
   knows more than one framewall PC, it uses the first one it reaches: set
   HOST="<this PC's name> wall" in ~/.config/framewall-vr.conf on the headset
   to pick this one.


Network: set it to Private
--------------------------
framewall only accepts the headset on networks Windows calls "Private".
Set the network the headset connects through to Private: your Wi-Fi or
Ethernet, and the Steam Frame wireless adapter's network if you use it
(it may show up as its own network).

  Settings > Network & internet > Wi-Fi (or Ethernet) > the network's
  properties > Network profile type: Private network

Or in an administrator PowerShell, list them and change one:

    Get-NetConnectionProfile
    Set-NetConnectionProfile -InterfaceAlias "Wi-Fi" -NetworkCategory Private

install.ps1 lists any connected network that is still Public.
Symptom when it's wrong: the headset can't find or connect to the PC.


Settings
--------
%APPDATA%\framewall\config.toml: the wall presets (how many virtual monitors,
their size and refresh rate), which physical screens to include, the encoder.
After editing, run in a new terminal:

    framewall install

Other commands: framewall status | apps | uninstall.
Logs: %APPDATA%\framewall\sunshine\ (framewall.log, sunshine.log).

"Framewall panels" (Start menu) resizes and places the panels in the headset
live.


Limitations (this version)
--------------------------
- SDR only.
- The wall is captured on one GPU (the one driving your primary screen, or
  `adapter` in config.toml). Screens attached to a different GPU, and rotated
  screens, show as black areas.
- Display scaling is fine; positions are in pixels.
- Gamepads need ViGEmBus; mouse and keyboard work without it.
- While a wall is up, Windows' display mode is Extend (Win+P): if Windows
  mirrors a new virtual monitor onto your screen, framewall switches to
  Extend, because a mirrored monitor can't be captured. This also extends
  screens you had on Duplicate.


Troubleshooting
---------------
- "virtual monitor 1 never appeared" in %APPDATA%\framewall\sunshine\framewall.log:
  press Win+P, pick Extend, and start the stream again.


Update / uninstall
------------------
Update: extract the new zip and run its install.ps1 (settings and pairing are
kept).

Uninstall:

    powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\framewall\uninstall.ps1"

Add -RemoveDriver to also remove SudoVDA and its certificate (skip it if
Apollo uses SudoVDA too), and -Purge to delete settings and pairing.

Licenses: LICENSE (framewall, GPL-3.0-or-later) and licenses\NOTICE.txt for
the bundled programs.
