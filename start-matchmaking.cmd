@echo off
cd /d "%~dp0"
cargo run --release -- --matchmaking-mode on
pause
