@echo off
rem framewall's host command (framewall install / status / apps / ...), with the bundled Python.
"%~dp0python\python.exe" "%~dp0host\framewall" %*
