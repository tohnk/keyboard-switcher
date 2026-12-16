use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use crate::backend::{DeviceController, create_controller};
use crate::config::Config;
use crate::input::scan_sysfs_input;
use crate::policy::{PolicyEvaluation, evaluate_policy_with_activity};

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub dry_run: bool,
    pub verbose: bool,
}

#[derive(Debug)]
pub struct ReconcileOutcome {
    pub evaluation: PolicyEvaluation,
    pub changes: Vec<DeviceChange>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceChange {
    pub sysfs_name: String,
    pub device_name: String,
    pub role_label: &'static str,
    pub disabled: bool,
}

/// Returns `true` if a raw Linux `NETLINK_KOBJECT_UEVENT` payload is for the `input` subsystem.
pub fn parse_uevent_is_input(payload: &[u8]) -> bool {
    payload
        .split(|&b| b == 0)
        .any(|field| field == b"SUBSYSTEM=input")
}

/// Perform a single sysfs scan, policy evaluation, and backend reconciliation pass without
/// activity gating (used by `--once` and tests).
pub fn reconcile_once(
    sysfs_input_root: &Path,
    config: &Config,
    controller: &mut dyn DeviceController,
) -> io::Result<ReconcileOutcome> {
    reconcile_once_with_activity(sysfs_input_root, config, controller, None)
}

/// Perform a single sysfs scan, policy evaluation, and backend reconciliation pass,
/// pruning `active_external_keyboards` to currently present devices before evaluating.
pub fn reconcile_once_with_activity(
    sysfs_input_root: &Path,
    config: &Config,
    controller: &mut dyn DeviceController,
    mut active_external_keyboards: Option<&mut BTreeSet<PathBuf>>,
) -> io::Result<ReconcileOutcome> {
    let devices = scan_sysfs_input(sysfs_input_root)?;
    let present_paths: Vec<_> = devices.iter().map(|d| d.sysfs_path.clone()).collect();
    controller.retain_present(&present_paths);

    if let Some(active) = active_external_keyboards.as_deref_mut() {
        let present_set: BTreeSet<&Path> = present_paths.iter().map(PathBuf::as_path).collect();
        active.retain(|p| present_set.contains(p.as_path()));
    }

    let evaluation =
        evaluate_policy_with_activity(&devices, config, active_external_keyboards.as_deref());
    let mut changes = Vec::new();
    let mut errors = Vec::new();

    for dev in &evaluation.internal_keyboards {
        match controller.set_disabled(dev, evaluation.disable_internal_keyboard) {
            Ok(true) => changes.push(DeviceChange {
                sysfs_name: dev.sysfs_name.clone(),
                device_name: dev.name.clone(),
                role_label: "internal-keyboard",
                disabled: evaluation.disable_internal_keyboard,
            }),
            Ok(false) => {}
            Err(err) => errors.push(format!(
                "failed to {} internal-keyboard '{}' ({}): {err}",
                action_verb(evaluation.disable_internal_keyboard),
                dev.name,
                dev.sysfs_name
            )),
        }
    }

    for dev in &evaluation.internal_touchpads {
        match controller.set_disabled(dev, evaluation.disable_internal_touchpad) {
            Ok(true) => changes.push(DeviceChange {
                sysfs_name: dev.sysfs_name.clone(),
                device_name: dev.name.clone(),
                role_label: "internal-touchpad",
                disabled: evaluation.disable_internal_touchpad,
            }),
            Ok(false) => {}
            Err(err) => errors.push(format!(
                "failed to {} internal-touchpad '{}' ({}): {err}",
                action_verb(evaluation.disable_internal_touchpad),
                dev.name,
                dev.sysfs_name
            )),
        }
    }

    for dev in &evaluation.internal_power_buttons {
        match controller.set_disabled(dev, evaluation.disable_internal_power_button) {
            Ok(true) => changes.push(DeviceChange {
                sysfs_name: dev.sysfs_name.clone(),
                device_name: dev.name.clone(),
                role_label: "internal-power-button",
                disabled: evaluation.disable_internal_power_button,
            }),
            Ok(false) => {}
            Err(err) => errors.push(format!(
                "failed to {} internal-power-button '{}' ({}): {err}",
                action_verb(evaluation.disable_internal_power_button),
                dev.name,
                dev.sysfs_name
            )),
        }
    }

    Ok(ReconcileOutcome {
        evaluation,
        changes,
        errors,
    })
}

fn action_verb(disable: bool) -> &'static str {
    if disable { "disable" } else { "enable" }
}

