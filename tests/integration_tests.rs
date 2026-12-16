use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use keyboard_switcher::backend::{
    DryRunController, SysfsInhibitedController, reset_inhibited_devices,
};
use keyboard_switcher::config::{Config, DeviceMatcher};
use keyboard_switcher::daemon::{
    parse_uevent_is_input, reconcile_once, reconcile_once_with_activity,
};
use keyboard_switcher::input::{
    BusType, CapabilityMask, bus, codes, find_composite_usb_devices, is_keyboard_press_event,
    scan_sysfs_input,
};
use keyboard_switcher::policy::{
    DeviceRole, build_initial_config, evaluate_policy, render_config_toml,
};
use keyboard_switcher::quirks::{QuirkKind, detect_verified_quirks};
use keyboard_switcher::setup::{
    OsReleaseInfo, RelabelMethod, SelinuxMode, SelinuxRelabelRecord, SetupAction, SetupOptions,
    SetupState, SystemProbe, UninstallAction, VerifiedProfile, build_setup_plan,
    build_uninstall_plan, canonicalize_preserving_leaf, extract_selinux_type,
    match_verified_profile, parse_elf64_interp,
};

struct FakeInputDeviceSpec<'a> {
    sysfs_name: &'a str,
    name: &'a str,
    phys: &'a str,
    bus_raw: u16,
    vendor: u16,
    product: u16,
    ev_bits: &'a [u16],
    key_bits: &'a [u16],
    rel_bits: &'a [u16],
    abs_bits: &'a [u16],
    prop_bits: &'a [u16],
    inhibited: bool,
    event_node: Option<&'a str>,
}

fn format_bitmap_64(bits: &[u16]) -> String {
    if bits.is_empty() {
        return "0".to_string();
    }
    let max_bit = *bits.iter().max().unwrap_or(&0);
    let num_words = (usize::from(max_bit) / 64) + 1;
    let mut words = vec![0u64; num_words];
    for &b in bits {
        words[usize::from(b) / 64] |= 1u64 << (usize::from(b) % 64);
    }
    words
        .into_iter()
        .rev()
        .map(|w| format!("{w:x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn all_alpha_keys() -> Vec<u16> {
    let mut keys = Vec::new();
    keys.extend(codes::KEY_Q..=codes::KEY_P);
    keys.extend(codes::KEY_A..=codes::KEY_L);
    keys.extend(codes::KEY_Z..=codes::KEY_M);
    keys
}

fn create_fake_device(root: &Path, spec: &FakeInputDeviceSpec<'_>) -> PathBuf {
    let dir = root.join(spec.sysfs_name);
    fs::create_dir_all(dir.join("id")).unwrap();
    fs::create_dir_all(dir.join("capabilities")).unwrap();

    fs::write(dir.join("name"), format!("{}\n", spec.name)).unwrap();
    fs::write(dir.join("phys"), format!("{}\n", spec.phys)).unwrap();
    fs::write(dir.join("uniq"), "\n").unwrap();
    fs::write(dir.join("id/bustype"), format!("{:04x}\n", spec.bus_raw)).unwrap();
    fs::write(dir.join("id/vendor"), format!("{:04x}\n", spec.vendor)).unwrap();
    fs::write(dir.join("id/product"), format!("{:04x}\n", spec.product)).unwrap();
    fs::write(dir.join("id/version"), "0111\n").unwrap();

    fs::write(
        dir.join("capabilities/ev"),
        format!("{}\n", format_bitmap_64(spec.ev_bits)),
    )
    .unwrap();
    fs::write(
        dir.join("capabilities/key"),
        format!("{}\n", format_bitmap_64(spec.key_bits)),
    )
    .unwrap();
    fs::write(
        dir.join("capabilities/rel"),
        format!("{}\n", format_bitmap_64(spec.rel_bits)),
    )
    .unwrap();
    fs::write(
        dir.join("capabilities/abs"),
        format!("{}\n", format_bitmap_64(spec.abs_bits)),
    )
    .unwrap();
    fs::write(
        dir.join("capabilities/prop"),
        format!("{}\n", format_bitmap_64(spec.prop_bits)),
    )
    .unwrap();
    fs::write(
        dir.join("inhibited"),
        if spec.inhibited { "1\n" } else { "0\n" },
    )
    .unwrap();

    if let Some(ev_name) = spec.event_node {
        fs::create_dir_all(dir.join(ev_name)).unwrap();
    }

    dir
}

fn read_inhibited_flag(root: &Path, sysfs_name: &str) -> bool {
    fs::read_to_string(root.join(sysfs_name).join("inhibited"))
        .unwrap()
        .trim()
        == "1"
}

fn populate_dell_inspiron_15_base(root: &Path) {
    let alpha = all_alpha_keys();

    // Two ACPI Power Button entries (common on x86 laptops).
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input0",
            name: "Power Button",
            phys: "PNP0C0C/button/input0",
            bus_raw: bus::HOST,
            vendor: 0x0000,
            product: 0x0001,
            ev_bits: &[codes::EV_KEY],
            key_bits: &[116], // KEY_POWER
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event0"),
        },
    );
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input1",
            name: "Power Button",
            phys: "LNXPWRBN/button/input0",
            bus_raw: bus::HOST,
            vendor: 0x0000,
            product: 0x0001,
            ev_bits: &[codes::EV_KEY],
            key_bits: &[116],
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event1"),
        },
    );

    // Intel HID 5 button array (common on modern Intel Dell Inspiron 15 models).
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input2",
            name: "Intel HID 5 button array",
            phys: "",
            bus_raw: bus::HOST,
            vendor: 0x0000,
            product: 0x0000,
            ev_bits: &[codes::EV_KEY],
            key_bits: &[codes::KEY_POWER, 114, 115],
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event2"),
        },
    );

    // Lid Switch (EV_SW = 0x05 only, no KEY_POWER) must NEVER be disabled.
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input4",
            name: "Lid Switch",
            phys: "PNP0C0D/button/input0",
            bus_raw: bus::HOST,
            vendor: 0x0000,
            product: 0x0005,
            ev_bits: &[0x05],
            key_bits: &[],
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event4"),
        },
    );

    // Built-in PS/2 keyboard.
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input3",
            name: "AT Translated Set 2 keyboard",
            phys: "isa0060/serio0/input0",
            bus_raw: bus::I8042,
            vendor: 0x0001,
            product: 0x0001,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event3"),
        },
    );

    // Dell WMI hotkeys (media keys only, not a full keyboard).
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input7",
            name: "Dell WMI hotkeys",
            phys: "wmi/input0",
            bus_raw: bus::HOST,
            vendor: 0x0000,
            product: 0x0000,
            ev_bits: &[codes::EV_KEY],
            key_bits: &[113, 114, 115], // Volume keys
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event7"),
        },
    );

    // Dell Inspiron 15 I2C-HID touchpad sibling "Mouse" node (must be internal touchpad, NOT external mouse).
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input10",
            name: "DELL0A78:00 04F3:311C Mouse",
            phys: "i2c-DELL0A78:00",
            bus_raw: bus::I2C,
            vendor: 0x04f3,
            product: 0x311c,
            ev_bits: &[codes::EV_KEY, codes::EV_REL],
            key_bits: &[codes::BTN_LEFT],
            rel_bits: &[codes::REL_X, codes::REL_Y],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event10"),
        },
    );

    // Dell Inspiron 15 I2C-HID primary Touchpad node.
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input11",
            name: "DELL0A78:00 04F3:311C Touchpad",
            phys: "i2c-DELL0A78:00",
            bus_raw: bus::I2C,
            vendor: 0x04f3,
            product: 0x311c,
            ev_bits: &[codes::EV_KEY, codes::EV_ABS],
            key_bits: &[codes::BTN_LEFT, codes::BTN_TOOL_FINGER, codes::BTN_TOUCH],
            rel_bits: &[],
            abs_bits: &[
                codes::ABS_X,
                codes::ABS_Y,
                codes::ABS_MT_POSITION_X,
                codes::ABS_MT_POSITION_Y,
            ],
            prop_bits: &[codes::INPUT_PROP_POINTER, codes::INPUT_PROP_BUTTONPAD],
            inhibited: false,
            event_node: Some("event11"),
        },
    );

    // Optional built-in touchscreen (must never be confused with touchpad or disabled).
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input12",
            name: "ELAN2514:00 04F3:2C1A Touchscreen",
            phys: "i2c-ELAN2514:00",
            bus_raw: bus::I2C,
            vendor: 0x04f3,
            product: 0x2c1a,
            ev_bits: &[codes::EV_KEY, codes::EV_ABS],
            key_bits: &[codes::BTN_TOUCH],
            rel_bits: &[],
            abs_bits: &[
                codes::ABS_X,
                codes::ABS_Y,
                codes::ABS_MT_POSITION_X,
                codes::ABS_MT_POSITION_Y,
            ],
            prop_bits: &[codes::INPUT_PROP_DIRECT],
            inhibited: false,
            event_node: Some("event12"),
        },
    );

    // Virtual uinput keyboard (e.g. keyd / kmonad) must never trigger external keyboard state.
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input15",
            name: "keyd virtual keyboard",
            phys: "",
            bus_raw: bus::VIRTUAL,
            vendor: 0x0fac,
            product: 0x0ade,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event15"),
        },
    );
}

