use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::config::{Config, DEFAULT_CONFIG_PATH, DeviceMatcher};
use crate::input::DEFAULT_SYSFS_INPUT_ROOT;
use crate::policy::evaluate_policy;

#[cfg(target_os = "linux")]
use std::io::IsTerminal;
#[cfg(target_os = "linux")]
use crate::backend::reset_inhibited_devices;
#[cfg(target_os = "linux")]
use crate::input::scan_sysfs_input;
#[cfg(target_os = "linux")]
use crate::policy::{build_initial_config, render_config_toml};

pub const DEFAULT_INSTALL_BIN_PATH: &str = "/usr/local/bin/keyboard-switcher";
pub const DEFAULT_SERVICE_PATH: &str = "/etc/systemd/system/keyboard-switcher.service";
pub const DEFAULT_SERVICE_NAME: &str = "keyboard-switcher.service";
pub const DEFAULT_STATE_PATH: &str = "/etc/keyboard-switcher/setup-state.toml";
pub const SYSTEMD_UNIT_TEMPLATE: &str = include_str!("../systemd/keyboard-switcher.service");

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OsReleaseInfo {
    pub id: String,
    pub id_like: Vec<String>,
    pub variant_id: Option<String>,
    pub pretty_name: Option<String>,
}

impl OsReleaseInfo {
    pub fn parse(raw: &str) -> Self {
        let mut info = Self::default();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, val_raw)) = trimmed.split_once('=') else {
                continue;
            };
            let val = unquote_os_release_value(val_raw.trim());
            match key.trim() {
                "ID" => info.id = val,
                "ID_LIKE" => {
                    info.id_like = val.split_whitespace().map(str::to_string).collect();
                }
                "VARIANT_ID" if !val.is_empty() => info.variant_id = Some(val),
                "PRETTY_NAME" if !val.is_empty() => info.pretty_name = Some(val),
                _ => {}
            }
        }
        info
    }

    pub fn display_label(&self) -> String {
        if let Some(pretty) = &self.pretty_name {
            return pretty.clone();
        }
        match (&self.id.is_empty(), &self.variant_id) {
            (false, Some(variant)) => format!("{} ({variant})", self.id),
            (false, None) => self.id.clone(),
            (true, _) => "unknown Linux".to_string(),
        }
    }
}