fn log_reconcile(
    outcome: &ReconcileOutcome,
    last_mode: &mut Option<&'static str>,
    opts: &DaemonOptions,
) {
    let prefix = if opts.dry_run { "[dry-run] " } else { "" };
    let mode = outcome.evaluation.mode_summary();
    let mode_changed = *last_mode != Some(mode);
    *last_mode = Some(mode);

    if mode_changed || !outcome.changes.is_empty() || opts.verbose {
        println!(
            "{prefix}{mode} (ext_kb={}, ext_mouse={})",
            outcome.evaluation.external_keyboards.len(),
            outcome.evaluation.external_mice.len()
        );
    }

    for change in &outcome.changes {
        let verb = if change.disabled {
            "disabled"
        } else {
            "enabled"
        };
        println!(
            "{prefix}  {verb} {} '{}' ({})",
            change.role_label, change.device_name, change.sysfs_name
        );
    }

    for err in &outcome.errors {
        eprintln!("{prefix}error: {err}");
    }
}

pub fn run_once(
    sysfs_input_root: &Path,
    config: &Config,
    opts: &DaemonOptions,
) -> Result<ReconcileOutcome, String> {
    // For `--once`, never undo the applied state on drop.
    let mut controller = create_controller(config.general.backend, opts.dry_run, false);
    let outcome = reconcile_once(sysfs_input_root, config, controller.as_mut())
        .map_err(|e| format!("failed to scan '{}': {e}", sysfs_input_root.display()))?;
    let mut last_mode = None;
    log_reconcile(&outcome, &mut last_mode, opts);
    Ok(outcome)
}

#[cfg(target_os = "linux")]
pub fn run_daemon(
    sysfs_input_root: &Path,
    config: &Config,
    opts: &DaemonOptions,
) -> Result<(), String> {
    linux_daemon::run(sysfs_input_root, config, opts)
}

#[cfg(not(target_os = "linux"))]
pub fn run_daemon(
    _sysfs_input_root: &Path,
    _config: &Config,
    _opts: &DaemonOptions,
) -> Result<(), String> {
    Err("live uevent daemon mode requires Linux (use `--once --sysfs-root <dir>` for offline testing)".to_string())
}

#[cfg(target_os = "linux")]
mod linux_daemon {
    use std::collections::BTreeSet;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use crate::backend::create_controller;
    use crate::config::Config;
    use crate::input::is_keyboard_press_event;
    use crate::policy::PolicyEvaluation;

    use super::{
        DaemonOptions, log_reconcile, parse_uevent_is_input, reconcile_once_with_activity,
    };

    struct WatchedKeyboardFd {
        sysfs_path: PathBuf,
        device_name: String,
        event_path: PathBuf,
        file: File,
    }

