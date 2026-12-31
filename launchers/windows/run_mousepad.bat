@echo off
echo ============================================================
echo Starting Kurogane OS -- Text Editor (Mousepad)
echo Acceleration: KVM when available (fallback qemu64)
echo ============================================================
wsl bash -c "cd \"$(wslpath '%~dp0/../..')\" && ./kurogane run recipes/editor-mousepad.yaml"
