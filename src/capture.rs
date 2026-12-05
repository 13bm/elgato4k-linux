//! High-throughput USB Bulk UVC capture engine for the Elgato 4K X.
//!
//! Linux's `uvcvideo` kernel driver allocates only 5 URB buffers of
//! `dwMaxPayloadTransferSize` (16 KiB = 80 KiB in flight) for Bulk endpoints.
//! Under host/controller or VM passthrough latency, 80 KiB in flight starves
//! high-bandwidth modes (e.g. 1440p60, 4K30/4K60 NV12), overflowing the 4K X's
//! internal FIFO and wedging the streaming endpoint.
//!
//! This module streams directly from the 4K X Bulk IN endpoint (`0x82`) using
//! large async `libusb` Bulk transfers (default 16 x 256 KiB = 4 MiB in flight),
//! strips 12-byte UVC payload headers, drops error-flagged/incomplete frames,
//! and writes clean frames to a `v4l2loopback` device, raw output/stdout, or a
//! benchmark sink.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::raw::{c_int, c_uchar, c_void};
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use rusb::ffi;
use rusb::{Context, Device, DeviceHandle, Direction, TransferType, UsbContext};

use crate::error::ElgatoError;
use crate::protocol::{PIDS_4KX, USB_TIMEOUT, VENDOR_ID};

/// Default number of concurrent async bulk URBs in flight.
pub const DEFAULT_URB_COUNT: usize = 16;
/// Default size of each async bulk URB in bytes (256 KiB).
pub const DEFAULT_URB_SIZE: usize = 256 * 1024;
/// UVC VideoStreaming class-specific requests.
const UVC_SET_CUR: u8 = 0x01;
const UVC_GET_CUR: u8 = 0x81;
const UVC_REQUEST_OUT: u8 = 0x21;
const UVC_REQUEST_IN: u8 = 0xA1;
const VS_PROBE_CONTROL: u16 = 0x0100;
const VS_COMMIT_CONTROL: u16 = 0x0200;
/// Timeout per async bulk URB in milliseconds (high enough for >1s mode locks).
const BULK_URB_TIMEOUT_MS: u32 = 3000;
/// Maximum allowed frame buffer size (64 MiB safety cap against malformed headers).
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Pixel format & UVC descriptor model
// ---------------------------------------------------------------------------

/// Capture pixel formats supported by the Elgato 4K X.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureFormat {
    Nv12,
    Mjpg,
    Yuyv,
    Yu12,
    Bgr3,
    P010,
}

impl CaptureFormat {
    pub const VALID_VALUES: &str = "nv12, mjpg, yuyv, yu12, bgr3, p010";

    /// FourCC code used by V4L2 (`VIDIOC_S_FMT`).
    pub fn fourcc(self) -> u32 {
        match self {
            Self::Nv12 => u32::from_le_bytes(*b"NV12"),
            Self::Mjpg => u32::from_le_bytes(*b"MJPG"),
            Self::Yuyv => u32::from_le_bytes(*b"YUYV"),
            Self::Yu12 => u32::from_le_bytes(*b"YU12"),
            Self::Bgr3 => u32::from_le_bytes(*b"BGR3"),
            Self::P010 => u32::from_le_bytes(*b"P010"),
        }
    }

    /// Expected uncompressed byte size for a single frame, or `None` for MJPEG.
    pub fn expected_frame_bytes(self, width: u16, height: u16) -> Option<usize> {
        let pixels = (width as usize) * (height as usize);
        match self {
            Self::Nv12 | Self::Yu12 => Some(pixels * 3 / 2),
            Self::Yuyv => Some(pixels * 2),
            Self::Bgr3 | Self::P010 => Some(pixels * 3),
            Self::Mjpg => None,
        }
    }

    /// V4L2 `bytesperline` value for `VIDIOC_S_FMT`.
    pub fn bytes_per_line(self, width: u16) -> u32 {
        let w = width as u32;
        match self {
            Self::Nv12 | Self::Yu12 => w,
            Self::Yuyv | Self::P010 => w * 2,
            Self::Bgr3 => w * 3,
            Self::Mjpg => 0,
        }
    }

    /// Match a 16-byte UVC `guidFormat` field to a known uncompressed format.
    fn from_uvc_guid(guid: &[u8]) -> Option<Self> {
        if guid.len() != 16 {
            return None;
        }
        // Standard USB Video Class suffix: -0000-0010-8000-00aa00389b71
        const UVC_SUFFIX: [u8; 12] = [
            0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
        ];
        // DirectShow BGR24 GUID: {e436eb7d-524f-11ce-9f53-0020af0ba770}
        const BGR3_GUID: [u8; 16] = [
            0x7d, 0xeb, 0x36, 0xe4, 0x4f, 0x52, 0xce, 0x11, 0x9f, 0x53, 0x00, 0x20, 0xaf, 0x0b,
            0xa7, 0x70,
        ];
        if guid == BGR3_GUID {
            return Some(Self::Bgr3);
        }
        if guid[4..] == UVC_SUFFIX {
            return match &guid[..4] {
                b"NV12" => Some(Self::Nv12),
                b"YUY2" => Some(Self::Yuyv),
                b"I420" => Some(Self::Yu12),
                b"P010" => Some(Self::P010),
                _ => None,
            };
        }
        None
    }
}

impl fmt::Display for CaptureFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nv12 => write!(f, "NV12"),
            Self::Mjpg => write!(f, "MJPG"),
            Self::Yuyv => write!(f, "YUYV"),
            Self::Yu12 => write!(f, "YU12"),
            Self::Bgr3 => write!(f, "BGR3"),
            Self::P010 => write!(f, "P010"),
        }
    }
}

