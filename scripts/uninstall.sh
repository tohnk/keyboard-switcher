#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
    echo "This uninstaller is intended to be run on your Linux laptop." >&2
    exit 1
fi

echo "Stopping and disabling systemd service..."
sudo systemctl disable --now keyboard-switcher.service 2>/dev/null || true

if [[ -x /usr/local/bin/keyboard-switcher ]]; then
    echo "Re-enabling any inhibited internal devices..."
    sudo /usr/local/bin/keyboard-switcher reset --all || true
fi

sudo rm -f /etc/systemd/system/keyboard-switcher.service
sudo systemctl daemon-reload
sudo rm -f /usr/local/bin/keyboard-switcher

echo "Removed binary and service. Config left intact at /etc/keyboard-switcher/config.toml (remove manually if desired)."
