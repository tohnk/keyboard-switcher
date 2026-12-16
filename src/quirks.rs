use crate::config::DeviceMatcher;
use crate::input::InputDevice;

/// A verified, unambiguous peripheral quirk learned from real hardware.
///
/// Only devices whose physical hardware is unconditionally one kind (e.g. a pure keyboard
/// that spuriously advertises mouse capabilities) belong here. Ambiguous multi-device
/// receivers (such as Logitech Logi Bolt `046d:c548`, which may host a mouse, a keyboard,
/// or both) are NOT auto-ignored; instead they are surfaced as interactive prompts during
/// `init`/`setup`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedQuirk {
    pub description: String,
    pub matcher: DeviceMatcher,
    pub kind: QuirkKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuirkKind {
    IgnoreAsMouse,
    IgnoreAsKeyboard,
}

/// Inspect detected input devices and return verified hardware quirks that should be
/// pre-applied during `init` / `setup`.
pub fn detect_verified_quirks(devices: &[InputDevice]) -> Vec<AppliedQuirk> {
    let mut quirks = Vec::new();
    let mut added_lofree_05ac_024f = false;

    for dev in devices {
        if !dev.bus.is_external_bus() {
            continue;
        }

        // Lofree Flow84 (Bluetooth "Flow84-L@Lofree" and 2.4GHz "CX 2.4G Wireless Receiver")
        // reuses Apple VID:PID 05ac:024f and advertises relative mouse capabilities despite
        // being a keyboard-only peripheral.
        if !added_lofree_05ac_024f
            && dev.vendor == 0x05ac
            && dev.product == 0x024f
            && dev.is_mouse_cap()
            && is_known_lofree_or_cx_name(&dev.name)
        {
            added_lofree_05ac_024f = true;
            quirks.push(AppliedQuirk {
                description: format!(
                    "Lofree/CX keyboard '{}' ({}) advertises a spurious mouse capability; added to external.ignore_as_mouse",
                    dev.name,
                    dev.vid_pid()
                ),
                matcher: DeviceMatcher {
                    vid_pid: Some("05ac:024f".to_string()),
                    ..Default::default()
                },
                kind: QuirkKind::IgnoreAsMouse,
            });
        }
    }

    quirks
}

fn is_known_lofree_or_cx_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("lofree") || lower.contains("flow84") || lower.contains("cx 2.4g")
}
