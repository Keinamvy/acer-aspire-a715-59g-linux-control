use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

use acer_core::error::{AcerError, Result};

pub const SUITE_BINARIES: [&str; 4] = ["acerctl", "acer-daemon", "acer-tray", "acer-gui"];

pub const DEST_BIN_DIR: &str = "/usr/local/bin";
pub const DEST_DAEMON_UNIT: &str = "/etc/systemd/system/acer-control-daemon.service";
pub const DEST_TRAY_UNIT: &str = "/etc/systemd/user/acer-control-tray.service";
pub const DEST_DESKTOP_FILE: &str = "/usr/local/share/applications/acer-control.desktop";

pub const DEFAULT_DAEMON_UNIT: &str = r#"[Unit]
Description=Acer Aspire A715-59G EC/ACPI Control Daemon
After=local-fs.target systemd-modules-load.service
Wants=systemd-modules-load.service

[Service]
Type=simple
ExecStart=/usr/local/bin/acer-daemon --boot-init
Restart=on-failure
RestartSec=3
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
"#;

pub const DEFAULT_TRAY_UNIT: &str = r#"[Unit]
Description=Acer Aspire A715-59G System Tray Indicator
After=graphical-session.target
PartOf=graphical-session.target

[Service]
Type=simple
PassEnvironment=DISPLAY WAYLAND_DISPLAY XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS
ExecStart=/usr/local/bin/acer-tray
Restart=on-failure
RestartSec=3
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=graphical-session.target default.target
"#;

pub const DEFAULT_DESKTOP_ENTRY: &str = r#"[Desktop Entry]
Type=Application
Version=1.0
Name=Acer Aspire A715-59G Control Center
GenericName=Hardware & EC Control Center
Comment=Control power profiles, CPU RAPL, fans, keyboard RGB, and battery FlexiCharger on Acer Aspire A715-59G
Exec=/usr/local/bin/acer-gui
Icon=preferences-system
Terminal=false
StartupNotify=true
Categories=Settings;HardwareSettings;
Keywords=Acer;Aspire;Fan;Power;RAPL;RGB;Keyboard;Battery;FlexiCharger;
"#;

#[derive(Debug, Clone, Serialize)]
pub struct BinaryCopySpec {
    pub name: String,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnitWriteSpec {
    pub label: String,
    pub src_hint: String,
    pub dst: PathBuf,
    #[serde(skip_serializing)]
    pub contents: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallPlan {
    pub dry_run: bool,
    pub root_prefix: PathBuf,
    pub binaries: Vec<BinaryCopySpec>,
    pub files: Vec<UnitWriteSpec>,
    pub sudo_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UninstallPlan {
    pub dry_run: bool,
    pub root_prefix: PathBuf,
    pub remove_paths: Vec<PathBuf>,
    pub sudo_commands: Vec<String>,
}

pub fn effective_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut parts = rest.split_whitespace();
            let _ruid = parts.next()?;
            let euid = parts.next()?;
            return euid.parse::<u32>().ok();
        }
    }
    None
}

pub fn has_root_permissions() -> bool {
    effective_uid() == Some(0)
}

