# Getting full bandwidth from 4K X on Linux

This program controls settings. The kernel's `uvcvideo` driver exposes capture
formats, and OBS/FFmpeg records them. Settings cannot unlock modes that the
hardware, firmware, USB link or recording application does not support.

## 1. Diagnose on the capture host

Install `v4l-utils` using your distribution's package manager, then run:

```bash
elgato4k-linux --diagnose
uname -r
journalctl -k -b
```

Diagnostics does not claim USB interfaces, detach drivers, change settings, or
start a stream. It reports every enumerated 4K X, its negotiated sysfs speed and
associated video nodes, then asks `v4l2-ctl` for advertised formats. Metadata
nodes may have no video formats. Missing `v4l2-ctl` or permission errors are
reported separately; a successful diagnostic command is not a capture test.

## 2. Fix enumeration and negotiate 10Gbps

The 4K X can hang when Linux requests its BOS descriptor at SuperSpeed Plus.
Use a distribution kernel containing upstream commit
[`2740ac33c87b`](https://git.zx2c4.com/linux-rng/commit/?id=2740ac33c87b3d0dfa022efd6ba04c6261b1abbd),
which implements `USB_QUIRK_NO_BOS` and applies it to `0fd9:009b`. Distribution
backports vary, so the version string alone does not establish support.

The old README's `usbcore.quirks=0fd9:009b:o` advice was incorrect:
[`o` means slow hub reset](https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/core/quirks.c).
It does not skip BOS requests. Remove that entry if you added it for this reason
(preserve unrelated entries), and update your bootloader using your distribution's
instructions. Install a fixed kernel and boot it before switching to 10g.

Connect directly to a USB 3.2 Gen 2 port with a 10Gbps-capable cable. Close capture
software and switch modes as a standalone operation:

```bash
sudo elgato4k-linux --usb-speed 10g
# After the device disconnects and reconnects:
elgato4k-linux --diagnose
```

Look for `10000 Mbps`, not just PID `009b`. Re-select the video device in OBS if
its node changed. A switch request/ACK alone does not verify the new connection.
If the device disappears, inspect the kernel logs and verify the kernel fix;
this userspace tool cannot control a device that failed USB enumeration.

## 3. Select the right capture format

Elgato's [format specifications](https://help.elgato.com/hc/en-us/articles/23479175821069-Elgato-Game-Capture-4K-X-Supported-Resolutions-and-Frame-Rates)
distinguish HDMI passthrough from USB capture. For example, 4K60 uncompressed
NV12/I420 needs 10Gbps; 4K120/144 uses MJPEG. P010 10-bit capture at 4K is limited
to 30fps. These are hardware specifications, not a promise that every Linux
kernel/application exposes every mode. Use the actual V4L2 enumeration.

In OBS, select the 4K X Video Capture Device (V4L2), choose a listed pixel format,
resolution and frame rate explicitly, and match the desired output FPS in OBS's
video settings. A 60fps OBS output cannot record 120 distinct frames per second.
For native HDR, both the input format and the application's entire recording
pipeline must support 10-bit HDR; `--hdr-map on` converts HDR to SDR instead.
Do not change EDID/color range indiscriminately to increase bandwidth.

For a black capture with working passthrough, check whether the source uses
Display Stream Compression (DSC): 4K X cannot capture DSC signals. Select a
source timing that does not require DSC. EDID passthrough can advertise display
modes that are unsuitable for capture; use a compatible input timing and check
the manufacturer's input/capture matrix.

## 4. Bypass `uvcvideo` Bulk URB limits with `--capture`

The 4K X (`0fd9:009b`) streams over a USB 3.2 Bulk IN endpoint (`0x82`) and reports `dwMaxPayloadTransferSize = 16384`. Linux's `uvcvideo` driver allocates only 5 URB buffers of 16 KiB (`80 KiB` in flight), which chokes high-bandwidth modes (`1440p60 NV12`, `4K30/4K60 NV12`, `4K30 P010`) whenever host/controller or VM latency rises, overflowing the card's FIFO (`ERR` bit `0x40`) and wedging the endpoint.

`elgato4k-linux --capture` streams directly from `EP 0x82` with large async Bulk URBs (default `16 x 256 KiB` = `4 MiB` in flight), strips 12-byte UVC headers, drops error-flagged/incomplete startup frames, and resets the USB configuration cleanly on exit without triggering a bus reset.

### Plug-and-Play installation (`systemd` + `udev` + `v4l2loopback`)

Install `v4l2loopback-dkms` (and kernel headers if required by your distribution), then run `--install` once:

```bash
# Arch / CachyOS
sudo pacman -S v4l2loopback-dkms linux-headers
sudo elgato4k-linux --install
```

This sets up:
- `/etc/modprobe.d/elgato4k.conf` (`options uvcvideo nodrop=0` and `options v4l2loopback video_nr=10 card_label="Elgato 4K X (Bridge)" exclusive_caps=1`)
- `/etc/modules-load.d/elgato4k.conf` (`v4l2loopback` loaded on boot)
- `/etc/udev/rules.d/99-elgato4k.rules` (non-root USB permissions + hotplug trigger)
- `/etc/elgato4k/capture.conf` (`FORMAT=auto`, `SIZE=auto`, `FPS=auto` — picks `4K60 NV12` on bare-metal 10Gbps, `1440p60 NV12` in 10Gbps VMs, `1080p60 NV12` on 5Gbps)
- `/etc/systemd/system/elgato4k-capture.service` (auto-starts `elgato4k-linux --daemon`, reconnects automatically across unplug/replug)

In OBS Studio, select **Video Capture Device (V4L2)** -> **Elgato 4K X (Bridge)** (`/dev/video10`). To override the resolution/format (for example `4K120 MJPG`), edit `/etc/elgato4k/capture.conf` and run `sudo systemctl restart elgato4k-capture`. Remove everything anytime with `sudo elgato4k-linux --uninstall`.

### Manual `--capture` CLI usage

```bash
# Verify sustained bandwidth & complete frames without disk I/O
sudo elgato4k-linux --capture --format nv12 --size 3840x2160 --fps 30 --duration 5
sudo elgato4k-linux --capture --format mjpg --size 3840x2160 --fps 120 --duration 5

# Bridge to OBS Studio via v4l2loopback
sudo modprobe v4l2loopback video_nr=10 card_label="Elgato 4K X (Bridge)" exclusive_caps=1
sudo elgato4k-linux --capture --format nv12 --size 2560x1440 --fps 60 --v4l2-out /dev/video10

# Or pipe raw frames to FFmpeg / mpv
sudo elgato4k-linux --capture --format mjpg --size 3840x2160 --fps 60 --raw-out - | ffplay -f mjpeg -
```

### Additional Linux driver notes

- **OBS MJPEG decoder failure on first frame (`nodrop=1`):** Linux `uvcvideo` defaults to `nodrop=1`, forwarding incomplete/error-flagged startup packets to V4L2 consumers so OBS's MJPEG decoder fails on frame 0. If using `uvcvideo` directly, set:
  ```bash
  echo 0 | sudo tee /sys/module/uvcvideo/parameters/nodrop
  # Persistent: echo "options uvcvideo nodrop=0" | sudo tee /etc/modprobe.d/elgato4k.conf
  ```
- **OBS `P010` marked unavailable:** OBS's `linux-v4l2` input plugin does not map `V4L2_PIX_FMT_P010`. Use `NV12` or `MJPG` for OBS, or `--capture --format p010 --raw-out -` piped to FFmpeg.
- **Virtual machines (VMware USB passthrough):** Hypervisor USB proxies cap bulk throughput (measured ~515–532 MiB/s on VMware Workstation 17.6.1, below the ~712 MiB/s required for `4K60 NV12` / `4K30 P010`) and can reorder concurrent `uvcvideo` URBs. Full `4K60 NV12` requires bare-metal Linux or PCIe USB controller passthrough; `1440p60 NV12`, `4K30 NV12`, `1080p120 NV12`, and `4K60/120 MJPG` fit within VM passthrough bandwidth when using `--capture`.

## 5. Verify real streaming with `v4l2-ctl`

Replace `/dev/videoN` with a capture node from diagnostics (or your `v4l2loopback` node). Close OBS first.
Only request combinations that appear in `--list-formats-ext`:

```bash
# Example: uncompressed 4K60, if NV12 at this rate is advertised
v4l2-ctl --device /dev/videoN \
  --set-fmt-video=width=3840,height=2160,pixelformat=NV12 --set-parm=60 \
  --get-fmt-video --get-parm \
  --stream-mmap=4 --stream-count=600 --stream-to=/dev/null --verbose
```

Check the returned format/rate for driver substitutions and the measured stream
FPS for drops. Discarding frames tests capture delivery, not encoder or disk
performance. Then verify a recording in OBS and inspect its dropped/skipped
frame statistics. For 4K120/144, choose MJPG only if advertised and test the
corresponding rate. MJPEG decoding can itself become a CPU bottleneck.

If the target mode is absent or fails, retain diagnostics, the requested versus
returned mode/rate, kernel logs, firmware version (`--firmware-version` while
capture apps are closed), and OBS version. These distinguish a USB/kernel
problem from firmware, source timing, decoder, encoder or storage limits.

## Validation status

Automated unit tests cover UVC descriptor parsing, frame header stripping and
error-frame dropping, V4L2 output format struct encoding, diagnostic speed/sysfs
checks, and CLI argument validation. Physical 4K X hardware tests in a CachyOS
VMware guest verified `--capture` at `1080p60/120 NV12`, `1440p60 NV12`, `4K30 NV12`,
`4K30 P010`, and `4K60/120/144 MJPG` (with `4K60 NV12` reaching the ~532 MiB/s
VMware USB passthrough ceiling; bare-metal Windows verified 60 fps `4K60 NV12`
and 120 fps `4K120 MJPG` on the same physical hardware).