#[test]
fn capability_mask_parses_64bit_and_32bit_sysfs_bitmaps() {
    // Word 0 has bits 16..=25 (0x03ff_0000), 30..=38 (0x007f_c000_0000), 44..=50 (0x0007_f000_0000_0000)
    // => 0x0007_f07f_c3ff_0000; word 4 has BTN_LEFT (0x110 = 272 = 4*64 + 16 => 0x10000).
    let raw_64 = "10000 0 0 0 7f07fc3ff0000";
    let mask_64 = CapabilityMask::parse_sysfs_with_word_bits(raw_64, 64).unwrap();
    assert!(mask_64.test_bit(codes::KEY_Q));
    assert!(mask_64.test_bit(codes::KEY_P));
    assert!(mask_64.test_bit(codes::KEY_A));
    assert!(mask_64.test_bit(codes::KEY_L));
    assert!(mask_64.test_bit(codes::KEY_Z));
    assert!(mask_64.test_bit(codes::KEY_M));
    assert!(mask_64.test_bit(codes::BTN_LEFT));
    assert!(!mask_64.test_bit(codes::BTN_TOUCH));

    // Same BTN_LEFT (bit 272 = 8*32 + 16) in 32-bit kernel sysfs output.
    let raw_32 = "10000 0 0 0 0 0 0 0 0";
    let mask_32 = CapabilityMask::parse_sysfs_with_word_bits(raw_32, 32).unwrap();
    assert!(mask_32.test_bit(codes::BTN_LEFT));
    assert!(!mask_32.test_bit(codes::BTN_TOOL_FINGER));

    assert!(CapabilityMask::parse_sysfs("not_hex").is_err());
}

