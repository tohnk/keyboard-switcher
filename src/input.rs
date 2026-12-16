use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Linux `<uapi/linux/input.h>` bus type identifiers.
pub mod bus {
    pub const PCI: u16 = 0x0001;
    pub const USB: u16 = 0x0003;
    pub const BLUETOOTH: u16 = 0x0005;
    pub const VIRTUAL: u16 = 0x0006;
    pub const I8042: u16 = 0x0011;
    pub const I2C: u16 = 0x0018;
    pub const HOST: u16 = 0x0019;
    pub const SPI: u16 = 0x001c;
}

/// Linux `<uapi/linux/input-event-codes.h>` event types and codes.
pub mod codes {
    pub const EV_KEY: u16 = 0x01;
    pub const EV_REL: u16 = 0x02;
    pub const EV_ABS: u16 = 0x03;

    // Alphanumeric keyboard rows (A-Z across QWERTY rows).
    pub const KEY_Q: u16 = 16;
    pub const KEY_P: u16 = 25;
    pub const KEY_A: u16 = 30;
    pub const KEY_L: u16 = 38;
    pub const KEY_Z: u16 = 44;
    pub const KEY_M: u16 = 50;
    pub const KEY_POWER: u16 = 116;

    // Linux button code block (mouse, gamepad, touch buttons) sits at 0x100..0x160.
    pub const BTN_MISC: u16 = 0x100;
    pub const BTN_LEFT: u16 = 0x110;
    pub const BTN_TOOL_FINGER: u16 = 0x145;
    pub const BTN_TOUCH: u16 = 0x14a;
    pub const KEY_OK: u16 = 0x160;

    pub const REL_X: u16 = 0x00;
    pub const REL_Y: u16 = 0x01;

    pub const ABS_X: u16 = 0x00;
    pub const ABS_Y: u16 = 0x01;
    pub const ABS_MT_POSITION_X: u16 = 0x35;
    pub const ABS_MT_POSITION_Y: u16 = 0x36;

    pub const INPUT_PROP_POINTER: u16 = 0x00;
    pub const INPUT_PROP_DIRECT: u16 = 0x01;
    pub const INPUT_PROP_BUTTONPAD: u16 = 0x02;
    pub const INPUT_PROP_SEMI_MT: u16 = 0x03;
    pub const INPUT_PROP_TOPBUTTONPAD: u16 = 0x04;
}

/// Returns `true` if a raw Linux `evdev` event is a real keyboard key-press (`EV_KEY`,
/// value `1`, excluding `KEY_RESERVED` and the `BTN_MISC..KEY_OK` mouse/touch button range).
pub fn is_keyboard_press_event(ev_type: u16, ev_code: u16, ev_value: i32) -> bool {
    ev_type == codes::EV_KEY
        && ev_value == 1
        && ev_code != 0
        && !(codes::BTN_MISC..codes::KEY_OK).contains(&ev_code)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BusType {
    Pci,
    Usb,
    Bluetooth,
    Virtual,
    I8042,
    I2c,
    Host,
    Spi,
    Other(u16),
}

impl BusType {
    pub fn from_raw(raw: u16) -> Self {
        match raw {
            bus::PCI => Self::Pci,
            bus::USB => Self::Usb,
            bus::BLUETOOTH => Self::Bluetooth,
            bus::VIRTUAL => Self::Virtual,
            bus::I8042 => Self::I8042,
            bus::I2C => Self::I2c,
            bus::HOST => Self::Host,
            bus::SPI => Self::Spi,
            other => Self::Other(other),
        }
    }

    pub fn from_hex_str(s: &str) -> Option<Self> {
        let trimmed = s.trim().trim_start_matches("0x").trim_start_matches("0X");
        u16::from_str_radix(trimmed, 16).ok().map(Self::from_raw)
    }

    pub fn raw(self) -> u16 {
        match self {
            Self::Pci => bus::PCI,
            Self::Usb => bus::USB,
            Self::Bluetooth => bus::BLUETOOTH,
            Self::Virtual => bus::VIRTUAL,
            Self::I8042 => bus::I8042,
            Self::I2c => bus::I2C,
            Self::Host => bus::HOST,
            Self::Spi => bus::SPI,
            Self::Other(v) => v,
        }
    }

    /// Buses that physically represent built-in laptop controllers (PS/2, I2C-HID, SPI, ACPI host).
    pub fn is_internal_bus(self) -> bool {
        matches!(self, Self::I8042 | Self::I2c | Self::Spi | Self::Host)
    }

    /// Buses that normally carry external user peripherals.
    pub fn is_external_bus(self) -> bool {
        matches!(self, Self::Usb | Self::Bluetooth)
    }

    pub fn is_virtual(self) -> bool {
        matches!(self, Self::Virtual)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pci => "pci",
            Self::Usb => "usb",
            Self::Bluetooth => "bluetooth",
            Self::Virtual => "virtual",
            Self::I8042 => "i8042",
            Self::I2c => "i2c",
            Self::Host => "host",
            Self::Spi => "spi",
            Self::Other(_) => "other",
        }
    }
}