impl FromStr for CaptureFormat {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "nv12" => Ok(Self::Nv12),
            "mjpg" | "mjpeg" => Ok(Self::Mjpg),
            "yuyv" | "yuy2" => Ok(Self::Yuyv),
            "yu12" | "i420" => Ok(Self::Yu12),
            "bgr3" | "bgr24" => Ok(Self::Bgr3),
            "p010" => Ok(Self::P010),
            _ => Err(()),
        }
    }
}

/// A single `(format, resolution, frame_intervals)` entry parsed from UVC descriptors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvcVideoMode {
    pub format: CaptureFormat,
    pub format_index: u8,
    pub frame_index: u8,
    pub width: u16,
    pub height: u16,
    pub max_frame_bytes: u32,
    pub intervals_100ns: Vec<u32>,
}

/// Parse UVC VideoStreaming class-specific descriptors (`CS_INTERFACE = 0x24`).
pub fn parse_vs_descriptors(extra: &[u8]) -> Vec<UvcVideoMode> {
    let mut modes = Vec::new();
    let mut current_format: Option<(CaptureFormat, u8)> = None;
    let mut offset = 0;

    while offset + 2 <= extra.len() {
        let len = extra[offset] as usize;
        if len < 3 || offset + len > extra.len() {
            break;
        }
        let desc = &extra[offset..offset + len];
        offset += len;

        // CS_INTERFACE = 0x24
        if desc[1] != 0x24 {
            continue;
        }

        match desc[2] {
            // VS_FORMAT_UNCOMPRESSED
            0x04 if len >= 21 => {
                let fmt_idx = desc[3];
                current_format = CaptureFormat::from_uvc_guid(&desc[5..21]).map(|f| (f, fmt_idx));
            }
            // VS_FORMAT_MJPEG
            0x06 if len >= 5 => {
                current_format = Some((CaptureFormat::Mjpg, desc[3]));
            }
            // VS_FRAME_UNCOMPRESSED (0x05) or VS_FRAME_MJPEG (0x07)
            0x05 | 0x07 if len >= 26 => {
                let Some((format, format_index)) = current_format else {
                    continue;
                };
                let frame_index = desc[3];
                let width = u16::from_le_bytes([desc[5], desc[6]]);
                let height = u16::from_le_bytes([desc[7], desc[8]]);
                let max_frame_bytes =
                    u32::from_le_bytes([desc[17], desc[18], desc[19], desc[20]]);
                let interval_type = desc[25] as usize;
                let mut intervals_100ns = Vec::new();
                if interval_type > 0 {
                    let count = interval_type.min((len - 26) / 4);
                    for i in 0..count {
                        let base = 26 + i * 4;
                        intervals_100ns.push(u32::from_le_bytes([
                            desc[base],
                            desc[base + 1],
                            desc[base + 2],
                            desc[base + 3],
                        ]));
                    }
                }
                modes.push(UvcVideoMode {
                    format,
                    format_index,
                    frame_index,
                    width,
                    height,
                    max_frame_bytes,
                    intervals_100ns,
                });
            }
            _ => {}
        }
    }

    modes
}

/// Select the UVC mode matching `format`, `width x height`, and closest FPS.
pub fn select_mode(
    modes: &[UvcVideoMode],
    format: CaptureFormat,
    width: u16,
    height: u16,
    target_fps: u32,
) -> Result<(&UvcVideoMode, u32), ElgatoError> {
    let mode = modes
        .iter()
        .find(|m| m.format == format && m.width == width && m.height == height)
        .ok_or_else(|| {
            let available: Vec<String> = modes
                .iter()
                .filter(|m| m.format == format)
                .map(|m| format!("{}x{}", m.width, m.height))
                .collect();
            ElgatoError::UvcTransfer(format!(
                "Mode {} {}x{} is not advertised by the 4K X. Available {} sizes: {}",
                format,
                width,
                height,
                format,
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            ))
        })?;

    if target_fps == 0 || mode.intervals_100ns.is_empty() {
        return Err(ElgatoError::UvcTransfer(format!(
            "No discrete frame intervals advertised for {} {}x{}",
            format, width, height
        )));
    }

    let target_interval = 10_000_000u64 / (target_fps as u64);
    let best = *mode
        .intervals_100ns
        .iter()
        .min_by_key(|&&iv| (iv as i64 - target_interval as i64).abs())
        .unwrap();

    let best_fps = 10_000_000.0 / (best as f64);
    if (best_fps - target_fps as f64).abs() > 1.0 {
        let rates: Vec<String> = mode
            .intervals_100ns
            .iter()
            .map(|&iv| format!("{:.2}", 10_000_000.0 / iv as f64))
            .collect();
        return Err(ElgatoError::UvcTransfer(format!(
            "{} {}x{} does not advertise {} fps. Advertised rates: {}",
            format,
            width,
            height,
            target_fps,
            rates.join(", ")
        )));
    }

    Ok((mode, best))
}

// ---------------------------------------------------------------------------
// UVC bulk payload header stripper & frame reassembler
// ---------------------------------------------------------------------------

/// Reassembles complete video frames from bulk USB transfers containing
/// `payload_size`-spaced UVC payload headers.
pub struct UvcFrameAssembler {
    payload_size: usize,
    expected_frame_bytes: Option<usize>,
    require_jpeg_soi: bool,
    buf: Vec<u8>,
    cur_fid: Option<u8>,
    frame_bad: bool,
    pub frames_emitted: u64,
    pub frames_dropped: u64,
    pub uvc_errors: u64,
}

impl UvcFrameAssembler {
    pub fn new(
        payload_size: usize,
        expected_frame_bytes: Option<usize>,
        require_jpeg_soi: bool,
    ) -> Self {
        let cap = expected_frame_bytes.unwrap_or(1024 * 1024).min(MAX_FRAME_BYTES);
        Self {
            payload_size: payload_size.max(16),
            expected_frame_bytes,
            require_jpeg_soi,
            buf: Vec::with_capacity(cap),
            cur_fid: None,
            frame_bad: false,
            frames_emitted: 0,
            frames_dropped: 0,
            uvc_errors: 0,
        }
    }