fn unquote_os_release_value(val: &str) -> String {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        val[1..val.len() - 1].to_string()
    } else {
        val.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelinuxMode {
    Enforcing,
    Permissive,
    Disabled,
}

impl fmt::Display for SelinuxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Enforcing => f.write_str("enforcing"),
            Self::Permissive => f.write_str("permissive"),
            Self::Disabled => f.write_str("disabled"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerifiedProfile {
    /// Fedora Atomic / ostree desktops with systemd (e.g. Kinoite, Silverblue).
    FedoraAtomicSystemd,
}

impl VerifiedProfile {
    pub fn id(self) -> &'static str {
        match self {
            Self::FedoraAtomicSystemd => "fedora-atomic-systemd",
        }
    }
}

impl fmt::Display for VerifiedProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemProbe {
    pub os_release: OsReleaseInfo,
    pub is_ostree: bool,
    pub has_systemd: bool,
    pub selinux: SelinuxMode,
    pub current_exe: PathBuf,
    pub elf_interp: Option<String>,
    /// Canonical path of `elf_interp` with parent symlinks resolved but the leaf symlink preserved.
    pub interp_canonical_leaf: Option<PathBuf>,
    pub interp_selinux_context: Option<String>,
    pub has_restorecon: bool,
    pub has_chcon: bool,
    pub has_semanage: bool,
    pub config_exists: bool,
    pub install_bin_exists: bool,
    pub service_exists: bool,
}

impl SystemProbe {
    pub fn collect(config_path: &Path) -> io::Result<Self> {
        let os_release = fs::read_to_string("/etc/os-release")
            .map(|s| OsReleaseInfo::parse(&s))
            .unwrap_or_default();
        let is_ostree = Path::new("/run/ostree-booted").exists();
        let has_systemd = Path::new("/run/systemd/system").exists();
        let selinux = detect_selinux_mode();

        let current_exe = std::env::current_exe()?;
        let elf_interp = fs::read(&current_exe)
            .ok()
            .and_then(|bytes| parse_elf64_interp(&bytes));
        let interp_canonical_leaf = elf_interp
            .as_deref()
            .map(|p| canonicalize_preserving_leaf(Path::new(p)));
        let interp_selinux_context = interp_canonical_leaf
            .as_deref()
            .and_then(read_selinux_context);

        Ok(Self {
            os_release,
            is_ostree,
            has_systemd,
            selinux,
            current_exe,
            elf_interp,
            interp_canonical_leaf,
            interp_selinux_context,
            has_restorecon: find_system_tool("restorecon").is_some(),
            has_chcon: find_system_tool("chcon").is_some(),
            has_semanage: find_system_tool("semanage").is_some(),
            config_exists: config_path.exists(),
            install_bin_exists: Path::new(DEFAULT_INSTALL_BIN_PATH).exists(),
            service_exists: Path::new(DEFAULT_SERVICE_PATH).exists(),
        })
    }
}

/// Match a host [`SystemProbe`] against explicitly verified automatic setup profiles.
///
/// Unknown or unverified systems intentionally return `None` so `setup` never mutates
/// system files using unverified assumptions.
pub fn match_verified_profile(probe: &SystemProbe) -> Option<VerifiedProfile> {
    if probe.is_ostree && probe.has_systemd && probe.os_release.id.eq_ignore_ascii_case("fedora") {
        return Some(VerifiedProfile::FedoraAtomicSystemd);
    }
    None
}

/// Parse the ELF64 `PT_INTERP` dynamic linker path directly from binary bytes (no subprocesses).
pub fn parse_elf64_interp(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 64 || &bytes[0..4] != b"\x7fELF" {
        return None;
    }
    // EI_CLASS = 2 (ELFCLASS64)
    if bytes[4] != 2 {
        return None;
    }
    let little_endian = match bytes[5] {
        1 => true,
        2 => false,
        _ => return None,
    };

    let read_u16 = |off: usize| -> Option<u16> {
        let slice: [u8; 2] = bytes.get(off..off + 2)?.try_into().ok()?;
        Some(if little_endian {
            u16::from_le_bytes(slice)
        } else {
            u16::from_be_bytes(slice)
        })
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let slice: [u8; 4] = bytes.get(off..off + 4)?.try_into().ok()?;
        Some(if little_endian {
            u32::from_le_bytes(slice)
        } else {
            u32::from_be_bytes(slice)
        })
    };
    let read_u64 = |off: usize| -> Option<u64> {
        let slice: [u8; 8] = bytes.get(off..off + 8)?.try_into().ok()?;
        Some(if little_endian {
            u64::from_le_bytes(slice)
        } else {
            u64::from_be_bytes(slice)
        })
    };

    let e_phoff = usize::try_from(read_u64(32)?).ok()?;
    let e_phentsize = usize::from(read_u16(54)?);
    let e_phnum = usize::from(read_u16(56)?);
    if e_phentsize < 56 {
        return None;
    }

    const PT_INTERP: u32 = 3;
    for idx in 0..e_phnum {
        let ph_off = e_phoff.checked_add(idx.checked_mul(e_phentsize)?)?;
        let p_type = read_u32(ph_off)?;
        if p_type == PT_INTERP {
            let p_offset = usize::try_from(read_u64(ph_off.checked_add(8)?)?).ok()?;
            let p_filesz = usize::try_from(read_u64(ph_off.checked_add(32)?)?).ok()?;
            let end = p_offset.checked_add(p_filesz)?;
            let raw = bytes.get(p_offset..end)?;
            let nul_pos = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let interp = std::str::from_utf8(&raw[..nul_pos]).ok()?;
            return (!interp.is_empty()).then(|| interp.to_string());
        }
    }
    None
}

/// Canonicalize all parent directories of `path` while preserving the final path component
/// (critical for symlinks such as `/home/linuxbrew/.linuxbrew/lib/ld.so`, where `/home` ->
/// `/var/home` should be resolved without dereferencing `ld.so` itself).
pub fn canonicalize_preserving_leaf(path: &Path) -> PathBuf {
    let Some(file_name) = path.file_name() else {
        return path.to_path_buf();
    };
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    match fs::canonicalize(parent) {
        Ok(canon_parent) => canon_parent.join(file_name),
        Err(_) => path.to_path_buf(),
    }
}

/// Extract the SELinux type (3rd colon-delimited field) from `user:role:type:level`.
pub fn extract_selinux_type(context: &str) -> Option<&str> {
    let mut parts = context.trim().split(':');
    let _user = parts.next()?;
    let _role = parts.next()?;
    let ty = parts.next()?;
    (!ty.is_empty()).then_some(ty)
}

pub fn path_is_under_home(path: &Path) -> bool {
    path.starts_with("/home") || path.starts_with("/var/home")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelabelMethod {
    Chcon,
    Semanage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelinuxRelabelRecord {
    pub path: PathBuf,
    pub previous_context: String,
    pub applied_type: String,
    pub method: RelabelMethod,
}

/// Persistent ledger of exact host mutations performed by `keyboard-switcher setup`,
/// enabling `keyboard-switcher uninstall` to revert only what `setup` changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupState {
    pub schema_version: u32,
    pub profile: VerifiedProfile,
    pub installed_binary: PathBuf,
    pub binary_installed_by_setup: bool,
    pub service_path: PathBuf,
    pub service_installed_by_setup: bool,
    pub config_path: PathBuf,
    pub config_created_by_setup: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selinux_relabels: Vec<SelinuxRelabelRecord>,
}

impl SetupState {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read setup state '{}': {e}", path.display()))?;
        toml::from_str(&raw)
            .map_err(|e| format!("failed to parse setup state '{}': {e}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create directory '{}': {e}",
                    parent.display()
                )
            })?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize setup state: {e}"))?;
        let header = "# Managed by `keyboard-switcher setup`. Used by `keyboard-switcher uninstall` to cleanly revert changes.\n\n";
        fs::write(path, format!("{header}{body}"))
            .map_err(|e| format!("failed to write setup state '{}': {e}", path.display()))
    }

    pub fn record_relabel(&mut self, record: SelinuxRelabelRecord) {
        if self.selinux_relabels.iter().any(|r| r.path == record.path) {
            return;
        }
        self.selinux_relabels.push(record);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupAction {
    InstallBinary {
        source: PathBuf,
        destination: PathBuf,
    },
    RestoreconBinary {
        path: PathBuf,
    },
    RelabelInterpreter {
        path: PathBuf,
        previous_context: String,
        target_type: String,
        method: RelabelMethod,
    },
    WriteConfig {
        path: PathBuf,
        overwrite: bool,
    },
    KeepExistingConfig {
        path: PathBuf,
    },
    WriteSystemdUnit {
        path: PathBuf,
    },
    EnableAndStartService {
        unit_name: String,
    },
}

impl fmt::Display for SetupAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InstallBinary {
                source,
                destination,
            } => write!(
                f,
                "Install binary {} -> {}",
                source.display(),
                destination.display()
            ),
            Self::RestoreconBinary { path } => {
                write!(f, "Apply SELinux default context via restorecon on {}", path.display())
            }
            Self::RelabelInterpreter {
                path,
                previous_context,
                target_type,
                method,
            } => write!(
                f,
                "Relabel dynamic loader symlink {} ({previous_context} -> type {target_type}, method={method:?})",
                path.display()
            ),
            Self::WriteConfig { path, overwrite } => {
                let verb = if *overwrite { "Overwrite" } else { "Create" };
                write!(f, "{verb} hardware-pinned config at {}", path.display())
            }
            Self::KeepExistingConfig { path } => {
                write!(
                    f,
                    "Keep existing config at {} (pass --force to regenerate)",
                    path.display()
                )
            }
            Self::WriteSystemdUnit { path } => {
                write!(f, "Write systemd service unit to {}", path.display())
            }
            Self::EnableAndStartService { unit_name } => {
                write!(f, "Reload systemd and enable/restart {unit_name}")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub config_path: PathBuf,
    pub state_path: PathBuf,
    pub sysfs_root: PathBuf,
    pub dry_run: bool,
    pub force_config: bool,
    pub pin_external: bool,
    pub non_interactive: bool,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self {
            config_path: PathBuf::from(DEFAULT_CONFIG_PATH),
            state_path: PathBuf::from(DEFAULT_STATE_PATH),
            sysfs_root: PathBuf::from(DEFAULT_SYSFS_INPUT_ROOT),
            dry_run: false,
            force_config: false,
            pin_external: false,
            non_interactive: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupPlan {
    pub profile: VerifiedProfile,
    pub actions: Vec<SetupAction>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedSystemReport {
    pub os_label: String,
    pub is_ostree: bool,
    pub has_systemd: bool,
    pub selinux: SelinuxMode,
    pub elf_interp: Option<String>,
    pub reason: String,
}

/// Build a concrete, verified [`SetupPlan`] from a [`SystemProbe`].
///
/// Returns `Err(UnsupportedSystemReport)` when no verified setup profile matches the host,
/// ensuring unknown systems are never mutated automatically.
pub fn build_setup_plan(
    probe: &SystemProbe,
    opts: &SetupOptions,
) -> Result<SetupPlan, UnsupportedSystemReport> {
    let Some(profile) = match_verified_profile(probe) else {
        return Err(UnsupportedSystemReport {
            os_label: probe.os_release.display_label(),
            is_ostree: probe.is_ostree,
            has_systemd: probe.has_systemd,
            selinux: probe.selinux,
            elf_interp: probe.elf_interp.clone(),
            reason: format!(
                "No pre-verified automatic setup profile matches this system (os='{}', ostree={}, systemd={}). \
                 Refusing to modify system files automatically.",
                probe.os_release.display_label(),
                probe.is_ostree,
                probe.has_systemd
            ),
        });
    };

    let mut actions = Vec::new();
    let mut warnings = Vec::new();

    match profile {
        VerifiedProfile::FedoraAtomicSystemd => {
            let dest_bin = PathBuf::from(DEFAULT_INSTALL_BIN_PATH);
            let same_binary = fs::canonicalize(&probe.current_exe)
                .ok()
                .zip(fs::canonicalize(&dest_bin).ok())
                .is_some_and(|(a, b)| a == b);
            if !same_binary {
                actions.push(SetupAction::InstallBinary {
                    source: probe.current_exe.clone(),
                    destination: dest_bin.clone(),
                });
            }

            if probe.selinux != SelinuxMode::Disabled && probe.has_restorecon {
                actions.push(SetupAction::RestoreconBinary { path: dest_bin });
            }

            // If a Linuxbrew-built binary embeds a PT_INTERP symlink under /home or /var/home
            // (e.g. /home/linuxbrew/.linuxbrew/lib/ld.so) labeled user_home_t while SELinux is
            // enforcing, systemd (init_t) gets 203/EXEC until the symlink itself is labeled lib_t.
            if probe.selinux == SelinuxMode::Enforcing {
                if let Some(interp_leaf) = &probe.interp_canonical_leaf {
                    if path_is_under_home(interp_leaf) {
                        if let Some(ctx) = &probe.interp_selinux_context {
                            let se_type = extract_selinux_type(ctx);
                            if matches!(se_type, Some("user_home_t" | "home_root_t")) {
                                if probe.has_semanage && probe.has_restorecon {
                                    actions.push(SetupAction::RelabelInterpreter {
                                        path: interp_leaf.clone(),
                                        previous_context: ctx.clone(),
                                        target_type: "lib_t".to_string(),
                                        method: RelabelMethod::Semanage,
                                    });
                                } else if probe.has_chcon {
                                    actions.push(SetupAction::RelabelInterpreter {
                                        path: interp_leaf.clone(),
                                        previous_context: ctx.clone(),
                                        target_type: "lib_t".to_string(),
                                        method: RelabelMethod::Chcon,
                                    });
                                } else {
                                    warnings.push(format!(
                                        "Binary ELF interpreter '{}' has SELinux context '{}' under /home, \
                                         but neither `semanage` nor `chcon` was found; systemd may fail with 203/EXEC.",
                                        interp_leaf.display(),
                                        ctx
                                    ));
                                }
                            }
                        } else {
                            warnings.push(format!(
                                "Binary ELF interpreter '{}' is under /home, but its SELinux context could not be read.",
                                interp_leaf.display()
                            ));
                        }
                    }
                }
            }

            if !probe.config_exists || opts.force_config {
                actions.push(SetupAction::WriteConfig {
                    path: opts.config_path.clone(),
                    overwrite: probe.config_exists,
                });
            } else {
                actions.push(SetupAction::KeepExistingConfig {
                    path: opts.config_path.clone(),
                });
            }

            actions.push(SetupAction::WriteSystemdUnit {
                path: PathBuf::from(DEFAULT_SERVICE_PATH),
            });
            actions.push(SetupAction::EnableAndStartService {
                unit_name: DEFAULT_SERVICE_NAME.to_string(),
            });
        }
    }

    Ok(SetupPlan {
        profile,
        actions,
        warnings,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UninstallAction {
    DisableAndStopService { unit_name: String },
    ResetInhibitedDevices,
    RemoveSystemdUnit { path: PathBuf },
    ReloadSystemd,
    RestoreSelinuxLabel(SelinuxRelabelRecord),
    RemoveBinary { path: PathBuf },
    RemoveConfig { path: PathBuf },
    KeepConfig { path: PathBuf },
    RemoveStateFile { path: PathBuf },
}

impl fmt::Display for UninstallAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DisableAndStopService { unit_name } => {
                write!(f, "Stop and disable {unit_name}")
            }
            Self::ResetInhibitedDevices => {
                write!(f, "Re-enable any inhibited internal input devices")
            }
            Self::RemoveSystemdUnit { path } => {
                write!(f, "Remove systemd unit {}", path.display())
            }
            Self::ReloadSystemd => f.write_str("Run systemctl daemon-reload"),
            Self::RestoreSelinuxLabel(rec) => write!(
                f,
                "Restore SELinux context on {} back to '{}' (method={:?})",
                rec.path.display(),
                rec.previous_context,
                rec.method
            ),
            Self::RemoveBinary { path } => {
                write!(f, "Remove installed binary {}", path.display())
            }
            Self::RemoveConfig { path } => write!(f, "Remove config {}", path.display()),
            Self::KeepConfig { path } => write!(f, "Keep config {}", path.display()),
            Self::RemoveStateFile { path } => {
                write!(f, "Remove setup ledger {}", path.display())
            }
        }
    }
}

pub fn build_uninstall_plan(
    state: &SetupState,
    state_path: &Path,
    keep_config: bool,
    purge_config: bool,
) -> Vec<UninstallAction> {
    let mut actions = vec![
        UninstallAction::DisableAndStopService {
            unit_name: DEFAULT_SERVICE_NAME.to_string(),
        },
        UninstallAction::ResetInhibitedDevices,
    ];

    if state.service_installed_by_setup {
        actions.push(UninstallAction::RemoveSystemdUnit {
            path: state.service_path.clone(),
        });
        actions.push(UninstallAction::ReloadSystemd);
    }

    for rec in state.selinux_relabels.iter().rev() {
        actions.push(UninstallAction::RestoreSelinuxLabel(rec.clone()));
    }

    if state.binary_installed_by_setup {
        actions.push(UninstallAction::RemoveBinary {
            path: state.installed_binary.clone(),
        });
    }

    let remove_config = purge_config || (state.config_created_by_setup && !keep_config);
    if remove_config {
        actions.push(UninstallAction::RemoveConfig {
            path: state.config_path.clone(),
        });
    } else {
        actions.push(UninstallAction::KeepConfig {
            path: state.config_path.clone(),
        });
    }

    actions.push(UninstallAction::RemoveStateFile {
        path: state_path.to_path_buf(),
    });
    actions
}

/// Execute guided, verified automatic setup on Linux.
pub fn run_setup(opts: &SetupOptions) -> Result<(), String> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = opts;
        Err("`keyboard-switcher setup` is only supported on Linux".to_string())
    }

    #[cfg(target_os = "linux")]
    {
        let probe = SystemProbe::collect(&opts.config_path)
            .map_err(|e| format!("failed to probe host system: {e}"))?;

        let plan = match build_setup_plan(&probe, opts) {
            Ok(plan) => plan,
            Err(report) => {
                eprintln!("System probe:");
                eprintln!("  OS:       {}", report.os_label);
                eprintln!("  OSTree:   {}", report.is_ostree);
                eprintln!("  Systemd:  {}", report.has_systemd);
                eprintln!("  SELinux:  {}", report.selinux);
                if let Some(interp) = &report.elf_interp {
                    eprintln!("  ELF ld:   {interp}");
                }
                eprintln!("\n{}", report.reason);
                eprintln!(
                    "Currently verified profiles: {}.",
                    VerifiedProfile::FedoraAtomicSystemd
                );
                eprintln!("You can still generate a config safely with:");
                eprintln!(
                    "  sudo {} init --output {}",
                    probe.current_exe.display(),
                    opts.config_path.display()
                );
                return Err("unverified system profile; no changes were made".to_string());
            }
        };

        println!(
            "Matched verified profile: {} ({}, SELinux={})",
            plan.profile,
            probe.os_release.display_label(),
            probe.selinux
        );
        if let Some(interp) = &probe.elf_interp {
            println!("Detected binary ELF interpreter: {interp}");
        }
        println!("\nPlanned actions:");
        for (idx, action) in plan.actions.iter().enumerate() {
            println!("  {}. {action}", idx + 1);
        }
        for warn in &plan.warnings {
            eprintln!("warning: {warn}");
        }

        if opts.dry_run {
            println!("\nDry run complete; no changes were made.");
            return Ok(());
        }

        if !is_root() {
            return Err(format!(
                "setup requires root privileges. Re-run with:\n  sudo {} setup",
                probe.current_exe.display()
            ));
        }

        // Preserve original records across re-runs (e.g. upgrades) so `uninstall` can still
        // restore the true pre-setup state.
        let mut state = SetupState::load(&opts.state_path).unwrap_or_else(|_| SetupState {
            schema_version: 1,
            profile: plan.profile,
            installed_binary: PathBuf::from(DEFAULT_INSTALL_BIN_PATH),
            binary_installed_by_setup: false,
            service_path: PathBuf::from(DEFAULT_SERVICE_PATH),
            service_installed_by_setup: false,
            config_path: opts.config_path.clone(),
            config_created_by_setup: false,
            selinux_relabels: Vec::new(),
        });
        state.profile = plan.profile;
        state.config_path = opts.config_path.clone();

        for action in &plan.actions {
            match action {
                SetupAction::InstallBinary {
                    source,
                    destination,
                } => {
                    install_executable(source, destination)?;
                    if !probe.install_bin_exists {
                        state.binary_installed_by_setup = true;
                    } else if state.installed_binary == *destination
                        && state.binary_installed_by_setup
                    {
                        // Keep existing ownership flag.
                    } else if !opts.state_path.exists() {
                        // Adopting an unmanaged binary path; mark managed if it didn't exist earlier.
                        state.binary_installed_by_setup = true;
                    }
                    state.installed_binary = destination.clone();
                    state.save(&opts.state_path)?;
                    println!("Installed binary to {}", destination.display());
                }
                SetupAction::RestoreconBinary { path } => {
                    run_tool("restorecon", &["-v", &path.display().to_string()])?;
                }
                SetupAction::RelabelInterpreter {
                    path,
                    previous_context,
                    target_type,
                    method,
                } => {
                    apply_selinux_relabel(path, target_type, *method)?;
                    state.record_relabel(SelinuxRelabelRecord {
                        path: path.clone(),
                        previous_context: previous_context.clone(),
                        applied_type: target_type.clone(),
                        method: *method,
                    });
                    state.save(&opts.state_path)?;
                    println!(
                        "Relabeled {} -> {} (original '{}' recorded for uninstall)",
                        path.display(),
                        target_type,
                        previous_context
                    );
                }
                SetupAction::WriteConfig { path, .. } => {
                    let devices = scan_sysfs_input(&opts.sysfs_root).map_err(|e| {
                        format!("failed to scan '{}': {e}", opts.sysfs_root.display())
                    })?;
                    let (mut cfg, mut notes) = build_initial_config(&devices, opts.pin_external);
                    if !opts.non_interactive && io::stdin().is_terminal() {
                        resolve_ambiguous_composites_interactively(&devices, &mut cfg, &mut notes);
                    }
                    let rendered = render_config_toml(&cfg, &notes)?;
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).map_err(|e| {
                            format!("failed to create '{}': {e}", parent.display())
                        })?;
                    }
                    fs::write(path, rendered)
                        .map_err(|e| format!("failed to write '{}': {e}", path.display()))?;
                    if !probe.config_exists {
                        state.config_created_by_setup = true;
                    }
                    state.save(&opts.state_path)?;
                    println!("Wrote config to {}", path.display());
                    for note in &notes {
                        println!("  note: {note}");
                    }
                }
                SetupAction::KeepExistingConfig { path } => {
                    // Validate the existing config before starting the service so syntax errors
                    // are caught immediately instead of crash-looping systemd.
                    Config::load(path)?;
                    println!("Validated existing config at {}", path.display());
                }
                SetupAction::WriteSystemdUnit { path } => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).map_err(|e| {
                            format!("failed to create '{}': {e}", parent.display())
                        })?;
                    }
                    let unit_body = render_systemd_unit(&opts.config_path);
                    fs::write(path, unit_body)
                        .map_err(|e| format!("failed to write '{}': {e}", path.display()))?;
                    state.service_installed_by_setup = true;
                    state.service_path = path.clone();
                    state.save(&opts.state_path)?;
                    println!("Wrote systemd unit to {}", path.display());
                }
                SetupAction::EnableAndStartService { unit_name } => {
                    run_tool("systemctl", &["daemon-reload"])?;
                    let _ = run_tool("systemctl", &["reset-failed", unit_name]);
                    run_tool("systemctl", &["enable", unit_name])?;
                    run_tool("systemctl", &["restart", unit_name])?;

                    std::thread::sleep(std::time::Duration::from_millis(500));
                    let active = run_tool("systemctl", &["is-active", unit_name]);
                    if active.is_err() {
                        return Err(format!(
                            "{unit_name} failed to stay active after starting. Inspect logs with:\n  \
                             sudo systemctl status {unit_name} --no-pager\n  \
                             sudo journalctl -u {unit_name} -n 30 --no-pager"
                        ));
                    }
                    println!("Service {unit_name} is active and enabled on boot.");
                }
            }
        }

        state.save(&opts.state_path)?;
        println!(
            "\nSetup complete. Recorded reversible state at {}.",
            opts.state_path.display()
        );
        println!("To undo everything cleanly later, run:\n  sudo keyboard-switcher uninstall");
        Ok(())
    }
}