    pub fn run(sysfs_input_root: &Path, config: &Config, opts: &DaemonOptions) -> Result<(), String> {
        let netlink_fd = open_uevent_socket()
            .map_err(|e| format!("failed to open Linux netlink uevent socket: {e}"))?;
        let signal_fd = open_signal_fd()
            .map_err(|e| format!("failed to initialize signalfd for SIGINT/SIGTERM: {e}"))?;

        let mut controller = create_controller(
            config.general.backend,
            opts.dry_run,
            config.general.restore_on_exit,
        );

        let debounce = Duration::from_millis(config.general.debounce_ms);
        let max_debounce_window = debounce.saturating_mul(4);
        let rescan_interval = if config.general.rescan_interval_secs > 0 {
            Some(Duration::from_secs(config.general.rescan_interval_secs))
        } else {
            None
        };

        let mut last_mode: Option<&'static str> = None;
        let mut activated_keyboards: BTreeSet<PathBuf> = BTreeSet::new();
        let mut watched_fds: Vec<WatchedKeyboardFd> = Vec::new();
        let mut logged_open_errors: BTreeSet<PathBuf> = BTreeSet::new();

        println!(
            "keyboard-switcher daemon started (backend={}, debounce={}ms, rescan={}s, require_activity={}, dry_run={})",
            config.general.backend,
            config.general.debounce_ms,
            config.general.rescan_interval_secs,
            config.general.require_activity_before_disable,
            opts.dry_run
        );

        // Reconcile immediately on startup so current hardware state is enforced.
        match reconcile_once_with_activity(
            sysfs_input_root,
            config,
            controller.as_mut(),
            Some(&mut activated_keyboards),
        ) {
            Ok(outcome) => {
                for comp in &outcome.evaluation.composite_warnings {
                    eprintln!(
                        "warning: composite USB device {} ({}) exposes both keyboard {:?} and mouse {:?}",
                        comp.vid_pid, comp.parent_phys, comp.keyboard_names, comp.mouse_names
                    );
                }
                log_reconcile(&outcome, &mut last_mode, opts);
                sync_activity_watchers(
                    &mut watched_fds,
                    &outcome.evaluation,
                    config.general.require_activity_before_disable,
                    &mut logged_open_errors,
                );
            }
            Err(err) => {
                eprintln!(
                    "error during initial scan of '{}': {err}",
                    sysfs_input_root.display()
                );
            }
        }

        let mut pending_rescan_at: Option<Instant> = None;
        let mut first_pending_event_at: Option<Instant> = None;
        let mut next_periodic = rescan_interval.map(|d| Instant::now() + d);

        let mut buf = [0u8; 8192];

        loop {
            let now = Instant::now();
            let timeout_ms = compute_poll_timeout_ms(now, pending_rescan_at, next_periodic);

            let mut fds = Vec::with_capacity(2 + watched_fds.len());
            fds.push(libc::pollfd {
                fd: netlink_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            fds.push(libc::pollfd {
                fd: signal_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for w in &watched_fds {
                fds.push(libc::pollfd {
                    fd: w.file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }

            // SAFETY: `fds` is a valid contiguous `pollfd` buffer for the duration of the syscall.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("poll() failed: {err}"));
            }

            if (fds[1].revents & libc::POLLIN) != 0 {
                drain_signal_fd(&signal_fd);
                println!("received shutdown signal; exiting");
                break;
            }

            let mut schedule_rescan = false;

            if (fds[0].revents & (libc::POLLIN | libc::POLLERR)) != 0 {
                loop {
                    // SAFETY: `buf` is a valid writable byte slice of length `buf.len()`.
                    let n = unsafe {
                        libc::recv(
                            netlink_fd.as_raw_fd(),
                            buf.as_mut_ptr().cast::<libc::c_void>(),
                            buf.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        match err.raw_os_error() {
                            Some(libc::EAGAIN) => break,
                            Some(libc::EINTR) => continue,
                            Some(libc::ENOBUFS) => {
                                eprintln!(
                                    "warning: netlink uevent buffer overflow; scheduling rescan"
                                );
                                schedule_rescan = true;
                                break;
                            }
                            _ => {
                                eprintln!(
                                    "warning: netlink recv error: {err}; scheduling rescan"
                                );
                                schedule_rescan = true;
                                break;
                            }
                        }
                    }
                    let len = n as usize;
                    if len == 0 {
                        break;
                    }
                    if parse_uevent_is_input(&buf[..len]) {
                        schedule_rescan = true;
                    }
                }
            }

            // Check passive evdev watchers for a real keypress on any external keyboard.
            let mut activated_device: Option<(PathBuf, String)> = None;
            let mut stale_indices: Vec<usize> = Vec::new();
            for (idx, pfd) in fds[2..].iter().enumerate() {
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    stale_indices.push(idx);
                    schedule_rescan = true;
                    continue;
                }
                if (pfd.revents & libc::POLLIN) != 0 {
                    match read_evdev_for_keypress(&watched_fds[idx].file) {
                        EvdevReadResult::KeyPressed => {
                            if activated_device.is_none() {
                                activated_device = Some((
                                    watched_fds[idx].sysfs_path.clone(),
                                    watched_fds[idx].device_name.clone(),
                                ));
                            }
                        }
                        EvdevReadResult::NoKeyPress => {}
                        EvdevReadResult::DeviceGone => {
                            stale_indices.push(idx);
                            schedule_rescan = true;
                        }
                    }
                }
            }

            for idx in stale_indices.into_iter().rev() {
                watched_fds.swap_remove(idx);
            }

            let mut immediate_reconcile = false;
            if let Some((sysfs_path, device_name)) = activated_device {
                println!(
                    "detected keypress on '{}'; activating external keyboard mode",
                    device_name
                );
                activated_keyboards.insert(sysfs_path);
                // Close all passive watchers immediately so normal typing incurs zero wakeups.
                watched_fds.clear();
                immediate_reconcile = true;
            }

            if schedule_rescan && !immediate_reconcile {
                let event_time = Instant::now();
                let first = *first_pending_event_at.get_or_insert(event_time);
                let max_deadline = first + max_debounce_window;
                let target = (event_time + debounce).min(max_deadline);
                pending_rescan_at = Some(target);
            }

            let now = Instant::now();
            let debounce_due = pending_rescan_at.is_some_and(|t| now >= t);
            let periodic_due = next_periodic.is_some_and(|t| now >= t);

            if immediate_reconcile || debounce_due || periodic_due {
                pending_rescan_at = None;
                first_pending_event_at = None;
                if let Some(interval) = rescan_interval {
                    next_periodic = Some(now + interval);
                }
                match reconcile_once_with_activity(
                    sysfs_input_root,
                    config,
                    controller.as_mut(),
                    Some(&mut activated_keyboards),
                ) {
                    Ok(outcome) => {
                        log_reconcile(&outcome, &mut last_mode, opts);
                        sync_activity_watchers(
                            &mut watched_fds,
                            &outcome.evaluation,
                            config.general.require_activity_before_disable,
                            &mut logged_open_errors,
                        );
                    }
                    Err(err) => eprintln!("error during rescan: {err}"),
                }
            }
        }

        watched_fds.clear();

        if config.general.restore_on_exit && !opts.dry_run {
            let errs = controller.restore_all();
            if errs.is_empty() {
                println!("restored all managed internal input devices");
            } else {
                for (path, err) in errs {
                    eprintln!("failed to restore '{}': {err}", path.display());
                }
            }
        }

        Ok(())
    }

    enum EvdevReadResult {
        KeyPressed,
        NoKeyPress,
        DeviceGone,
    }

    fn read_evdev_for_keypress(file: &File) -> EvdevReadResult {
        // SAFETY: `libc::input_event` is a C POD struct safe to zero-initialize.
        let mut events: [libc::input_event; 16] = unsafe { zeroed() };
        let event_size = size_of::<libc::input_event>();
        let mut saw_keypress = false;

        loop {
            // SAFETY: `events` is a valid, properly aligned writable buffer.
            let n = unsafe {
                libc::read(
                    file.as_raw_fd(),
                    events.as_mut_ptr().cast::<libc::c_void>(),
                    events.len() * event_size,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EAGAIN) => break,
                    Some(libc::EINTR) => continue,
                    Some(libc::ENODEV) => return EvdevReadResult::DeviceGone,
                    _ => return EvdevReadResult::DeviceGone,
                }
            }
            if n == 0 {
                return EvdevReadResult::DeviceGone;
            }
            let count = (n as usize) / event_size;
            for ev in &events[..count] {
                if is_keyboard_press_event(ev.type_, ev.code, ev.value) {
                    saw_keypress = true;
                }
            }
        }

        if saw_keypress {
            EvdevReadResult::KeyPressed
        } else {
            EvdevReadResult::NoKeyPress
        }
    }

    fn sync_activity_watchers(
        watched: &mut Vec<WatchedKeyboardFd>,
        eval: &PolicyEvaluation,
        require_activity: bool,
        logged_open_errors: &mut BTreeSet<PathBuf>,
    ) {
        if !require_activity || !eval.awaiting_external_keyboard_activity {
            watched.clear();
            return;
        }

        let mut desired: Vec<(PathBuf, String, PathBuf)> = Vec::new();
        for dev in &eval.external_keyboards {
            for event_path in &dev.event_nodes {
                desired.push((dev.sysfs_path.clone(), dev.name.clone(), event_path.clone()));
            }
        }

        watched.retain(|w| {
            desired
                .iter()
                .any(|(sp, _, ep)| *sp == w.sysfs_path && *ep == w.event_path)
        });

        let desired_event_paths: BTreeSet<&Path> =
            desired.iter().map(|(_, _, ep)| ep.as_path()).collect();
        logged_open_errors.retain(|p| desired_event_paths.contains(p.as_path()));

        for (sysfs_path, device_name, event_path) in desired {
            let already_open = watched
                .iter()
                .any(|w| w.sysfs_path == sysfs_path && w.event_path == event_path);
            if already_open {
                continue;
            }

            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&event_path)
            {
                Ok(file) => {
                    logged_open_errors.remove(&event_path);
                    watched.push(WatchedKeyboardFd {
                        sysfs_path,
                        device_name,
                        event_path,
                        file,
                    });
                }
                Err(err) => {
                    if err.kind() != io::ErrorKind::NotFound
                        && logged_open_errors.insert(event_path.clone())
                    {
                        eprintln!(
                            "warning: unable to watch '{}' for keypresses: {err}",
                            event_path.display()
                        );
                    }
                }
            }
        }
    }

    fn compute_poll_timeout_ms(
        now: Instant,
        pending_rescan_at: Option<Instant>,
        next_periodic: Option<Instant>,
    ) -> libc::c_int {
        let next_deadline = match (pending_rescan_at, next_periodic) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        match next_deadline {
            None => -1,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(now);
                let ms = remaining.as_millis();
                if ms == 0 && deadline > now {
                    1
                } else {
                    ms.min(i32::MAX as u128) as libc::c_int
                }
            }
        }
    }

    fn open_uevent_socket() -> io::Result<OwnedFd> {
        // SAFETY: Standard Linux netlink socket creation syscall.
        let raw_fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a newly created valid fd owned exclusively by this function.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // Best-effort larger receive buffer to absorb USB hub attach bursts.
        let rcvbuf: libc::c_int = 256 * 1024;
        // SAFETY: `rcvbuf` is a valid `c_int` pointer with matching length.
        let _ = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&rcvbuf as *const libc::c_int).cast::<libc::c_void>(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };

        // SAFETY: `sockaddr_nl` is a POD C struct safe to zero-initialize.
        let mut addr: libc::sockaddr_nl = unsafe { zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = 0; // Kernel assigns unique port ID.
        addr.nl_groups = 1; // Kernel kobject uevent multicast group.

        // SAFETY: `addr` points to a valid `sockaddr_nl` matching `size_of::<sockaddr_nl>()`.
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(fd)
    }

    fn open_signal_fd() -> io::Result<OwnedFd> {
        // SAFETY: `sigset_t` initialized via `sigemptyset`/`sigaddset` before use.
        let mut mask: libc::sigset_t = unsafe { zeroed() };
        unsafe {
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGTERM);
        }

        // SAFETY: Blocking SIGINT/SIGTERM in the main thread so `signalfd` receives them.
        let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }

        // SAFETY: `mask` is a valid initialized signal set.
        let raw_fd = unsafe { libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a newly created valid fd owned exclusively by this function.
        Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
    }

    fn drain_signal_fd(signal_fd: &OwnedFd) {
        // SAFETY: `signalfd_siginfo` is a POD C struct safe to zero-initialize.
        let mut info: libc::signalfd_siginfo = unsafe { zeroed() };
        loop {
            // SAFETY: `info` is a valid writable struct of matching size.
            let n = unsafe {
                libc::read(
                    signal_fd.as_raw_fd(),
                    (&mut info as *mut libc::signalfd_siginfo).cast::<libc::c_void>(),
                    size_of::<libc::signalfd_siginfo>(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}