    /// Process one completed bulk transfer buffer and invoke `on_frame` for
    /// every valid, complete video frame.
    pub fn push_transfer<F>(&mut self, data: &[u8], mut on_frame: F)
    where
        F: FnMut(&[u8]),
    {
        let mut off = 0;
        while off < data.len() {
            let chunk_len = (data.len() - off).min(self.payload_size);
            let chunk = &data[off..off + chunk_len];
            off += chunk_len;

            if chunk.len() < 2 {
                self.frame_bad = true;
                break;
            }
            let hlen = chunk[0] as usize;
            let flags = chunk[1];
            // Valid 4K X UVC headers have EOH (0x80) set and hlen == 12 (or 2).
            if hlen < 2 || hlen > chunk.len() || (hlen != 12 && hlen != 2) || (flags & 0x80) == 0 {
                self.frame_bad = true;
                break;
            }

            let fid = flags & 0x01;
            if let Some(prev) = self.cur_fid
                && prev != fid
            {
                self.flush_frame(&mut on_frame);
            }
            self.cur_fid = Some(fid);

            if (flags & 0x40) != 0 {
                self.uvc_errors += 1;
                self.frame_bad = true;
            }

            let payload = &chunk[hlen..];
            if !self.frame_bad {
                if self.buf.len() + payload.len() <= MAX_FRAME_BYTES {
                    self.buf.extend_from_slice(payload);
                } else {
                    self.frame_bad = true;
                }
            }

            if (flags & 0x02) != 0 {
                self.flush_frame(&mut on_frame);
                self.cur_fid = None;
            }
        }
    }

    fn flush_frame<F>(&mut self, on_frame: &mut F)
    where
        F: FnMut(&[u8]),
    {
        if self.buf.is_empty() && !self.frame_bad {
            return;
        }
        let valid_size = self
            .expected_frame_bytes
            .is_none_or(|expected| self.buf.len() == expected);
        let valid_soi = !self.require_jpeg_soi
            || (self.buf.len() >= 4 && self.buf[0] == 0xff && self.buf[1] == 0xd8);

        if !self.frame_bad && !self.buf.is_empty() && valid_size && valid_soi {
            self.frames_emitted += 1;
            on_frame(&self.buf);
        } else {
            self.frames_dropped += 1;
        }
        self.buf.clear();
        self.frame_bad = false;
    }
}

// ---------------------------------------------------------------------------
// Capture CLI options and outputs
// ---------------------------------------------------------------------------

/// Output destination for `--capture`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureOutput {
    /// Measure sustained USB throughput and frame rate without writing video data.
    Benchmark,
    /// Write complete frames to a `v4l2loopback` device (e.g. `/dev/video10`).
    V4l2Loopback(String),
    /// Write raw complete frames to stdout (`-`) or a file path.
    RawFile(String),
}

/// Configuration for [`run_capture`].
#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub format: CaptureFormat,
    pub width: u16,
    pub height: u16,
    pub fps: u32,
    pub output: CaptureOutput,
    pub duration: Option<Duration>,
    pub max_frames: Option<u64>,
    pub urb_count: usize,
    pub urb_size: usize,
    pub quiet: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            format: CaptureFormat::Nv12,
            width: 1920,
            height: 1080,
            fps: 60,
            output: CaptureOutput::Benchmark,
            duration: Some(Duration::from_secs(5)),
            max_frames: None,
            urb_count: DEFAULT_URB_COUNT,
            urb_size: DEFAULT_URB_SIZE,
            quiet: false,
        }
    }
}

/// Build the 208-byte (64-bit) or 204-byte (32-bit) Linux `struct v4l2_format`
/// buffer for `V4L2_BUF_TYPE_VIDEO_OUTPUT`.
pub fn build_v4l2_output_format(
    width: u16,
    height: u16,
    format: CaptureFormat,
    sizeimage: u32,
) -> Vec<u8> {
    #[cfg(target_pointer_width = "64")]
    const STRUCT_LEN: usize = 208;
    #[cfg(not(target_pointer_width = "64"))]
    const STRUCT_LEN: usize = 204;

    let pix_offset = if STRUCT_LEN == 208 { 8 } else { 4 };
    let mut buf = vec![0u8; STRUCT_LEN];
    // type = V4L2_BUF_TYPE_VIDEO_OUTPUT (2)
    buf[0..4].copy_from_slice(&2u32.to_ne_bytes());
    // fmt.pix.width, height
    buf[pix_offset..pix_offset + 4].copy_from_slice(&(width as u32).to_ne_bytes());
    buf[pix_offset + 4..pix_offset + 8].copy_from_slice(&(height as u32).to_ne_bytes());
    // fmt.pix.pixelformat
    buf[pix_offset + 8..pix_offset + 12].copy_from_slice(&format.fourcc().to_ne_bytes());
    // fmt.pix.field = V4L2_FIELD_NONE (1)
    buf[pix_offset + 12..pix_offset + 16].copy_from_slice(&1u32.to_ne_bytes());
    // fmt.pix.bytesperline
    buf[pix_offset + 16..pix_offset + 20]
        .copy_from_slice(&format.bytes_per_line(width).to_ne_bytes());
    // fmt.pix.sizeimage
    buf[pix_offset + 20..pix_offset + 24].copy_from_slice(&sizeimage.to_ne_bytes());
    // fmt.pix.colorspace = V4L2_COLORSPACE_REC709 (3) or JPEG (7)
    let colorspace: u32 = if format == CaptureFormat::Mjpg { 7 } else { 3 };
    buf[pix_offset + 24..pix_offset + 28].copy_from_slice(&colorspace.to_ne_bytes());
    buf
}