/// Cleanly revert every host modification recorded by `keyboard-switcher setup`.
pub fn run_uninstall(
    state_path: &Path,
    sysfs_root: &Path,
    dry_run: bool,
    keep_config: bool,
    purge_config: bool,
) -> Result<(), String> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state_path, sysfs_root, dry_run, keep_config, purge_config);
        Err("`keyboard-switcher uninstall` is only supported on Linux".to_string())
    }

    #[cfg(target_os = "linux")]
    {
        if !state_path.exists() {
            return Err(format!(
                "no setup ledger found at '{}'; refusing to remove files not created by `keyboard-switcher setup`",
                state_path.display()
            ));
        }

        let state = SetupState::load(state_path)?;
        let actions = build_uninstall_plan(&state, state_path, keep_config, purge_config);

        println!(
            "Uninstall plan for profile {} (ledger {}):",
            state.profile,
            state_path.display()
        );
        for (idx, action) in actions.iter().enumerate() {
            println!("  {}. {action}", idx + 1);
        }

        if dry_run {
            println!("\nDry run complete; no changes were made.");
            return Ok(());
        }

        if !is_root() {
            return Err("uninstall requires root privileges. Re-run with `sudo keyboard-switcher uninstall`.".to_string());
        }

        let mut errors = Vec::new();
        for action in &actions {
            match action {
                UninstallAction::DisableAndStopService { unit_name } => {
                    let _ = run_tool("systemctl", &["disable", "--now", unit_name]);
                }
                UninstallAction::ResetInhibitedDevices => {
                    if let Ok(devices) = scan_sysfs_input(sysfs_root) {
                        for (path, res) in reset_inhibited_devices(&devices) {
                            if let Err(err) = res {
                                errors.push(format!(
                                    "failed to re-enable '{}': {err}",
                                    path.display()
                                ));
                            }
                        }
                    }
                }
                UninstallAction::RemoveSystemdUnit { path } => {
                    if let Err(err) = remove_if_exists(path) {
                        errors.push(err);
                    }
                }
                UninstallAction::ReloadSystemd => {
                    if let Err(err) = run_tool("systemctl", &["daemon-reload"]) {
                        errors.push(err);
                    }
                }
                UninstallAction::RestoreSelinuxLabel(rec) => {
                    if let Err(err) = revert_selinux_relabel(rec) {
                        errors.push(err);
                    } else {
                        println!(
                            "Restored SELinux context on {} -> {}",
                            rec.path.display(),
                            rec.previous_context
                        );
                    }
                }
                UninstallAction::RemoveBinary { path } => {
                    if let Err(err) = remove_if_exists(path) {
                        errors.push(err);
                    } else {
                        println!("Removed {}", path.display());
                    }
                }
                UninstallAction::RemoveConfig { path } => {
                    if let Err(err) = remove_if_exists(path) {
                        errors.push(err);
                    } else {
                        println!("Removed {}", path.display());
                    }
                }
                UninstallAction::KeepConfig { path } => {
                    println!("Kept config at {}", path.display());
                }
                UninstallAction::RemoveStateFile { path } => {
                    if errors.is_empty() {
                        if let Err(err) = remove_if_exists(path) {
                            errors.push(err);
                        }
                        if let Some(dir) = path.parent() {
                            let _ = fs::remove_dir(dir); // succeeds only if empty
                        }
                    } else {
                        eprintln!(
                            "keeping setup ledger '{}' because earlier revert steps reported errors",
                            path.display()
                        );
                    }
                }
            }
        }

        if !errors.is_empty() {
            return Err(format!(
                "uninstall finished with {} error(s):\n  - {}",
                errors.len(),
                errors.join("\n  - ")
            ));
        }

        println!("\nUninstall complete. All setup changes have been reverted.");
        Ok(())
    }
}

