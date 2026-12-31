@echo off
echo ============================================================
echo Starting Kurogane OS -- Unified Multi-Boot UEFI Menu
echo Composes build/kurogane_combined.img if missing.
echo ============================================================
wsl bash -c "cd \"$(wslpath '%~dp0/../..')\" && (test -s build/kurogane_combined.img || ./kurogane compose -o build/kurogane_combined.img recipes/browser-dillo.yaml recipes/editor-mousepad.yaml) && ./kurogane run build/kurogane_combined.img --efi"