#[cfg(target_os = "linux")]
pub(crate) mod platform {
    use super::*;
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn ioctl(fd: c_int, request: std::os::raw::c_ulong, ...) -> c_int;
        fn signal(sig: c_int, handler: usize) -> usize;
    }

    #[cfg(target_pointer_width = "64")]
    const VIDIOC_S_FMT: std::os::raw::c_ulong = 0xc0d0_5605;
    #[cfg(not(target_pointer_width = "64"))]
    const VIDIOC_S_FMT: std::os::raw::c_ulong = 0xc0cc_5605;

    const VIDIOC_S_PARM: std::os::raw::c_ulong = 0xc0cc_5616;

    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
    static HANDLERS_INSTALLED: std::sync::Once = std::sync::Once::new();

    extern "C" fn handle_sig(_sig: c_int) {
        STOP_REQUESTED.store(true, Ordering::Relaxed);
    }

    pub fn install_signal_handlers() {
        HANDLERS_INSTALLED.call_once(|| unsafe {
            signal(2, handle_sig as *const () as usize); // SIGINT
            signal(15, handle_sig as *const () as usize); // SIGTERM
        });
    }

    pub fn stop_requested() -> bool {
        STOP_REQUESTED.load(Ordering::Relaxed)
    }

    pub fn open_v4l2_output(
        path: &str,
        width: u16,
        height: u16,
        format: CaptureFormat,
        sizeimage: u32,
        interval_100ns: u32,
    ) -> io::Result<std::fs::File> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut fmt_buf = build_v4l2_output_format(width, height, format, sizeimage);
        let rc = unsafe { ioctl(file.as_raw_fd(), VIDIOC_S_FMT, fmt_buf.as_mut_ptr()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        // Best-effort VIDIOC_S_PARM for output framerate
        let mut parm = [0u8; 204];
        parm[0..4].copy_from_slice(&2u32.to_ne_bytes()); // V4L2_BUF_TYPE_VIDEO_OUTPUT
        parm[12..16].copy_from_slice(&interval_100ns.to_ne_bytes());
        parm[16..20].copy_from_slice(&10_000_000u32.to_ne_bytes());
        let _ = unsafe { ioctl(file.as_raw_fd(), VIDIOC_S_PARM, parm.as_mut_ptr()) };

        Ok(file)
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) mod platform {
    use super::*;

    pub fn install_signal_handlers() {}
    pub fn stop_requested() -> bool {
        false
    }
    pub fn open_v4l2_output(
        _path: &str,
        _width: u16,
        _height: u16,
        _format: CaptureFormat,
        _sizeimage: u32,
        _interval_100ns: u32,
    ) -> io::Result<std::fs::File> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--v4l2-out is only supported on Linux",
        ))
    }
}

// ---------------------------------------------------------------------------
// USB device discovery, VS negotiation, and async bulk transfer pool
// ---------------------------------------------------------------------------

pub(crate) struct VideoStreamInfo {
    pub(crate) device: Device<Context>,
    pub(crate) pid: u16,
    pub(crate) num_interfaces: u8,
    pub(crate) vs_interface: u8,
    pub(crate) bulk_endpoint: u8,
    pub(crate) modes: Vec<UvcVideoMode>,
}

pub(crate) fn find_4kx_video_stream(context: &Context) -> Result<VideoStreamInfo, ElgatoError> {
    for device in context.devices()?.iter() {
        let Ok(desc) = device.device_descriptor() else {
            continue;
        };
        if desc.vendor_id() != VENDOR_ID {
            continue;
        }
        let pid = desc.product_id();
        if !PIDS_4KX.iter().any(|&(known, _)| known == pid) {
            continue;
        }

        let cfg = device.active_config_descriptor()?;
        let num_interfaces = cfg.num_interfaces();
        for iface in cfg.interfaces() {
            for idesc in iface.descriptors() {
                // Video Class (14), VideoStreaming Subclass (2)
                if idesc.class_code() == 14 && idesc.sub_class_code() == 2 {
                    if let Some(ep) = idesc.endpoint_descriptors().find(|ep| {
                        ep.direction() == Direction::In && ep.transfer_type() == TransferType::Bulk
                    }) {
                        let modes = parse_vs_descriptors(idesc.extra());
                        return Ok(VideoStreamInfo {
                            device,
                            pid,
                            num_interfaces,
                            vs_interface: idesc.interface_number(),
                            bulk_endpoint: ep.address(),
                            modes,
                        });
                    }
                }
            }
        }
    }
    Err(ElgatoError::DeviceNotFound)
}

/// RAII guard that claims VideoStreaming Interface 1, optionally resets the
/// USB configuration on exit so the bulk endpoint is never left wedged for
/// `uvcvideo` or subsequent captures, and reattaches detached kernel drivers.
struct StreamHandle {
    handle: DeviceHandle<Context>,
    num_interfaces: u8,
    vs_interface: u8,
    detached_interfaces: Vec<u8>,
}

impl StreamHandle {
    fn open(info: &VideoStreamInfo, reset_config_first: bool) -> Result<Self, ElgatoError> {
        let handle = info.device.open()?;
        let mut detached_interfaces = Vec::new();

        if reset_config_first {
            for idx in 0..info.num_interfaces {
                if matches!(handle.kernel_driver_active(idx), Ok(true)) {
                    handle.detach_kernel_driver(idx)?;
                    detached_interfaces.push(idx);
                }
            }
            if let Err(err) = handle.set_active_configuration(1) {
                for &idx in &detached_interfaces {
                    let _ = handle.attach_kernel_driver(idx);
                }
                return Err(err.into());
            }
        } else if matches!(handle.kernel_driver_active(info.vs_interface), Ok(true)) {
            handle.detach_kernel_driver(info.vs_interface)?;
            detached_interfaces.push(info.vs_interface);
        }

        if let Err(err) = handle.claim_interface(info.vs_interface) {
            for &idx in &detached_interfaces {
                let _ = handle.attach_kernel_driver(idx);
            }
            if err == rusb::Error::Busy {
                return Err(ElgatoError::UvcTransfer(
                    "4K X streaming interface is busy (stop OBS, other capture apps, or `sudo systemctl stop elgato4k-capture`)".into(),
                ));
            }
            return Err(err.into());
        }

        Ok(Self {
            handle,
            num_interfaces: info.num_interfaces,
            vs_interface: info.vs_interface,
            detached_interfaces,
        })
    }

