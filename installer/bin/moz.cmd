@echo off
setlocal
set "ARG=%~1"
if "%ARG%"=="" set "ARG=."
rem A trailing backslash would escape the closing quote of the argument.
if "%ARG:~-1%"=="\" set "ARG=%ARG%."
start "" "%~dp0..\image-moz.exe" "%ARG%"
