# keyboard-switcher

A lightweight, pure-Rust Linux daemon (zero C library dependencies) that automatically disables your laptop's built-in keyboard and trackpad so you can rest an external keyboard directly on the laptop deck without accidental keypresses.

Works identically across **Wayland, X11, login screens, and TTYs** using the Linux kernel's `/sys/class/input/inputN/inhibited` interface (or optional `EVIOCGRAB` exclusive grabs) and instant `AF_NETLINK` kernel uevent monitoring.

## Switching Policy

| External Keyboard | External Mouse | Laptop Keyboard | Laptop Power Button | Laptop Trackpad |
| --- | --- | --- | --- | --- |
| No | No | **Enabled** | **Enabled** | **Enabled** |
| No | Yes | **Enabled** | **Enabled** | **Enabled** |
| Yes | No | **Disabled** | **Disabled** | **Enabled** |
| Yes | Yes | **Disabled** | **Disabled** | **Disabled** |

## Quick Start (on your Linux Dell Inspiron 15)

### Option A: Install via Homebrew (Linuxbrew)

```bash
brew install tohnk/tap/keyboard-switcher
```

Then inspect your devices and generate your config:

```bash
keyboard-switcher devices
keyboard-switcher run --dry-run
sudo "$(which keyboard-switcher)" init --output /etc/keyboard-switcher/config.toml
```

To run as a background service on boot, choose one of the two systemd setups below:

- **Conventional `sudo systemd` (recommended on Fedora Kinoite / SELinux-enforcing distros):**
  Copy the binary to `/usr/local/bin` (writable via `/var/usrlocal/bin` on Kinoite) so SELinux assigns it the proper `bin_t` label instead of `user_home_t`:
  ```bash
  sudo install -Dm755 "$(brew --prefix keyboard-switcher)/bin/keyboard-switcher" /usr/local/bin/keyboard-switcher
  sudo restorecon -v /usr/local/bin/keyboard-switcher
  sudo install -Dm644 "$(brew --prefix keyboard-switcher)/share/keyboard-switcher/keyboard-switcher.service" /etc/systemd/system/keyboard-switcher.service
  sudo systemctl daemon-reload
  sudo systemctl enable --now keyboard-switcher.service
  ```
- **Homebrew `brew services` (generates a systemd system unit directly):**
  ```bash
  sudo "$(which brew)" services start keyboard-switcher
  ```
  *(Note: on stock Fedora Kinoite, SELinux may block systemd from executing a binary inside `/home/linuxbrew` unless its path is labeled `bin_t`. If `systemctl status homebrew.keyboard-switcher` fails with `203/EXEC`, use the `/usr/local/bin` setup above.)*

### Option B: Build from Source

1. **Build:**
   ```bash
   cargo build --release
   ```

2. **Inspect your detected devices (safe, read-only):**
   Plug in your external keyboard/mouse and run:
   ```bash
   ./target/release/keyboard-switcher devices
   ./target/release/keyboard-switcher status
   ```
   Verify that your internal keyboard (`AT Translated Set 2 keyboard` or similar) and internal touchpad (including any I2C-HID sibling `DELL0...:00 ... Mouse` node) show up as `internal-keyboard` and `internal-touchpad`, and that your external keyboard/mouse show up as `external-keyboard` and `external-mouse`.

3. **Dry-run live hotplug detection (safe, makes no changes):**
   ```bash
   ./target/release/keyboard-switcher run --dry-run
   ```
   Plug and unplug your external keyboard and mouse to verify the transitions before enabling real inhibition.

4. **Generate a config pinned to your exact laptop hardware:**
   ```bash
   sudo ./target/release/keyboard-switcher init --output /etc/keyboard-switcher/config.toml
   ```
   *(Pass `--pin-external` as well if you only want your specific external keyboard/mouse to trigger switching and ignore everything else.)*

5. **Install and start as a systemd service:**
   ```bash
   ./scripts/install.sh
   ```

## Dell Inspiron 15 Notes

- **Dual I2C-HID touchpad nodes:** Many Dell Inspiron 15 models expose both `DELL0...:00 ... Touchpad` and a sibling `DELL0...:00 ... Mouse` on the `i2c` bus. `keyboard-switcher` classifies both as internal touchpad/pointer nodes so the sibling node never falsely counts as an external mouse and both are disabled together.
- **Touchscreens:** On Inspiron 15 touch/2-in-1 models, devices with `INPUT_PROP_DIRECT` are classified as `touchscreen` and left untouched.
- **Composite USB devices:** If your gaming mouse exposes a fake macro-keyboard interface (or a QMK/VIA keyboard exposes Mouse Keys), `keyboard-switcher devices` and `init` warn you explicitly so you can add a one-line rule under `external.ignore_as_keyboard` or `external.ignore_as_mouse`.
- **Power button:** Many Inspiron 15 models place the power button directly on the top-right corner of the keyboard deck.
  - By default (`disable_power_button = true`), internal `KEY_POWER` devices (such as ACPI `Power Button` and `Intel HID 5 button array`) are inhibited whenever an external keyboard is connected, blocking accidental short presses (and immediately re-enabled when the external keyboard disconnects).
  - A sustained physical press (4–10 seconds) is handled directly by the laptop's Embedded Controller (EC) firmware and **cannot** be blocked in software—still keep your external keyboard's rubber feet off the power key.
- **Dell WMI hotkeys:** If resting your external keyboard triggers `Dell WMI hotkeys`, add it under `internal.extra_keyboard_devices` in `/etc/keyboard-switcher/config.toml`.

## Safety & Emergency Recovery

- Stopping the daemon (`SIGINT`/`SIGTERM` or `systemctl stop keyboard-switcher`) automatically re-enables all managed internal devices, and the systemd unit also runs `keyboard-switcher reset` in `ExecStopPost`.
- If you ever need to manually un-inhibit everything:
  ```bash
  sudo keyboard-switcher reset --all
  ```
- If you prefer crash-proof grabs that the kernel releases automatically even on `SIGKILL`, set `backend = "grab"` under `[general]` in `/etc/keyboard-switcher/config.toml`.