impl fmt::Display for BusType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Other(v) => write!(f, "other(0x{v:04x})"),
            _ => f.write_str(self.as_str()),
        }
    }
}

/// Bitmask parsed from Linux `/sys/class/input/inputN/capabilities/*`.
///
/// The Linux kernel's `input_print_bitmap()` formats an array of `unsigned long`
/// words as space-separated lowercase hex tokens from most-significant word down
/// to word 0.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityMask {
    /// Words stored least-significant word first (`words[0]` covers bits `0..word_bits`).
    words: Vec<u64>,
    word_bits: u32,
}

impl CapabilityMask {
    pub fn empty() -> Self {
        Self {
            words: Vec::new(),
            word_bits: usize::BITS,
        }
    }

    /// Parse a sysfs capability bitmap using the host's native `unsigned long` width
    /// (upgrading automatically to 64-bit if any token exceeds 8 hex digits).
    pub fn parse_sysfs(raw: &str) -> Result<Self, std::num::ParseIntError> {
        let tokens: Vec<&str> = raw.split_whitespace().collect();
        let has_wide_token = tokens.iter().any(|t| t.len() > 8);
        let word_bits = if has_wide_token { 64 } else { usize::BITS };
        Self::parse_sysfs_with_word_bits(raw, word_bits)
    }

    /// Parse a sysfs capability bitmap with an explicit kernel `BITS_PER_LONG` (32 or 64).
    pub fn parse_sysfs_with_word_bits(
        raw: &str,
        word_bits: u32,
    ) -> Result<Self, std::num::ParseIntError> {
        assert!(
            word_bits == 32 || word_bits == 64,
            "word_bits must be 32 or 64"
        );
        let mut words = Vec::new();
        for token in raw.split_whitespace().rev() {
            let val = u64::from_str_radix(token, 16)?;
            words.push(val);
        }
        Ok(Self { words, word_bits })
    }

    /// Construct a mask from explicit bit indices (useful for unit tests).
    pub fn from_bits(bits: &[u16]) -> Self {
        let mut words = Vec::new();
        let word_bits = 64u32;
        for &bit in bits {
            let idx = (u32::from(bit) / word_bits) as usize;
            let offset = u32::from(bit) % word_bits;
            if words.len() <= idx {
                words.resize(idx + 1, 0);
            }
            words[idx] |= 1u64 << offset;
        }
        Self { words, word_bits }
    }

    pub fn test_bit(&self, bit: u16) -> bool {
        if self.word_bits == 0 {
            return false;
        }
        let idx = (u32::from(bit) / self.word_bits) as usize;
        let offset = u32::from(bit) % self.word_bits;
        self.words
            .get(idx)
            .is_some_and(|word| (word & (1u64 << offset)) != 0)
    }

