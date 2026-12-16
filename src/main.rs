use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use keyboard_switcher::backend::reset_inhibited_devices;
use keyboard_switcher::config::{Config, DEFAULT_CONFIG_PATH};
use keyboard_switcher::daemon::{DaemonOptions, run_daemon, run_once};
use keyboard_switcher::input::{DEFAULT_SYSFS_INPUT_ROOT, scan_sysfs_input};
use keyboard_switcher::policy::{build_initial_config, evaluate_policy, render_config_toml};
use keyboard_switcher::setup::{
    DEFAULT_STATE_PATH, SetupOptions, run_setup, run_uninstall,
};

#[derive(Debug, Parser)]
#[command(
    name = "keyboard-switcher",
    version,
    about = "Automatically disable built-in laptop keyboard and trackpad when external peripherals are connected"
)]
struct Cli {
    /// Path to TOML configuration file (defaults to /etc/keyboard-switcher/config.toml if present)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Path to Linux sysfs input directory (override for offline testing)
    #[arg(long, global = true, default_value = DEFAULT_SYSFS_INPUT_ROOT)]
    sysfs_root: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List all detected input devices, capabilities, and policy classifications
    Devices,

    /// Show current external peripherals, policy decision, and internal device states
    Status,

    /// Detect this laptop's built-in devices and generate a tailored config.toml
    Init {
        /// Output config path (use '-' to print to stdout)
        #[arg(short, long, default_value = DEFAULT_CONFIG_PATH)]
        output: PathBuf,

        /// Pin currently connected external keyboard/mouse into external allowlists
        #[arg(long)]
        pin_external: bool,

        /// Overwrite an existing output file
        #[arg(long)]
        force: bool,
    },

    /// Run the hotplug daemon (or perform a single pass with --once)
    Run {
        /// Log planned enable/disable actions without modifying sysfs or grabbing devices
        #[arg(long)]
        dry_run: bool,

        /// Reconcile once and exit instead of watching uevents
        #[arg(long)]
        once: bool,

        /// Log every reconciliation scan, even when nothing changes
        #[arg(short, long)]
        verbose: bool,
    },

    /// Emergency recovery: immediately re-enable inhibited internal devices
    Reset {
        /// Un-inhibit every inhibited input device under sysfs, not just matched internal devices
        #[arg(long)]
        all: bool,
    },

    /// One-command system setup on verified OS profiles (refuses to mutate unverified systems)
    Setup {
        /// Preview the detected profile and planned actions without modifying the system
        #[arg(long)]
        dry_run: bool,

        /// Overwrite an existing /etc/keyboard-switcher/config.toml instead of keeping it
        #[arg(long)]
        force: bool,

        /// Pin currently connected external keyboard/mouse into external allowlists
        #[arg(long)]
        pin_external: bool,

        /// Do not prompt interactively for ambiguous composite USB devices
        #[arg(long)]
        non_interactive: bool,

        /// Path to the reversible setup ledger file
        #[arg(long, default_value = DEFAULT_STATE_PATH)]
        state_file: PathBuf,
    },

    /// Cleanly revert every system change recorded by `keyboard-switcher setup`
    Uninstall {
        /// Preview the revert plan without modifying the system
        #[arg(long)]
        dry_run: bool,

        /// Keep /etc/keyboard-switcher/config.toml even if setup created it
        #[arg(long)]
        keep_config: bool,

        /// Remove /etc/keyboard-switcher/config.toml even if it existed before setup
        #[arg(long)]
        purge_config: bool,

        /// Path to the reversible setup ledger file
        #[arg(long, default_value = DEFAULT_STATE_PATH)]
        state_file: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Devices => cmd_devices(cli.config.as_deref(), &cli.sysfs_root),
        Command::Status => cmd_status(cli.config.as_deref(), &cli.sysfs_root),
        Command::Init {
            output,
            pin_external,
            force,
        } => cmd_init(&cli.sysfs_root, &output, pin_external, force),
        Command::Run {
            dry_run,
            once,
            verbose,
        } => cmd_run(
            cli.config.as_deref(),
            &cli.sysfs_root,
            dry_run,
            once,
            verbose,
        ),
        Command::Reset { all } => cmd_reset(cli.config.as_deref(), &cli.sysfs_root, all),
        Command::Setup {
            dry_run,
            force,
            pin_external,
            non_interactive,
            state_file,
        } => {
            let config_path = cli
                .config
                .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH));
            let opts = SetupOptions {
                config_path,
                state_path: state_file,
                sysfs_root: cli.sysfs_root,
                dry_run,
                force_config: force,
                pin_external,
                non_interactive,
            };
            run_setup(&opts)
        }
        Command::Uninstall {
            dry_run,
            keep_config,
            purge_config,
            state_file,
        } => run_uninstall(
            &state_file,
            &cli.sysfs_root,
            dry_run,
            keep_config,
            purge_config,
        ),
    }
}