pub fn resolve_binary_source_dir(
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> PathBuf {
    // 1. Check current executable's directory when it's a release/bundle directory (not cargo target/debug)
    if let Some(dir) = exe_dir {
        let is_cargo_debug = dir.ends_with("target/debug") || dir.ends_with("target/debug/deps");
        if !is_cargo_debug && dir.join("acerctl").is_file() && dir.join("acer-daemon").is_file() {
            return dir.to_path_buf();
        }
        // Walk up from target/{debug,release} to locate workspace target/release
        for anc in dir.ancestors() {
            let rel = anc.join("target/release");
            if rel.join("acerctl").is_file() || rel.join("acer-daemon").is_file() {
                return rel;
            }
        }
        for anc in dir.ancestors() {
            let rel = anc.join("target/release");
            if anc.join("Cargo.toml").is_file() {
                return rel;
            }
        }
    }

    // 2. Check cwd/target/release
    if let Some(c) = cwd {
        return c.join("target/release");
    }

    PathBuf::from("target/release")
}

fn load_template_or_default(
    candidates: &[&str],
    default_content: &str,
    cwd: Option<&Path>,
) -> (String, String) {
    if let Some(base) = cwd {
        for rel_repo_path in candidates {
            let candidate = base.join(rel_repo_path);
            if candidate.is_file()
                && let Ok(text) = fs::read_to_string(&candidate)
            {
                return ((*rel_repo_path).to_string(), text);
            }
        }
    }
    let fallback_hint = candidates.first().copied().unwrap_or("embedded");
    (format!("embedded:{fallback_hint}"), default_content.to_string())
}

fn prefixed(root_prefix: &Path, abs_path: &str) -> PathBuf {
    if root_prefix == Path::new("/") {
        PathBuf::from(abs_path)
    } else {
        root_prefix.join(abs_path.trim_start_matches('/'))
    }
}

pub fn build_install_plan(
    src_dir: &Path,
    cwd: Option<&Path>,
    root_prefix: &Path,
    dry_run: bool,
) -> InstallPlan {
    let binaries: Vec<BinaryCopySpec> = SUITE_BINARIES
        .iter()
        .map(|name| {
            let src = src_dir.join(name);
            let dst = prefixed(root_prefix, &format!("{DEST_BIN_DIR}/{name}"));
            BinaryCopySpec {
                name: (*name).to_string(),
                src_exists: src.is_file(),
                src,
                dst,
            }
        })
        .collect();

    let (daemon_hint, daemon_body) =
        load_template_or_default(&["systemd/acer-control-daemon.service"], DEFAULT_DAEMON_UNIT, cwd);
    let (tray_hint, tray_body) =
        load_template_or_default(&["systemd/acer-control-tray.service"], DEFAULT_TRAY_UNIT, cwd);
    let (desktop_hint, desktop_body) = load_template_or_default(
        &["assets/acer-control.desktop", "systemd/acer-control.desktop"],
        DEFAULT_DESKTOP_ENTRY,
        cwd,
    );

    let files = vec![
        UnitWriteSpec {
            label: "daemon systemd unit".into(),
            src_hint: daemon_hint.clone(),
            dst: prefixed(root_prefix, DEST_DAEMON_UNIT),
            contents: daemon_body,
        },
        UnitWriteSpec {
            label: "tray user systemd unit".into(),
            src_hint: tray_hint.clone(),
            dst: prefixed(root_prefix, DEST_TRAY_UNIT),
            contents: tray_body,
        },
        UnitWriteSpec {
            label: "desktop application entry".into(),
            src_hint: desktop_hint.clone(),
            dst: prefixed(root_prefix, DEST_DESKTOP_FILE),
            contents: desktop_body,
        },
    ];

    let mut sudo_commands = Vec::new();
    for b in &binaries {
        sudo_commands.push(format!(
            "sudo install -Dm755 {} {}",
            b.src.display(),
            b.dst.display()
        ));
    }
    let daemon_src = daemon_hint.strip_prefix("embedded:").unwrap_or(&daemon_hint);
    let tray_src = tray_hint.strip_prefix("embedded:").unwrap_or(&tray_hint);
    let desktop_src = desktop_hint.strip_prefix("embedded:").unwrap_or(&desktop_hint);
    sudo_commands.push(format!(
        "sudo install -Dm644 {} {}",
        daemon_src,
        files[0].dst.display()
    ));
    sudo_commands.push(format!(
        "sudo install -Dm644 {} {}",
        tray_src,
        files[1].dst.display()
    ));
    sudo_commands.push(format!(
        "sudo install -Dm644 {} {}",
        desktop_src,
        files[2].dst.display()
    ));
    sudo_commands.push("sudo systemctl daemon-reload".into());
    sudo_commands.push("sudo systemctl enable --now acer-control-daemon.service".into());
    sudo_commands.push("sudo systemctl --global enable acer-control-tray.service".into());

    InstallPlan {
        dry_run,
        root_prefix: root_prefix.to_path_buf(),
        binaries,
        files,
        sudo_commands,
    }
}

pub fn build_uninstall_plan(root_prefix: &Path, dry_run: bool) -> UninstallPlan {
    let mut remove_paths: Vec<PathBuf> = SUITE_BINARIES
        .iter()
        .map(|name| prefixed(root_prefix, &format!("{DEST_BIN_DIR}/{name}")))
        .collect();
    remove_paths.push(prefixed(root_prefix, DEST_DAEMON_UNIT));
    remove_paths.push(prefixed(root_prefix, DEST_TRAY_UNIT));
    remove_paths.push(prefixed(root_prefix, DEST_DESKTOP_FILE));

    let rm_args: Vec<String> = remove_paths
        .iter()
        .map(|p| p.display().to_string())
        .collect();

    let sudo_commands = vec![
        "systemctl --user disable --now acer-control-tray.service".into(),
        "sudo systemctl --global disable acer-control-tray.service".into(),
        "sudo systemctl disable --now acer-control-daemon.service".into(),
        format!("sudo rm -f {}", rm_args.join(" ")),
        "sudo systemctl daemon-reload".into(),
    ];

    UninstallPlan {
        dry_run,
        root_prefix: root_prefix.to_path_buf(),
        remove_paths,
        sudo_commands,
    }
}

pub fn execute_install(plan: &InstallPlan, json: bool) -> Result<()> {
    if plan.dry_run {
        print_install_plan(plan, json)?;
        return Ok(());
    }

    if plan.root_prefix == Path::new("/") && !has_root_permissions() {
        let cmds = plan.sudo_commands.join("\n  ");
        return Err(AcerError::Config(format!(
            "insufficient permissions to install into {DEST_BIN_DIR} and /etc/systemd (run with sudo, or pass --dry-run).\nEquivalent sudo commands:\n  {cmds}"
        )));
    }

    let missing: Vec<&str> = plan
        .binaries
        .iter()
        .filter(|b| !b.src_exists)
        .map(|b| b.name.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(AcerError::Config(format!(
            "missing compiled binaries in {}: {} (run `cargo build --release` first)",
            plan.binaries
                .first()
                .and_then(|b| b.src.parent())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "target/release".into()),
            missing.join(", ")
        )));
    }

    for bin in &plan.binaries {
        if let Some(parent) = bin.dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| AcerError::Config(format!("mkdir {}: {e}", parent.display())))?;
        }
        // Stage beside destination and rename atomically so replacing a running binary
        // (e.g. active acer-daemon or acer-tray) never fails with ETXTBSY (Text file busy).
        let tmp_dst = bin.dst.with_file_name(format!(
            ".{}.install.{}",
            bin.name,
            std::process::id()
        ));
        let copy_res = (|| -> Result<()> {
            fs::copy(&bin.src, &tmp_dst).map_err(|e| {
                AcerError::Config(format!(
                    "copy {} -> {}: {e}",
                    bin.src.display(),
                    tmp_dst.display()
                ))
            })?;
            fs::set_permissions(&tmp_dst, fs::Permissions::from_mode(0o755)).map_err(|e| {
                AcerError::Config(format!("chmod 755 {}: {e}", tmp_dst.display()))
            })?;
            fs::rename(&tmp_dst, &bin.dst).map_err(|e| {
                AcerError::Config(format!(
                    "rename {} -> {}: {e}",
                    tmp_dst.display(),
                    bin.dst.display()
                ))
            })?;
            Ok(())
        })();
        if let Err(e) = copy_res {
            let _ = fs::remove_file(&tmp_dst);
            return Err(e);
        }
    }

    for file in &plan.files {
        if let Some(parent) = file.dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| AcerError::Config(format!("mkdir {}: {e}", parent.display())))?;
        }
        fs::write(&file.dst, &file.contents)
            .map_err(|e| AcerError::Config(format!("write {}: {e}", file.dst.display())))?;
        fs::set_permissions(&file.dst, fs::Permissions::from_mode(0o644)).map_err(|e| {
            AcerError::Config(format!("chmod 644 {}: {e}", file.dst.display()))
        })?;
    }

    if plan.root_prefix == Path::new("/") {
        run_systemctl(&["daemon-reload"])?;
        run_systemctl(&["enable", "acer-control-daemon.service"])?;
        run_systemctl(&["restart", "acer-control-daemon.service"])?;
        let _ = Command::new("systemctl")
            .args(["--global", "enable", "acer-control-tray.service"])
            .status();
        let _ = Command::new("update-desktop-database")
            .arg("/usr/local/share/applications")
            .status();
    }

    print_install_plan(plan, json)
}

