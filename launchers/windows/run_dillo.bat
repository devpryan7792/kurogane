@echo off
echo ============================================================
echo Starting Kurogane OS -- Web Browser (Dillo)
echo Acceleration: KVM when available (fallback qemu64)
echo ============================================================
wsl bash -c "cd \"$(wslpath '%~dp0/../..')\" && ./kurogane run recipes/browser-dillo.yaml"