#[allow(dead_code)]
fn resolve_ambiguous_composites_interactively(
    devices: &[crate::input::InputDevice],
    cfg: &mut Config,
    notes: &mut Vec<String>,
) {
    let eval = evaluate_policy(devices, cfg);
    for comp in &eval.composite_warnings {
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

        println!(
            "\nComposite USB device {} ({}) exposes both keyboard {:?} and mouse {:?}.",
            comp.vid_pid, comp.parent_phys, comp.keyboard_names, comp.mouse_names
        );
        println!("How do you use this device?");
        println!("  [1] Mouse only (ignore as keyboard — e.g. Logitech Bolt mouse or gaming mouse)");
        println!("  [2] Keyboard only (ignore as mouse — e.g. QMK/VIA keyboard with Mouse Keys)");
        println!("  [3] Both keyboard and mouse (keep both active) [default]");
        print!("Choice [1/2/3]: ");
        let _ = io::stdout().flush();

        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            continue;
        }
        match answer.trim() {
            "1" => {
                cfg.external.ignore_as_keyboard.push(DeviceMatcher {
                    vid_pid: Some(comp.vid_pid.clone()),
                    ..Default::default()
                });
                notes.retain(|n| !n.contains(&comp.vid_pid));
                notes.push(format!(
                    "Configured composite device {} as mouse-only (added to external.ignore_as_keyboard).",
                    comp.vid_pid
                ));
            }
            "2" => {
                cfg.external.ignore_as_mouse.push(DeviceMatcher {
                    vid_pid: Some(comp.vid_pid.clone()),
                    ..Default::default()
                });
                notes.retain(|n| !n.contains(&comp.vid_pid));
                notes.push(format!(
                    "Configured composite device {} as keyboard-only (added to external.ignore_as_mouse).",
                    comp.vid_pid
                ));
            }
            _ => {}
        }
    }
}

