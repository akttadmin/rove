//! ROVE_DEMO only: records the app's own window to an MP4 by snapshotting its
//! web view (WebKit's takeSnapshot needs no screen-recording permission) and
//! piping the frames into ffmpeg. Used to make the setup-wizard video.
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::NSImage;
use objc2_core_graphics::{CGDataProvider, CGImage};
use objc2_foundation::{NSError, NSNumber};
use objc2_web_kit::{WKSnapshotConfiguration, WKWebView};
use tauri::WebviewWindow;

const FPS: u32 = 30;
/// Snapshot width in points; Retina screens return twice as many pixels.
const SNAPSHOT_POINTS: f64 = 1360.0;

struct Frame {
    at: Instant,
    width: usize,
    height: usize,
    pix_fmt: &'static str,
    bytes: Vec<u8>,
}

pub struct Recording {
    stop: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<Result<String, String>>>,
}

impl Recording {
    pub fn start(window: WebviewWindow, out: PathBuf) -> Result<Self, String> {
        let ffmpeg = ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
            .ok_or("ffmpeg is not installed")?;
        let stop = Arc::new(AtomicBool::new(false));
        let inflight = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Frame>(6);
        let writer = std::thread::spawn(move || write_frames(rx, ffmpeg, out));
        let ticker_stop = stop.clone();
        let ticker = std::thread::spawn(move || {
            let period = Duration::from_secs_f64(1.0 / f64::from(FPS));
            let mut next = Instant::now();
            while !ticker_stop.load(Ordering::Relaxed) {
                if !inflight.swap(true, Ordering::AcqRel) {
                    let tx = tx.clone();
                    let inflight = inflight.clone();
                    let queued = window.with_webview(move |webview| snapshot(webview.inner(), tx, inflight));
                    if queued.is_err() {
                        break;
                    }
                }
                next += period;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
            // Dropping the last sender lets the writer finish.
        });
        Ok(Self { stop, ticker: Some(ticker), writer: Some(writer) })
    }

    pub fn finish(mut self) -> Result<String, String> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.ticker.take() {
            let _ = t.join();
        }
        // Give the last snapshot callback a moment to release its sender.
        std::thread::sleep(Duration::from_millis(300));
        self.writer.take().map(|w| w.join().unwrap_or_else(|_| Err("recorder crashed".into()))).unwrap_or(Err("not recording".into()))
    }
}

/// Runs on the main thread (inside with_webview).
fn snapshot(webview: *mut std::ffi::c_void, tx: SyncSender<Frame>, inflight: Arc<AtomicBool>) {
    let Some(mtm) = MainThreadMarker::new() else {
        inflight.store(false, Ordering::Release);
        return;
    };
    // SAFETY: on macOS, Tauri's platform web view is a WKWebView, valid for
    // the duration of this main-thread callback.
    let webview: &WKWebView = unsafe { &*(webview as *const WKWebView) };
    let config = unsafe { WKSnapshotConfiguration::new(mtm) };
    unsafe {
        config.setSnapshotWidth(Some(&NSNumber::new_f64(SNAPSHOT_POINTS)));
        config.setAfterScreenUpdates(false);
    }
    let done = inflight.clone();
    let block = RcBlock::new(move |image: *mut NSImage, _error: *mut NSError| {
        // SAFETY: WebKit passes a valid NSImage (or null) for this call.
        if let Some(image) = unsafe { image.as_ref() } {
            if let Some(frame) = unsafe { copy_frame(image) } {
                match tx.try_send(frame) {
                    Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
                }
            }
        }
        done.store(false, Ordering::Release);
    });
    unsafe { webview.takeSnapshotWithConfiguration_completionHandler(Some(&config), &block) };
}

unsafe fn copy_frame(image: &NSImage) -> Option<Frame> {
    let at = Instant::now();
    let cg = unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }?;
    let cg: &CGImage = &cg;
    let width = CGImage::width(Some(cg));
    let height = CGImage::height(Some(cg));
    let stride = CGImage::bytes_per_row(Some(cg));
    if CGImage::bits_per_pixel(Some(cg)) != 32 || width == 0 || height == 0 {
        return None;
    }
    let info = CGImage::bitmap_info(Some(cg)).0;
    let little = info & 0x7000 == 0x2000;
    let alpha = info & 0x1f;
    // alpha: 1 premultiplied last, 2 premultiplied first, 3 last, 4 first, 5 skip last, 6 skip first
    let alpha_first = matches!(alpha, 2 | 4 | 6);
    let pix_fmt = match (little, alpha_first) {
        (true, true) => "bgra",
        (true, false) => "abgr",
        (false, true) => "argb",
        (false, false) => "rgba",
    };
    let provider = CGImage::data_provider(Some(cg))?;
    let data = CGDataProvider::data(Some(&provider))?;
    let len = data.length() as usize;
    let ptr = data.byte_ptr();
    if ptr.is_null() || len < stride * (height - 1) + width * 4 {
        return None;
    }
    // SAFETY: CFData owns `len` bytes at `ptr` for as long as `data` lives.
    let all = unsafe { std::slice::from_raw_parts(ptr, len) };
    let mut bytes = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        bytes.extend_from_slice(&all[row * stride..row * stride + width * 4]);
    }
    Some(Frame { at, width, height, pix_fmt, bytes })
}

/// Keeps real time: a slow snapshot repeats the previous frame, a fast one is skipped.
fn write_frames(rx: Receiver<Frame>, ffmpeg: &str, out: PathBuf) -> Result<String, String> {
    let mut child: Option<(Child, usize, usize)> = None;
    let mut start: Option<Instant> = None;
    let mut written: u64 = 0;
    let mut last: Option<Vec<u8>> = None;
    for frame in rx {
        if child.is_none() {
            let size = format!("{}x{}", frame.width, frame.height);
            let spawned = Command::new(ffmpeg)
                .args(["-y", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", frame.pix_fmt, "-s", &size, "-r", &FPS.to_string(), "-i", "-"])
                .args(["-vf", "scale=1920:-2:flags=lanczos,format=yuv420p", "-c:v", "h264_videotoolbox", "-b:v", "14M", "-movflags", "+faststart"])
                .arg(&out)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("could not start ffmpeg: {e}"))?;
            child = Some((spawned, frame.width, frame.height));
            start = Some(frame.at);
        }
        let (proc, w, h) = child.as_mut().unwrap();
        if frame.width != *w || frame.height != *h {
            continue;
        }
        let due = (frame.at.duration_since(start.unwrap()).as_secs_f64() * f64::from(FPS)).round() as u64 + 1;
        let stdin = proc.stdin.as_mut().ok_or("ffmpeg closed")?;
        while written + 1 < due {
            if let Some(prev) = &last {
                stdin.write_all(prev).map_err(|e| e.to_string())?;
            } else {
                stdin.write_all(&frame.bytes).map_err(|e| e.to_string())?;
            }
            written += 1;
        }
        if written < due {
            stdin.write_all(&frame.bytes).map_err(|e| e.to_string())?;
            written += 1;
        }
        last = Some(frame.bytes);
    }
    let (mut proc, _, _) = child.ok_or("no frames were captured")?;
    drop(proc.stdin.take());
    let status = proc.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("ffmpeg failed ({status})"));
    }
    Ok(format!("{} ({} frames)", out.display(), written))
}
