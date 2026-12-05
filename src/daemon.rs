//! Plug-and-play background capture daemon and Linux system installer.
//!
//! `--daemon` monitors USB for an Elgato 4K X, selects an appropriate video
//! mode based on negotiated USB speed and hypervisor environment, and streams
//! continuously into a `v4l2loopback` device ("Elgato 4K X (Bridge)"),
//! automatically recovering across USB disconnects and reconnects.
//!
//! `--install` configures `udev`, `modprobe.d` (`uvcvideo nodrop=0` and
//! `v4l2loopback`), `modules-load.d`, `/etc/elgato4k/capture.conf`, and a
//! `systemd` service so capture is ready automatically on boot and hotplug.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use rusb::Context;

use crate::capture::{
    CaptureFormat, CaptureOptions, CaptureOutput, DEFAULT_URB_COUNT, DEFAULT_URB_SIZE,
    UvcVideoMode, find_4kx_video_stream, platform, run_capture, select_mode,
};
use crate::diagnostics::{detect_hypervisor, read_4kx_link_speed_mbps};
use crate::error::ElgatoError;

/// Default configuration file read by `--daemon`.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/elgato4k/capture.conf";
/// Default fallback `v4l2loopback` node if sysfs discovery finds no labeled virtual node.
pub const DEFAULT_V4L2_NODE: &str = "/dev/video10";
/// Human-readable label configured for `v4l2loopback` so OBS clearly distinguishes it.
pub const BRIDGE_CARD_LABEL: &str = "Elgato 4K X (Bridge)";

const INSTALL_BIN_PATH: &str = "/usr/local/bin/elgato4k-linux";
const SERVICE_NAME: &str = "elgato4k-capture.service";
const SERVICE_PATH: &str = "/etc/systemd/system/elgato4k-capture.service";
const UDEV_RULES_PATH: &str = "/etc/udev/rules.d/99-elgato4k.rules";
const MODPROBE_PATH: &str = "/etc/modprobe.d/elgato4k.conf";
const MODULES_LOAD_PATH: &str = "/etc/modules-load.d/elgato4k.conf";

/// Configuration for [`run_daemon`] and `auto` capture resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    pub format: Option<CaptureFormat>,
    pub size: Option<(u16, u16)>,
    pub fps: Option<u32>,
    pub v4l2_out: Option<String>,
    pub urb_count: usize,
    pub urb_size: usize,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            format: None,
            size: None,
            fps: None,
            v4l2_out: None,
            urb_count: DEFAULT_URB_COUNT,
            urb_size: DEFAULT_URB_SIZE,
        }
    }
}

