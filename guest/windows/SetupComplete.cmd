@echo off
rem Windows runs this once as SYSTEM when its setup ends. The install disc can be any of these drives.
if not exist C:\ProgramData\Guesthouse mkdir C:\ProgramData\Guesthouse
for %%d in (D E F G H) do if exist %%d:\setup.ps1 powershell -NoProfile -ExecutionPolicy Bypass -File %%d:\setup.ps1 >> C:\ProgramData\Guesthouse\setup-out.log 2>&1