#[test]
fn dell_inspiron_15_four_state_policy_matrix_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    populate_dell_inspiron_15_base(root);

    let cfg = Config::default();
    let mut ctrl = SysfsInhibitedController::new(false);

    // State 1: Laptop only -> internal keyboard, power buttons, and trackpad ENABLED.
    let out1 = reconcile_once(root, &cfg, &mut ctrl).unwrap();
    assert!(out1.errors.is_empty());
    assert!(!out1.evaluation.disable_internal_keyboard);
    assert!(!out1.evaluation.disable_internal_power_button);
    assert!(!out1.evaluation.disable_internal_touchpad);
    assert_eq!(out1.evaluation.internal_keyboards.len(), 1);
    assert_eq!(out1.evaluation.internal_touchpads.len(), 2); // Both Touchpad and sibling I2C Mouse
    assert_eq!(out1.evaluation.internal_power_buttons.len(), 3); // 2 ACPI Power Buttons + Intel HID 5 button array
    assert_eq!(out1.evaluation.external_keyboards.len(), 0);
    assert_eq!(out1.evaluation.external_mice.len(), 0);
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input1"));
    assert!(!read_inhibited_flag(root, "input2"));
    assert!(!read_inhibited_flag(root, "input3"));
    assert!(!read_inhibited_flag(root, "input4"));
    assert!(!read_inhibited_flag(root, "input10"));
    assert!(!read_inhibited_flag(root, "input11"));
    assert!(!read_inhibited_flag(root, "input12"));

    // State 2: External USB mouse ONLY -> STILL leave everything enabled!
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input20",
            name: "Logitech MX Master 3S",
            phys: "usb-0000:00:14.0-1/input0",
            bus_raw: bus::USB,
            vendor: 0x046d,
            product: 0xb034,
            ev_bits: &[codes::EV_KEY, codes::EV_REL],
            key_bits: &[codes::BTN_LEFT],
            rel_bits: &[codes::REL_X, codes::REL_Y],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event20"),
        },
    );
    let out2 = reconcile_once(root, &cfg, &mut ctrl).unwrap();
    assert!(out2.errors.is_empty());
    assert_eq!(out2.evaluation.external_keyboards.len(), 0);
    assert_eq!(out2.evaluation.external_mice.len(), 1);
    assert!(!out2.evaluation.disable_internal_keyboard);
    assert!(!out2.evaluation.disable_internal_power_button);
    assert!(!out2.evaluation.disable_internal_touchpad);
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input1"));
    assert!(!read_inhibited_flag(root, "input2"));
    assert!(!read_inhibited_flag(root, "input3"));
    assert!(!read_inhibited_flag(root, "input4"));
    assert!(!read_inhibited_flag(root, "input10"));
    assert!(!read_inhibited_flag(root, "input11"));

    // State 3: External keyboard ONLY (unplug mouse, plug in keyboard)
    // -> internal keyboard & power buttons DISABLED, internal trackpad & lid switch ENABLED!
    fs::remove_dir_all(root.join("input20")).unwrap();
    let alpha = all_alpha_keys();
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input21",
            name: "Keychron K2",
            phys: "usb-0000:00:14.0-2/input0",
            bus_raw: bus::USB,
            vendor: 0x3434,
            product: 0x0101,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event21"),
        },
    );
    let out3 = reconcile_once(root, &cfg, &mut ctrl).unwrap();
    assert!(out3.errors.is_empty());
    assert!(out3.evaluation.disable_internal_keyboard);
    assert!(out3.evaluation.disable_internal_power_button);
    assert!(!out3.evaluation.disable_internal_touchpad);
    assert!(read_inhibited_flag(root, "input0"));
    assert!(read_inhibited_flag(root, "input1"));
    assert!(read_inhibited_flag(root, "input2"));
    assert!(read_inhibited_flag(root, "input3"));
    assert!(!read_inhibited_flag(root, "input4")); // Lid Switch untouched
    assert!(!read_inhibited_flag(root, "input10"));
    assert!(!read_inhibited_flag(root, "input11"));
    assert!(!read_inhibited_flag(root, "input12"));

    // State 4: External keyboard + Bluetooth mouse
    // -> internal keyboard, power buttons, and both I2C trackpad nodes DISABLED (touchscreen & lid untouched)!
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input22",
            name: "MX Anywhere 3 Mouse",
            phys: "aa:bb:cc:dd:ee:ff",
            bus_raw: bus::BLUETOOTH,
            vendor: 0x046d,
            product: 0xb025,
            ev_bits: &[codes::EV_KEY, codes::EV_REL],
            key_bits: &[codes::BTN_LEFT],
            rel_bits: &[codes::REL_X, codes::REL_Y],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event22"),
        },
    );
    let out4 = reconcile_once(root, &cfg, &mut ctrl).unwrap();
    assert!(out4.errors.is_empty());
    assert!(out4.evaluation.disable_internal_keyboard);
    assert!(out4.evaluation.disable_internal_power_button);
    assert!(out4.evaluation.disable_internal_touchpad);
    assert!(read_inhibited_flag(root, "input0"));
    assert!(read_inhibited_flag(root, "input1"));
    assert!(read_inhibited_flag(root, "input2"));
    assert!(read_inhibited_flag(root, "input3"));
    assert!(!read_inhibited_flag(root, "input4"));
    assert!(read_inhibited_flag(root, "input10"));
    assert!(read_inhibited_flag(root, "input11"));
    assert!(!read_inhibited_flag(root, "input12"));

    // Unplug keyboard while Bluetooth mouse stays connected -> everything re-enabled!
    fs::remove_dir_all(root.join("input21")).unwrap();
    let out5 = reconcile_once(root, &cfg, &mut ctrl).unwrap();
    assert!(out5.errors.is_empty());
    assert!(!out5.evaluation.disable_internal_keyboard);
    assert!(!out5.evaluation.disable_internal_power_button);
    assert!(!out5.evaluation.disable_internal_touchpad);
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input1"));
    assert!(!read_inhibited_flag(root, "input2"));
    assert!(!read_inhibited_flag(root, "input3"));
    assert!(!read_inhibited_flag(root, "input10"));
    assert!(!read_inhibited_flag(root, "input11"));
}