impl DaemonConfig {
    /// Parse `KEY=VALUE` lines from a capture configuration file.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
                return Err(format!("line {line_no}: expected KEY=VALUE, got '{trimmed}'"));
            };
            let key = raw_key.trim().to_ascii_uppercase();
            let val = raw_val
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim();

            match key.as_str() {
                "FORMAT" => {
                    cfg.format = if val.eq_ignore_ascii_case("auto") {
                        None
                    } else {
                        Some(val.parse().map_err(|_| {
                            format!(
                                "line {line_no}: invalid FORMAT '{val}' (expected auto or {})",
                                CaptureFormat::VALID_VALUES
                            )
                        })?)
                    };
                }
                "SIZE" => {
                    cfg.size = if val.eq_ignore_ascii_case("auto") {
                        None
                    } else {
                        Some(parse_size_pair(val).map_err(|e| format!("line {line_no}: {e}"))?)
                    };
                }
                "FPS" => {
                    cfg.fps = if val.eq_ignore_ascii_case("auto") {
                        None
                    } else {
                        let fps: u32 = val
                            .parse()
                            .map_err(|_| format!("line {line_no}: invalid FPS '{val}'"))?;
                        if fps == 0 {
                            return Err(format!("line {line_no}: FPS must be > 0"));
                        }
                        Some(fps)
                    };
                }
                "V4L2_OUT" => {
                    cfg.v4l2_out = if val.eq_ignore_ascii_case("auto") || val.is_empty() {
                        None
                    } else {
                        Some(val.to_string())
                    };
                }
                "URB_COUNT" => {
                    let count: usize = val
                        .parse()
                        .map_err(|_| format!("line {line_no}: invalid URB_COUNT '{val}'"))?;
                    if count == 0 {
                        return Err(format!("line {line_no}: URB_COUNT must be >= 1"));
                    }
                    cfg.urb_count = count;
                }
                "URB_SIZE_KB" => {
                    let kb: usize = val
                        .parse()
                        .map_err(|_| format!("line {line_no}: invalid URB_SIZE_KB '{val}'"))?;
                    if kb < 16 {
                        return Err(format!("line {line_no}: URB_SIZE_KB must be >= 16"));
                    }
                    cfg.urb_size = kb * 1024;
                }
                "URB_SIZE" => {
                    let bytes: usize = val
                        .parse()
                        .map_err(|_| format!("line {line_no}: invalid URB_SIZE '{val}'"))?;
                    if bytes < 16 * 1024 {
                        return Err(format!("line {line_no}: URB_SIZE must be >= 16384"));
                    }
                    cfg.urb_size = bytes;
                }
                _ => {
                    return Err(format!("line {line_no}: unknown configuration key '{key}'"));
                }
            }
        }
        Ok(cfg)
    }

    /// Merge explicit CLI overrides on top of file-loaded settings.
    pub fn apply_overrides(&mut self, overrides: &DaemonConfig) {
        if overrides.format.is_some() {
            self.format = overrides.format;
        }
        if overrides.size.is_some() {
            self.size = overrides.size;
        }
        if overrides.fps.is_some() {
            self.fps = overrides.fps;
        }
        if overrides.v4l2_out.is_some() {
            self.v4l2_out = overrides.v4l2_out.clone();
        }
        if overrides.urb_count != DEFAULT_URB_COUNT {
            self.urb_count = overrides.urb_count;
        }
        if overrides.urb_size != DEFAULT_URB_SIZE {
            self.urb_size = overrides.urb_size;
        }
    }
}

/// Parse `<WIDTH>x<HEIGHT>`.
pub fn parse_size_pair(value: &str) -> Result<(u16, u16), String> {
    let (w, h) = value
        .split_once('x')
        .or_else(|| value.split_once('X'))
        .ok_or_else(|| format!("invalid size '{value}' (expected <WIDTH>x<HEIGHT>)"))?;
    let width: u16 = w
        .parse()
        .map_err(|_| format!("invalid width in size '{value}'"))?;
    let height: u16 = h
        .parse()
        .map_err(|_| format!("invalid height in size '{value}'"))?;
    if width == 0 || height == 0 {
        return Err(format!("size '{value}' must have positive dimensions"));
    }
    Ok((width, height))
}

/// Locate a virtual `v4l2loopback` device node under `dev_root` matching our bridge label,
/// avoiding physical USB `uvcvideo` nodes.
pub fn find_loopback_device(sys_root: &Path, dev_root: &Path) -> Option<String> {
    let class_dir = sys_root.join("class/video4linux");
    let mut entries: Vec<_> = fs::read_dir(&class_dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());

    let mut fallback_virtual: Option<String> = None;

    for entry in entries {
        let node_name = entry.file_name().to_string_lossy().into_owned();
        if !node_name
            .strip_prefix("video")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }

        let path = entry.path();
        let dev_link = path.join("device");
        let is_virtual = if dev_link.exists() {
            fs::canonicalize(&dev_link)
                .map(|p| p.to_string_lossy().contains("virtual"))
                .unwrap_or(false)
        } else {
            true
        };
        if !is_virtual {
            continue;
        }

        let dev_path = dev_root.join(&node_name);
        let label = fs::read_to_string(path.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();

        if label == BRIDGE_CARD_LABEL || label.contains("Elgato 4K X") {
            return Some(dev_path.to_string_lossy().into_owned());
        }
        if fallback_virtual.is_none() && node_name == "video10" && dev_path.exists() {
            fallback_virtual = Some(dev_path.to_string_lossy().into_owned());
        }
    }

    fallback_virtual
}

