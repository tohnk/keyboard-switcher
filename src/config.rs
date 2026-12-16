use std::fmt;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::input::{BusType, InputDevice};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/keyboard-switcher/config.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BackendMode {
    /// Write `1`/`0` to `/sys/class/input/inputN/inhibited`.
    #[default]
    Inhibited,
    /// Hold `EVIOCGRAB` on `/dev/input/eventN` nodes.
    Grab,
}

impl fmt::Display for BackendMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inhibited => f.write_str("inhibited"),
            Self::Grab => f.write_str("grab"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub backend: BackendMode,
    /// Debounce delay after receiving input hotplug events before rescanning.
    pub debounce_ms: u64,
    /// Periodic safety rescan interval in seconds (`0` disables periodic rescan).
    pub rescan_interval_secs: u64,
    /// Re-enable all inhibited internal devices when the daemon exits cleanly.
    pub restore_on_exit: bool,
    /// Require at least one real keypress on an external keyboard before disabling
    /// internal devices (prevents boot lockouts and ignores idle 2.4GHz USB dongles).
    #[serde(default = "default_true")]
    pub require_activity_before_disable: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            backend: BackendMode::Inhibited,
            debounce_ms: 150,
            rescan_interval_secs: 5,
            restore_on_exit: true,
            require_activity_before_disable: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InternalConfig {
    /// Explicit matchers for built-in laptop keyboard(s).
    /// When empty, built-in keyboards are auto-detected on internal buses.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keyboards: Vec<DeviceMatcher>,
    /// Explicit matchers for built-in laptop trackpad/touchpad(s).
    /// When empty, built-in touchpads (and sibling I2C/PS2 pointer nodes) are auto-detected.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub touchpads: Vec<DeviceMatcher>,
    /// Disable internal power button device(s) (e.g. ACPI "Power Button",
    /// "Intel HID 5 button array") whenever the internal keyboard is disabled.
    #[serde(default = "default_true")]
    pub disable_power_button: bool,
    /// Explicit matchers for built-in power button device(s).
    /// When empty and `disable_power_button = true`, internal `KEY_POWER` devices are auto-detected.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub power_buttons: Vec<DeviceMatcher>,
    /// Optional extra internal devices disabled whenever the internal keyboard is disabled
    /// (for example `Dell WMI hotkeys`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_keyboard_devices: Vec<DeviceMatcher>,
}

impl Default for InternalConfig {
    fn default() -> Self {
        Self {
            keyboards: Vec::new(),
            touchpads: Vec::new(),
            disable_power_button: true,
            power_buttons: Vec::new(),
            extra_keyboard_devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalConfig {
    /// When non-empty, only external devices matching this list count as external keyboards.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keyboard_allowlist: Vec<DeviceMatcher>,
    /// When non-empty, only external devices matching this list count as external mice/pointers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mouse_allowlist: Vec<DeviceMatcher>,
    /// Devices completely ignored for external keyboard/mouse detection (e.g. YubiKeys).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignore_devices: Vec<DeviceMatcher>,
    /// Devices ignored as external keyboards only (e.g. a gaming mouse's macro keyboard node).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignore_as_keyboard: Vec<DeviceMatcher>,
    /// Devices ignored as external mice only (e.g. a QMK/VIA keyboard's Mouse Keys node).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignore_as_mouse: Vec<DeviceMatcher>,
    /// Treat USB devices whose sysfs `removable` attribute is `"fixed"` as internal hardware.
    pub treat_fixed_usb_as_internal: bool,
}

impl Default for ExternalConfig {
    fn default() -> Self {
        Self {
            keyboard_allowlist: Vec::new(),
            mouse_allowlist: Vec::new(),
            ignore_devices: Vec::new(),
            ignore_as_keyboard: Vec::new(),
            ignore_as_mouse: Vec::new(),
            treat_fixed_usb_as_internal: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub internal: InternalConfig,
    pub external: ExternalConfig,
}

/// Matches an [`InputDevice`] using one or more attributes (logical AND across set fields).
///
/// An empty matcher (all fields `None`) never matches any device and is rejected by validation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceMatcher {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_contains: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phys: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phys_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus: Option<String>,
    /// Matches `vvvv:pppp`, `vvvv:*`, or `*:pppp` (case-insensitive hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vid_pid: Option<String>,
}

impl DeviceMatcher {
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.name_contains.is_none()
            && self.phys.is_none()
            && self.phys_prefix.is_none()
            && self.bus.is_none()
            && self.vid_pid.is_none()
    }

    pub fn from_internal_device(dev: &InputDevice) -> Self {
        let phys = (!dev.phys.is_empty()).then(|| dev.phys.clone());
        let vid_pid = (dev.vendor != 0 || dev.product != 0).then(|| dev.vid_pid());
        Self {
            name: Some(dev.name.clone()),
            name_contains: None,
            phys,
            phys_prefix: None,
            bus: Some(dev.bus.as_str().to_string()),
            vid_pid,
        }
    }

    pub fn from_external_device(dev: &InputDevice) -> Self {
        let vid_pid = (dev.vendor != 0 || dev.product != 0).then(|| dev.vid_pid());
        Self {
            name: Some(dev.name.clone()),
            name_contains: None,
            phys: None,
            phys_prefix: None,
            bus: Some(dev.bus.as_str().to_string()),
            vid_pid,
        }
    }

    pub fn matches(&self, dev: &InputDevice) -> bool {
        if self.is_empty() {
            return false;
        }
        if let Some(expected) = &self.name {
            if !dev.name.eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        if let Some(needle) = &self.name_contains {
            if !dev
                .name
                .to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase())
            {
                return false;
            }
        }
        if let Some(expected) = &self.phys {
            if dev.phys != *expected {
                return false;
            }
        }
        if let Some(prefix) = &self.phys_prefix {
            if !dev.phys.starts_with(prefix) {
                return false;
            }
        }
        if let Some(expected_bus) = &self.bus {
            if !bus_matches(dev.bus, expected_bus) {
                return false;
            }
        }
        if let Some(pattern) = &self.vid_pid {
            if !vid_pid_matches(dev.vendor, dev.product, pattern) {
                return false;
            }
        }
        true
    }

    pub fn validate(&self, context: &str) -> Result<(), String> {
        if self.is_empty() {
            return Err(format!(
                "{context}: matcher has no fields set (would never match anything)"
            ));
        }
        if let Some(bus) = &self.bus {
            if !is_known_bus_label(bus) {
                return Err(format!(
                    "{context}: unrecognized bus '{bus}' (expected i8042, i2c, spi, host, pci, usb, bluetooth, or 0xNNNN)"
                ));
            }
        }
        if let Some(pattern) = &self.vid_pid {
            validate_vid_pid_pattern(pattern)
                .map_err(|msg| format!("{context}: invalid vid_pid '{pattern}': {msg}"))?;
        }
        Ok(())
    }
}

pub fn matches_any(matchers: &[DeviceMatcher], dev: &InputDevice) -> bool {
    matchers.iter().any(|m| m.matches(dev))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
        Self::parse_toml(&raw)
    }

    pub fn load_or_default(path: &Path) -> Result<(Self, bool), String> {
        if path.exists() {
            Ok((Self::load(path)?, true))
        } else {
            Ok((Self::default(), false))
        }
    }

    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        let cfg: Self = toml::from_str(raw).map_err(|e| format!("invalid TOML config: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        let sections: [(&str, &[DeviceMatcher]); 9] = [
            ("internal.keyboards", &self.internal.keyboards),
            ("internal.touchpads", &self.internal.touchpads),
            ("internal.power_buttons", &self.internal.power_buttons),
            (
                "internal.extra_keyboard_devices",
                &self.internal.extra_keyboard_devices,
            ),
            (
                "external.keyboard_allowlist",
                &self.external.keyboard_allowlist,
            ),
            ("external.mouse_allowlist", &self.external.mouse_allowlist),
            ("external.ignore_devices", &self.external.ignore_devices),
            (
                "external.ignore_as_keyboard",
                &self.external.ignore_as_keyboard,
            ),
            ("external.ignore_as_mouse", &self.external.ignore_as_mouse),
        ];
        for (name, list) in sections {
            for (idx, matcher) in list.iter().enumerate() {
                matcher.validate(&format!("{name}[{idx}]"))?;
            }
        }
        Ok(())
    }
}

fn is_known_bus_label(label: &str) -> bool {
    let lower = label.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "i8042" | "i2c" | "spi" | "host" | "pci" | "usb" | "bluetooth" | "virtual"
    ) || BusType::from_hex_str(&lower).is_some()
}

fn bus_matches(actual: BusType, expected: &str) -> bool {
    let lower = expected.trim().to_ascii_lowercase();
    if actual.as_str() == lower {
        return true;
    }
    BusType::from_hex_str(&lower).is_some_and(|parsed| parsed.raw() == actual.raw())
}

fn validate_vid_pid_pattern(pattern: &str) -> Result<(), &'static str> {
    let Some((vid_str, pid_str)) = pattern.trim().split_once(':') else {
        return Err("expected 'vvvv:pppp', 'vvvv:*', or '*:pppp'");
    };
    if vid_str == "*" && pid_str == "*" {
        return Err("wildcard '*:*' matches everything; omit vid_pid or specify at least one side");
    }
    if vid_str != "*" && (vid_str.len() != 4 || u16::from_str_radix(vid_str, 16).is_err()) {
        return Err("vendor ID must be 4 hex digits or '*'");
    }
    if pid_str != "*" && (pid_str.len() != 4 || u16::from_str_radix(pid_str, 16).is_err()) {
        return Err("product ID must be 4 hex digits or '*'");
    }
    Ok(())
}

fn vid_pid_matches(vendor: u16, product: u16, pattern: &str) -> bool {
    let Some((vid_str, pid_str)) = pattern.trim().split_once(':') else {
        return false;
    };
    let vid_ok = if vid_str == "*" {
        true
    } else {
        u16::from_str_radix(vid_str, 16).is_ok_and(|v| v == vendor)
    };
    let pid_ok = if pid_str == "*" {
        true
    } else {
        u16::from_str_radix(pid_str, 16).is_ok_and(|p| p == product)
    };
    vid_ok && pid_ok
}
