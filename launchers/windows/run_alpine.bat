@echo off
echo ============================================================
echo Kurogane OS -- Alpine/musl Cartridge (Mousepad)
echo Note: Requires a pre-built build/cartridge_mousepad_alpine.img
echo and a musl-linked kurogane-init binary (not built locally on GNU).
echo ============================================================
wsl bash -c "cd \"$(wslpath '%~dp0/../..')\" && ./launchers/linux/run_alpine.sh"
