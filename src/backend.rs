use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::BackendMode;
use crate::input::InputDevice;

/// Controls enabling/disabling of internal input devices.
pub trait DeviceController {
    /// Set `dev` to disabled (`true`) or enabled (`false`).
    ///
    /// Returns `Ok(true)` if the state changed, `Ok(false)` if already in the desired state.
    fn set_disabled(&mut self, dev: &InputDevice, disabled: bool) -> io::Result<bool>;

    /// Re-enable every device currently disabled by this controller.
    fn restore_all(&mut self) -> Vec<(PathBuf, io::Error)>;

    /// Drop tracking state for devices no longer present in `/sys/class/input`.
    fn retain_present(&mut self, present_sysfs_paths: &[PathBuf]);
}

pub fn create_controller(
    mode: BackendMode,
    dry_run: bool,
    restore_on_drop: bool,
) -> Box<dyn DeviceController> {
    if dry_run {
        return Box::new(DryRunController::default());
    }
    match mode {
        BackendMode::Inhibited => Box::new(SysfsInhibitedController::new(restore_on_drop)),
        BackendMode::Grab => Box::new(EvdevGrabController::new()),
    }
}

/// Simulates enable/disable transitions without touching sysfs or `/dev/input`.
#[derive(Debug, Default)]
pub struct DryRunController {
    simulated_disabled: BTreeMap<PathBuf, bool>,
}

impl DeviceController for DryRunController {
    fn set_disabled(&mut self, dev: &InputDevice, disabled: bool) -> io::Result<bool> {
        let current = self
            .simulated_disabled
            .get(&dev.sysfs_path)
            .copied()
            .unwrap_or_else(|| dev.inhibited.unwrap_or(false));
        self.simulated_disabled
            .insert(dev.sysfs_path.clone(), disabled);
        Ok(current != disabled)
    }

    fn restore_all(&mut self) -> Vec<(PathBuf, io::Error)> {
        self.simulated_disabled.clear();
        Vec::new()
    }

    fn retain_present(&mut self, present_sysfs_paths: &[PathBuf]) {
        let present: BTreeSet<&Path> = present_sysfs_paths.iter().map(PathBuf::as_path).collect();
        self.simulated_disabled
            .retain(|p, _| present.contains(p.as_path()));
    }
}

/// Controls devices via Linux kernel `/sys/class/input/inputN/inhibited`.
#[derive(Debug)]
pub struct SysfsInhibitedController {
    /// Maps device `sysfs_path` -> `inhibited` file path for devices disabled/adopted.
    managed_inhibited: BTreeMap<PathBuf, PathBuf>,
    restore_on_drop: bool,
}

impl SysfsInhibitedController {
    pub fn new(restore_on_drop: bool) -> Self {
        Self {
            managed_inhibited: BTreeMap::new(),
            restore_on_drop,
        }
    }

    pub fn write_inhibited(path: &Path, inhibited: bool) -> io::Result<()> {
        let payload = if inhibited { b"1\n" } else { b"0\n" };
        fs::write(path, payload)
    }

    pub fn read_inhibited(path: &Path) -> io::Result<bool> {
        let raw = fs::read_to_string(path)?;
        match raw.trim() {
            "0" => Ok(false),
            "1" => Ok(true),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected value '{other}' in {}", path.display()),
            )),
        }
    }
}

impl DeviceController for SysfsInhibitedController {
    fn set_disabled(&mut self, dev: &InputDevice, disabled: bool) -> io::Result<bool> {
        let path = dev.inhibited_path();
        let current = Self::read_inhibited(&path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "{} not found (requires Linux kernel with input inhibited sysfs support, or use backend = \"grab\")",
                        path.display()
                    ),
                )
            } else {
                err
            }
        })?;

        if current == disabled {
            if disabled {
                self.managed_inhibited.insert(dev.sysfs_path.clone(), path);
            } else {
                self.managed_inhibited.remove(&dev.sysfs_path);
            }
            return Ok(false);
        }

        Self::write_inhibited(&path, disabled)?;
        if disabled {
            self.managed_inhibited.insert(dev.sysfs_path.clone(), path);
        } else {
            self.managed_inhibited.remove(&dev.sysfs_path);
        }
        Ok(true)
    }

    fn restore_all(&mut self) -> Vec<(PathBuf, io::Error)> {
        let entries = std::mem::take(&mut self.managed_inhibited);
        let mut errors = Vec::new();
        for (_sysfs_path, inhibited_path) in entries {
            if let Err(err) = Self::write_inhibited(&inhibited_path, false) {
                if err.kind() != io::ErrorKind::NotFound {
                    errors.push((inhibited_path, err));
                }
            }
        }
        errors
    }

    fn retain_present(&mut self, present_sysfs_paths: &[PathBuf]) {
        let present: BTreeSet<&Path> = present_sysfs_paths.iter().map(PathBuf::as_path).collect();
        self.managed_inhibited
            .retain(|sysfs_path, _| present.contains(sysfs_path.as_path()));
    }
}

impl Drop for SysfsInhibitedController {
    fn drop(&mut self) {
        if self.restore_on_drop && !self.managed_inhibited.is_empty() {
            let _ = self.restore_all();
        }
    }
}

/// Controls devices via Linux `evdev` `EVIOCGRAB` exclusive grab on `/dev/input/eventN`.
#[derive(Debug, Default)]
pub struct EvdevGrabController {
    #[cfg(target_os = "linux")]
    grabbed: BTreeMap<PathBuf, Vec<linux_evdev::GrabbedEventNode>>,
}