/// Choose the highest reliable capture `(format, width, height, fps)` supported
/// by `modes`, given optional user constraints, USB link speed, and hypervisor detection.
pub fn choose_best_mode(
    modes: &[UvcVideoMode],
    req_format: Option<CaptureFormat>,
    req_size: Option<(u16, u16)>,
    req_fps: Option<u32>,
    speed_mbps: Option<u32>,
    is_vm: bool,
) -> Result<(CaptureFormat, u16, u16, u32), ElgatoError> {
    let is_10g = speed_mbps.unwrap_or(10000) >= 10000;
    let candidates: &[(CaptureFormat, u16, u16, u32)] = if is_10g && !is_vm {
        &[
            (CaptureFormat::Nv12, 3840, 2160, 60),
            (CaptureFormat::Nv12, 2560, 1440, 60),
            (CaptureFormat::Mjpg, 3840, 2160, 60),
            (CaptureFormat::Nv12, 1920, 1080, 60),
        ]
    } else if is_10g && is_vm {
        &[
            (CaptureFormat::Nv12, 2560, 1440, 60),
            (CaptureFormat::Mjpg, 3840, 2160, 60),
            (CaptureFormat::Nv12, 1920, 1080, 60),
        ]
    } else {
        &[
            (CaptureFormat::Nv12, 1920, 1080, 60),
            (CaptureFormat::Mjpg, 3840, 2160, 60),
            (CaptureFormat::Mjpg, 1920, 1080, 60),
        ]
    };

    for &(cand_fmt, cand_w, cand_h, cand_fps) in candidates {
        let fmt = req_format.unwrap_or(cand_fmt);
        let (w, h) = req_size.unwrap_or((cand_w, cand_h));
        let fps = req_fps.unwrap_or(cand_fps);
        if let Ok((mode, interval)) = select_mode(modes, fmt, w, h, fps) {
            let resolved_fps = (10_000_000.0 / interval as f64).round() as u32;
            return Ok((mode.format, mode.width, mode.height, resolved_fps.max(1)));
        }
    }

    // If partial constraints matched nothing in the preset table, fall back across
    // all advertised modes matching the user's constraints, preferring highest resolution.
    let mut matching: Vec<&UvcVideoMode> = modes
        .iter()
        .filter(|m| req_format.is_none_or(|f| m.format == f))
        .filter(|m| req_size.is_none_or(|(w, h)| m.width == w && m.height == h))
        .collect();
    matching.sort_by_key(|m| {
        let fmt_rank = match m.format {
            CaptureFormat::Nv12 => 3u8,
            CaptureFormat::Mjpg => 2,
            CaptureFormat::Yuyv | CaptureFormat::Yu12 => 1,
            _ => 0,
        };
        (
            (m.width as u64) * (m.height as u64),
            fmt_rank,
            m.intervals_100ns.iter().copied().min().unwrap_or(u32::MAX),
        )
    });

    for m in matching.into_iter().rev() {
        let fps = req_fps.unwrap_or_else(|| {
            m.intervals_100ns
                .iter()
                .copied()
                .min()
                .map(|iv| (10_000_000.0 / iv as f64).round() as u32)
                .unwrap_or(60)
                .clamp(1, 60)
        });
        if let Ok((mode, interval)) = select_mode(modes, m.format, m.width, m.height, fps) {
            let resolved_fps = (10_000_000.0 / interval as f64).round() as u32;
            return Ok((mode.format, mode.width, mode.height, resolved_fps.max(1)));
        }
    }

    Err(ElgatoError::UvcTransfer(
        "No matching UVC video mode advertised by the 4K X".into(),
    ))
}

fn sleep_interruptible(total: Duration) {
    let step = Duration::from_millis(200);
    let mut elapsed = Duration::ZERO;
    while elapsed < total && !platform::stop_requested() {
        let chunk = step.min(total - elapsed);
        thread::sleep(chunk);
        elapsed += chunk;
    }
}

fn load_config_with_overrides(
    config_path: Option<&Path>,
    overrides: &DaemonConfig,
) -> Result<DaemonConfig, Box<dyn std::error::Error>> {
    let mut cfg = match config_path {
        Some(path) => {
            let content = fs::read_to_string(path)
                .map_err(|e| format!("Failed to read config {}: {e}", path.display()))?;
            DaemonConfig::parse(&content)
                .map_err(|e| format!("Invalid config {}: {e}", path.display()))?
        }
        None => {
            let default_path = Path::new(DEFAULT_CONFIG_PATH);
            if default_path.exists() {
                let content = fs::read_to_string(default_path)
                    .map_err(|e| format!("Failed to read {}: {e}", default_path.display()))?;
                DaemonConfig::parse(&content)
                    .map_err(|e| format!("Invalid {}: {e}", default_path.display()))?
            } else {
                DaemonConfig::default()
            }
        }
    };
    cfg.apply_overrides(overrides);
    Ok(cfg)
}

