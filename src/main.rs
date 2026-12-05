//! Elgato 4K X/S Controller — USB control tool for Linux.
//!
//! A command-line utility for changing settings on the Elgato 4K X (UVC) and
//! 4K S (HID) capture cards.  Run `elgato4k --help` for usage information.

use std::fmt;

use elgato4k_linux::*;

/// Delay between consecutive setting changes to give the device time to process.
const SETTING_APPLY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

/// CLI-specific errors for argument parsing.
#[derive(Debug)]
enum CliError {
    /// Invalid CLI argument value.
    InvalidArgument {
        arg: &'static str,
        value: String,
        valid: &'static str,
    },
    /// A required CLI argument value is missing.
    MissingArgumentValue(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument { arg, value, valid } => {
                write!(f, "Invalid value '{}' for {}.\nValid values: {}", value, arg, valid)
            }
            Self::MissingArgumentValue(arg) => {
                write!(f, "{} requires a value", arg)
            }
        }
    }
}

impl std::error::Error for CliError {}

fn print_usage() {
    println!("Elgato 4K X/S Controller - USB Control Tool\n");
    println!("USAGE:");
    println!("    sudo elgato4k-linux [OPTIONS]\n");
    println!("OPTIONS:");
    println!("    --diagnose                  Inspect USB link and V4L2 formats without detaching drivers");
    println!("    --capture                   High-throughput USB bulk capture/bridge (4K X only)");
    println!("                                Options: --format <nv12|mjpg|yuyv|yu12|bgr3|p010>");
    println!("                                         --size <WxH> --fps <N>");
    println!("                                         --v4l2-out <DEV> | --raw-out <PATH|->");
    println!("                                         --duration <SECS> --frames <N>");
    println!("                                         --urb-count <N> --urb-size <BYTES>");
    println!("    --daemon                    Plug-and-play hotplug bridge to v4l2loopback (4K X)");
    println!("                                Options: --config <PATH> (default: /etc/elgato4k/capture.conf)");
    println!("                                         --format <auto|...> --size <auto|WxH> --fps <auto|N>");
    println!("                                         --v4l2-out <auto|DEV> --urb-count <N> --urb-size <BYTES>");
    println!("    --install                   Install udev, modprobe, v4l2loopback, and systemd auto-bridge");
    println!("    --uninstall                 Remove plug-and-play service, udev, and modprobe rules");
    println!("    --status                    Read current device settings");
    println!("    --firmware-version          Read firmware version\n");
    println!("    --hdmi-range <VALUE>        Set HDMI color range");
    println!("                                Values: auto, expand, shrink");
    println!("                                  auto   = match input source (recommended)");
    println!("                                  expand = limited (16-235) to full (0-255)");
    println!("                                  shrink = full (0-255) to limited (16-235)\n");
    println!("    --edid-source <VALUE>       Set EDID source selection");
    println!("                                Values: display, merged, internal");
    println!("                                  display  = passthrough monitor's EDID");
    println!("                                  merged   = combined EDID from all displays");
    println!("                                  internal = capture card's built-in EDID\n");
    println!("    --hdr-map <VALUE>           Set HDR tone mapping");
    println!("                                Values: on, off\n");
    println!("    --custom-edid <VALUE>       Set custom EDID preset (4K X only)");
    println!("                                Values: on, off");
    println!("                                Note: selects preset index, not file upload\n");
    println!("    --audio-input <VALUE>        Set audio input source (4K S only)");
    println!("                                Values: embedded, analog");
    println!("                                (embedded = HDMI audio, analog = line-in)\n");
    println!("    --video-scaler <VALUE>      Enable/disable video scaler (4K S only)");
    println!("                                Values: on, off\n");
    println!("    --usb-speed <VALUE>         Set USB speed mode (4K X only)");
    println!("                                Values: 5g, 10g");
    println!("                                WARNING: Device will disconnect and");
    println!("                                re-enumerate with a different PID\n");
    println!("    --help, -h                  Show this help message\n");
    println!("EXAMPLES:");
    println!("    sudo elgato4k-linux --status");
    println!("    sudo elgato4k-linux --firmware-version");
    println!("    sudo elgato4k-linux --hdr-map on");
    println!("    sudo elgato4k-linux --hdmi-range expand --hdr-map on");
    println!("    sudo elgato4k-linux --edid-source display --hdmi-range auto");
    println!("    sudo elgato4k-linux --custom-edid on");
    println!("    sudo elgato4k-linux --audio-input analog  # 4K S only");
    println!("    sudo elgato4k-linux --video-scaler on     # 4K S only");
    println!("    sudo elgato4k-linux --usb-speed 10g");
    println!("\nSUPPORTED DEVICES:");
    println!("    Elgato 4K X:");
    println!("      0fd9:009b  (10Gbps / SuperSpeed+)");
    println!("      0fd9:009c  (5Gbps / SuperSpeed)");
    println!("      0fd9:009d  (USB 2.0)");
    println!("    Elgato 4K S:");
    println!("      0fd9:00af  (USB 3.0)");
    println!("      0fd9:00ae  (USB 2.0)");
}

