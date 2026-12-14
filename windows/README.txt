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
     - open framewall's port (48389, TCP and UDP) in Windows Firewall, for
       private and domain networks only (see "Network: set it to Private").
   Then, as you, it copies framewall to %LOCALAPPDATA%\Programs\framewall,
   adds `framewall` to your PATH, and starts framewall (and at every login).
3. Pair: open framewall-vr on the headset and pick this PC (it finds PCs on
   the network by itself). The headset shows a 4-digit PIN; in a new
   terminal on this PC, enter it:

       framewall pair 1234

   Pairing happens once per headset; `framewall paired` lists them and
   `framewall forget NAME` unpairs one.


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
their size and refresh rate), which physical screens to include, the
encoder. After editing, run:

    framewall restart

Other commands: framewall status | presets | up PRESET | down | uninstall
(framewall with no arguments lists them all).
Log: %APPDATA%\framewall\framewall.log.

The panels are placed and resized in the headset (its menu: Edit panels).


Limitations (this version)
--------------------------
- SDR only.
- The wall is captured on one GPU (the one driving your primary screen, or
  `adapter` in config.toml). Screens attached to a different GPU, and rotated
  screens, show as black areas.
- Display scaling is fine; positions are in pixels.
- Gamepads need ViGEmBus; mouse and keyboard work without it.
- Programs running as administrator don't take the headset's mouse and
  keyboard while they have focus (Windows blocks input from a normal
  program to them).
- While a wall is up, Windows' display mode is Extend (Win+P): if Windows
  mirrors a new virtual monitor onto your screen, framewall switches to
  Extend, because a mirrored monitor can't be captured. This also extends
  screens you had on Duplicate.


Troubleshooting
---------------
- "virtual monitor 1 never appeared" in the log: press Win+P, pick Extend,
  and start the stream again.
- `framewall status` shows the encoder, the GPU and the screens.


Update / uninstall
------------------
Update: extract the new zip and run its install.ps1 (settings and pairing are
kept). Updating from 0.3 or older (with Sunshine and Moonlight): the old
files are removed; pair the headset again with the new framewall-vr.

Uninstall:

    powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\framewall\uninstall.ps1"

Add -RemoveDriver to also remove SudoVDA and its certificate (skip it if
Apollo uses SudoVDA too), and -Purge to delete settings and pairing.

Licenses: LICENSE (framewall, GPL-3.0-or-later) and licenses\NOTICE.txt for
the bundled programs.