    pub fn has_range(&self, start: u16, end_inclusive: u16) -> bool {
        (start..=end_inclusive).all(|bit| self.test_bit(bit))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDevice {
    /// Directory name under `/sys/class/input`, e.g. `input3`.
    pub sysfs_name: String,
    /// Full path under `/sys/class/input`, e.g. `/sys/class/input/input3`.
    pub sysfs_path: PathBuf,
    /// Canonical path in `/sys/devices/...` when resolvable.
    pub canonical_path: Option<PathBuf>,
    /// Corresponding `/dev/input/eventN` nodes for `EVIOCGRAB` support.
    pub event_nodes: Vec<PathBuf>,
    pub name: String,
    pub phys: String,
    pub uniq: String,
    pub bus: BusType,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    /// For USB devices, the ancestor USB device's `removable` attribute if readable
    /// (`"fixed"`, `"removable"`, or `"unknown"`).
    pub usb_removable: Option<String>,
    pub ev_caps: CapabilityMask,
    pub key_caps: CapabilityMask,
    pub rel_caps: CapabilityMask,
    pub abs_caps: CapabilityMask,
    pub prop_caps: CapabilityMask,
    /// Current value of `/sys/class/input/inputN/inhibited` if present.
    pub inhibited: Option<bool>,
}

impl InputDevice {
    pub fn vid_pid(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor, self.product)
    }

    pub fn inhibited_path(&self) -> PathBuf {
        self.sysfs_path.join("inhibited")
    }

    /// Physical USB/I2C parent prefix stripped of `/inputN`, e.g.
    /// `usb-0000:00:14.0-2/input0` -> `Some("usb-0000:00:14.0-2")`.
    pub fn physical_parent_key(&self) -> Option<String> {
        let trimmed = self.phys.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => Some(parent.to_string()),
            _ => Some(trimmed.to_string()),
        }
    }

    /// Returns true if the device advertises `EV_KEY` and all 26 A-Z typing keys.
    ///
    /// This filters out power buttons, lid switches, consumer-control multimedia
    /// interfaces, WMI hotkey devices, and simple macro pads without full typing keys.
    pub fn has_full_keyboard_keys(&self) -> bool {
        self.ev_caps.test_bit(codes::EV_KEY)
            && self.key_caps.has_range(codes::KEY_Q, codes::KEY_P)
            && self.key_caps.has_range(codes::KEY_A, codes::KEY_L)
            && self.key_caps.has_range(codes::KEY_Z, codes::KEY_M)
    }

    /// Returns true if the device advertises `EV_KEY` and `KEY_POWER` (116),
    /// e.g. ACPI `Power Button` or `Intel HID 5 button array`.
    pub fn is_power_button_cap(&self) -> bool {
        self.ev_caps.test_bit(codes::EV_KEY) && self.key_caps.test_bit(codes::KEY_POWER)
    }

    /// Returns true if the device has direct-mapped touch coordinates (touchscreen / pen display).
    pub fn is_touchscreen_cap(&self) -> bool {
        if !self.has_abs_xy() {
            return false;
        }
        if self.prop_caps.test_bit(codes::INPUT_PROP_DIRECT) {
            return true;
        }
        self.key_caps.test_bit(codes::BTN_TOUCH)
            && !self.key_caps.test_bit(codes::BTN_TOOL_FINGER)
            && !self.prop_caps.test_bit(codes::INPUT_PROP_POINTER)
            && !self.prop_caps.test_bit(codes::INPUT_PROP_BUTTONPAD)
            && !self.prop_caps.test_bit(codes::INPUT_PROP_TOPBUTTONPAD)
    }

    /// Returns true if the device advertises laptop/external touchpad capabilities.
    pub fn is_touchpad_cap(&self) -> bool {
        if self.is_touchscreen_cap() || !self.has_abs_xy() {
            return false;
        }
        self.key_caps.test_bit(codes::BTN_TOOL_FINGER)
            || self.prop_caps.test_bit(codes::INPUT_PROP_BUTTONPAD)
            || self.prop_caps.test_bit(codes::INPUT_PROP_TOPBUTTONPAD)
            || self.prop_caps.test_bit(codes::INPUT_PROP_SEMI_MT)
            || (self.key_caps.test_bit(codes::BTN_TOUCH)
                && self.prop_caps.test_bit(codes::INPUT_PROP_POINTER))
    }