pub fn execute_uninstall(plan: &UninstallPlan, json: bool) -> Result<()> {
    if plan.dry_run {
        print_uninstall_plan(plan, json)?;
        return Ok(());
    }

    if plan.root_prefix == Path::new("/") && !has_root_permissions() {
        let cmds = plan.sudo_commands.join("\n  ");
        return Err(AcerError::Config(format!(
            "insufficient permissions to uninstall from {DEST_BIN_DIR} and /etc/systemd (run with sudo, or pass --dry-run).\nEquivalent sudo commands:\n  {cmds}"
        )));
    }

    if plan.root_prefix == Path::new("/") {
        let _ = Command::new("systemctl")
            .args(["--global", "disable", "acer-control-tray.service"])
            .status();
        let _ = Command::new("systemctl")
            .args(["disable", "--now", "acer-control-daemon.service"])
            .status();
    }

    for path in &plan.remove_paths {
        if path.exists() {
            fs::remove_file(path)
                .map_err(|e| AcerError::Config(format!("remove {}: {e}", path.display())))?;
        }
    }

    if plan.root_prefix == Path::new("/") {
        let _ = Command::new("systemctl").arg("daemon-reload").status();
        let _ = Command::new("update-desktop-database")
            .arg("/usr/local/share/applications")
            .status();
    }

    print_uninstall_plan(plan, json)
}