#[test]
fn composite_usb_gaming_mouse_and_qmk_keyboard_handling() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    populate_dell_inspiron_15_base(root);

    let alpha = all_alpha_keys();
    // Gaming mouse exposing BOTH mouse and macro-keyboard interfaces on the same USB device.
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input30",
            name: "Logitech G502 HERO Gaming Mouse",
            phys: "usb-0000:00:14.0-3/input0",
            bus_raw: bus::USB,
            vendor: 0x046d,
            product: 0xc08b,
            ev_bits: &[codes::EV_KEY, codes::EV_REL],
            key_bits: &[codes::BTN_LEFT],
            rel_bits: &[codes::REL_X, codes::REL_Y],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event30"),
        },
    );
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input31",
            name: "Logitech G502 HERO Gaming Mouse Keyboard",
            phys: "usb-0000:00:14.0-3/input1",
            bus_raw: bus::USB,
            vendor: 0x046d,
            product: 0xc08b,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event31"),
        },
    );

    let devices = scan_sysfs_input(root).unwrap();
    let composites = find_composite_usb_devices(&devices);
    assert_eq!(composites.len(), 1);
    assert_eq!(composites[0].vid_pid, "046d:c08b");

    // Ignoring the gaming mouse as a keyboard keeps internal keyboard enabled when only the mouse is plugged in.
    let mut cfg = Config::default();
    cfg.external.ignore_as_keyboard.push(DeviceMatcher {
        vid_pid: Some("046d:c08b".to_string()),
        ..Default::default()
    });
    let eval = evaluate_policy(&devices, &cfg);
    assert_eq!(eval.external_keyboards.len(), 0);
    assert_eq!(eval.external_mice.len(), 1);
    assert!(!eval.disable_internal_keyboard);
    assert!(!eval.disable_internal_touchpad);

    // Now plug in a QMK keyboard that also exposes a virtual Mouse Keys node, and ignore it as a mouse.
    fs::remove_dir_all(root.join("input30")).unwrap();
    fs::remove_dir_all(root.join("input31")).unwrap();
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input32",
            name: "Keychron Q1",
            phys: "usb-0000:00:14.0-4/input0",
            bus_raw: bus::USB,
            vendor: 0x3434,
            product: 0x0104,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event32"),
        },
    );
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input33",
            name: "Keychron Q1 Mouse",
            phys: "usb-0000:00:14.0-4/input1",
            bus_raw: bus::USB,
            vendor: 0x3434,
            product: 0x0104,
            ev_bits: &[codes::EV_KEY, codes::EV_REL],
            key_bits: &[codes::BTN_LEFT],
            rel_bits: &[codes::REL_X, codes::REL_Y],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event33"),
        },
    );

    cfg.external.ignore_as_mouse.push(DeviceMatcher {
        vid_pid: Some("3434:0104".to_string()),
        ..Default::default()
    });
    let devices2 = scan_sysfs_input(root).unwrap();
    let eval2 = evaluate_policy(&devices2, &cfg);
    assert_eq!(eval2.external_keyboards.len(), 1);
    assert_eq!(eval2.external_mice.len(), 0);
    assert!(eval2.disable_internal_keyboard);
    assert!(!eval2.disable_internal_touchpad);
}

#[test]
fn fixed_usb_keyboard_treated_as_internal_and_yubikey_ignored() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let alpha = all_alpha_keys();

    // Simulate a USB device hierarchy with an ancestor `removable` file set to "fixed".
    let usb_device_dir = root.join("usb_bus/1-5");
    let fixed_input = usb_device_dir.join("1-5:1.0/input/input4");
    fs::create_dir_all(fixed_input.join("id")).unwrap();
    fs::create_dir_all(fixed_input.join("capabilities")).unwrap();
    fs::write(usb_device_dir.join("removable"), "fixed\n").unwrap();
    fs::write(fixed_input.join("name"), "Internal USB Keyboard\n").unwrap();
    fs::write(fixed_input.join("phys"), "usb-0000:00:14.0-5/input0\n").unwrap();
    fs::write(fixed_input.join("id/bustype"), format!("{:04x}\n", bus::USB)).unwrap();
    fs::write(fixed_input.join("id/vendor"), "413c\n").unwrap();
    fs::write(fixed_input.join("id/product"), "8199\n").unwrap();
    fs::write(fixed_input.join("capabilities/ev"), format!("{}\n", format_bitmap_64(&[codes::EV_KEY]))).unwrap();
    fs::write(fixed_input.join("capabilities/key"), format!("{}\n", format_bitmap_64(&alpha))).unwrap();
    fs::write(fixed_input.join("inhibited"), "0\n").unwrap();

    let class_dir = root.join("class_input");
    fs::create_dir_all(&class_dir).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&fixed_input, class_dir.join("input4")).unwrap();

    // Also add a YubiKey OTP keyboard (vendor 1050).
    create_fake_device(
        &class_dir,
        &FakeInputDeviceSpec {
            sysfs_name: "input9",
            name: "Yubico YubiKey OTP+FIDO+CCID",
            phys: "usb-0000:00:14.0-6/input0",
            bus_raw: bus::USB,
            vendor: 0x1050,
            product: 0x0407,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: None,
        },
    );

    let devices = scan_sysfs_input(&class_dir).unwrap();
    assert_eq!(devices[0].bus, BusType::Usb);
    assert_eq!(devices[0].usb_removable.as_deref(), Some("fixed"));

    let mut cfg = Config::default();
    cfg.external.ignore_devices.push(DeviceMatcher {
        vid_pid: Some("1050:*".to_string()),
        ..Default::default()
    });

    let eval = evaluate_policy(&devices, &cfg);
    assert_eq!(eval.internal_keyboards.len(), 1);
    assert_eq!(eval.internal_keyboards[0].name, "Internal USB Keyboard");
    assert_eq!(eval.external_keyboards.len(), 0);
    assert!(!eval.disable_internal_keyboard);
}

#[test]
fn init_generates_valid_roundtrip_toml_with_dell_notes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    populate_dell_inspiron_15_base(root);

    let devices = scan_sysfs_input(root).unwrap();
    let (cfg, notes) = build_initial_config(&devices, false);
    assert_eq!(cfg.internal.keyboards.len(), 1);
    assert_eq!(cfg.internal.touchpads.len(), 2);
    assert_eq!(cfg.internal.power_buttons.len(), 3);
    assert!(cfg.internal.disable_power_button);

    // Power button note should be deduplicated (only once despite multiple KEY_POWER devices).
    let power_notes = notes.iter().filter(|n| n.contains("power button")).count();
    assert_eq!(power_notes, 1);
    assert!(notes.iter().any(|n| n.contains("Dell WMI hotkeys")));

    let rendered = render_config_toml(&cfg, &notes).unwrap();
    let reparsed = Config::parse_toml(&rendered).unwrap();
    assert_eq!(reparsed, cfg);

    // Confirm pinned config still classifies all Inspiron 15 internal devices and Touchscreen accurately.
    let eval = evaluate_policy(&devices, &reparsed);
    assert_eq!(eval.internal_keyboards.len(), 1);
    assert_eq!(eval.internal_touchpads.len(), 2);
    assert_eq!(eval.internal_power_buttons.len(), 3);
    assert!(
        eval.classified
            .iter()
            .any(|c| c.device.sysfs_name == "input12" && c.role == DeviceRole::Touchscreen)
    );
}

