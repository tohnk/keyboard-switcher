use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use crate::config::{Config, DeviceMatcher, matches_any};
use crate::input::{BusType, CompositeUsbWarning, InputDevice, find_composite_usb_devices};
use crate::quirks::{QuirkKind, detect_verified_quirks};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceRole {
    InternalKeyboard,
    InternalTouchpad,
    InternalPowerButton,
    ExternalKeyboard,
    ExternalMouse,
    ExternalKeyboardAndMouse,
    Touchscreen,
    Ignored,
}

impl fmt::Display for DeviceRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InternalKeyboard => f.write_str("internal-keyboard"),
            Self::InternalTouchpad => f.write_str("internal-touchpad"),
            Self::InternalPowerButton => f.write_str("internal-power"),
            Self::ExternalKeyboard => f.write_str("external-keyboard"),
            Self::ExternalMouse => f.write_str("external-mouse"),
            Self::ExternalKeyboardAndMouse => f.write_str("external-kb+mouse"),
            Self::Touchscreen => f.write_str("touchscreen"),
            Self::Ignored => f.write_str("ignored"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedDevice {
    pub device: InputDevice,
    pub role: DeviceRole,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluation {
    pub classified: Vec<ClassifiedDevice>,
    pub internal_keyboards: Vec<InputDevice>,
    pub internal_touchpads: Vec<InputDevice>,
    pub internal_power_buttons: Vec<InputDevice>,
    pub external_keyboards: Vec<InputDevice>,
    pub external_mice: Vec<InputDevice>,
    pub disable_internal_keyboard: bool,
    pub disable_internal_touchpad: bool,
    pub disable_internal_power_button: bool,
    /// True when an external keyboard is connected, `require_activity_before_disable` is
    /// enabled, and no keypress has been observed on it yet.
    pub awaiting_external_keyboard_activity: bool,
    pub composite_warnings: Vec<CompositeUsbWarning>,
}

impl PolicyEvaluation {
    pub fn mode_summary(&self) -> &'static str {
        if self.awaiting_external_keyboard_activity {
            return "external keyboard connected (waiting for keypress) -> internal devices ENABLED";
        }
        match (
            self.disable_internal_keyboard,
            !self.external_mice.is_empty(),
            self.disable_internal_power_button,
        ) {
            (false, false, _) => {
                "laptop only -> internal keyboard ENABLED, trackpad ENABLED, power button ENABLED"
            }
            (false, true, _) => {
                "external mouse only -> internal keyboard ENABLED, trackpad ENABLED, power button ENABLED"
            }
            (true, false, true) => {
                "external keyboard only -> internal keyboard & power button DISABLED, trackpad ENABLED"
            }
            (true, false, false) => {
                "external keyboard only -> internal keyboard DISABLED, trackpad & power button ENABLED"
            }
            (true, true, true) => {
                "external keyboard + mouse -> internal keyboard, power button & trackpad DISABLED"
            }
            (true, true, false) => {
                "external keyboard + mouse -> internal keyboard & trackpad DISABLED, power button ENABLED"
            }
        }
    }

    /// Returns desired `(device, should_disable)` state for every managed internal device.
    pub fn desired_internal_states(&self) -> Vec<(&InputDevice, bool)> {
        let mut states = Vec::with_capacity(
            self.internal_keyboards.len()
                + self.internal_touchpads.len()
                + self.internal_power_buttons.len(),
        );
        for dev in &self.internal_keyboards {
            states.push((dev, self.disable_internal_keyboard));
        }
        for dev in &self.internal_touchpads {
            states.push((dev, self.disable_internal_touchpad));
        }
        for dev in &self.internal_power_buttons {
            states.push((dev, self.disable_internal_power_button));
        }
        states
    }
}

pub fn classify_device(dev: &InputDevice, config: &Config) -> ClassifiedDevice {
    if dev.bus.is_virtual() {
        return ClassifiedDevice {
            device: dev.clone(),
            role: DeviceRole::Ignored,
            reason: "virtual/uinput device".to_string(),
        };
    }

    // 1. Explicit internal configuration matchers always take priority.
    if matches_any(&config.internal.keyboards, dev) {
        return ClassifiedDevice {
            device: dev.clone(),
            role: DeviceRole::InternalKeyboard,
            reason: "matched internal.keyboards".to_string(),
        };
    }
    if matches_any(&config.internal.extra_keyboard_devices, dev) {
        return ClassifiedDevice {
            device: dev.clone(),
            role: DeviceRole::InternalKeyboard,
            reason: "matched internal.extra_keyboard_devices".to_string(),
        };
    }
    if matches_any(&config.internal.touchpads, dev) {
        return ClassifiedDevice {
            device: dev.clone(),
            role: DeviceRole::InternalTouchpad,
            reason: "matched internal.touchpads".to_string(),
        };
    }
    if matches_any(&config.internal.power_buttons, dev) {
        return ClassifiedDevice {
            device: dev.clone(),
            role: DeviceRole::InternalPowerButton,
            reason: "matched internal.power_buttons".to_string(),
        };
    }

    // 2. Hardware attached to internal laptop buses (or fixed internal USB ports).
    let is_fixed_usb = config.external.treat_fixed_usb_as_internal
        && dev.bus == BusType::Usb
        && dev.usb_removable.as_deref() == Some("fixed");

    if dev.bus.is_internal_bus() || is_fixed_usb {
        if dev.is_touchscreen_cap() {
            return ClassifiedDevice {
                device: dev.clone(),
                role: DeviceRole::Touchscreen,
                reason: "built-in touchscreen (INPUT_PROP_DIRECT)".to_string(),
            };
        }

        if config.internal.keyboards.is_empty() && dev.has_full_keyboard_keys() {
            let reason = if is_fixed_usb {
                "auto-detected internal USB (removable=fixed) keyboard"
            } else {
                "auto-detected internal bus keyboard"
            };
            return ClassifiedDevice {
                device: dev.clone(),
                role: DeviceRole::InternalKeyboard,
                reason: reason.to_string(),
            };
        }

        if config.internal.touchpads.is_empty() && (dev.is_touchpad_cap() || dev.is_mouse_cap()) {
            let reason = if dev.is_touchpad_cap() {
                "auto-detected internal touchpad"
            } else {
                // Covers Dell Inspiron I2C-HID sibling `DELL0...:00 ... Mouse` nodes
                // as well as PS/2 fallback pointer/trackpoint nodes.
                "auto-detected internal pointer/touchpad sibling"
            };
            return ClassifiedDevice {
                device: dev.clone(),
                role: DeviceRole::InternalTouchpad,
                reason: reason.to_string(),
            };
        }

        if config.internal.power_buttons.is_empty() && dev.is_power_button_cap() {
            return ClassifiedDevice {
                device: dev.clone(),
                role: DeviceRole::InternalPowerButton,
                reason: "auto-detected internal power button (KEY_POWER)".to_string(),
            };
        }

        return ClassifiedDevice {
            device: dev.clone(),
            role: DeviceRole::Ignored,
            reason: "internal non-typing/non-touchpad device".to_string(),
        };
    }

    // 3. Touchscreens wired over USB without `removable=fixed` (common on 2-in-1 laptops).
    if dev.is_touchscreen_cap() {
        return ClassifiedDevice {
            device: dev.clone(),
            role: DeviceRole::Touchscreen,
            reason: "touchscreen (INPUT_PROP_DIRECT)".to_string(),
        };
    }

    // 4. External USB / Bluetooth devices.
    if dev.bus.is_external_bus() {
        if matches_any(&config.external.ignore_devices, dev) {
            return ClassifiedDevice {
                device: dev.clone(),
                role: DeviceRole::Ignored,
                reason: "matched external.ignore_devices".to_string(),
            };
        }

        let raw_kb = dev.has_full_keyboard_keys();
        let raw_mouse = dev.is_mouse_cap() || dev.is_touchpad_cap();

        let kb_ignored = matches_any(&config.external.ignore_as_keyboard, dev);
        let kb_allowed = config.external.keyboard_allowlist.is_empty()
            || matches_any(&config.external.keyboard_allowlist, dev);
        let is_ext_kb = raw_kb && !kb_ignored && kb_allowed;

        let mouse_ignored = matches_any(&config.external.ignore_as_mouse, dev);
        let mouse_allowed = config.external.mouse_allowlist.is_empty()
            || matches_any(&config.external.mouse_allowlist, dev);
        let is_ext_mouse = raw_mouse && !mouse_ignored && mouse_allowed;

        return match (is_ext_kb, is_ext_mouse) {
            (true, true) => ClassifiedDevice {
                device: dev.clone(),
                role: DeviceRole::ExternalKeyboardAndMouse,
                reason: "external combined keyboard + pointer".to_string(),
            },
            (true, false) => ClassifiedDevice {
                device: dev.clone(),
                role: DeviceRole::ExternalKeyboard,
                reason: format!("external {} keyboard", dev.bus),
            },
            (false, true) => {
                let kind = if dev.is_touchpad_cap() {
                    "touchpad/pointer"
                } else {
                    "mouse"
                };
                ClassifiedDevice {
                    device: dev.clone(),
                    role: DeviceRole::ExternalMouse,
                    reason: format!("external {} {kind}", dev.bus),
                }
            }
            (false, false) => {
                let reason = if raw_kb && kb_ignored {
                    "filtered by external.ignore_as_keyboard"
                } else if raw_kb && !kb_allowed {
                    "not in external.keyboard_allowlist"
                } else if raw_mouse && mouse_ignored {
                    "filtered by external.ignore_as_mouse"
                } else if raw_mouse && !mouse_allowed {
                    "not in external.mouse_allowlist"
                } else {
                    "external non-keyboard/non-mouse interface (e.g. consumer control)"
                };
                ClassifiedDevice {
                    device: dev.clone(),
                    role: DeviceRole::Ignored,
                    reason: reason.to_string(),
                }
            }
        };
    }

    ClassifiedDevice {
        device: dev.clone(),
        role: DeviceRole::Ignored,
        reason: format!("unmanaged bus {}", dev.bus),
    }
}

/// Evaluate switching policy over a snapshot of input devices without activity gating
/// (used by one-shot commands such as `status`, `devices`, and `run --once`).
pub fn evaluate_policy(devices: &[InputDevice], config: &Config) -> PolicyEvaluation {
    evaluate_policy_with_activity(devices, config, None)
}

/// Evaluate switching policy over a snapshot of input devices, optionally gating external
/// keyboard activation on observed keypresses in `active_external_keyboards`.
///
/// Rules:
/// - External keyboard connected (and activated if `require_activity_before_disable` is enabled)
///   -> disable internal keyboard (and internal power button if `disable_power_button = true`).
/// - Active external keyboard AND external mouse connected -> also disable internal trackpad.
/// - External mouse ONLY (no active external keyboard) -> leave all internal devices enabled.
/// - Neither connected -> leave all internal devices enabled.
pub fn evaluate_policy_with_activity(
    devices: &[InputDevice],
    config: &Config,
    active_external_keyboards: Option<&BTreeSet<PathBuf>>,
) -> PolicyEvaluation {
    let mut classified = Vec::with_capacity(devices.len());
    let mut internal_keyboards = Vec::new();
    let mut internal_touchpads = Vec::new();
    let mut internal_power_buttons = Vec::new();
    let mut external_keyboards = Vec::new();
    let mut external_mice = Vec::new();

    for dev in devices {
        let item = classify_device(dev, config);
        match item.role {
            DeviceRole::InternalKeyboard => internal_keyboards.push(dev.clone()),
            DeviceRole::InternalTouchpad => internal_touchpads.push(dev.clone()),
            DeviceRole::InternalPowerButton => internal_power_buttons.push(dev.clone()),
            DeviceRole::ExternalKeyboard => external_keyboards.push(dev.clone()),
            DeviceRole::ExternalMouse => external_mice.push(dev.clone()),
            DeviceRole::ExternalKeyboardAndMouse => {
                external_keyboards.push(dev.clone());
                external_mice.push(dev.clone());
            }
            DeviceRole::Touchscreen | DeviceRole::Ignored => {}
        }
        classified.push(item);
    }

    let has_connected_ext_kb = !external_keyboards.is_empty();
    let (has_active_ext_kb, awaiting_external_keyboard_activity) =
        if config.general.require_activity_before_disable {
            match active_external_keyboards {
                Some(active) => {
                    let any_active = external_keyboards
                        .iter()
                        .any(|d| active.contains(&d.sysfs_path));
                    (any_active, has_connected_ext_kb && !any_active)
                }
                None => (has_connected_ext_kb, false),
            }
        } else {
            (has_connected_ext_kb, false)
        };
    let has_ext_mouse = !external_mice.is_empty();

    PolicyEvaluation {
        classified,
        internal_keyboards,
        internal_touchpads,
        internal_power_buttons,
        external_keyboards,
        external_mice,
        disable_internal_keyboard: has_active_ext_kb,
        disable_internal_touchpad: has_active_ext_kb && has_ext_mouse,
        disable_internal_power_button: config.internal.disable_power_button && has_active_ext_kb,
        awaiting_external_keyboard_activity,
        composite_warnings: find_composite_usb_devices(devices),
    }
}

/// Build a tailored [`Config`] from a live device scan (used by `keyboard-switcher init`).
pub fn build_initial_config(devices: &[InputDevice], pin_external: bool) -> (Config, Vec<String>) {
    let default_cfg = Config::default();
    let eval = evaluate_policy(devices, &default_cfg);
    let mut notes = Vec::new();

    let mut cfg = Config::default();
    cfg.internal.keyboards = eval
        .internal_keyboards
        .iter()
        .map(DeviceMatcher::from_internal_device)
        .collect();
    cfg.internal.touchpads = eval
        .internal_touchpads
        .iter()
        .map(DeviceMatcher::from_internal_device)
        .collect();
    cfg.internal.power_buttons = eval
        .internal_power_buttons
        .iter()
        .map(DeviceMatcher::from_internal_device)
        .collect();

    if cfg.internal.keyboards.is_empty() {
        notes.push(
            "No internal keyboard was auto-detected; leaving internal.keyboards empty. \
             Run `keyboard-switcher devices` to inspect your hardware."
                .to_string(),
        );
    }
    if cfg.internal.touchpads.is_empty() {
        notes.push(
            "No internal trackpad was auto-detected; leaving internal.touchpads empty. \
             Run `keyboard-switcher devices` to inspect your hardware."
                .to_string(),
        );
    }

    for quirk in detect_verified_quirks(devices) {
        notes.push(format!("Applied verified hardware quirk: {}", quirk.description));
        match quirk.kind {
            QuirkKind::IgnoreAsMouse => cfg.external.ignore_as_mouse.push(quirk.matcher),
            QuirkKind::IgnoreAsKeyboard => cfg.external.ignore_as_keyboard.push(quirk.matcher),
        }
    }

    if pin_external {
        let quirk_eval = evaluate_policy(devices, &cfg);
        cfg.external.keyboard_allowlist = quirk_eval
            .external_keyboards
            .iter()
            .map(DeviceMatcher::from_external_device)
            .collect();
        cfg.external.mouse_allowlist = quirk_eval
            .external_mice
            .iter()
            .map(DeviceMatcher::from_external_device)
            .collect();
    }

    let mut noted_power_button = false;
    for dev in devices {
        if dev.name.to_ascii_lowercase().contains("dell wmi") {
            notes.push(format!(
                "Detected Dell hotkey device '{}' ({}). If resting your external keyboard \
                 triggers Dell WMI hotkeys, add it to internal.extra_keyboard_devices.",
                dev.name, dev.sysfs_name
            ));
        }
        if !noted_power_button && dev.is_power_button_cap() && dev.bus.is_internal_bus() {
            noted_power_button = true;
            notes.push(
                "Internal power button device(s) will be inhibited by default whenever an \
                 external keyboard is connected (blocking accidental short presses). Note that \
                 a 4-10s physical hold is handled by firmware/EC and cannot be blocked in software."
                    .to_string(),
            );
        }
    }

    for comp in &eval.composite_warnings {
        // Skip warning if a verified quirk already resolved one half of this composite device.
        let already_handled = cfg
            .external
            .ignore_as_mouse
            .iter()
            .chain(cfg.external.ignore_as_keyboard.iter())
            .any(|m| {
                m.vid_pid
                    .as_deref()
                    .is_some_and(|vp| vp.eq_ignore_ascii_case(&comp.vid_pid))
            });
        if already_handled {
            continue;
        }
        notes.push(format!(
            "Composite USB device {} ({}) exposes both keyboard {:?} and mouse {:?} interfaces. \
             If it is a mouse with macro keys, add it to external.ignore_as_keyboard; \
             if it is a keyboard with Mouse Keys, add it to external.ignore_as_mouse.",
            comp.vid_pid, comp.parent_phys, comp.keyboard_names, comp.mouse_names
        ));
    }

    (cfg, notes)
}

/// Render a documented TOML configuration file from [`Config`] plus discovery notes.
pub fn render_config_toml(cfg: &Config, notes: &[String]) -> Result<String, String> {
    let mut out = String::new();
    out.push_str("# keyboard-switcher configuration\n");
    out.push_str("# Policy:\n");
    out.push_str("#   - External keyboard only       -> disable internal keyboard\n");
    out.push_str("#   - External keyboard + mouse    -> disable internal keyboard + trackpad\n");
    out.push_str("#   - External mouse only / none   -> keep internal keyboard + trackpad enabled\n");
    if !notes.is_empty() {
        out.push_str("#\n# Hardware detection notes:\n");
        for note in notes {
            out.push_str(&format!("#   - {note}\n"));
        }
    }
    out.push('\n');

    let serialized = toml::to_string_pretty(cfg)
        .map_err(|e| format!("failed to serialize config to TOML: {e}"))?;
    out.push_str(&serialized);
    Ok(out)
}