fn detect_selinux_mode() -> SelinuxMode {
    match fs::read_to_string("/sys/fs/selinux/enforce") {
        Ok(val) => match val.trim() {
            "1" => SelinuxMode::Enforcing,
            "0" => SelinuxMode::Permissive,
            _ => SelinuxMode::Disabled,
        },
        Err(_) => SelinuxMode::Disabled,
    }
}

fn find_system_tool(name: &str) -> Option<PathBuf> {
    for dir in ["/usr/sbin", "/usr/bin", "/sbin", "/bin"] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_selinux_context(path: &Path) -> Option<String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let attr = b"security.selinux\0";
    let mut buf = [0u8; 256];
    // SAFETY: `c_path` and `attr` are NUL-terminated C strings; `buf` is valid writable memory.
    let len = unsafe {
        libc::lgetxattr(
            c_path.as_ptr(),
            attr.as_ptr().cast::<libc::c_char>(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
        )
    };
    if len <= 0 {
        return None;
    }
    let slice = &buf[..len as usize];
    let nul_pos = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    std::str::from_utf8(&slice[..nul_pos])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(not(target_os = "linux"))]
fn read_selinux_context(_path: &Path) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn is_root() -> bool {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(target_os = "linux")]
fn install_executable(source: &Path, destination: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
    }
    // Atomic install via sibling temp file so replacing a running binary never hits ETXTBSY.
    let tmp_path = destination.with_extension("tmp");
    fs::copy(source, &tmp_path).map_err(|e| {
        format!(
            "failed to copy '{}' to '{}': {e}",
            source.display(),
            tmp_path.display()
        )
    })?;
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("failed to chmod '{}': {e}", tmp_path.display()))?;
    fs::rename(&tmp_path, destination).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "failed to move '{}' to '{}': {e}",
            tmp_path.display(),
            destination.display()
        )
    })?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_selinux_relabel(path: &Path, target_type: &str, method: RelabelMethod) -> Result<(), String> {
    let path_str = path.display().to_string();
    match method {
        RelabelMethod::Chcon => run_tool("chcon", &["-h", "-t", target_type, &path_str]),
        RelabelMethod::Semanage => {
            let escaped = escape_regex_literal(&path_str);
            if run_tool("semanage", &["fcontext", "-a", "-t", target_type, &escaped]).is_err() {
                run_tool("semanage", &["fcontext", "-m", "-t", target_type, &escaped])?;
            }
            run_tool("restorecon", &["-v", &path_str])
        }
    }
}

