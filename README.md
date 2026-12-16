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

### Option A: Install via Homebrew (Linuxbrew) + One-Command Setup

```bash
brew install tohnk/tap/keyboard-switcher
sudo "$(which keyboard-switcher)" setup
```

`setup` probes your system and **only modifies system files when a pre-verified setup profile matches** (currently `fedora-atomic-systemd`: Fedora Kinoite / Silverblue / ostree Fedora with `systemd`). On unknown/unverified distros it refuses to mutate system files and prints your probe summary instead. You can preview everything first with `sudo "$(which keyboard-switcher)" setup --dry-run`.

On verified Fedora Atomic / Kinoite systems, `setup` automatically:
1. Installs the binary to `/usr/local/bin/keyboard-switcher` (writable `/var/usrlocal/bin`) and runs `restorecon` (`bin_t`).
2. Inspects the binary's ELF `PT_INTERP` header; if SELinux is enforcing and a Linuxbrew dynamic loader symlink under `/home` (such as `/var/home/linuxbrew/.linuxbrew/lib/ld.so`) is labeled `user_home_t`, relabels it to `lib_t` and records the original SELinux context.
3. Generates `/etc/keyboard-switcher/config.toml` (applying verified hardware quirks like the Lofree Flow84's spurious mouse capability, prompting for ambiguous composite USB receivers like Logitech Logi Bolt, and keeping existing configs intact on upgrade re-runs).
4. Installs `/etc/systemd/system/keyboard-switcher.service`, enables/starts it, verifies it stays active, and writes a reversible state ledger to `/etc/keyboard-switcher/setup-state.toml`.

To cleanly revert everything `setup` touched (stopping the service, re-enabling internal devices, restoring any original SELinux contexts, removing the unit and `/usr/local/bin/keyboard-switcher`):

```bash
sudo keyboard-switcher uninstall
```

*(Pass `--dry-run` to preview, `--keep-config` to preserve `/etc/keyboard-switcher/config.toml`, or `--purge-config` to remove a pre-existing config.)*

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

- **Keypress failsafe (on by default):** With `require_activity_before_disable = true`, `keyboard-switcher` waits for **one real keypress** on a connected external keyboard before inhibiting your laptop's internal keyboard, power button, or trackpad. This prevents boot-time lockouts from false-positive devices and ignores idle 2.4GHz USB dongles while your wireless keyboard is powered off.
- Stopping the daemon (`SIGINT`/`SIGTERM` or `systemctl stop keyboard-switcher`) automatically re-enables all managed internal devices, and the systemd unit also runs `keyboard-switcher reset` in `ExecStopPost`.
- Kernel `inhibited=1` does not survive a reboot; for an offline last resort, hold the power button 4–10s to force power off, then append `systemd.mask=keyboard-switcher.service` to the Linux kernel line in GRUB.
- If you ever need to manually un-inhibit everything (e.g. over SSH):
  ```bash
  sudo keyboard-switcher reset --all
  ```
- If you prefer crash-proof grabs that the kernel releases automatically even on `SIGKILL`, set `backend = "grab"` under `[general]` in `/etc/keyboard-switcher/config.toml`.