    fn reset_config_and_reclaim(&mut self) -> Result<(), ElgatoError> {
        let _ = self.handle.release_interface(self.vs_interface);
        for idx in 0..self.num_interfaces {
            if !self.detached_interfaces.contains(&idx)
                && matches!(self.handle.kernel_driver_active(idx), Ok(true))
            {
                self.handle.detach_kernel_driver(idx)?;
                self.detached_interfaces.push(idx);
            }
        }
        self.handle.set_active_configuration(1)?;
        self.handle.claim_interface(self.vs_interface)?;
        Ok(())
    }

    fn negotiate_vs(
        &self,
        format_index: u8,
        frame_index: u8,
        interval_100ns: u32,
    ) -> Result<(u32, u32), ElgatoError> {
        let mut ctrl = [0u8; 26];
        ctrl[0] = 0x01; // bmHint: dwFrameInterval
        ctrl[2] = format_index;
        ctrl[3] = frame_index;
        ctrl[4..8].copy_from_slice(&interval_100ns.to_le_bytes());

        let w_index = self.vs_interface as u16;
        self.handle
            .write_control(
                UVC_REQUEST_OUT,
                UVC_SET_CUR,
                VS_PROBE_CONTROL,
                w_index,
                &ctrl,
                USB_TIMEOUT,
            )
            .map_err(|e| ElgatoError::UvcTransfer(format!("VS_PROBE SET_CUR failed: {e}")))?;

        let n = self
            .handle
            .read_control(
                UVC_REQUEST_IN,
                UVC_GET_CUR,
                VS_PROBE_CONTROL,
                w_index,
                &mut ctrl,
                USB_TIMEOUT,
            )
            .map_err(|e| ElgatoError::UvcTransfer(format!("VS_PROBE GET_CUR failed: {e}")))?;
        if n < 26 {
            return Err(ElgatoError::UvcTransfer(format!(
                "VS_PROBE GET_CUR short response: {n} bytes"
            )));
        }

        self.handle
            .write_control(
                UVC_REQUEST_OUT,
                UVC_SET_CUR,
                VS_COMMIT_CONTROL,
                w_index,
                &ctrl,
                USB_TIMEOUT,
            )
            .map_err(|e| ElgatoError::UvcTransfer(format!("VS_COMMIT SET_CUR failed: {e}")))?;

        let frame_bytes = u32::from_le_bytes([ctrl[18], ctrl[19], ctrl[20], ctrl[21]]);
        let raw_payload = u32::from_le_bytes([ctrl[22], ctrl[23], ctrl[24], ctrl[25]]);
        // The 4K X sometimes reports dwMaxPayloadTransferSize=0 on subsequent
        // probes; its hardware UVC bulk payload stride is 16 KiB.
        let payload_bytes = if raw_payload < 1024 { 16384 } else { raw_payload };
        Ok((frame_bytes, payload_bytes))
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(self.vs_interface);
        // Detach remaining interfaces briefly so SET_CONFIGURATION(1) can
        // reset the bulk endpoint cleanly before kernel drivers reattach.
        for idx in 0..self.num_interfaces {
            if !self.detached_interfaces.contains(&idx)
                && matches!(self.handle.kernel_driver_active(idx), Ok(true))
                && self.handle.detach_kernel_driver(idx).is_ok()
            {
                self.detached_interfaces.push(idx);
            }
        }
        let _ = self.handle.set_active_configuration(1);
        for &idx in &self.detached_interfaces {
            let _ = self.handle.attach_kernel_driver(idx);
        }
    }
}

enum PacketMsg {
    Chunk(Vec<u8>),
    Flush,
}

struct TransferContext {
    tx: SyncSender<PacketMsg>,
    free_rx: Receiver<Vec<u8>>,
    raw_bytes: u64,
    usb_errors: u64,
    timeouts: u64,
    first_data_at: Option<Instant>,
    active: usize,
    stop: bool,
}

extern "system" fn bulk_callback(xfer: *mut ffi::libusb_transfer) {
    unsafe {
        let ctx = &mut *((*xfer).user_data as *mut TransferContext);
        let status = (*xfer).status;
        if status == ffi::constants::LIBUSB_TRANSFER_COMPLETED {
            let actual = (*xfer).actual_length.max(0) as usize;
            if actual > 0 {
                if ctx.first_data_at.is_none() {
                    ctx.first_data_at = Some(Instant::now());
                }
                ctx.raw_bytes += actual as u64;
                let data = std::slice::from_raw_parts((*xfer).buffer, actual);
                let mut buf = ctx.free_rx.try_recv().unwrap_or_else(|_| Vec::with_capacity(actual));
                buf.clear();
                buf.extend_from_slice(data);
                if ctx.tx.send(PacketMsg::Chunk(buf)).is_err() {
                    ctx.stop = true;
                }
            }
        } else if status == ffi::constants::LIBUSB_TRANSFER_TIMED_OUT {
            ctx.timeouts += 1;
        } else if status != ffi::constants::LIBUSB_TRANSFER_CANCELLED {
            ctx.usb_errors += 1;
        }

        let should_resubmit = !ctx.stop
            && (status == ffi::constants::LIBUSB_TRANSFER_COMPLETED
                || status == ffi::constants::LIBUSB_TRANSFER_TIMED_OUT);
        if should_resubmit && ffi::libusb_submit_transfer(xfer) == 0 {
            return;
        }
        ctx.active = ctx.active.saturating_sub(1);
    }
}