/// Run the continuous plug-and-play USB-to-v4l2loopback capture loop.
pub fn run_daemon(
    config_path: Option<&Path>,
    overrides: &DaemonConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    if !cfg!(target_os = "linux") {
        return Err("--daemon is only supported on Linux".into());
    }

    let cfg = load_config_with_overrides(config_path, overrides)?;
    platform::install_signal_handlers();

    let mut announced_usb_wait = false;
    let mut announced_v4l2_wait = false;

    while !platform::stop_requested() {
        let usb_ctx = Context::new()?;
        let info = match find_4kx_video_stream(&usb_ctx) {
            Ok(info) => {
                announced_usb_wait = false;
                info
            }
            Err(ElgatoError::DeviceNotFound) => {
                if !announced_usb_wait {
                    eprintln!("Waiting for Elgato 4K X USB device...");
                    announced_usb_wait = true;
                }
                sleep_interruptible(Duration::from_secs(1));
                continue;
            }
            Err(err) => {
                eprintln!("USB discovery error: {err}; retrying in 2s...");
                sleep_interruptible(Duration::from_secs(2));
                continue;
            }
        };

        let out_node = match &cfg.v4l2_out {
            Some(path) => {
                if Path::new(path).exists() {
                    Some(path.clone())
                } else {
                    None
                }
            }
            None => find_loopback_device(Path::new("/sys"), Path::new("/dev")),
        };

        let Some(v4l2_dev) = out_node else {
            if !announced_v4l2_wait {
                eprintln!(
                    "Waiting for v4l2loopback device ({})...",
                    cfg.v4l2_out.as_deref().unwrap_or(DEFAULT_V4L2_NODE)
                );
                let _ = Command::new("modprobe").arg("v4l2loopback").status();
                announced_v4l2_wait = true;
            }
            sleep_interruptible(Duration::from_secs(1));
            continue;
        };
        announced_v4l2_wait = false;

        let sys_root = Path::new("/sys");
        let speed_mbps = read_4kx_link_speed_mbps(sys_root);
        let is_vm = detect_hypervisor(sys_root).is_some();

        let (format, width, height, fps) = match choose_best_mode(
            &info.modes,
            cfg.format,
            cfg.size,
            cfg.fps,
            speed_mbps,
            is_vm,
        ) {
            Ok(m) => m,
            Err(err) => {
                eprintln!("Mode selection error: {err}; retrying in 2s...");
                sleep_interruptible(Duration::from_secs(2));
                continue;
            }
        };

        drop(info);
        drop(usb_ctx);

        eprintln!(
            "Plug-and-play bridge starting -> {v4l2_dev} ({format} {width}x{height} @ {fps} fps, link={} Mbps, vm={is_vm})",
            speed_mbps
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown".into())
        );

        let opts = CaptureOptions {
            format,
            width,
            height,
            fps,
            output: CaptureOutput::V4l2Loopback(v4l2_dev),
            duration: None,
            max_frames: None,
            urb_count: cfg.urb_count,
            urb_size: cfg.urb_size,
            quiet: true,
        };

        match run_capture(&opts) {
            Ok(()) => {
                if platform::stop_requested() {
                    break;
                }
                eprintln!("Capture stream ended; waiting before restart...");
            }
            Err(err) => {
                if platform::stop_requested() {
                    break;
                }
                eprintln!("Capture bridge interrupted ({err}); retrying in 2s...");
            }
        }
        sleep_interruptible(Duration::from_secs(2));
    }

    eprintln!("Elgato 4K X capture bridge stopped.");
    Ok(())
}

// ---------------------------------------------------------------------------
// System installer (--install / --uninstall)
// ---------------------------------------------------------------------------