/// Check GitHub for a newer release. Returns silently on any failure.
fn check_for_update() {
    #[cfg(not(feature = "update-check"))]
    return;

    #[cfg(feature = "update-check")]
    {
        let current = env!("CARGO_PKG_VERSION");
        let url = "https://api.github.com/repos/13bm/elgato4k-linux/releases/latest";

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(3)))
            .build()
            .into();

        if let Some(latest) = agent.get(url)
            .header("User-Agent", "elgato4k-linux")
            .header("Accept", "application/vnd.github.v3+json")
            .call()
            .and_then(|resp| resp.into_body().read_to_string())
            .ok()
            .and_then(|body| extract_tag_name(&body))
            .filter(|v| is_newer(v, current))
        {
            println!("\nUpdate available: v{} -> v{}", current, latest);
            println!("   https://github.com/13bm/elgato4k-linux/releases/latest");
        }
    }
}

/// Extract version from `"tag_name":"vX.Y.Z"` in a JSON response body.
#[cfg(any(feature = "update-check", test))]
fn extract_tag_name(json: &str) -> Option<String> {
    let marker = "\"tag_name\":\"";
    let start = json.find(marker)? + marker.len();
    let end = json[start..].find('"')? + start;
    let tag = &json[start..end];
    Some(tag.strip_prefix('v').unwrap_or(tag).to_string())
}

/// Compare semver strings: is `latest` newer than `current`?
#[cfg(any(feature = "update-check", test))]
fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |v: &str| -> Vec<u32> {
        v.split('.').filter_map(|s| s.parse().ok()).collect()
    };
    let l = parse(latest);
    let c = parse(current);
    l > c
}

fn parse_size(value: &str) -> Result<(u16, u16), Box<dyn std::error::Error>> {
    let (w, h) = value
        .split_once('x')
        .or_else(|| value.split_once('X'))
        .ok_or_else(|| CliError::InvalidArgument {
            arg: "--size",
            value: value.to_string(),
            valid: "<WIDTH>x<HEIGHT> (e.g. 3840x2160)",
        })?;
    let width: u16 = w.parse().map_err(|_| CliError::InvalidArgument {
        arg: "--size",
        value: value.to_string(),
        valid: "<WIDTH>x<HEIGHT> (e.g. 3840x2160)",
    })?;
    let height: u16 = h.parse().map_err(|_| CliError::InvalidArgument {
        arg: "--size",
        value: value.to_string(),
        valid: "<WIDTH>x<HEIGHT> (e.g. 3840x2160)",
    })?;
    Ok((width, height))
}

fn parse_capture_options(args: &[String]) -> Result<CaptureOptions, Box<dyn std::error::Error>> {
    let mut opts = CaptureOptions::default();
    let mut has_output = false;
    let mut duration_explicit = false;
    let mut i = 1;

    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--capture" {
            i += 1;
            continue;
        }
        if i + 1 >= args.len() {
            return Err(CliError::MissingArgumentValue(arg.to_string()).into());
        }
        let val = &args[i + 1];
        match arg {
            "--format" => {
                opts.format = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--format",
                    value: val.clone(),
                    valid: CaptureFormat::VALID_VALUES,
                })?;
            }
            "--size" => {
                let (w, h) = parse_size(val)?;
                opts.width = w;
                opts.height = h;
            }
            "--fps" => {
                opts.fps = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--fps",
                    value: val.clone(),
                    valid: "positive integer (e.g. 30, 60, 120, 144)",
                })?;
            }
            "--v4l2-out" => {
                if has_output {
                    return Err("--v4l2-out and --raw-out are mutually exclusive".into());
                }
                opts.output = CaptureOutput::V4l2Loopback(val.clone());
                has_output = true;
            }
            "--raw-out" => {
                if has_output {
                    return Err("--v4l2-out and --raw-out are mutually exclusive".into());
                }
                opts.output = CaptureOutput::RawFile(val.clone());
                has_output = true;
            }
            "--duration" => {
                let secs: f64 = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--duration",
                    value: val.clone(),
                    valid: "positive number of seconds",
                })?;
                if !secs.is_finite() || secs <= 0.0 {
                    return Err(CliError::InvalidArgument {
                        arg: "--duration",
                        value: val.clone(),
                        valid: "positive number of seconds",
                    }
                    .into());
                }
                opts.duration = Some(std::time::Duration::from_secs_f64(secs));
                duration_explicit = true;
            }
            "--frames" => {
                let count: u64 = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--frames",
                    value: val.clone(),
                    valid: "positive integer",
                })?;
                if count == 0 {
                    return Err(CliError::InvalidArgument {
                        arg: "--frames",
                        value: val.clone(),
                        valid: "positive integer",
                    }
                    .into());
                }
                opts.max_frames = Some(count);
            }
            "--urb-count" => {
                opts.urb_count = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--urb-count",
                    value: val.clone(),
                    valid: "positive integer (default: 16)",
                })?;
            }
            "--urb-size" => {
                opts.urb_size = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--urb-size",
                    value: val.clone(),
                    valid: "byte count >= 16384 (default: 262144)",
                })?;
            }
            _ => {
                return Err(format!("--capture cannot be combined with '{arg}'").into());
            }
        }
        i += 2;
    }

    if (has_output || opts.max_frames.is_some()) && !duration_explicit {
        opts.duration = None;
    }
    Ok(opts)
}