struct AsyncTransferPool {
    transfers: Vec<*mut ffi::libusb_transfer>,
    buffers: Vec<Vec<u8>>,
}

impl AsyncTransferPool {
    fn new(
        handle: &DeviceHandle<Context>,
        endpoint: u8,
        urb_count: usize,
        urb_size: usize,
        ctx: &mut TransferContext,
    ) -> Result<Self, ElgatoError> {
        let mut transfers = Vec::with_capacity(urb_count);
        let mut buffers = Vec::with_capacity(urb_count);
        let ctx_ptr = ctx as *mut TransferContext as *mut c_void;

        for _ in 0..urb_count {
            let mut buf = vec![0u8; urb_size];
            let xfer = unsafe { ffi::libusb_alloc_transfer(0) };
            if xfer.is_null() {
                return Err(ElgatoError::UvcTransfer(
                    "libusb_alloc_transfer returned null".into(),
                ));
            }
            unsafe {
                ffi::libusb_fill_bulk_transfer(
                    xfer,
                    handle.as_raw(),
                    endpoint,
                    buf.as_mut_ptr() as *mut c_uchar,
                    urb_size as c_int,
                    bulk_callback,
                    ctx_ptr,
                    BULK_URB_TIMEOUT_MS,
                );
            }
            transfers.push(xfer);
            buffers.push(buf);
        }

        for &xfer in &transfers {
            let rc = unsafe { ffi::libusb_submit_transfer(xfer) };
            if rc != 0 {
                ctx.stop = true;
                for &submitted in &transfers {
                    unsafe {
                        ffi::libusb_cancel_transfer(submitted);
                    }
                }
                let deadline = Instant::now() + Duration::from_millis(500);
                while ctx.active > 0 && Instant::now() < deadline {
                    let _ = handle.context().handle_events(Some(Duration::from_millis(20)));
                }
                for x in transfers {
                    unsafe {
                        ffi::libusb_free_transfer(x);
                    }
                }
                return Err(ElgatoError::UvcTransfer(format!(
                    "libusb_submit_transfer failed: {rc}"
                )));
            }
            ctx.active += 1;
        }

        Ok(Self { transfers, buffers })
    }

