@echo off
rem Builds gdmon.exe on Windows, for any 64-bit Windows computer.
rem The last setting writes ~ instead of the home folder into it, so that the app
rem does not show the name of the user who built it.
cd /d "%~dp0.."
cargo build --release --bin gdmon --target x86_64-pc-windows-msvc --config .cargo/windows.toml --config "target.'cfg(windows)'.rustflags=['--remap-path-prefix','%USERPROFILE%=~']" || exit /b 1
echo.
echo Ready: target\x86_64-pc-windows-msvc\release\gdmon.exe