#[test]
fn drop_guard_restores_inhibited_devices_and_dry_run_makes_no_writes() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    populate_dell_inspiron_15_base(root);
    let alpha = all_alpha_keys();
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input25",
            name: "HHKB Professional",
            phys: "usb-0000:00:14.0-2/input0",
            bus_raw: bus::USB,
            vendor: 0x04fe,
            product: 0x0021,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: None,
        },
    );

    let cfg = Config::default();

    // Dry-run reports changes (keyboard + 3 power buttons) but leaves disk untouched.
    let mut dry = DryRunController::default();
    let dry_out = reconcile_once(root, &cfg, &mut dry).unwrap();
    assert_eq!(dry_out.changes.len(), 4);
    assert!(dry_out.changes.iter().all(|c| c.disabled));
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input3"));

    // Real controller with restore_on_drop = true inhibits keyboard + power buttons while alive, restores on drop.
    {
        let mut ctrl = SysfsInhibitedController::new(true);
        let out = reconcile_once(root, &cfg, &mut ctrl).unwrap();
        assert_eq!(out.changes.len(), 4);
        assert!(read_inhibited_flag(root, "input0"));
        assert!(read_inhibited_flag(root, "input1"));
        assert!(read_inhibited_flag(root, "input2"));
        assert!(read_inhibited_flag(root, "input3"));
    }
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input1"));
    assert!(!read_inhibited_flag(root, "input2"));
    assert!(!read_inhibited_flag(root, "input3"));

    // Emergency reset_inhibited_devices clears manually inhibited files.
    fs::write(root.join("input3/inhibited"), "1\n").unwrap();
    let devices = scan_sysfs_input(root).unwrap();
    let reset_res = reset_inhibited_devices(&devices);
    assert!(reset_res.iter().any(|(_, r)| matches!(r, Ok(true))));
    assert!(!read_inhibited_flag(root, "input3"));
}

#[test]
fn config_validation_rejects_empty_and_malformed_matchers() {
    let empty_matcher = r#"
[internal]
keyboards = [{}]
"#;
    assert!(Config::parse_toml(empty_matcher).is_err());

    let bad_vid_pid = r#"
[external]
ignore_devices = [{ vid_pid = "*:*" }]
"#;
    assert!(Config::parse_toml(bad_vid_pid).is_err());

    let bad_bus = r#"
[internal]
keyboards = [{ bus = "firewire" }]
"#;
    assert!(Config::parse_toml(bad_bus).is_err());

    // Shipped example config must always parse and validate cleanly.
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
    let example_cfg = Config::load(&example_path).unwrap();
    example_cfg.validate().unwrap();
}

#[test]
fn netlink_uevent_filter_detects_input_subsystem_only() {
    let input_add = b"add@/devices/pci0000:00/usb1/input/input21\0ACTION=add\0SUBSYSTEM=input\0SEQNUM=42\0";
    assert!(parse_uevent_is_input(input_add));

    let usb_only = b"add@/devices/pci0000:00/usb1\0ACTION=add\0SUBSYSTEM=usb\0SEQNUM=41\0";
    assert!(!parse_uevent_is_input(usb_only));

    let prefix_mismatch = b"change@/devices/foo\0SUBSYSTEM=input_extra\0";
    assert!(!parse_uevent_is_input(prefix_mismatch));
}

#[test]
fn cli_end_to_end_init_status_run_once_and_reset() {
    let tmp = TempDir::new().unwrap();
    let sysfs = tmp.path().join("sysfs");
    let cfg_path = tmp.path().join("config.toml");
    populate_dell_inspiron_15_base(&sysfs);

    let bin = env!("CARGO_BIN_EXE_keyboard-switcher");

    // 1. `init` writes a tailored config file for the Inspiron 15 fixture.
    let init_out = std::process::Command::new(bin)
        .args([
            "--sysfs-root",
            sysfs.to_str().unwrap(),
            "init",
            "--output",
            cfg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(cfg_path.exists());

    // 2. Plug in an external USB keyboard, run `devices`, `status`, and `run --once`.
    let alpha = all_alpha_keys();
    create_fake_device(
        &sysfs,
        &FakeInputDeviceSpec {
            sysfs_name: "input40",
            name: "Leopold FC660M",
            phys: "usb-0000:00:14.0-1/input0",
            bus_raw: bus::USB,
            vendor: 0x0853,
            product: 0x0134,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event40"),
        },
    );

    let dev_out = std::process::Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--sysfs-root",
            sysfs.to_str().unwrap(),
            "devices",
        ])
        .output()
        .unwrap();
    assert!(dev_out.status.success());
    let dev_stdout = String::from_utf8_lossy(&dev_out.stdout);
    assert!(dev_stdout.contains("internal-keyboard"));
    assert!(dev_stdout.contains("internal-touchpad"));
    assert!(dev_stdout.contains("external-keyboard"));

    let run_out = std::process::Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--sysfs-root",
            sysfs.to_str().unwrap(),
            "run",
            "--once",
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "run --once failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert!(read_inhibited_flag(&sysfs, "input0"));
    assert!(read_inhibited_flag(&sysfs, "input1"));
    assert!(read_inhibited_flag(&sysfs, "input2"));
    assert!(read_inhibited_flag(&sysfs, "input3"));
    assert!(!read_inhibited_flag(&sysfs, "input10"));
    assert!(!read_inhibited_flag(&sysfs, "input11"));

    // 3. `reset` re-enables the inhibited internal keyboard and power buttons.
    let reset_out = std::process::Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--sysfs-root",
            sysfs.to_str().unwrap(),
            "reset",
        ])
        .output()
        .unwrap();
    assert!(reset_out.status.success());
    assert!(!read_inhibited_flag(&sysfs, "input0"));
    assert!(!read_inhibited_flag(&sysfs, "input1"));
    assert!(!read_inhibited_flag(&sysfs, "input2"));
    assert!(!read_inhibited_flag(&sysfs, "input3"));
}

#[test]
fn power_button_opt_out_and_legacy_config_compatibility() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    populate_dell_inspiron_15_base(root);
    let alpha = all_alpha_keys();
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input50",
            name: "External USB Keyboard",
            phys: "usb-0000:00:14.0-1/input0",
            bus_raw: bus::USB,
            vendor: 0x3434,
            product: 0x0101,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: None,
        },
    );

    // v0.1.0 config with pinned keyboard and NO disable_power_button field still disables power buttons by default.
    let legacy_toml = r#"