pub fn render_systemd_unit(config_path: &Path) -> String {
    let cfg_str = config_path.display().to_string();
    if cfg_str == DEFAULT_CONFIG_PATH {
        SYSTEMD_UNIT_TEMPLATE.to_string()
    } else {
        SYSTEMD_UNIT_TEMPLATE.replace(DEFAULT_CONFIG_PATH, &cfg_str)
    }
}

#[cfg(target_os = "linux")]
fn revert_selinux_relabel(rec: &SelinuxRelabelRecord) -> Result<(), String> {
    if !rec.path.exists() && rec.path.symlink_metadata().is_err() {
        return Ok(());
    }
    let path_str = rec.path.display().to_string();
    match rec.method {
        RelabelMethod::Chcon => run_tool("chcon", &["-h", &rec.previous_context, &path_str]),
        RelabelMethod::Semanage => {
            let escaped = escape_regex_literal(&path_str);
            let _ = run_tool("semanage", &["fcontext", "-d", &escaped]);
            run_tool("restorecon", &["-v", &path_str])
        }
    }
}

pub fn escape_regex_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        if matches!(
            ch,
            '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[allow(dead_code)]
fn run_tool(name: &str, args: &[&str]) -> Result<(), String> {
    let exe = find_system_tool(name)
        .ok_or_else(|| format!("required system tool '{name}' not found"))?;
    let output = Command::new(&exe)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run '{}': {e}", exe.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "'{} {}' exited with {}: {detail}",
            exe.display(),
            args.join(" "),
            output.status
        ));
    }
    Ok(())
}

#[allow(dead_code)]
fn remove_if_exists(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to remove '{}': {err}", path.display())),
    }
}