fn parse_daemon_args(
    args: &[String],
) -> Result<(Option<std::path::PathBuf>, DaemonConfig), Box<dyn std::error::Error>> {
    let mut config_path: Option<std::path::PathBuf> = None;
    let mut overrides = DaemonConfig::default();
    let mut i = 1;

    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--daemon" {
            i += 1;
            continue;
        }
        if i + 1 >= args.len() {
            return Err(CliError::MissingArgumentValue(arg.to_string()).into());
        }
        let val = &args[i + 1];
        match arg {
            "--config" => {
                config_path = Some(std::path::PathBuf::from(val));
            }
            "--format" => {
                overrides.format = if val.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    Some(val.parse().map_err(|_| CliError::InvalidArgument {
                        arg: "--format",
                        value: val.clone(),
                        valid: CaptureFormat::VALID_VALUES,
                    })?)
                };
            }
            "--size" => {
                overrides.size = if val.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    Some(parse_size(val)?)
                };
            }
            "--fps" => {
                overrides.fps = if val.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    let fps: u32 = val.parse().map_err(|_| CliError::InvalidArgument {
                        arg: "--fps",
                        value: val.clone(),
                        valid: "auto or positive integer (e.g. 30, 60, 120, 144)",
                    })?;
                    if fps == 0 {
                        return Err(CliError::InvalidArgument {
                            arg: "--fps",
                            value: val.clone(),
                            valid: "auto or positive integer (e.g. 30, 60, 120, 144)",
                        }
                        .into());
                    }
                    Some(fps)
                };
            }
            "--v4l2-out" => {
                overrides.v4l2_out = if val.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    Some(val.clone())
                };
            }
            "--urb-count" => {
                overrides.urb_count = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--urb-count",
                    value: val.clone(),
                    valid: "positive integer (default: 16)",
                })?;
            }
            "--urb-size" => {
                overrides.urb_size = val.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--urb-size",
                    value: val.clone(),
                    valid: "byte count >= 16384 (default: 262144)",
                })?;
            }
            _ => {
                return Err(format!("--daemon cannot be combined with '{arg}'").into());
            }
        }
        i += 2;
    }

    Ok((config_path, overrides))
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();

    if args.len() < 2 || args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(());
    }

    // Speed changes invalidate the USB handle; do not silently skip other
    // options or send subsequent settings to the disconnected device.
    if args.iter().any(|a| a == "--usb-speed") && args.len() != 3 {
        return Err("--usb-speed must be used alone; apply other settings before switching speed".into());
    }
    if args.iter().any(|a| a == "--diagnose") {
        if args.len() != 2 {
            return Err("--diagnose must be used alone".into());
        }
        diagnose_capture()?;
        return Ok(());
    }
    if args.iter().any(|a| a == "--install") {
        if args.len() != 2 {
            return Err("--install must be used alone".into());
        }
        install_plug_and_play()?;
        return Ok(());
    }
    if args.iter().any(|a| a == "--uninstall") {
        if args.len() != 2 {
            return Err("--uninstall must be used alone".into());
        }
        uninstall_plug_and_play()?;
        return Ok(());
    }
    if args.iter().any(|a| a == "--daemon") {
        let (config_path, overrides) = parse_daemon_args(&args)?;
        run_daemon(config_path.as_deref(), &overrides)?;
        return Ok(());
    }
    if args.iter().any(|a| a == "--capture") {
        let opts = parse_capture_options(&args)?;
        run_capture(&opts)?;
        return Ok(());
    }

    let device = ElgatoDevice::open()?;

    // Handle flags that don't require a value
    if args.iter().any(|a| a == "--status") {
        println!("Reading current settings from {} (PID: 0x{:04x})...\n", device.model(), device.pid());
        print!("{}", device.read_status()?);
        return Ok(());
    }

    if args.iter().any(|a| a == "--firmware-version") {
        println!("Firmware version: {}", device.read_firmware_version()?);
        return Ok(());
    }

    let mut i = 1;
    let mut settings_applied = false;

    while i < args.len() {
        let arg = &args[i];

        if i + 1 >= args.len() {
            return Err(CliError::MissingArgumentValue(arg.clone()).into());
        }

        let value = &args[i + 1];

        match arg.as_str() {
            "--hdmi-range" => {
                let range: EdidRangePolicy = value.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--hdmi-range",
                    value: value.clone(),
                    valid: EdidRangePolicy::VALID_VALUES,
                })?;
                println!("Setting HDMI color range to {}", range);
                device.set_hdmi_range(range)?;
                settings_applied = true;
            }
            "--edid-source" => {
                let source: EdidSource = value.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--edid-source",
                    value: value.clone(),
                    valid: EdidSource::VALID_VALUES,
                })?;
                println!("Setting EDID source to {}", source);
                device.set_edid_source(source)?;
                settings_applied = true;
            }
            "--hdr-map" => {
                let mode: HdrToneMapping = value.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--hdr-map",
                    value: value.clone(),
                    valid: HdrToneMapping::VALID_VALUES,
                })?;
                println!("Setting HDR tone mapping to {}", mode);
                device.set_hdr_mapping(mode)?;
                settings_applied = true;
            }
            "--custom-edid" => {
                let mode: CustomEdidMode = value.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--custom-edid",
                    value: value.clone(),
                    valid: CustomEdidMode::VALID_VALUES,
                })?;
                println!("Setting custom EDID to {}", mode);
                device.set_custom_edid(mode)?;
                settings_applied = true;
            }
            "--audio-input" => {
                let input: AudioInput = value.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--audio-input",
                    value: value.clone(),
                    valid: AudioInput::VALID_VALUES,
                })?;
                println!("Setting audio input to {}", input);
                device.set_audio_input(input)?;
                settings_applied = true;
            }
            "--video-scaler" => {
                let scaler: VideoScaler = value.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--video-scaler",
                    value: value.clone(),
                    valid: VideoScaler::VALID_VALUES,
                })?;
                println!("Setting video scaler to {}", scaler);
                device.set_video_scaler(scaler)?;
                settings_applied = true;
            }
            "--usb-speed" => {
                let speed: UsbSpeed = value.parse().map_err(|_| CliError::InvalidArgument {
                    arg: "--usb-speed",
                    value: value.clone(),
                    valid: UsbSpeed::VALID_VALUES,
                })?;
                println!("Setting USB speed to {}", speed);
                println!("WARNING: Device will disconnect and re-enumerate with a different PID!");
                device.set_usb_speed(speed)?;
                settings_applied = true;
            }
            _ => {
                eprintln!("Error: Unknown option '{}'", arg);
                print_usage();
                return Err("Unknown option".into());
            }
        }

        i += 2;
        // Delay between consecutive settings, but not after the last one
        if i < args.len() {
            std::thread::sleep(SETTING_APPLY_DELAY);
        }
    }

    if settings_applied {
        println!("\nAll settings applied successfully!");
    } else {
        println!("No settings were changed.");
    }

    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let result = run();
    check_for_update();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_tag_with_v_prefix() {
        let json = r#"{"tag_name":"v0.3.0","name":"v0.3.0"}"#;
        assert_eq!(extract_tag_name(json), Some("0.3.0".to_string()));
    }

    #[test]
    fn extract_tag_without_v_prefix() {
        let json = r#"{"tag_name":"0.3.0","name":"0.3.0"}"#;
        assert_eq!(extract_tag_name(json), Some("0.3.0".to_string()));
    }

    #[test]
    fn extract_tag_missing() {
        let json = r#"{"name":"v0.3.0"}"#;
        assert_eq!(extract_tag_name(json), None);
    }

    #[test]
    fn newer_version() {
        assert!(is_newer("0.3.0", "0.2.0"));
        assert!(is_newer("0.2.1", "0.2.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
    }

    #[test]
    fn same_version() {
        assert!(!is_newer("0.2.0", "0.2.0"));
    }

    #[test]
    fn older_version() {
        assert!(!is_newer("0.1.0", "0.2.0"));
    }
}