    fn cancel_and_drain(&mut self, usb_ctx: &Context, ctx: &mut TransferContext) {
        ctx.stop = true;
        for &xfer in &self.transfers {
            let rc = unsafe { ffi::libusb_cancel_transfer(xfer) };
            if rc == ffi::constants::LIBUSB_ERROR_NOT_FOUND {
                // Already completed or not submitted; callback won't run again
            }
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while ctx.active > 0 && Instant::now() < deadline {
            let _ = usb_ctx.handle_events(Some(Duration::from_millis(10)));
        }
    }
}

impl Drop for AsyncTransferPool {
    fn drop(&mut self) {
        for xfer in self.transfers.drain(..) {
            unsafe {
                ffi::libusb_free_transfer(xfer);
            }
        }
        self.buffers.clear();
    }
}

struct WorkerStats {
    frames_emitted: u64,
    frames_dropped: u64,
    uvc_errors: u64,
    error: Option<io::Error>,
}

/// Run high-throughput Bulk USB capture on the Elgato 4K X.
pub fn run_capture(opts: &CaptureOptions) -> Result<(), Box<dyn std::error::Error>> {
    if opts.urb_count == 0 || opts.urb_size < 16 * 1024 {
        return Err("URB count must be >= 1 and URB size >= 16384 bytes".into());
    }

    let usb_ctx = Context::new()?;
    let info = find_4kx_video_stream(&usb_ctx)?;
    let (mode, interval) = select_mode(&info.modes, opts.format, opts.width, opts.height, opts.fps)?;

    let mut stream_handle = StreamHandle::open(&info, false)?;
    let (negotiated_frame_bytes, payload_bytes) =
        stream_handle.negotiate_vs(mode.format_index, mode.frame_index, interval)?;

    let expected_bytes = opts.format.expected_frame_bytes(opts.width, opts.height);
    let fallback_frame_bytes = if negotiated_frame_bytes > 0 {
        negotiated_frame_bytes
    } else {
        mode.max_frame_bytes.max(4 * 1024 * 1024)
    };
    let sizeimage = expected_bytes.unwrap_or(fallback_frame_bytes as usize) as u32;

    let mut raw_writer: Option<Box<dyn Write + Send>> = match &opts.output {
        CaptureOutput::Benchmark => None,
        CaptureOutput::V4l2Loopback(dev) => {
            let file = platform::open_v4l2_output(
                dev,
                opts.width,
                opts.height,
                opts.format,
                sizeimage,
                interval,
            )?;
            Some(Box::new(file))
        }
        CaptureOutput::RawFile(path) if path == "-" => Some(Box::new(io::stdout())),
        CaptureOutput::RawFile(path) => {
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(Path::new(path))?;
            Some(Box::new(file))
        }
    };

    eprintln!(
        "4K X (0fd9:{:04x}) bulk capture: {} {}x{} @ {:.2} fps | payload={}B frame={}B | URBs={}x{} KiB",
        info.pid,
        opts.format,
        opts.width,
        opts.height,
        10_000_000.0 / interval as f64,
        payload_bytes,
        sizeimage,
        opts.urb_count,
        opts.urb_size / 1024,
    );

    platform::install_signal_handlers();

    let ring_depth = opts.urb_count * 4;
    let (tx, rx) = mpsc::sync_channel::<PacketMsg>(ring_depth);
    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(ring_depth);
    for _ in 0..ring_depth {
        let _ = free_tx.try_send(Vec::with_capacity(opts.urb_size));
    }

    let emitted_shared = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let dropped_shared = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let uvc_err_shared = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let worker_stop = std::sync::Arc::new(AtomicBool::new(false));

    let emitted_w = emitted_shared.clone();
    let dropped_w = dropped_shared.clone();
    let uvc_err_w = uvc_err_shared.clone();
    let stop_w = worker_stop.clone();
    let max_frames = opts.max_frames;
    let require_soi = opts.format == CaptureFormat::Mjpg;

    let worker = thread::spawn(move || {
        let mut assembler =
            UvcFrameAssembler::new(payload_bytes as usize, expected_bytes, require_soi);
        let mut io_err: Option<io::Error> = None;

        while let Ok(msg) = rx.recv() {
            match msg {
                PacketMsg::Flush => {
                    assembler = UvcFrameAssembler::new(
                        payload_bytes as usize,
                        expected_bytes,
                        require_soi,
                    );
                }
                PacketMsg::Chunk(buf) => {
                    assembler.push_transfer(&buf, |frame| {
                        if io_err.is_none()
                            && let Some(writer) = raw_writer.as_mut()
                            && let Err(err) = writer.write_all(frame)
                        {
                            io_err = Some(err);
                        }
                    });
                    let _ = free_tx.try_send(buf);
                    emitted_w.store(assembler.frames_emitted, Ordering::Relaxed);
                    dropped_w.store(assembler.frames_dropped, Ordering::Relaxed);
                    uvc_err_w.store(assembler.uvc_errors, Ordering::Relaxed);
                    if io_err.is_some()
                        || max_frames.is_some_and(|m| assembler.frames_emitted >= m)
                    {
                        stop_w.store(true, Ordering::Relaxed);
                    }
                }
            }
        }

        WorkerStats {
            frames_emitted: assembler.frames_emitted,
            frames_dropped: assembler.frames_dropped,
            uvc_errors: assembler.uvc_errors,
            error: io_err,
        }
    });

    let mut transfer_ctx = TransferContext {
        tx: tx.clone(),
        free_rx,
        raw_bytes: 0,
        usb_errors: 0,
        timeouts: 0,
        first_data_at: None,
        active: 0,
        stop: false,
    };

    let mut started = Instant::now();
    let mut pool = AsyncTransferPool::new(
        &stream_handle.handle,
        info.bulk_endpoint,
        opts.urb_count,
        opts.urb_size,
        &mut transfer_ctx,
    )?;

    let mut retried_config = false;
    let mut last_report = Instant::now();
    let mut last_frames = 0u64;
    let mut last_bytes = 0u64;

    loop {
        if platform::stop_requested()
            || worker_stop.load(Ordering::Relaxed)
            || transfer_ctx.active == 0
        {
            break;
        }
        if let Some(dur) = opts.duration
            && started.elapsed() >= dur
        {
            break;
        }

        // If the bulk endpoint came in wedged or stalled right after initial
        // mode negotiation, reset USB config once and re-negotiate.
        if !retried_config
            && started.elapsed() >= Duration::from_millis(1600)
            && emitted_shared.load(Ordering::Relaxed) == 0
            && transfer_ctx.raw_bytes <= (opts.urb_size as u64) * 8
        {
            retried_config = true;
            eprintln!("  No frames within 1.6s; resetting USB configuration and re-negotiating...");
            pool.cancel_and_drain(&usb_ctx, &mut transfer_ctx);
            drop(pool);
            let _ = tx.send(PacketMsg::Flush);
            stream_handle.reset_config_and_reclaim()?;
            stream_handle.negotiate_vs(mode.format_index, mode.frame_index, interval)?;
            transfer_ctx.raw_bytes = 0;
            transfer_ctx.first_data_at = None;
            transfer_ctx.stop = false;
            started = Instant::now();
            last_report = Instant::now();
            last_frames = 0;
            last_bytes = 0;
            pool = AsyncTransferPool::new(
                &stream_handle.handle,
                info.bulk_endpoint,
                opts.urb_count,
                opts.urb_size,
                &mut transfer_ctx,
            )?;
            continue;
        }

        let _ = usb_ctx.handle_events(Some(Duration::from_millis(50)));

        let report_dt = last_report.elapsed().as_secs_f64();
        if report_dt >= 1.0 {
            if !opts.quiet {
                let cur_frames = emitted_shared.load(Ordering::Relaxed);
                let cur_bytes = transfer_ctx.raw_bytes;
                let fps = (cur_frames - last_frames) as f64 / report_dt;
                let mibs = ((cur_bytes - last_bytes) as f64 / (1024.0 * 1024.0)) / report_dt;
                eprintln!(
                    "  {:.1} fps | {:.1} MiB/s | emitted={} dropped={} uvc_err={} usb_err={}",
                    fps,
                    mibs,
                    cur_frames,
                    dropped_shared.load(Ordering::Relaxed),
                    uvc_err_shared.load(Ordering::Relaxed),
                    transfer_ctx.usb_errors,
                );
                last_frames = cur_frames;
                last_bytes = cur_bytes;
            }
            last_report = Instant::now();
        }
    }

    pool.cancel_and_drain(&usb_ctx, &mut transfer_ctx);
    drop(pool);
    drop(transfer_ctx.tx);
    drop(tx);
    let stats = worker.join().map_err(|_| "capture worker panicked")?;

    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let lock_ms = transfer_ctx
        .first_data_at
        .map(|t| t.duration_since(started).as_millis() as i64)
        .unwrap_or(-1);
    let avg_mibs = (transfer_ctx.raw_bytes as f64 / (1024.0 * 1024.0)) / elapsed;
    let avg_fps = stats.frames_emitted as f64 / elapsed;

    eprintln!(
        "Capture finished in {:.2}s (first packet: {} ms): {:.1} MiB/s, {:.1} avg fps, {} frames emitted, {} dropped, {} UVC errors, {} USB errors, {} timeouts",
        elapsed,
        lock_ms,
        avg_mibs,
        avg_fps,
        stats.frames_emitted,
        stats.frames_dropped,
        stats.uvc_errors,
        transfer_ctx.usb_errors,
        transfer_ctx.timeouts,
    );

    if let Some(err) = stats.error {
        return Err(err.into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn nv12_mode_bytes(w: u16, h: u16, idx: u8) -> Vec<u8> {
        let fsz = (w as u32) * (h as u32) * 3 / 2;
        let mut v = vec![
            30, 0x24, 0x05, idx, 0x00,
        ];
        v.extend_from_slice(&w.to_le_bytes());
        v.extend_from_slice(&h.to_le_bytes());
        v.extend_from_slice(&[0; 8]); // min/max bitrate
        v.extend_from_slice(&fsz.to_le_bytes());
        v.extend_from_slice(&166666u32.to_le_bytes()); // default interval
        v.push(1); // 1 discrete interval
        v.extend_from_slice(&166666u32.to_le_bytes());
        v
    }

    #[test]
    fn parse_descriptors_extracts_nv12_and_mjpg() {
        let mut desc = Vec::new();
        // VS_FORMAT_UNCOMPRESSED NV12, format_index=3
        desc.extend_from_slice(&[
            27, 0x24, 0x04, 3, 1, b'N', b'V', b'1', b'2', 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00,
            0xaa, 0x00, 0x38, 0x9b, 0x71, 12, 1, 0, 0, 0, 0,
        ]);
        desc.extend_from_slice(&nv12_mode_bytes(3840, 2160, 9));
        // VS_FORMAT_MJPEG, format_index=2
        desc.extend_from_slice(&[11, 0x24, 0x06, 2, 1, 0, 0, 0, 0, 0, 0]);
        let mut mjpg_frame = nv12_mode_bytes(1920, 1080, 2);
        mjpg_frame[2] = 0x07; // VS_FRAME_MJPEG
        desc.extend_from_slice(&mjpg_frame);

        let modes = parse_vs_descriptors(&desc);
        assert_eq!(modes.len(), 2);
        assert_eq!(modes[0].format, CaptureFormat::Nv12);
        assert_eq!(modes[0].format_index, 3);
        assert_eq!(modes[0].frame_index, 9);
        assert_eq!((modes[0].width, modes[0].height), (3840, 2160));
        assert_eq!(modes[1].format, CaptureFormat::Mjpg);
        assert_eq!(modes[1].format_index, 2);
        assert_eq!((modes[1].width, modes[1].height), (1920, 1080));

        let (m, iv) = select_mode(&modes, CaptureFormat::Nv12, 3840, 2160, 60).unwrap();
        assert_eq!(m.frame_index, 9);
        assert_eq!(iv, 166666);
        assert!(select_mode(&modes, CaptureFormat::Nv12, 3840, 2160, 120).is_err());
    }

    #[test]
    fn assembler_strips_12b_headers_and_drops_error_frames() {
        let mut asm = UvcFrameAssembler::new(16, Some(8), false);
        let mut frames = Vec::new();

        // Bad startup chunk (ERR bit 0x40 set) + EOF
        let mut pkt_bad = vec![12, 0x80 | 0x40 | 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        pkt_bad.extend_from_slice(&[1, 2, 3, 4]);
        // Good frame across two 16-byte UVC payloads: 4 bytes + 4 bytes = 8 bytes
        let mut pkt_good = vec![12, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 20, 30, 40];
        pkt_good.extend_from_slice(&[12, 0x80 | 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 50, 60, 70, 80]);

        asm.push_transfer(&pkt_bad, |f| frames.push(f.to_vec()));
        asm.push_transfer(&pkt_good, |f| frames.push(f.to_vec()));

        assert_eq!(asm.uvc_errors, 1);
        assert_eq!(asm.frames_dropped, 1);
        assert_eq!(asm.frames_emitted, 1);
        assert_eq!(frames, vec![vec![10, 20, 30, 40, 50, 60, 70, 80]]);
    }

    #[test]
    fn assembler_rejects_mjpeg_without_soi() {
        let mut asm = UvcFrameAssembler::new(32, None, true);
        let mut frames = Vec::new();
        let mut bad_jpg = vec![12, 0x80 | 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44];
        bad_jpg[1] |= 0x01;
        let good_jpg = vec![12, 0x80 | 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xd8, 0xff, 0xd9];

        asm.push_transfer(&bad_jpg, |f| frames.push(f.to_vec()));
        asm.push_transfer(&good_jpg, |f| frames.push(f.to_vec()));

        assert_eq!(asm.frames_dropped, 1);
        assert_eq!(asm.frames_emitted, 1);
        assert_eq!(frames, vec![vec![0xff, 0xd8, 0xff, 0xd9]]);
    }

    #[test]
    fn v4l2_output_format_encodes_expected_offsets() {
        let buf = build_v4l2_output_format(3840, 2160, CaptureFormat::Nv12, 12_441_600);
        let pix_off = if buf.len() == 208 { 8 } else { 4 };
        assert_eq!(u32::from_ne_bytes(buf[0..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_ne_bytes(buf[pix_off..pix_off + 4].try_into().unwrap()), 3840);
        assert_eq!(u32::from_ne_bytes(buf[pix_off + 4..pix_off + 8].try_into().unwrap()), 2160);
        assert_eq!(
            &buf[pix_off + 8..pix_off + 12],
            b"NV12"
        );
        assert_eq!(
            u32::from_ne_bytes(buf[pix_off + 20..pix_off + 24].try_into().unwrap()),
            12_441_600
        );
    }
}