fn run_systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .args(args)
        .status()
        .map_err(|e| AcerError::Config(format!("failed to execute systemctl {}: {e}", args.join(" "))))?;
    if !status.success() {
        return Err(AcerError::Config(format!(
            "systemctl {} exited with status {}",
            args.join(" "),
            status
        )));
    }
    Ok(())
}

fn print_install_plan(plan: &InstallPlan, json: bool) -> Result<()> {
    if json {
        let out = serde_json::to_string_pretty(plan)
            .map_err(|e| AcerError::Config(format!("encode install JSON: {e}")))?;
        println!("{out}");
        return Ok(());
    }
    let prefix = if plan.dry_run { "[dry-run] " } else { "" };
    if plan.dry_run {
        println!("{prefix}Planned installation commands:");
        for cmd in &plan.sudo_commands {
            println!("  {cmd}");
        }
        let missing: Vec<&str> = plan
            .binaries
            .iter()
            .filter(|b| !b.src_exists)
            .map(|b| b.name.as_str())
            .collect();
        if !missing.is_empty() {
            println!(
                "{prefix}Note: build missing release binaries first (`cargo build --release`): {}",
                missing.join(", ")
            );
        }
    } else {
        for b in &plan.binaries {
            println!("Installed binary : {} -> {}", b.src.display(), b.dst.display());
        }
        for f in &plan.files {
            println!("Installed unit   : {} ({})", f.dst.display(), f.src_hint);
        }
        println!("Enabled systemd service: acer-control-daemon.service");
        println!("Tray user service      : systemctl --user enable --now acer-control-tray.service");
    }
    Ok(())
}

fn print_uninstall_plan(plan: &UninstallPlan, json: bool) -> Result<()> {
    if json {
        let out = serde_json::to_string_pretty(plan)
            .map_err(|e| AcerError::Config(format!("encode uninstall JSON: {e}")))?;
        println!("{out}");
        return Ok(());
    }
    let prefix = if plan.dry_run { "[dry-run] " } else { "" };
    if plan.dry_run {
        println!("{prefix}Planned uninstallation commands:");
        for cmd in &plan.sudo_commands {
            println!("  {cmd}");
        }
    } else {
        for p in &plan.remove_paths {
            println!("Removed (if present): {}", p.display());
        }
        println!("Uninstalled Acer Aspire A715-59G Control Suite.");
    }
    Ok(())
}