    /// Returns true if the device advertises standard relative pointer + left button.
    pub fn is_mouse_cap(&self) -> bool {
        if self.is_touchscreen_cap() || self.is_touchpad_cap() {
            return false;
        }
        self.ev_caps.test_bit(codes::EV_REL)
            && self.rel_caps.test_bit(codes::REL_X)
            && self.rel_caps.test_bit(codes::REL_Y)
            && self.ev_caps.test_bit(codes::EV_KEY)
            && self.key_caps.test_bit(codes::BTN_LEFT)
    }

    fn has_abs_xy(&self) -> bool {
        if !self.ev_caps.test_bit(codes::EV_ABS) {
            return false;
        }
        let single_touch =
            self.abs_caps.test_bit(codes::ABS_X) && self.abs_caps.test_bit(codes::ABS_Y);
        let multi_touch = self.abs_caps.test_bit(codes::ABS_MT_POSITION_X)
            && self.abs_caps.test_bit(codes::ABS_MT_POSITION_Y);
        single_touch || multi_touch
    }
}

/// Summary of a composite USB device that exposes both keyboard and mouse interfaces
/// under the same `(vendor, product, physical_parent)` tuple (e.g. a gaming mouse with
/// macro-key emulation or a QMK/VIA keyboard with Mouse Keys enabled).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositeUsbWarning {
    pub vid_pid: String,
    pub parent_phys: String,
    pub keyboard_names: Vec<String>,
    pub mouse_names: Vec<String>,
}

pub fn find_composite_usb_devices(devices: &[InputDevice]) -> Vec<CompositeUsbWarning> {
    let mut groups: BTreeMap<(String, String), (Vec<String>, Vec<String>)> = BTreeMap::new();

    for dev in devices {
        if dev.bus != BusType::Usb {
            continue;
        }
        let Some(parent) = dev.physical_parent_key() else {
            continue;
        };
        let is_kb = dev.has_full_keyboard_keys();
        let is_mouse = dev.is_mouse_cap() || dev.is_touchpad_cap();
        if !is_kb && !is_mouse {
            continue;
        }
        let entry = groups.entry((dev.vid_pid(), parent)).or_default();
        if is_kb {
            entry.0.push(dev.name.clone());
        }
        if is_mouse {
            entry.1.push(dev.name.clone());
        }
    }

    groups
        .into_iter()
        .filter(|(_, (kbs, mice))| !kbs.is_empty() && !mice.is_empty())
        .map(
            |((vid_pid, parent_phys), (keyboard_names, mouse_names))| CompositeUsbWarning {
                vid_pid,
                parent_phys,
                keyboard_names,
                mouse_names,
            },
        )
        .collect()
}

pub const DEFAULT_SYSFS_INPUT_ROOT: &str = "/sys/class/input";

