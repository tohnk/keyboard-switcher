#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
    echo "This installer is intended to be run on your Linux laptop." >&2
    exit 1
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

echo "Building release binary..."
cargo build --release

echo "Installing binary to /usr/local/bin/keyboard-switcher..."
sudo install -Dm755 target/release/keyboard-switcher /usr/local/bin/keyboard-switcher
if command -v restorecon >/dev/null 2>&1; then
    sudo restorecon -v /usr/local/bin/keyboard-switcher
fi

if [[ ! -f /etc/keyboard-switcher/config.toml ]]; then
    echo "Generating initial hardware config at /etc/keyboard-switcher/config.toml..."
    sudo /usr/local/bin/keyboard-switcher init --output /etc/keyboard-switcher/config.toml
else
    echo "Keeping existing /etc/keyboard-switcher/config.toml"
fi

echo "Installing systemd service..."
sudo install -Dm644 systemd/keyboard-switcher.service /etc/systemd/system/keyboard-switcher.service
sudo systemctl daemon-reload
sudo systemctl enable --now keyboard-switcher.service

echo "Done. Check status with:"
echo "  keyboard-switcher status"
echo "  sudo systemctl status keyboard-switcher"
