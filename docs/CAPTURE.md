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

## 4. Verify real streaming

Replace `/dev/videoN` with a capture node from diagnostics. Close OBS first.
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

The fork's automated tests cover diagnostic speed classification, sysfs device
filtering and CLI rejection of settings combined with a disruptive speed switch.
Actual 4K X capture, HDR and sustained high-frame-rate performance still require
testing on a Linux host with the physical card.
