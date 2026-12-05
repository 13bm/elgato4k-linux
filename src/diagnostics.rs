//! Read-only Linux capture diagnostics. Never opens or claims a USB interface.

use std::{fs, io, path::Path, process::Command};

fn attribute(path: &Path, name: &str) -> Option<String> {
    fs::read_to_string(path.join(name))
        .ok()
        .map(|s| s.trim().to_owned())
}

fn link_advice(speed: Option<&str>) -> &'static str {
    match speed.and_then(|s| s.parse::<u32>().ok()) {
        Some(10000..) => {
            "10Gbps link established. Choose a format/frame rate advertised by V4L2; this does not verify capture throughput."
        }
        Some(5000..=9999) => {
            "Link is limited to 5Gbps. For full bandwidth use a 10Gbps USB port and cable, preferably without a hub. If the card is in 5g mode, close capture apps and run --usb-speed 10g."
        }
        Some(1..=4999) => {
            "USB link is below SuperSpeed. Check the cable, port and hubs before selecting high-bandwidth capture modes."
        }
        _ => "Negotiated speed is unknown; do not infer throughput from the product ID.",
    }
}

/// Print negotiated USB speeds and the V4L2 formats exposed for each 4K X.
/// Requires Linux sysfs; installing v4l-utils enables format enumeration.
pub fn diagnose_capture() -> io::Result<()> {
    if !cfg!(target_os = "linux") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--diagnose must run on the Linux capture host",
        ));
    }
    if let Ok(kernel) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        println!("Kernel: {}", kernel.trim());
    }
    let report = inspect_sysfs(Path::new("/sys"))?;
    print!("{}", report.text);
    for node in report.video_nodes {
        println!("\nAdvertised formats for {node}:");
        match Command::new("v4l2-ctl")
            .args(["--device", &node, "--list-formats-ext"])
            .output()
        {
            Ok(output) => {
                print!("{}", String::from_utf8_lossy(&output.stdout));
                if !output.status.success() {
                    eprintln!(
                        "v4l2-ctl failed for {node}: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
            Err(error) => eprintln!(
                "Cannot enumerate {node}: {error}. Install v4l-utils and run v4l2-ctl --device {node} --list-formats-ext."
            ),
        }
    }
    Ok(())
}

struct Report {
    text: String,
    video_nodes: Vec<String>,
}

pub(crate) fn detect_hypervisor(sys_root: &Path) -> Option<String> {
    let vendor = attribute(&sys_root.join("class/dmi/id"), "sys_vendor")?;
    if vendor.contains("VMware") || vendor.contains("QEMU") || vendor.contains("VirtualBox") {
        Some(vendor)
    } else {
        None
    }
}

pub(crate) fn read_4kx_link_speed_mbps(sys_root: &Path) -> Option<u32> {
    let devices = fs::read_dir(sys_root.join("bus/usb/devices")).ok()?;
    for entry in devices.flatten() {
        let path = entry.path();
        if attribute(&path, "idVendor").as_deref() != Some("0fd9") {
            continue;
        }
        let pid = attribute(&path, "idProduct").unwrap_or_default();
        if matches!(pid.as_str(), "009b" | "009c" | "009d")
            && let Some(speed) = attribute(&path, "speed").and_then(|s| s.parse::<u32>().ok())
        {
            return Some(speed);
        }
    }
    None
}

fn inspect_sysfs(root: &Path) -> io::Result<Report> {
    use std::fmt::Write;
    let mut report = Report {
        text: String::new(),
        video_nodes: Vec::new(),
    };
    let mut found = false;
    let mut devices: Vec<_> =
        fs::read_dir(root.join("bus/usb/devices"))?.collect::<Result<_, _>>()?;
    devices.sort_by_key(|entry| entry.file_name());
    for entry in devices {
        let path = entry.path();
        if attribute(&path, "idVendor").as_deref() != Some("0fd9") {
            continue;
        }
        let pid = attribute(&path, "idProduct").unwrap_or_default();
        let mode = match pid.as_str() {
            "009b" => "10g",
            "009c" => "5g",
            "009d" => "USB 2.0",
            _ => continue,
        };
        found = true;
        let speed = attribute(&path, "speed");
        writeln!(
            report.text,
            "\n4K X at {} (0fd9:{pid}, PID mode: {mode})",
            entry.file_name().to_string_lossy()
        )
        .unwrap();
        writeln!(
            report.text,
            "Negotiated USB speed: {} Mbps\n{}",
            speed.as_deref().unwrap_or("unknown"),
            link_advice(speed.as_deref())
        )
        .unwrap();
        let usb_path = fs::canonicalize(&path)?;
        let start_count = report.video_nodes.len();
        if let Ok(nodes) = fs::read_dir(root.join("class/video4linux")) {
            for node in nodes {
                let node = node?;
                // Component-aware ancestry avoids matching another card (e.g. 1-10 vs 1-1).
                if fs::canonicalize(node.path().join("device"))
                    .is_ok_and(|p| p.starts_with(&usb_path))
                {
                    let name = node.file_name().to_string_lossy().into_owned();
                    if name
                        .strip_prefix("video")
                        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    {
                        writeln!(report.text, "Video node: /dev/{name}").unwrap();
                        report.video_nodes.push(format!("/dev/{name}"));
                    }
                }
            }
        }
        if report.video_nodes.len() == start_count {
            writeln!(report.text, "No V4L2 nodes found. Check uvcvideo binding and kernel USB logs (journalctl -k -b).").unwrap();
        }
    }
    if !found {
        writeln!(report.text, "No enumerated 4K X found. Check power/cable and journalctl -k -b for USB enumeration failures.").unwrap();
    }
    if let Some(nodrop) = attribute(&root.join("module/uvcvideo/parameters"), "nodrop") {
        if nodrop == "1" {
            writeln!(
                report.text,
                "\nWarning: uvcvideo nodrop=1 is active. Incomplete/error-flagged startup frames are forwarded to OBS/V4L2 and can break MJPEG decoding. Test with: echo 0 | sudo tee /sys/module/uvcvideo/parameters/nodrop"
            )
            .unwrap();
        } else {
            writeln!(report.text, "\nuvcvideo nodrop={nodrop}").unwrap();
        }
    }
    if let Some(vendor) = detect_hypervisor(root) {
        writeln!(
            report.text,
            "Hypervisor detected ({vendor}): USB passthrough proxies limit bulk throughput (e.g. VMware ~530 MiB/s < 712 MiB/s needed for 4K60 NV12) and may reorder concurrent URBs."
        )
        .unwrap();
    }
    writeln!(
        report.text,
        "\nNote: Linux uvcvideo allocates 5x16 KiB bulk URBs (80 KiB in flight) for 0fd9:009b, which bottlenecks high-bandwidth uncompressed modes. Use `sudo elgato4k-linux --capture --format nv12 --size 3840x2160 --fps 60` to benchmark or `--v4l2-out /dev/video10` with v4l2loopback.\nFor 10g enumeration hangs, use a kernel containing upstream commit 2740ac33c87b (USB_QUIRK_NO_BOS for 0fd9:009b). The boot flag usbcore.quirks=0fd9:009b:o is NOT this fix.\nSee docs/CAPTURE.md for format selection and capture verification."
    )
    .unwrap();
    report.video_nodes.sort();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_advice_uses_negotiated_speed_and_handles_unknown() {
        assert!(link_advice(Some("10000")).contains("10Gbps link established"));
        assert!(link_advice(Some("5000")).contains("limited to 5Gbps"));
        assert!(link_advice(Some("480")).contains("below SuperSpeed"));
        for value in [None, Some("garbage"), Some("0")] {
            assert!(link_advice(value).contains("unknown"));
        }
    }

    #[test]
    fn sysfs_reports_actual_speed_even_for_10g_pid() {
        let root = std::env::temp_dir().join(format!("elgato-diagnostics-{}", std::process::id()));
        let device = root.join("bus/usb/devices/1-1");
        fs::create_dir_all(&device).unwrap();
        fs::write(device.join("idVendor"), "0fd9\n").unwrap();
        fs::write(device.join("idProduct"), "009b\n").unwrap();
        fs::write(device.join("speed"), "5000\n").unwrap();
        let report = inspect_sysfs(&root).unwrap();
        assert!(report.text.contains("PID mode: 10g"));
        assert!(report.text.contains("limited to 5Gbps"));
        assert!(report.text.contains("No V4L2 nodes"));
        #[cfg(unix)]
        {
            let video0 = root.join("class/video4linux/video0");
            let video1 = root.join("class/video4linux/video1");
            let other_device = root.join("bus/usb/devices/1-10");
            fs::create_dir_all(&video0).unwrap();
            fs::create_dir_all(&video1).unwrap();
            fs::create_dir_all(device.join("1-1:1.0")).unwrap();
            fs::create_dir_all(&other_device).unwrap();
            std::os::unix::fs::symlink(device.join("1-1:1.0"), video0.join("device")).unwrap();
            std::os::unix::fs::symlink(&other_device, video1.join("device")).unwrap();
            assert_eq!(
                inspect_sysfs(&root).unwrap().video_nodes,
                vec!["/dev/video0"]
            );
        }
        fs::write(device.join("idProduct"), "00af\n").unwrap();
        assert!(
            inspect_sysfs(&root)
                .unwrap()
                .text
                .contains("No enumerated 4K X")
        );
        fs::create_dir_all(root.join("module/uvcvideo/parameters")).unwrap();
        fs::write(root.join("module/uvcvideo/parameters/nodrop"), "1\n").unwrap();
        fs::create_dir_all(root.join("class/dmi/id")).unwrap();
        fs::write(root.join("class/dmi/id/sys_vendor"), "VMware, Inc.\n").unwrap();
        let diag = inspect_sysfs(&root).unwrap().text;
        assert!(diag.contains("nodrop=1 is active"));
        assert!(diag.contains("Hypervisor detected (VMware, Inc.)"));
        fs::remove_dir_all(root).unwrap();
    }
}