impl EvdevGrabController {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(target_os = "linux")]
mod linux_evdev {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    // Linux `_IOW('E', 0x90, int)` on x86/x86_64/arm/aarch64/riscv64.
    // On Linux drivers/input/evdev.c, `case EVIOCGRAB:` checks `if (p)` directly
    // on the integer/pointer argument value (1 = grab, 0 = ungrab).
    #[cfg(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "loongarch64"
    ))]
    const EVIOCGRAB: libc::Ioctl = ((1u32 << 30)
        | ((std::mem::size_of::<libc::c_int>() as u32) << 16)
        | ((b'E' as u32) << 8)
        | 0x90) as libc::Ioctl;

    #[cfg(not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "riscv32",
        target_arch = "loongarch64"
    )))]
    compile_error!("EVIOCGRAB ioctl encoding is not defined for this target architecture");

    #[derive(Debug)]
    pub struct GrabbedEventNode {
        pub path: PathBuf,
        file: File,
    }

    impl GrabbedEventNode {
        pub fn grab(path: &Path) -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(path)?;

            // SAFETY: `file` is a valid open evdev file descriptor and `EVIOCGRAB`
            // accepts a pointer-sized non-zero value (`1`) to grab.
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB, 1 as libc::c_ulong) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }

            Ok(Self {
                path: path.to_path_buf(),
                file,
            })
        }

        pub fn release(self) -> io::Result<()> {
            // SAFETY: `self.file` is a valid open evdev file descriptor and `0` releases the grab.
            let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), EVIOCGRAB, 0 as libc::c_ulong) };
            let res = if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            };
            drop(self.file);
            res
        }
    }
}

#[cfg(target_os = "linux")]
impl DeviceController for EvdevGrabController {
    fn set_disabled(&mut self, dev: &InputDevice, disabled: bool) -> io::Result<bool> {
        if disabled {
            if let Some(existing) = self.grabbed.get(&dev.sysfs_path) {
                let existing_paths: Vec<&Path> =
                    existing.iter().map(|n| n.path.as_path()).collect();
                let desired_paths: Vec<&Path> =
                    dev.event_nodes.iter().map(PathBuf::as_path).collect();
                if existing_paths == desired_paths {
                    return Ok(false);
                }
            }
            // Release any stale grab before re-grabbing updated event nodes to avoid EBUSY.
            if let Some(old_nodes) = self.grabbed.remove(&dev.sysfs_path) {
                for node in old_nodes {
                    let _ = node.release();
                }
            }

            if dev.event_nodes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "no /dev/input/eventN node discovered for '{}' ({})",
                        dev.name, dev.sysfs_name
                    ),
                ));
            }

            let mut new_nodes = Vec::with_capacity(dev.event_nodes.len());
            for node in &dev.event_nodes {
                new_nodes.push(linux_evdev::GrabbedEventNode::grab(node)?);
            }
            self.grabbed.insert(dev.sysfs_path.clone(), new_nodes);
            Ok(true)
        } else if let Some(nodes) = self.grabbed.remove(&dev.sysfs_path) {
            let mut first_err: Option<io::Error> = None;
            for node in nodes {
                if let Err(err) = node.release() {
                    if err.kind() != io::ErrorKind::NotFound
                        && err.raw_os_error() != Some(libc::ENODEV)
                        && first_err.is_none()
                    {
                        first_err = Some(err);
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn restore_all(&mut self) -> Vec<(PathBuf, io::Error)> {
        let entries = std::mem::take(&mut self.grabbed);
        let mut errors = Vec::new();
        for (_sysfs_path, nodes) in entries {
            for node in nodes {
                let path = node.path.clone();
                if let Err(err) = node.release() {
                    if err.kind() != io::ErrorKind::NotFound
                        && err.raw_os_error() != Some(libc::ENODEV)
                    {
                        errors.push((path, err));
                    }
                }
            }
        }
        errors
    }

    fn retain_present(&mut self, present_sysfs_paths: &[PathBuf]) {
        let present: BTreeSet<&Path> = present_sysfs_paths.iter().map(PathBuf::as_path).collect();
        self.grabbed
            .retain(|sysfs_path, _| present.contains(sysfs_path.as_path()));
    }
}

#[cfg(not(target_os = "linux"))]
impl DeviceController for EvdevGrabController {
    fn set_disabled(&mut self, _dev: &InputDevice, _disabled: bool) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "EVIOCGRAB backend is only supported on Linux",
        ))
    }

    fn restore_all(&mut self) -> Vec<(PathBuf, io::Error)> {
        Vec::new()
    }

    fn retain_present(&mut self, _present_sysfs_paths: &[PathBuf]) {}
}

/// Immediately write `0` to `inhibited` for every specified device.
pub fn reset_inhibited_devices(devices: &[InputDevice]) -> Vec<(PathBuf, io::Result<bool>)> {
    let mut results = Vec::new();
    for dev in devices {
        let path = dev.inhibited_path();
        if !path.exists() {
            continue;
        }
        let res = match SysfsInhibitedController::read_inhibited(&path) {
            Ok(true) => SysfsInhibitedController::write_inhibited(&path, false).map(|()| true),
            Ok(false) => Ok(false),
            Err(err) => Err(err),
        };
        results.push((path, res));
    }
    results
}
