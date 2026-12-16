use std::io;
use std::path::Path;

use crate::backend::{DeviceController, create_controller};
use crate::config::Config;
use crate::input::scan_sysfs_input;
use crate::policy::{PolicyEvaluation, evaluate_policy};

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

/// Perform a single sysfs scan, policy evaluation, and backend reconciliation pass.
pub fn reconcile_once(
    sysfs_input_root: &Path,
    config: &Config,
    controller: &mut dyn DeviceController,
) -> io::Result<ReconcileOutcome> {
    let devices = scan_sysfs_input(sysfs_input_root)?;
    let present_paths: Vec<_> = devices.iter().map(|d| d.sysfs_path.clone()).collect();
    controller.retain_present(&present_paths);

    let evaluation = evaluate_policy(&devices, config);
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
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;
    use std::time::{Duration, Instant};

    use crate::backend::create_controller;
    use crate::config::Config;

    use super::{DaemonOptions, log_reconcile, parse_uevent_is_input, reconcile_once};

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

        println!(
            "keyboard-switcher daemon started (backend={}, debounce={}ms, rescan={}s, dry_run={})",
            config.general.backend,
            config.general.debounce_ms,
            config.general.rescan_interval_secs,
            opts.dry_run
        );

        // Reconcile immediately on startup so current hardware state is enforced.
        match reconcile_once(sysfs_input_root, config, controller.as_mut()) {
            Ok(outcome) => {
                for comp in &outcome.evaluation.composite_warnings {
                    eprintln!(
                        "warning: composite USB device {} ({}) exposes both keyboard {:?} and mouse {:?}",
                        comp.vid_pid, comp.parent_phys, comp.keyboard_names, comp.mouse_names
                    );
                }
                log_reconcile(&outcome, &mut last_mode, opts);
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

            let mut fds = [
                libc::pollfd {
                    fd: netlink_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: signal_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // SAFETY: `fds` is a valid 2-element `pollfd` array for the duration of the syscall.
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

            if (fds[0].revents & (libc::POLLIN | libc::POLLERR)) != 0 {
                let mut saw_input_event = false;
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
                                eprintln!("warning: netlink uevent buffer overflow; scheduling rescan");
                                saw_input_event = true;
                                break;
                            }
                            _ => {
                                eprintln!("warning: netlink recv error: {err}; scheduling rescan");
                                saw_input_event = true;
                                break;
                            }
                        }
                    }
                    let len = n as usize;
                    if len == 0 {
                        break;
                    }
                    if parse_uevent_is_input(&buf[..len]) {
                        saw_input_event = true;
                    }
                }

                if saw_input_event {
                    let event_time = Instant::now();
                    let first = *first_pending_event_at.get_or_insert(event_time);
                    let max_deadline = first + max_debounce_window;
                    let target = (event_time + debounce).min(max_deadline);
                    pending_rescan_at = Some(target);
                }
            }

            let now = Instant::now();
            let debounce_due = pending_rescan_at.is_some_and(|t| now >= t);
            let periodic_due = next_periodic.is_some_and(|t| now >= t);

            if debounce_due || periodic_due {
                pending_rescan_at = None;
                first_pending_event_at = None;
                if let Some(interval) = rescan_interval {
                    next_periodic = Some(now + interval);
                }
                match reconcile_once(sysfs_input_root, config, controller.as_mut()) {
                    Ok(outcome) => log_reconcile(&outcome, &mut last_mode, opts),
                    Err(err) => eprintln!("error during rescan: {err}"),
                }
            }
        }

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
        let raw_fd = unsafe {
            libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)
        };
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
