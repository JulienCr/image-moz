@echo off
setlocal
set "ARG=%~1"
if "%ARG%"=="" set "ARG=."
start "" "%~dp0..\image-moz.exe" "%ARG%"