fn default_capture_conf_contents() -> String {
    format!(
        "# Elgato 4K X Plug-and-Play Capture Bridge Configuration\n\
         # Values of 'auto' automatically pick the best mode for the USB link:\n\
         #   - 10Gbps bare-metal Linux : 3840x2160 @ 60 NV12\n\
         #   - 10Gbps hypervisor VM    : 2560x1440 @ 60 NV12\n\
         #   - 5Gbps link              : 1920x1080 @ 60 NV12\n\
         # Override explicitly if needed (then run: sudo systemctl restart {SERVICE_NAME}):\n\
         #   FORMAT=mjpg\n\
         #   SIZE=3840x2160\n\
         #   FPS=120\n\
         FORMAT=auto\n\
         SIZE=auto\n\
         FPS=auto\n\
         V4L2_OUT=auto\n\
         URB_COUNT={DEFAULT_URB_COUNT}\n\
         URB_SIZE_KB={}\n",
        DEFAULT_URB_SIZE / 1024
    )
}

fn udev_rules_contents() -> &'static str {
    "# Allow non-root access to Elgato 4K X / 4K S USB devices\n\
     SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0fd9\", ATTR{idProduct}==\"009b|009c|009d|00ae|00af\", MODE=\"0660\", GROUP=\"video\", TAG+=\"uaccess\"\n\
     # Auto-start the high-bandwidth capture bridge whenever a SuperSpeed 4K X connects\n\
     ACTION==\"add\", SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0fd9\", ATTR{idProduct}==\"009b|009c\", ENV{DEVTYPE}==\"usb_device\", TAG+=\"systemd\", ENV{SYSTEMD_WANTS}=\"elgato4k-capture.service\"\n"
}

fn modprobe_contents() -> String {
    format!(
        "options uvcvideo nodrop=0\n\
         options v4l2loopback video_nr=10 card_label=\"{BRIDGE_CARD_LABEL}\" exclusive_caps=1\n"
    )
}