[internal]
[[internal.keyboards]]
name = "AT Translated Set 2 keyboard"
bus = "i8042"
"#;
    let legacy_cfg = Config::parse_toml(legacy_toml).unwrap();
    assert!(legacy_cfg.internal.disable_power_button);

    let mut ctrl = SysfsInhibitedController::new(false);
    let out_legacy = reconcile_once(root, &legacy_cfg, &mut ctrl).unwrap();
    assert!(out_legacy.evaluation.disable_internal_power_button);
    assert!(read_inhibited_flag(root, "input0"));
    assert!(read_inhibited_flag(root, "input3"));

    // Opting out with disable_power_button = false re-enables power buttons while keeping keyboard disabled.
    let mut opt_out_cfg = legacy_cfg;
    opt_out_cfg.internal.disable_power_button = false;
    let out_opt = reconcile_once(root, &opt_out_cfg, &mut ctrl).unwrap();
    assert!(!out_opt.evaluation.disable_internal_power_button);
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input1"));
    assert!(!read_inhibited_flag(root, "input2"));
    assert!(read_inhibited_flag(root, "input3"));
}

fn build_synthetic_elf64(interp: Option<&str>) -> Vec<u8> {
    let mut bytes = vec![0u8; 64 + 56];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // ELFDATA2LSB
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    if let Some(interp_str) = interp {
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum = 1
        let interp_offset = bytes.len() as u64;
        let mut interp_bytes = interp_str.as_bytes().to_vec();
        interp_bytes.push(0);
        let interp_len = interp_bytes.len() as u64;
        bytes.extend_from_slice(&interp_bytes);

        // Program header 0 at offset 64: PT_INTERP = 3
        bytes[64..68].copy_from_slice(&3u32.to_le_bytes());
        bytes[72..80].copy_from_slice(&interp_offset.to_le_bytes());
        bytes[96..104].copy_from_slice(&interp_len.to_le_bytes());
    } else {
        bytes[56..58].copy_from_slice(&0u16.to_le_bytes());
    }
    bytes
}

#[test]
fn elf64_interp_parser_reads_linuxbrew_and_handles_invalid_inputs() {
    let linuxbrew_elf = build_synthetic_elf64(Some("/home/linuxbrew/.linuxbrew/lib/ld.so"));
    assert_eq!(
        parse_elf64_interp(&linuxbrew_elf).as_deref(),
        Some("/home/linuxbrew/.linuxbrew/lib/ld.so")
    );

    let static_elf = build_synthetic_elf64(None);
    assert_eq!(parse_elf64_interp(&static_elf), None);

    assert_eq!(parse_elf64_interp(b"not an elf"), None);
    assert_eq!(parse_elf64_interp(&[]), None);
}

#[test]
fn os_release_and_verified_profile_gating_refuses_unknown_systems() {
    let kinoite_raw = r#"
NAME="Fedora Linux"
ID=fedora
VARIANT="Kinoite"
VARIANT_ID=kinoite
PRETTY_NAME="Fedora Linux 43 (Kinoite)"
"#;
    let kinoite_os = OsReleaseInfo::parse(kinoite_raw);
    assert_eq!(kinoite_os.id, "fedora");
    assert_eq!(kinoite_os.variant_id.as_deref(), Some("kinoite"));

    let mut probe = SystemProbe {
        os_release: kinoite_os,
        is_ostree: true,
        has_systemd: true,
        selinux: SelinuxMode::Enforcing,
        current_exe: PathBuf::from("/home/linuxbrew/.linuxbrew/bin/keyboard-switcher"),
        elf_interp: Some("/home/linuxbrew/.linuxbrew/lib/ld.so".to_string()),
        interp_canonical_leaf: Some(PathBuf::from("/var/home/linuxbrew/.linuxbrew/lib/ld.so")),
        interp_selinux_context: Some("unconfined_u:object_r:user_home_t:s0".to_string()),
        has_restorecon: true,
        has_chcon: true,
        has_semanage: false,
        config_exists: false,
        install_bin_exists: false,
        service_exists: false,
    };

    assert_eq!(
        match_verified_profile(&probe),
        Some(VerifiedProfile::FedoraAtomicSystemd)
    );
    let plan = build_setup_plan(&probe, &SetupOptions::default()).unwrap();
    assert_eq!(plan.profile, VerifiedProfile::FedoraAtomicSystemd);
    assert!(plan.actions.iter().any(|a| matches!(
        a,
        SetupAction::RelabelInterpreter {
            target_type,
            method: RelabelMethod::Chcon,
            ..
        } if target_type == "lib_t"
    )));
    assert!(plan.actions.iter().any(|a| matches!(a, SetupAction::WriteConfig { overwrite: false, .. })));

    // If semanage is present, prefer persistent semanage fcontext.
    probe.has_semanage = true;
    let plan_semanage = build_setup_plan(&probe, &SetupOptions::default()).unwrap();
    assert!(plan_semanage.actions.iter().any(|a| matches!(
        a,
        SetupAction::RelabelInterpreter {
            method: RelabelMethod::Semanage,
            ..
        }
    )));

    // If ld.so is already labeled lib_t and config already exists, skip relabel and keep existing config.
    probe.interp_selinux_context = Some("unconfined_u:object_r:lib_t:s0".to_string());
    probe.config_exists = true;
    let plan_upgrade = build_setup_plan(&probe, &SetupOptions::default()).unwrap();
    assert!(!plan_upgrade
        .actions
        .iter()
        .any(|a| matches!(a, SetupAction::RelabelInterpreter { .. })));
    assert!(plan_upgrade
        .actions
        .iter()
        .any(|a| matches!(a, SetupAction::KeepExistingConfig { .. })));

    // Unverified distros (Ubuntu, non-ostree Fedora, NixOS) must return Err without mutating.
    let mut ubuntu_probe = probe.clone();
    ubuntu_probe.os_release = OsReleaseInfo::parse("ID=ubuntu\nPRETTY_NAME=\"Ubuntu 24.04\"");
    ubuntu_probe.is_ostree = false;
    assert_eq!(match_verified_profile(&ubuntu_probe), None);
    assert!(build_setup_plan(&ubuntu_probe, &SetupOptions::default()).is_err());

    let mut non_ostree_fedora = probe.clone();
    non_ostree_fedora.is_ostree = false;
    assert_eq!(match_verified_profile(&non_ostree_fedora), None);
}