fn load_config(explicit_path: Option<&Path>) -> Result<(Config, String), String> {
    match explicit_path {
        Some(path) => {
            let cfg = Config::load(path)?;
            Ok((cfg, path.display().to_string()))
        }
        None => {
            let default_path = Path::new(DEFAULT_CONFIG_PATH);
            let (cfg, loaded) = Config::load_or_default(default_path)?;
            let label = if loaded {
                DEFAULT_CONFIG_PATH.to_string()
            } else {
                format!("built-in defaults ({DEFAULT_CONFIG_PATH} not found)")
            };
            Ok((cfg, label))
        }
    }
}

fn cmd_devices(config_path: Option<&Path>, sysfs_root: &Path) -> Result<(), String> {
    let (cfg, source) = load_config(config_path)?;
    let devices = scan_sysfs_input(sysfs_root)
        .map_err(|e| format!("failed to scan '{}': {e}", sysfs_root.display()))?;
    let eval = evaluate_policy(&devices, &cfg);

    println!("Config: {source}");
    println!("Scanned {} input device(s) from {}:\n", eval.classified.len(), sysfs_root.display());

    for item in &eval.classified {
        let dev = &item.device;
        let inhibited_str = match dev.inhibited {
            Some(true) => "inhibited=1",
            Some(false) => "inhibited=0",
            None => "inhibited=n/a",
        };
        let removable_str = dev
            .usb_removable
            .as_deref()
            .map(|r| format!(" removable={r}"))
            .unwrap_or_default();
        println!(
            "{:<8} {:<18} bus={:<9} id={} {} {}",
            dev.sysfs_name,
            item.role.to_string(),
            dev.bus.to_string(),
            dev.vid_pid(),
            inhibited_str,
            dev.name
        );
        println!(
            "         phys='{}'{} | caps=[kb={} tp={} mouse={} ts={} pwr={}] | {}",
            dev.phys,
            removable_str,
            dev.has_full_keyboard_keys(),
            dev.is_touchpad_cap(),
            dev.is_mouse_cap(),
            dev.is_touchscreen_cap(),
            dev.is_power_button_cap(),
            item.reason
        );
    }

    if !eval.composite_warnings.is_empty() {
        println!("\nComposite USB warnings:");
        for comp in &eval.composite_warnings {
            println!(
                "  - {} ({}): keyboard={:?}, mouse={:?}",
                comp.vid_pid, comp.parent_phys, comp.keyboard_names, comp.mouse_names
            );
            println!(
                "    If this is a gaming mouse, add it to external.ignore_as_keyboard."
            );
            println!(
                "    If this is a QMK/VIA keyboard with Mouse Keys, add it to external.ignore_as_mouse."
            );
        }
    }

    Ok(())
}

fn cmd_status(config_path: Option<&Path>, sysfs_root: &Path) -> Result<(), String> {
    let (cfg, source) = load_config(config_path)?;
    let devices = scan_sysfs_input(sysfs_root)
        .map_err(|e| format!("failed to scan '{}': {e}", sysfs_root.display()))?;
    let eval = evaluate_policy(&devices, &cfg);

    println!("Config:   {source}");
    println!("Backend:  {}", cfg.general.backend);
    println!(
        "Failsafe: require keypress on external keyboard = {}",
        cfg.general.require_activity_before_disable
    );
    println!("Decision: {}", eval.mode_summary());

    println!("\nExternal keyboards ({}):", eval.external_keyboards.len());
    if eval.external_keyboards.is_empty() {
        println!("  (none)");
    } else {
        for dev in &eval.external_keyboards {
            println!("  - {} [{} {} {}]", dev.name, dev.sysfs_name, dev.bus, dev.vid_pid());
        }
    }

    println!("\nExternal mice/pointers ({}):", eval.external_mice.len());
    if eval.external_mice.is_empty() {
        println!("  (none)");
    } else {
        for dev in &eval.external_mice {
            println!("  - {} [{} {} {}]", dev.name, dev.sysfs_name, dev.bus, dev.vid_pid());
        }
    }

    println!("\nManaged internal devices:");
    for (dev, should_disable) in eval.desired_internal_states() {
        let desired = if should_disable { "DISABLED" } else { "ENABLED" };
        let actual = match dev.inhibited {
            Some(true) => "inhibited=1",
            Some(false) => "inhibited=0",
            None => "inhibited=n/a",
        };
        println!(
            "  - {} ({}) -> desired={desired}, current={actual}",
            dev.name, dev.sysfs_name
        );
    }

    Ok(())
}