fn systemd_service_contents(bin_path: &str) -> String {
    format!(
        "[Unit]\n\
         Description=Elgato 4K X High-Bandwidth USB Capture Bridge\n\
         After=systemd-modules-load.service systemd-udevd.service\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStartPre=-/usr/bin/env modprobe v4l2loopback\n\
         ExecStart={bin_path} --daemon --config {DEFAULT_CONFIG_PATH}\n\
         Restart=always\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

fn require_root(action: &str) -> Result<(), Box<dyn std::error::Error>> {
    let out = Command::new("id").arg("-u").output()?;
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uid != "0" {
        return Err(format!("{action} must be run as root (try: sudo elgato4k-linux {action})").into());
    }
    Ok(())
}

fn run_cmd_checked(program: &str, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{program} {}` failed ({}): {}",
            args.join(" "),
            output.status,
            stderr.trim()
        )
        .into());
    }
    Ok(())
}

fn ensure_stable_binary() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let current = std::env::current_exe()?;
    if current == Path::new("/usr/bin/elgato4k-linux")
        || current == Path::new(INSTALL_BIN_PATH)
    {
        return Ok(current);
    }

    let dest = Path::new(INSTALL_BIN_PATH);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("tmp");
    fs::copy(&current, &tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&tmp, dest)?;
    Ok(dest.to_path_buf())
}

fn ensure_v4l2loopback_loaded() -> Result<(), Box<dyn std::error::Error>> {
    if !Command::new("modprobe")
        .args(["-n", "v4l2loopback"])
        .status()
        .is_ok_and(|s| s.success())
    {
        return Err(
            "Kernel module 'v4l2loopback' is not installed.\n\
             Install it first with your package manager:\n\
               Arch/CachyOS : sudo pacman -S v4l2loopback-dkms linux-headers\n\
               Ubuntu/Debian: sudo apt install v4l2loopback-dkms\n\
               Fedora       : sudo dnf install v4l2loopback"
                .into(),
        );
    }

    let sys_root = Path::new("/sys");
    let dev_root = Path::new("/dev");
    let has_labeled = find_loopback_device(sys_root, dev_root)
        .and_then(|dev| {
            let name = Path::new(&dev).file_name()?.to_string_lossy().into_owned();
            fs::read_to_string(sys_root.join("class/video4linux").join(name).join("name")).ok()
        })
        .is_some_and(|label| label.trim() == BRIDGE_CARD_LABEL);

    if !has_labeled {
        // Reload best-effort if previously loaded with different parameters.
        let _ = Command::new("modprobe").args(["-r", "v4l2loopback"]).status();
        run_cmd_checked(
            "modprobe",
            &[
                "v4l2loopback",
                "video_nr=10",
                &format!("card_label={BRIDGE_CARD_LABEL}"),
                "exclusive_caps=1",
            ],
        )?;
    }
    Ok(())
}

/// Install persistent plug-and-play system integration (`udev`, `modprobe.d`, `v4l2loopback`,
/// `/etc/elgato4k/capture.conf`, and `elgato4k-capture.service`).
pub fn install_plug_and_play() -> Result<(), Box<dyn std::error::Error>> {
    if !cfg!(target_os = "linux") {
        return Err("--install is only supported on Linux".into());
    }
    require_root("--install")?;

    let bin_path = ensure_stable_binary()?;
    ensure_v4l2loopback_loaded()?;

    // Apply uvcvideo nodrop=0 right away if uvcvideo is loaded.
    let nodrop_param = Path::new("/sys/module/uvcvideo/parameters/nodrop");
    if nodrop_param.exists() {
        let _ = fs::write(nodrop_param, b"0\n");
    }

    fs::create_dir_all("/etc/modules-load.d")?;
    fs::create_dir_all("/etc/modprobe.d")?;
    fs::create_dir_all("/etc/udev/rules.d")?;
    fs::create_dir_all("/etc/elgato4k")?;
    fs::create_dir_all("/etc/systemd/system")?;

    fs::write(MODULES_LOAD_PATH, "v4l2loopback\n")?;
    fs::write(MODPROBE_PATH, modprobe_contents())?;
    fs::write(UDEV_RULES_PATH, udev_rules_contents())?;

    let conf_path = Path::new(DEFAULT_CONFIG_PATH);
    if !conf_path.exists() {
        fs::write(conf_path, default_capture_conf_contents())?;
        println!("Created {DEFAULT_CONFIG_PATH}");
    } else {
        println!("Keeping existing {DEFAULT_CONFIG_PATH}");
    }

    fs::write(
        SERVICE_PATH,
        systemd_service_contents(&bin_path.to_string_lossy()),
    )?;

    run_cmd_checked("udevadm", &["control", "--reload-rules"])?;
    run_cmd_checked("systemctl", &["daemon-reload"])?;
    run_cmd_checked("systemctl", &["enable", SERVICE_NAME])?;
    run_cmd_checked("systemctl", &["restart", SERVICE_NAME])?;

    let active_node = find_loopback_device(Path::new("/sys"), Path::new("/dev"))
        .unwrap_or_else(|| DEFAULT_V4L2_NODE.to_string());

    println!("\nElgato 4K X Plug-and-Play installed and enabled:");
    println!("  Binary  : {}", bin_path.display());
    println!("  Config  : {DEFAULT_CONFIG_PATH}");
    println!("  Service : {SERVICE_NAME}");
    println!("  V4L2    : {active_node} (\"{BRIDGE_CARD_LABEL}\")");
    println!("\nIn OBS Studio, select Video Capture Device (V4L2) -> \"{BRIDGE_CARD_LABEL}\" ({active_node}).");
    println!("Check service logs anytime with: journalctl -u {SERVICE_NAME} -f");
    Ok(())
}

/// Remove plug-and-play `systemd`, `udev`, `modprobe.d`, and `modules-load.d` integration.
pub fn uninstall_plug_and_play() -> Result<(), Box<dyn std::error::Error>> {
    if !cfg!(target_os = "linux") {
        return Err("--uninstall is only supported on Linux".into());
    }
    require_root("--uninstall")?;

    let _ = Command::new("systemctl")
        .args(["disable", "--now", SERVICE_NAME])
        .status();

    for path in [
        SERVICE_PATH,
        UDEV_RULES_PATH,
        MODPROBE_PATH,
        MODULES_LOAD_PATH,
        DEFAULT_CONFIG_PATH,
    ] {
        match fs::remove_file(path) {
            Ok(()) => println!("Removed {path}"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Failed to remove {path}: {e}").into()),
        }
    }
    let _ = fs::remove_dir("/etc/elgato4k");

    let _ = Command::new("systemctl").arg("daemon-reload").status();
    let _ = Command::new("udevadm")
        .args(["control", "--reload-rules"])
        .status();

    println!("Elgato 4K X Plug-and-Play service and rules uninstalled.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(fmt: CaptureFormat, w: u16, h: u16, fps: &[u32]) -> UvcVideoMode {
        UvcVideoMode {
            format: fmt,
            format_index: 1,
            frame_index: 1,
            width: w,
            height: h,
            max_frame_bytes: (w as u32) * (h as u32) * 3 / 2,
            intervals_100ns: fps.iter().map(|&f| 10_000_000 / f).collect(),
        }
    }

    #[test]
    fn daemon_config_parses_auto_and_explicit_values() {
        let cfg = DaemonConfig::parse(
            "
            # comment
            FORMAT=mjpg
            SIZE=3840x2160
            FPS=120
            V4L2_OUT=/dev/video12
            URB_COUNT=24
            URB_SIZE_KB=512
            ",
        )
        .unwrap();
        assert_eq!(cfg.format, Some(CaptureFormat::Mjpg));
        assert_eq!(cfg.size, Some((3840, 2160)));
        assert_eq!(cfg.fps, Some(120));
        assert_eq!(cfg.v4l2_out.as_deref(), Some("/dev/video12"));
        assert_eq!(cfg.urb_count, 24);
        assert_eq!(cfg.urb_size, 512 * 1024);

        let default_parsed = DaemonConfig::parse(&default_capture_conf_contents()).unwrap();
        assert_eq!(default_parsed, DaemonConfig::default());
    }

    #[test]
    fn choose_best_mode_adapts_to_bare_metal_vm_and_5g() {
        let modes = vec![
            mode(CaptureFormat::Nv12, 3840, 2160, &[60, 30]),
            mode(CaptureFormat::Nv12, 2560, 1440, &[60, 30]),
            mode(CaptureFormat::Nv12, 1920, 1080, &[120, 60]),
            mode(CaptureFormat::Mjpg, 3840, 2160, &[120, 60]),
        ];

        assert_eq!(
            choose_best_mode(&modes, None, None, None, Some(10000), false).unwrap(),
            (CaptureFormat::Nv12, 3840, 2160, 60)
        );
        assert_eq!(
            choose_best_mode(&modes, None, None, None, Some(10000), true).unwrap(),
            (CaptureFormat::Nv12, 2560, 1440, 60)
        );
        assert_eq!(
            choose_best_mode(&modes, None, None, None, Some(5000), false).unwrap(),
            (CaptureFormat::Nv12, 1920, 1080, 60)
        );
        assert_eq!(
            choose_best_mode(&modes, Some(CaptureFormat::Mjpg), None, Some(120), Some(10000), true)
                .unwrap(),
            (CaptureFormat::Mjpg, 3840, 2160, 120)
        );
    }

    #[test]
    fn find_loopback_device_ignores_usb_and_matches_virtual_label() {
        let root = std::env::temp_dir().join(format!("elgato-loopback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        let sys_v4l = root.join("sys/class/video4linux");
        let usb_dev = root.join("sys/bus/usb/devices/3-1");
        let virt_dev = root.join("sys/devices/virtual/video4linux/video10");
        let dev_dir = root.join("dev");

        fs::create_dir_all(sys_v4l.join("video0")).unwrap();
        fs::create_dir_all(sys_v4l.join("video10")).unwrap();
        fs::create_dir_all(&usb_dev).unwrap();
        fs::create_dir_all(&virt_dev).unwrap();
        fs::create_dir_all(&dev_dir).unwrap();

        fs::write(sys_v4l.join("video0/name"), "Elgato 4K X: Elgato 4K X\n").unwrap();
        fs::write(sys_v4l.join("video10/name"), format!("{BRIDGE_CARD_LABEL}\n")).unwrap();
        fs::write(dev_dir.join("video0"), "").unwrap();
        fs::write(dev_dir.join("video10"), "").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&usb_dev, sys_v4l.join("video0/device")).unwrap();
            std::os::unix::fs::symlink(&virt_dev, sys_v4l.join("video10/device")).unwrap();
            assert_eq!(
                find_loopback_device(&root.join("sys"), &dev_dir).as_deref(),
                Some(dev_dir.join("video10").to_string_lossy().as_ref())
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