/// Scan `/sys/class/input` (or a test fixture directory) for all `inputN` devices.
pub fn scan_sysfs_input(sysfs_input_root: &Path) -> io::Result<Vec<InputDevice>> {
    let mut numbered_entries: Vec<(u32, String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(sysfs_input_root)? {
        let entry = match entry {
            Ok(e) => e,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(num_str) = name_str.strip_prefix("input") else {
            continue;
        };
        let Ok(num) = num_str.parse::<u32>() else {
            continue;
        };
        numbered_entries.push((num, name_str.to_string(), entry.path()));
    }

    numbered_entries.sort_by_key(|(num, _, _)| *num);

    let mut devices = Vec::with_capacity(numbered_entries.len());
    for (_, sysfs_name, sysfs_path) in numbered_entries {
        match read_sysfs_device(&sysfs_name, &sysfs_path) {
            Ok(dev) => devices.push(dev),
            // Devices can vanish mid-scan during hot-unplug; skip cleanly.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }

    Ok(devices)
}

fn read_sysfs_device(sysfs_name: &str, sysfs_path: &Path) -> io::Result<InputDevice> {
    let name = read_trimmed_required(&sysfs_path.join("name"))?;
    let phys = read_trimmed_optional(&sysfs_path.join("phys")).unwrap_or_default();
    let uniq = read_trimmed_optional(&sysfs_path.join("uniq")).unwrap_or_default();

    let id_dir = sysfs_path.join("id");
    let bus = read_trimmed_optional(&id_dir.join("bustype"))
        .and_then(|s| BusType::from_hex_str(&s))
        .unwrap_or(BusType::Other(0));
    let vendor = read_hex_u16(&id_dir.join("vendor")).unwrap_or(0);
    let product = read_hex_u16(&id_dir.join("product")).unwrap_or(0);
    let version = read_hex_u16(&id_dir.join("version")).unwrap_or(0);

    let caps_dir = sysfs_path.join("capabilities");
    let ev_caps = read_cap_mask(&caps_dir.join("ev"));
    let key_caps = read_cap_mask(&caps_dir.join("key"));
    let rel_caps = read_cap_mask(&caps_dir.join("rel"));
    let abs_caps = read_cap_mask(&caps_dir.join("abs"));
    let prop_caps = read_cap_mask(&caps_dir.join("prop"));

    let inhibited = read_trimmed_optional(&sysfs_path.join("inhibited")).and_then(|s| match s.as_str()
    {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    });

    let canonical_path = fs::canonicalize(sysfs_path).ok();
    let usb_removable = if bus == BusType::Usb {
        canonical_path
            .as_deref()
            .and_then(find_usb_removable_attr)
    } else {
        None
    };

    let event_nodes = discover_event_nodes(sysfs_path);

    Ok(InputDevice {
        sysfs_name: sysfs_name.to_string(),
        sysfs_path: sysfs_path.to_path_buf(),
        canonical_path,
        event_nodes,
        name,
        phys,
        uniq,
        bus,
        vendor,
        product,
        version,
        usb_removable,
        ev_caps,
        key_caps,
        rel_caps,
        abs_caps,
        prop_caps,
        inhibited,
    })
}

fn discover_event_nodes(sysfs_path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(sysfs_path) else {
        return Vec::new();
    };
    let mut nodes: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        let Some(num_str) = name_str.strip_prefix("event") else {
            continue;
        };
        if let Ok(num) = num_str.parse::<u32>() {
            nodes.push((num, PathBuf::from("/dev/input").join(name_str)));
        }
    }
    nodes.sort_by_key(|(num, _)| *num);
    nodes.into_iter().map(|(_, p)| p).collect()
}

fn find_usb_removable_attr(canonical_input_path: &Path) -> Option<String> {
    let mut cursor = canonical_input_path.parent();
    for _ in 0..12 {
        let dir = cursor?;
        let removable_file = dir.join("removable");
        if let Some(val) = read_trimmed_optional(&removable_file) {
            if matches!(val.as_str(), "fixed" | "removable" | "unknown") {
                return Some(val);
            }
        }
        if dir == Path::new("/sys/devices") || dir == Path::new("/") {
            break;
        }
        cursor = dir.parent();
    }
    None
}

fn read_trimmed_required(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

fn read_trimmed_optional(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_hex_u16(path: &Path) -> Option<u16> {
    let text = read_trimmed_optional(path)?;
    let trimmed = text.trim_start_matches("0x").trim_start_matches("0X");
    u16::from_str_radix(trimmed, 16).ok()
}

fn read_cap_mask(path: &Path) -> CapabilityMask {
    read_trimmed_optional(path)
        .and_then(|s| CapabilityMask::parse_sysfs(&s).ok())
        .unwrap_or_else(CapabilityMask::empty)
}