fn cmd_init(
    sysfs_root: &Path,
    output: &Path,
    pin_external: bool,
    force: bool,
) -> Result<(), String> {
    let devices = scan_sysfs_input(sysfs_root)
        .map_err(|e| format!("failed to scan '{}': {e}", sysfs_root.display()))?;
    let (cfg, notes) = build_initial_config(&devices, pin_external);
    let rendered = render_config_toml(&cfg, &notes)?;

    if output == Path::new("-") {
        print!("{rendered}");
        return Ok(());
    }

    if output.exists() && !force {
        return Err(format!(
            "'{}' already exists (pass --force to overwrite, or --output - to preview)",
            output.display()
        ));
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create directory '{}': {e}",
                    parent.display()
                )
            })?;
        }
    }

    fs::write(output, &rendered)
        .map_err(|e| format!("failed to write '{}': {e}", output.display()))?;

    println!("Wrote configuration to {}", output.display());
    println!(
        "Pinned {} internal keyboard(s), {} internal touchpad/pointer node(s), and {} internal power button(s).",
        cfg.internal.keyboards.len(),
        cfg.internal.touchpads.len(),
        cfg.internal.power_buttons.len()
    );
    if pin_external {
        println!(
            "Pinned {} external keyboard(s) and {} external mouse/pointer(s) into allowlists.",
            cfg.external.keyboard_allowlist.len(),
            cfg.external.mouse_allowlist.len()
        );
    }
    if !notes.is_empty() {
        println!("\nNotes:");
        for note in notes {
            println!("  - {note}");
        }
    }

    Ok(())
}

fn cmd_run(
    config_path: Option<&Path>,
    sysfs_root: &Path,
    dry_run: bool,
    once: bool,
    verbose: bool,
) -> Result<(), String> {
    let (cfg, source) = load_config(config_path)?;
    if verbose || dry_run {
        println!("Using config: {source}");
    }
    let opts = DaemonOptions { dry_run, verbose };
    if once {
        let outcome = run_once(sysfs_root, &cfg, &opts)?;
        if !outcome.errors.is_empty() {
            return Err(format!(
                "{} device error(s) occurred during reconciliation",
                outcome.errors.len()
            ));
        }
        Ok(())
    } else {
        run_daemon(sysfs_root, &cfg, &opts)
    }
}

fn cmd_reset(config_path: Option<&Path>, sysfs_root: &Path, all: bool) -> Result<(), String> {
    let devices = scan_sysfs_input(sysfs_root)
        .map_err(|e| format!("failed to scan '{}': {e}", sysfs_root.display()))?;

    let targets = if all {
        devices
    } else {
        let (cfg, _) = load_config(config_path)?;
        let eval = evaluate_policy(&devices, &cfg);
        let mut combined = eval.internal_keyboards;
        combined.extend(eval.internal_touchpads);
        combined.extend(eval.internal_power_buttons);
        combined
    };

    let results = reset_inhibited_devices(&targets);
    let mut restored = 0usize;
    let mut errors = 0usize;

    for (path, outcome) in results {
        match outcome {
            Ok(true) => {
                restored += 1;
                println!("re-enabled {}", path.display());
            }
            Ok(false) => {}
            Err(err) => {
                errors += 1;
                eprintln!("error re-enabling {}: {err}", path.display());
            }
        }
    }

    if errors > 0 {
        return Err(format!(
            "failed to re-enable {errors} device(s) (try running with sudo)"
        ));
    }

    if restored == 0 {
        println!("No inhibited devices needed resetting.");
    } else {
        println!("Re-enabled {restored} device(s).");
    }
    Ok(())
}