#[test]
fn setup_state_ledger_roundtrip_and_reversible_uninstall_plan() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("setup-state.toml");

    let mut state = SetupState {
        schema_version: 1,
        profile: VerifiedProfile::FedoraAtomicSystemd,
        installed_binary: PathBuf::from("/usr/local/bin/keyboard-switcher"),
        binary_installed_by_setup: true,
        service_path: PathBuf::from("/etc/systemd/system/keyboard-switcher.service"),
        service_installed_by_setup: true,
        config_path: PathBuf::from("/etc/keyboard-switcher/config.toml"),
        config_created_by_setup: true,
        selinux_relabels: Vec::new(),
    };

    // Recording the same path twice must preserve the original pre-setup context.
    state.record_relabel(SelinuxRelabelRecord {
        path: PathBuf::from("/var/home/linuxbrew/.linuxbrew/lib/ld.so"),
        previous_context: "unconfined_u:object_r:user_home_t:s0".to_string(),
        applied_type: "lib_t".to_string(),
        method: RelabelMethod::Chcon,
    });
    state.record_relabel(SelinuxRelabelRecord {
        path: PathBuf::from("/var/home/linuxbrew/.linuxbrew/lib/ld.so"),
        previous_context: "unconfined_u:object_r:lib_t:s0".to_string(),
        applied_type: "lib_t".to_string(),
        method: RelabelMethod::Chcon,
    });
    assert_eq!(state.selinux_relabels.len(), 1);
    assert_eq!(
        extract_selinux_type(&state.selinux_relabels[0].previous_context),
        Some("user_home_t")
    );

    state.save(&state_path).unwrap();
    let reloaded = SetupState::load(&state_path).unwrap();
    assert_eq!(reloaded, state);

    let plan = build_uninstall_plan(&reloaded, &state_path, false, false);
    assert!(plan.iter().any(|a| matches!(a, UninstallAction::RestoreSelinuxLabel(_))));
    assert!(plan.iter().any(|a| matches!(a, UninstallAction::RemoveBinary { .. })));
    assert!(plan.iter().any(|a| matches!(a, UninstallAction::RemoveConfig { .. })));

    let plan_keep_cfg = build_uninstall_plan(&reloaded, &state_path, true, false);
    assert!(plan_keep_cfg.iter().any(|a| matches!(a, UninstallAction::KeepConfig { .. })));
}

#[cfg(unix)]
#[test]
fn canonicalize_preserving_leaf_resolves_parent_symlink_only() {
    let tmp = TempDir::new().unwrap();
    let real_lib = tmp.path().join("var/home/linuxbrew/lib");
    let fake_target = tmp.path().join("usr/lib64/ld-linux.so");
    fs::create_dir_all(&real_lib).unwrap();
    fs::create_dir_all(fake_target.parent().unwrap()).unwrap();
    fs::write(&fake_target, b"loader").unwrap();

    // Symlink /home -> /var/home AND leaf symlink ld.so -> fake_target.
    std::os::unix::fs::symlink(tmp.path().join("var/home"), tmp.path().join("home")).unwrap();
    std::os::unix::fs::symlink(&fake_target, real_lib.join("ld.so")).unwrap();

    let via_home = tmp.path().join("home/linuxbrew/lib/ld.so");
    let preserved = canonicalize_preserving_leaf(&via_home);
    assert_eq!(preserved.file_name().and_then(|s| s.to_str()), Some("ld.so"));
    assert_eq!(preserved, fs::canonicalize(&real_lib).unwrap().join("ld.so"));
}

#[test]
fn lofree_flow84_quirk_auto_applied_and_appending_toml_tables_has_no_duplicate_keys() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    populate_dell_inspiron_15_base(root);
    let alpha = all_alpha_keys();

    // Lofree Flow84 over Bluetooth advertises both keyboard + mouse on 05ac:024f.
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input31",
            name: "Flow84-L@Lofree",
            phys: "3c:0a:f3:3e:0d:82",
            bus_raw: bus::BLUETOOTH,
            vendor: 0x05ac,
            product: 0x024f,
            ev_bits: &[codes::EV_KEY, codes::EV_REL],
            key_bits: &[alpha.as_slice(), &[codes::BTN_LEFT, codes::KEY_POWER]].concat(),
            rel_bits: &[codes::REL_X, codes::REL_Y],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event31"),
        },
    );

    let devices = scan_sysfs_input(root).unwrap();
    let quirks = detect_verified_quirks(&devices);
    assert_eq!(quirks.len(), 1);
    assert_eq!(quirks[0].kind, QuirkKind::IgnoreAsMouse);
    assert_eq!(quirks[0].matcher.vid_pid.as_deref(), Some("05ac:024f"));

    let (cfg, notes) = build_initial_config(&devices, false);
    assert_eq!(cfg.external.ignore_as_mouse.len(), 1);
    let eval = evaluate_policy(&devices, &cfg);
    // Lofree Flow84 alone -> keyboard + power button disabled, trackpad stays ENABLED!
    assert!(eval.disable_internal_keyboard);
    assert!(eval.disable_internal_power_button);
    assert!(!eval.disable_internal_touchpad);

    // Serialized TOML omits empty `ignore_as_keyboard = []`, so appending a table works cleanly!
    let rendered = render_config_toml(&cfg, &notes).unwrap();
    assert!(!rendered.contains("ignore_as_keyboard = []"));
    let with_appended_bolt = format!(
        "{rendered}\n[[external.ignore_as_keyboard]]\nvid_pid = \"046d:c548\"\n"
    );
    let reparsed = Config::parse_toml(&with_appended_bolt).unwrap();
    assert_eq!(reparsed.external.ignore_as_keyboard.len(), 1);
    assert_eq!(reparsed.external.ignore_as_mouse.len(), 1);
}

#[test]
fn keyboard_press_event_filter_accepts_keys_and_rejects_mouse_buttons_and_releases() {
    // Real keyboard key-down events (letters, Space, Shift, Esc, extended key).
    assert!(is_keyboard_press_event(codes::EV_KEY, 1, 1)); // KEY_ESC
    assert!(is_keyboard_press_event(codes::EV_KEY, codes::KEY_A, 1));
    assert!(is_keyboard_press_event(codes::EV_KEY, 57, 1)); // KEY_SPACE
    assert!(is_keyboard_press_event(codes::EV_KEY, 42, 1)); // KEY_LEFTSHIFT
    assert!(is_keyboard_press_event(codes::EV_KEY, 0x1d0, 1)); // KEY_FN (extended)

    // Key release (0), key repeat (2), KEY_RESERVED (0), non-EV_KEY events.
    assert!(!is_keyboard_press_event(codes::EV_KEY, codes::KEY_A, 0));
    assert!(!is_keyboard_press_event(codes::EV_KEY, codes::KEY_A, 2));
    assert!(!is_keyboard_press_event(codes::EV_KEY, 0, 1));
    assert!(!is_keyboard_press_event(codes::EV_REL, codes::REL_X, 1));

    // Mouse / touch / gamepad button range 0x100..0x160 must NOT activate keyboard mode.
    assert!(!is_keyboard_press_event(codes::EV_KEY, codes::BTN_MISC, 1));
    assert!(!is_keyboard_press_event(codes::EV_KEY, codes::BTN_LEFT, 1));
    assert!(!is_keyboard_press_event(codes::EV_KEY, codes::BTN_TOUCH, 1));
}

#[test]
fn activity_failsafe_waits_for_keypress_before_disabling_and_resets_on_disconnect() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    populate_dell_inspiron_15_base(root);
    let alpha = all_alpha_keys();

    // Idle 2.4GHz USB dongle + external mouse plugged in at startup (no keypress yet).
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input23",
            name: "CX 2.4G Wireless Receiver",
            phys: "usb-0000:03:00.3-1/input0",
            bus_raw: bus::USB,
            vendor: 0x05ac,
            product: 0x024f,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event23"),
        },
    );
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input26",
            name: "Logitech USB Receiver Mouse",
            phys: "usb-0000:03:00.3-2/input1",
            bus_raw: bus::USB,
            vendor: 0x046d,
            product: 0xc548,
            ev_bits: &[codes::EV_KEY, codes::EV_REL],
            key_bits: &[codes::BTN_LEFT],
            rel_bits: &[codes::REL_X, codes::REL_Y],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event26"),
        },
    );

    // Legacy config without `require_activity_before_disable` defaults to true.
    let cfg = Config::parse_toml("[general]\nbackend = \"inhibited\"\n").unwrap();
    assert!(cfg.general.require_activity_before_disable);

    let mut ctrl = SysfsInhibitedController::new(false);
    let mut active_kbs: BTreeSet<PathBuf> = BTreeSet::new();

    // 1. Before any keypress on the external keyboard: ALL internal devices stay ENABLED!
    let out_wait =
        reconcile_once_with_activity(root, &cfg, &mut ctrl, Some(&mut active_kbs)).unwrap();
    assert!(out_wait.evaluation.awaiting_external_keyboard_activity);
    assert!(!out_wait.evaluation.disable_internal_keyboard);
    assert!(!out_wait.evaluation.disable_internal_power_button);
    assert!(!out_wait.evaluation.disable_internal_touchpad);
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input3"));
    assert!(!read_inhibited_flag(root, "input10"));
    assert!(!read_inhibited_flag(root, "input11"));

    // 2. Keypress arrives on input23 -> internal keyboard, power buttons, and trackpad DISABLE!
    active_kbs.insert(root.join("input23"));
    let out_active =
        reconcile_once_with_activity(root, &cfg, &mut ctrl, Some(&mut active_kbs)).unwrap();
    assert!(!out_active.evaluation.awaiting_external_keyboard_activity);
    assert!(out_active.evaluation.disable_internal_keyboard);
    assert!(out_active.evaluation.disable_internal_power_button);
    assert!(out_active.evaluation.disable_internal_touchpad);
    assert!(read_inhibited_flag(root, "input0"));
    assert!(read_inhibited_flag(root, "input3"));
    assert!(read_inhibited_flag(root, "input10"));
    assert!(read_inhibited_flag(root, "input11"));

    // 3. Unplug external keyboard dongle (mouse remains) -> active set pruned, everything RE-ENABLES!
    fs::remove_dir_all(root.join("input23")).unwrap();
    let out_unplug =
        reconcile_once_with_activity(root, &cfg, &mut ctrl, Some(&mut active_kbs)).unwrap();
    assert!(active_kbs.is_empty());
    assert!(!out_unplug.evaluation.awaiting_external_keyboard_activity);
    assert!(!out_unplug.evaluation.disable_internal_keyboard);
    assert!(!out_unplug.evaluation.disable_internal_power_button);
    assert!(!out_unplug.evaluation.disable_internal_touchpad);
    assert!(!read_inhibited_flag(root, "input0"));
    assert!(!read_inhibited_flag(root, "input3"));
    assert!(!read_inhibited_flag(root, "input10"));
    assert!(!read_inhibited_flag(root, "input11"));

    // 4. Opting out (require_activity_before_disable = false) disables immediately on connect.
    create_fake_device(
        root,
        &FakeInputDeviceSpec {
            sysfs_name: "input24",
            name: "CX 2.4G Wireless Receiver",
            phys: "usb-0000:03:00.3-1/input0",
            bus_raw: bus::USB,
            vendor: 0x05ac,
            product: 0x024f,
            ev_bits: &[codes::EV_KEY],
            key_bits: &alpha,
            rel_bits: &[],
            abs_bits: &[],
            prop_bits: &[],
            inhibited: false,
            event_node: Some("event24"),
        },
    );
    let mut immediate_cfg = cfg;
    immediate_cfg.general.require_activity_before_disable = false;
    let out_imm = reconcile_once_with_activity(
        root,
        &immediate_cfg,
        &mut ctrl,
        Some(&mut active_kbs),
    )
    .unwrap();
    assert!(!out_imm.evaluation.awaiting_external_keyboard_activity);
    assert!(out_imm.evaluation.disable_internal_keyboard);
    assert!(read_inhibited_flag(root, "input3"));
}
